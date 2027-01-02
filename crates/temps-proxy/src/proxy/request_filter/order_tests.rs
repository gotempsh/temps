// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pins the order of the checks in `request_filter`.
//!
//! Each test sets up a request two checks would both answer and asserts which
//! one does, through the real hook over an in-memory session. The database is
//! a mock serving only the settings row, so none of this needs Docker.

use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use pingora_http::RequestHeader;
use pingora_proxy::{ProxyHttp, Session};
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase};
use temps_core::admin_gate::{AdminGateConfig, AdminGateHandle, AdminGateSource};
use temps_core::gate::{GateKind, GatePolicy, TempsGate};
use temps_core::probe_auth::ResponseSource;
use temps_core::{ProjectIpGate, RequestPolicyContext, RequestPolicyDecision, RequestPolicyGate};
use temps_entities::deployment_config::{
    DeploymentConfig, PasswordProtectionConfig, RateLimitConfig, SecurityConfig,
};
use temps_entities::ingress_mode::IngressMode;
use temps_entities::{deployments, environments, project_edge_rules, projects, settings};
use temps_routes::{BackendEntry, BackendType, CachedPeerTable, PathRoute, RouteInfo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::ProxyConfig;
use crate::edge_rules::EdgeRuleGate;
use crate::handler::password_wall::PASSWORD_VERIFY_PATH;
use crate::on_demand::SleepingEnvironmentInfo;
use crate::on_demand::{ContainerLifecycle, OnDemandError, OnDemandManager};
use crate::on_demand_cert::{
    CertProvisionFailure, OnDemandCertConfig, OnDemandCertManager, OnDemandCertProvisioner,
    OnDemandCertState,
};
use crate::proxy::{LoadBalancer, ProxyContext};
use crate::service::acme_challenge_cache::{AcmeChallengeCache, PendingChallenge};
use crate::services::{ProjectContextResolverImpl, UpstreamResolverImpl};
use crate::traits::{ProjectContextResolver, UpstreamResolver};

const HOST: &str = "app.example.test";
const CLEAN_IP: &str = "8.8.8.8";
/// On the Shield block list below.
const SHIELD_BLOCKED_IP: &str = "185.93.89.7";
const ACME_TOKEN: &str = "stored-token";
const ACME_PATH: &str = "/.well-known/acme-challenge/stored-token";
const PROJECT: i32 = 10;
const ENVIRONMENT: i32 = 20;
const OTHER_ENVIRONMENT: i32 = 21;

pub(super) struct Fixture {
    pub(super) lb: LoadBalancer,
    routes: Arc<CachedPeerTable>,
}

fn mock_db(app_settings: temps_config::AppSettings) -> Arc<DatabaseConnection> {
    let now = chrono::Utc::now();
    let row = settings::Model {
        id: 1,
        data: serde_json::to_value(app_settings).expect("settings serialize"),
        created_at: now,
        updated_at: now,
    };
    Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![row]; 16])
            .into_connection(),
    )
}

fn fixture_with(config: ProxyConfig) -> Fixture {
    fixture_with_settings(config, temps_config::AppSettings::default())
}

fn fixture_with_settings(config: ProxyConfig, app_settings: temps_config::AppSettings) -> Fixture {
    fixture_with_db(config, mock_db(app_settings))
}

/// The fixture over a database the caller scripted.
pub(super) fn fixture_with_db(config: ProxyConfig, db: Arc<DatabaseConnection>) -> Fixture {
    let server_config = temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgresql://test@localhost/test".to_string(),
        None,
        None,
    )
    .expect("server config");
    let config_service = Arc::new(temps_config::ConfigService::new(
        Arc::new(server_config),
        db.clone(),
    ));

    let geoip = Arc::new(temps_geo::GeoIpService::Mock(
        temps_geo::MockGeoIpService::new(),
    ));
    let ip_service = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
    let log_storage: Arc<dyn crate::storage::ProxyLogStorage> = Arc::new(
        crate::storage::TimescaleDbProxyLogStore::new(db.clone(), ip_service.clone()),
    );
    let (proxy_log_handle, tracking_handle, _writer) =
        crate::service::proxy_log_batch_writer::ProxyLogBatchWriter::new(
            db.clone(),
            ip_service,
            log_storage,
        );

    let routes = Arc::new(CachedPeerTable::new(db.clone()));
    routes.mark_loaded_for_test();
    let upstream_resolver = Arc::new(UpstreamResolverImpl::new(
        Arc::new(config),
        Arc::new(crate::service::lb_service::LbService::new(db.clone())),
        routes.clone(),
    )) as Arc<dyn UpstreamResolver>;
    let project_context_resolver = Arc::new(ProjectContextResolverImpl::new(routes.clone()))
        as Arc<dyn ProjectContextResolver>;

    let mut lb = LoadBalancer::new(
        upstream_resolver,
        proxy_log_handle,
        tracking_handle,
        project_context_resolver,
        Arc::new(
            temps_core::CookieCrypto::new("default-32-byte-key-for-testing!").expect("crypto"),
        ),
        db.clone(),
        config_service,
        Arc::new(
            crate::service::ip_access_control_service::IpAccessControlService::new(db.clone()),
        ),
        Arc::new(temps_core::OpenIpGate),
        Arc::new(crate::shield::test_gate()),
        Arc::new(crate::service::cert_host_cache::CertHostCache::new(db)),
        false,
    );
    lb.acme_challenges = Arc::new(AcmeChallengeCache::with_pending_for_tests(vec![
        PendingChallenge {
            domain: HOST.to_string(),
            token: ACME_TOKEN.to_string(),
            key_authorization: "stored-token.thumbprint".to_string(),
        },
    ]));
    let now = temps_shield::unix_now() as i64;
    let lists = crate::shield::ShieldLists::from_snapshot(&temps_shield::ShieldSnapshot {
        revision: 1,
        generated_at: now,
        lists: vec![temps_shield::SourceList::new(
            "test_block_list",
            temps_shield::ListVerdict::Block,
            now,
            None,
            temps_shield::Network::parse("185.93.89.0/24"),
        )],
        ..temps_shield::ShieldSnapshot::default()
    });
    let lb = lb.with_shield_lists(Arc::new(lists));
    Fixture { lb, routes }
}

fn fixture() -> Fixture {
    fixture_with(ProxyConfig::default())
}

pub(in crate::proxy) fn project(id: i32) -> projects::Model {
    let now = chrono::Utc::now();
    projects::Model {
        id,
        name: format!("project-{id}"),
        repo_name: format!("project-{id}"),
        repo_owner: "test".to_string(),
        directory: String::new(),
        pull_only_root_directory: false,
        main_branch: "main".to_string(),
        preset: temps_entities::preset::Preset::NextJs,
        preset_config: None,
        deployment_config: None,
        created_at: now,
        updated_at: now,
        slug: format!("project-{id}"),
        is_deleted: false,
        deleted_at: None,
        last_deployment: None,
        is_public_repo: false,
        git_url: None,
        git_provider_connection_id: None,
        attack_mode: false,
        shield_mode: "off".to_string(),
        ai_alert_summaries_enabled: None,
        ai_debug_chat_enabled: None,
        ai_write_actions_enabled: false,
        error_source_context_enabled: false,
        vulnerability_scanning_enabled: false,
        error_source_root: None,
        enable_preview_environments: false,
        preview_envs_on_demand: false,
        preview_envs_idle_timeout_seconds: 300,
        preview_envs_wake_timeout_seconds: 30,
        source_type: Default::default(),
        project_type: temps_entities::types::ProjectType::Server,
        allow_alternate_sources: None,
        hosting: Default::default(),
        template_slug: None,
        service_template: None,
        gitlab_webhook_id: None,
        gitlab_webhook_signing_token: None,
        gitea_webhook_signing_token: None,
        github_webhook_id: None,
        github_webhook_signing_token: None,
        bitbucket_webhook_token: None,
        bitbucket_webhook_hook_id: None,
        generic_webhook_token: None,
        cross_project_trace_sharing: false,
        serves_own_temps_api: false,
        ai_api_traffic_summary_enabled: None,
        image_retention_hours: None,
        cloud_telemetry_fidelity: Default::default(),
        cloud_telemetry_attribute_allowlist: Vec::new(),
        cloud_telemetry_write_mode: Default::default(),
        cloud_analytics_write_mode: Default::default(),
        analytics_identity_mode: Default::default(),
        log_ingest_lines_per_sec: None,
        log_ingest_kib_per_sec: None,
        instantiation_token: None,
        allowed_capabilities: Vec::new(),
        read_only_root_paths: None,
        refuse_root_images: false,
        identical_build_mode: Default::default(),
        identical_build_scope: Default::default(),
    }
}

pub(in crate::proxy) fn environment(id: i32, project_id: i32) -> environments::Model {
    let now = chrono::Utc::now();
    environments::Model {
        id,
        name: "production".into(),
        slug: "production".into(),
        subdomain: format!("app-{id}"),
        last_deployment: None,
        host: String::new(),
        upstreams: Default::default(),
        created_at: now,
        updated_at: now,
        project_id,
        current_deployment_id: None,
        branch: None,
        deleted_at: None,
        deployment_config: None,
        is_preview: false,
        protected: false,
        sleeping: false,
        attack_mode: None,
        shield_mode: None,
        shield_exempt_paths: Default::default(),
        // These requests are plain HTTP; only the redirect tests want HTTPS.
        force_https: Some(false),
        last_activity_at: None,
        ingress_mode: IngressMode::default(),
        egress_recording: false,
        credential_delivery: Default::default(),
        workload_mode: Default::default(),
    }
}

pub(in crate::proxy) fn deployment(
    id: i32,
    project_id: i32,
    environment_id: i32,
) -> deployments::Model {
    let now = chrono::Utc::now();
    deployments::Model {
        id,
        project_id,
        environment_id,
        created_at: now,
        updated_at: now,
        slug: format!("d{id}"),
        state: "deployed".to_string(),
        metadata: None,
        deploying_at: None,
        ready_at: None,
        started_at: None,
        finished_at: None,
        context_vars: None,
        branch_ref: None,
        tag_ref: None,
        commit_sha: None,
        commit_message: None,
        commit_author: None,
        commit_json: None,
        cancelled_reason: None,
        static_dir_location: None,
        screenshot_location: None,
        image_name: None,
        deployment_config: None,
        promoted_from_deployment_id: None,
        upload_request_id: None,
        docker_socket_mounted: false,
        runs_as_root: false,
        image_user: None,
        resolved_image: None,
    }
}

fn upstream() -> BackendType {
    BackendType::Upstream {
        backends: vec![BackendEntry {
            compose_service: None,
            node_id: None,
            state: Default::default(),
            tier: 0,
            capacity: None,
            check_health: false,
            direct: None,
            pinned: None,
            address: "127.0.0.1:9".to_string(),
            container_id: None,
            container_name: None,
        }],
        round_robin_counter: Arc::new(AtomicUsize::new(0)),
    }
}

fn route_for(
    environment_id: i32,
    configure: impl FnOnce(&mut projects::Model, &mut environments::Model),
) -> RouteInfo {
    let mut project = project(PROJECT);
    let mut env = environment(environment_id, PROJECT);
    configure(&mut project, &mut env);
    RouteInfo {
        backend: upstream(),
        redirect_to: None,
        status_code: None,
        project: Some(Arc::new(project)),
        environment: Some(Arc::new(env)),
        deployment: Some(Arc::new(deployment(1, PROJECT, environment_id))),
        cert_eligible: false,
    }
}

/// A proxy serving an app at `app.example.test` from `address`. Any other host
/// has no route and is answered by the console, also at `address`.
pub(in crate::proxy) fn load_balancer_for_upstream(address: &str) -> LoadBalancer {
    let fixture = fixture_with(ProxyConfig {
        console_address: address.to_string(),
        ..ProxyConfig::default()
    });
    let mut route = route_for(ENVIRONMENT, |_, _| {});
    if let BackendType::Upstream { backends, .. } = &mut route.backend {
        for backend in backends {
            backend.address = address.to_string();
        }
    }
    fixture.routes.insert_route_for_test(HOST, route);
    fixture.lb
}

impl Fixture {
    /// `HOST` is served by the test project, as `configure` sets it up.
    fn route_host(&self, configure: impl FnOnce(&mut projects::Model, &mut environments::Model)) {
        self.routes
            .insert_route_for_test(HOST, route_for(ENVIRONMENT, configure));
    }

    fn deny_all_ips(&mut self) {
        self.lb.project_ip_gate = Arc::new(DenyEnvironment(None));
    }

    /// `host` becomes a signed-in address.
    fn sign_in_gate(&mut self, host: &str) {
        self.routes
            .insert_gate_policy_for_test(host, signed_in_policy());
        self.lb.gate = Some(Arc::new(crate::handler::gate::ProxyGate::new(
            self.routes.clone(),
            Arc::new(temps_routes::gate::GateService::new(
                mock_db(temps_config::AppSettings::default()),
                Arc::new(temps_core::EncryptionService::new_from_password(
                    "gate-test",
                )),
            )),
        )));
    }

    fn fix_request_policy(&mut self, decision: RequestPolicyDecision) {
        self.lb.request_policy_gate = Arc::new(FixedPolicy(decision));
    }

    fn with_edge_rules(self, action: serde_json::Value) -> Self {
        let gate = EdgeRuleGate::with_rules_for_tests(vec![every_path_rule(action)]);
        Self {
            lb: self.lb.with_edge_rules(Arc::new(gate), None),
            routes: self.routes,
        }
    }

    fn with_on_demand(self, lifecycle: Arc<CountingLifecycle>) -> (Self, Arc<OnDemandManager>) {
        let manager = Arc::new(OnDemandManager::new_test(
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            lifecycle,
        ));
        let mut lb = self.lb.with_on_demand_manager(manager.clone());
        lb.route_table = Some(self.routes.clone());
        (
            Self {
                lb,
                routes: self.routes,
            },
            manager,
        )
    }
}

/// Denies clients of one environment, or of all of them.
struct DenyEnvironment(Option<i32>);

impl ProjectIpGate for DenyEnvironment {
    fn is_allowed(&self, _project_id: i32, environment_id: i32, _ip: IpAddr) -> bool {
        self.0.is_some_and(|denied| denied != environment_id)
    }
}

struct FixedPolicy(RequestPolicyDecision);

impl RequestPolicyGate for FixedPolicy {
    fn evaluate(&self, _context: &RequestPolicyContext<'_>) -> RequestPolicyDecision {
        self.0
    }
}

const POLICY_DENY: RequestPolicyDecision = RequestPolicyDecision::Deny {
    reason: "test",
    rule_id: None,
    revision: None,
};

fn every_path_rule(action: serde_json::Value) -> project_edge_rules::Model {
    let now = chrono::Utc::now();
    project_edge_rules::Model {
        id: 1,
        project_id: PROJECT,
        environment_id: None,
        position: 1,
        name: "every path".into(),
        enabled: true,
        mode: "enforce".into(),
        expression: serde_json::json!({"combinator": "all", "children": [
            {"kind": "condition", "field": "path", "op": "starts_with", "values": ["/"]}
        ]}),
        action,
        revision: 1,
        created_by: None,
        updated_by: None,
        created_at: now,
        updated_at: now,
    }
}

fn block_rule() -> serde_json::Value {
    serde_json::json!({"type": "block", "status": 403})
}

fn allow_rule() -> serde_json::Value {
    serde_json::json!({"type": "allow"})
}

fn security_config(config: SecurityConfig) -> Option<DeploymentConfig> {
    Some(DeploymentConfig {
        security: Some(config),
        ..Default::default()
    })
}

/// One request per minute and per hour.
fn rate_limited(env: &mut environments::Model) {
    env.deployment_config = security_config(SecurityConfig {
        enabled: Some(true),
        rate_limiting: Some(RateLimitConfig {
            enabled: None,
            max_requests_per_minute: Some(1),
            max_requests_per_hour: Some(1),
            whitelist_ips: Vec::new(),
            blacklist_ips: Vec::new(),
        }),
        ..Default::default()
    });
}

fn password_walled(env: &mut environments::Model) {
    password_walled_with(env, "not-a-real-hash");
}

fn password_walled_with(env: &mut environments::Model, password_hash: &str) {
    env.deployment_config = security_config(SecurityConfig {
        password_protection: Some(PasswordProtectionConfig {
            enabled: true,
            password_hash: password_hash.to_string(),
        }),
        ..Default::default()
    });
}

/// Counts the containers a wake tried to start.
#[derive(Default)]
struct CountingLifecycle {
    starts: AtomicUsize,
}

#[async_trait]
impl ContainerLifecycle for CountingLifecycle {
    async fn start_container(&self, _container_id: &str) -> Result<(), OnDemandError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn stop_container(&self, _container_id: &str) -> Result<(), OnDemandError> {
        Ok(())
    }

    async fn is_container_healthy(&self, _container_id: &str) -> Result<bool, OnDemandError> {
        Ok(true)
    }
}

fn sleeping(environment_id: i32) -> SleepingEnvironmentInfo {
    SleepingEnvironmentInfo {
        environment_id,
        project_id: PROJECT,
        deployment_id: 1,
        wake_timeout_seconds: 1,
    }
}

/// Every wake slot, so the next request cannot get one.
fn all_wake_slots(manager: &OnDemandManager) -> Vec<tokio::sync::OwnedSemaphorePermit> {
    std::iter::from_fn(|| manager.try_acquire_wake_slot()).collect()
}

pub(super) struct Reply {
    pub(super) answered: bool,
    pub(super) head: String,
    pub(super) body: String,
    ctx: ProxyContext,
    /// The request as it would go upstream.
    request: RequestHeader,
}

impl Reply {
    pub(super) fn status(&self) -> &str {
        self.ctx.routing_status.as_str()
    }

    fn assert_answered(&self, routing_status: &str, status_line: &str) {
        assert!(self.answered, "must be answered: {}", self.status());
        assert_eq!(self.status(), routing_status, "{}", self.head);
        assert!(
            self.head.starts_with(&format!("HTTP/1.1 {status_line}")),
            "{}",
            self.head
        );
    }

    fn assert_forwarded(&self, routing_status: &str) {
        assert!(
            !self.answered,
            "must be forwarded, answered {}: {}",
            self.status(),
            self.head
        );
        assert_eq!(self.status(), routing_status);
    }

    fn upstream_header(&self, name: &str) -> Option<&str> {
        self.request
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
    }
}

/// Runs the request hooks over an in-memory session, for a client at `ip`:
/// the stream has no peer address, so it is set where
/// `early_request_filter` would have found it.
pub(super) async fn send(lb: &LoadBalancer, raw_request: &str, ip: &str) -> Reply {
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
    let mut ctx = lb.new_ctx();
    lb.early_request_filter(&mut session, &mut ctx)
        .await
        .expect("early_request_filter");
    ctx.ip_address = Some(ip.to_string());
    let answered = lb
        .request_filter(&mut session, &mut ctx)
        .await
        .expect("request_filter");
    let request = session.req_header().clone();
    drop(session);
    let mut raw = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.read_to_end(&mut raw),
    )
    .await
    .expect("response in time")
    .expect("read response");
    let response = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = response
        .split_once("\r\n\r\n")
        .map(|(head, body)| (head.to_string(), body.to_string()))
        .unwrap_or((response.clone(), String::new()));
    Reply {
        answered,
        head,
        body,
        ctx: *ctx,
        request,
    }
}

pub(super) fn get_on(host: &str, path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept: text/html\r\n\r\n")
}

fn get(path: &str) -> String {
    get_on(HOST, path)
}

fn post(path: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: {HOST}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

// ── Inbound headers ─────────────────────────────────────────────────────────

/// Everything only the proxy may set is gone or overwritten before the
/// request goes upstream or into the request log.
#[tokio::test]
async fn client_supplied_trust_headers_never_reach_the_app_or_the_log() {
    let f = fixture();
    f.route_host(|_, _| {});
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {HOST}\r\n\
         X-Origin-Probe-Authorization: test-credential\r\n\
         X-Temps-Demo-Mode: true\r\n\
         {identity}-email: spoofed@example.test\r\n\
         {status_host}: status.example.test\r\n\
         X-Real-IP: 1.2.3.4\r\n\
         CF-Connecting-IP: 1.2.3.4\r\n\
         Forwarded: for=1.2.3.4\r\n\
         X-Forwarded-For: 1.2.3.4\r\n\
         X-Forwarded-Host: evil.example.test\r\n\
         X-Forwarded-Proto: https\r\n\
         X-Forwarded-Port: 1234\r\n\
         \r\n",
        identity = temps_core::gate::IDENTITY_HEADER_PREFIX,
        status_host = temps_core::public_status_page::STATUS_HOST_HEADER,
    );

    let reply = send(&f.lb, &request, CLEAN_IP).await;

    reply.assert_forwarded("routed");
    for name in [
        "x-temps-demo-mode",
        temps_core::public_status_page::STATUS_HOST_HEADER,
        "x-real-ip",
        "cf-connecting-ip",
        "forwarded",
    ] {
        assert_eq!(reply.upstream_header(name), None, "{name} reached the app");
    }
    let identity = format!("{}-email", temps_core::gate::IDENTITY_HEADER_PREFIX);
    assert_eq!(reply.upstream_header(&identity), None);
    assert_eq!(reply.upstream_header("x-forwarded-for"), Some(CLEAN_IP));
    assert_eq!(reply.upstream_header("x-forwarded-host"), Some(HOST));
    assert_eq!(reply.upstream_header("x-forwarded-proto"), Some("http"));
    assert_eq!(reply.upstream_header("x-forwarded-port"), Some("80"));

    let logged = reply
        .ctx
        .request_headers
        .as_ref()
        .expect("headers captured");
    for name in [
        temps_core::probe_auth::HEADER,
        "x-real-ip",
        "cf-connecting-ip",
        "forwarded",
        identity.as_str(),
    ] {
        assert!(!logged.contains_key(name), "{name} reached the request log");
    }
}

/// The uptime monitor asks whether the app answers, so the HTTPS redirect a
/// visitor gets must not stand between its signed probe and the app: with no
/// certificate for the host, the redirect leads nowhere and a running app
/// would be recorded as down.
#[tokio::test]
async fn a_signed_probe_reaches_the_app_where_a_visitor_is_redirected_to_https() {
    // The install is served over HTTPS, so plain HTTP for a project host is
    // redirected, whether or not the host has a certificate.
    let f = fixture_with_settings(
        ProxyConfig::default(),
        temps_config::AppSettings {
            external_url: Some("https://console.example.com:8443".to_string()),
            ..Default::default()
        },
    );
    // The environment has no override of its own: it inherits the install's.
    f.route_host(|_, env| env.force_https = None);

    let visitor = send(&f.lb, &get("/health"), CLEAN_IP).await;
    visitor.assert_answered("http_to_https_redirect", "301");

    let key =
        f.lb.config_service
            .get_server_config()
            .encryption_key
            .clone();
    let signed = |host: &str| {
        format!(
            "GET /health HTTP/1.1\r\nHost: {HOST}\r\n{}: {}\r\n\r\n",
            temps_core::probe_auth::HEADER,
            temps_core::probe_auth::sign(&key, host, temps_core::probe_auth::now()),
        )
    };
    let probe = send(&f.lb, &signed(HOST), CLEAN_IP).await;
    probe.assert_forwarded("routed");
    // Letting it through keeps the credential out of the request log, as
    // for any probe; `upstream_request_filter` drops it before the app.
    let logged = probe
        .ctx
        .request_headers
        .as_ref()
        .expect("headers captured");
    assert!(!logged.contains_key(temps_core::probe_auth::HEADER));

    // A signature for another host is no probe of this one.
    let forged = send(&f.lb, &signed("other.example.test"), CLEAN_IP).await;
    forged.assert_answered("http_to_https_redirect", "301");

    // A probe that asks for the route a visitor takes is redirected too,
    // and told that Temps is what redirected it.
    let as_visitor = signed(HOST).replacen(
        "\r\n\r\n",
        &format!(
            "\r\n{}: 1\r\n\r\n",
            temps_core::probe_auth::AS_VISITOR_HEADER
        ),
        1,
    );
    let redirected = send(&f.lb, &as_visitor, CLEAN_IP).await;
    redirected.assert_answered("http_to_https_redirect", "301");
    assert!(redirected
        .head
        .to_ascii_lowercase()
        .contains("x-temps-proxy-probe-capable"));
}

/// Temps looks every minute whether an address opens from its own server.
/// That is not a visitor: it must not keep an on-demand environment awake.
/// The mark alone, which anyone can send, changes nothing.
#[tokio::test]
async fn looking_whether_an_address_opens_is_not_activity() {
    let lifecycle = Arc::new(CountingLifecycle::default());
    let (f, manager) = fixture().with_on_demand(lifecycle);
    f.route_host(|_, _| {});
    let key =
        f.lb.config_service
            .get_server_config()
            .encryption_key
            .clone();
    let with = |headers: String| format!("HEAD / HTTP/1.1\r\nHost: {HOST}\r\n{headers}\r\n");
    let mark = format!("{}: 1\r\n", temps_core::probe_auth::AS_VISITOR_HEADER);
    let signature = format!(
        "{}: {}\r\n",
        temps_core::probe_auth::HEADER,
        temps_core::probe_auth::sign(&key, HOST, temps_core::probe_auth::now()),
    );

    send(&f.lb, &with(format!("{mark}{signature}")), CLEAN_IP)
        .await
        .assert_forwarded("routed");
    assert!(!manager.has_recorded_activity(ENVIRONMENT));

    send(&f.lb, &with(mark), CLEAN_IP)
        .await
        .assert_forwarded("routed");
    assert!(manager.has_recorded_activity(ENVIRONMENT));
}

/// An environment that falls asleep between Temps deciding to look at its
/// address and the look itself stays asleep, behind its own host and behind
/// a path of another. Anyone else still wakes it: without the signature the
/// mark is only a header.
#[tokio::test]
async fn looking_whether_an_address_opens_does_not_wake_its_environment() {
    let request = |f: &Fixture, look: bool| {
        let mark = format!(
            "HEAD /api/users HTTP/1.1\r\nHost: {HOST}\r\n{}: 1\r\n\r\n",
            temps_core::probe_auth::AS_VISITOR_HEADER
        );
        if look {
            signed(f, HOST, &mark)
        } else {
            mark
        }
    };
    let host = |manager: &OnDemandManager, _: &Fixture| {
        manager.register_sleeping_domain(HOST.to_string(), sleeping(ENVIRONMENT));
    };
    let path = |manager: &OnDemandManager, f: &Fixture| {
        f.route_host(|_, _| {});
        f.routes.insert_path_routes_for_test(
            ENVIRONMENT,
            vec![path_route(None, Some(OTHER_ENVIRONMENT))],
        );
        manager.register_sleeping_domain(
            "sleeping-target.example.test".to_string(),
            sleeping(OTHER_ENVIRONMENT),
        );
    };
    type Setup = dyn Fn(&OnDemandManager, &Fixture);
    for setup in [&host as &Setup, &path as &Setup] {
        let (f, manager) = fixture().with_on_demand(Arc::new(CountingLifecycle::default()));
        setup(&manager, &f);

        let look = send(&f.lb, &request(&f, true), CLEAN_IP).await;
        look.assert_answered("asleep", "503");
        assert_eq!(source_in(&look.head), Some(ResponseSource::Asleep));

        // The mock database has no such environment, so the wake fails.
        let visitor = send(&f.lb, &request(&f, false), CLEAN_IP).await;
        visitor.assert_answered("wake_failed", "503");
        assert_eq!(source_in(&visitor.head), None);
    }
}

/// The header the status-host branch tags a request with cannot be supplied
/// by a client to reach a status route on an ordinary host.
#[tokio::test]
async fn a_spoofed_status_host_tag_is_stripped_before_the_status_host_branch() {
    let f = fixture();
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {HOST}\r\n{}: {HOST}\r\n\r\n",
        temps_core::public_status_page::STATUS_HOST_HEADER,
    );
    let reply = send(&f.lb, &request, CLEAN_IP).await;
    assert!(!reply.ctx.status_page_host);
    assert_eq!(
        reply.upstream_header(temps_core::public_status_page::STATUS_HOST_HEADER),
        None
    );
}

// ── Status-page hostname ────────────────────────────────────────────────────

/// A status hostname also routed to a locked-down app answers as a status
/// page: nothing the app's route carries is consulted, for any path.
#[tokio::test]
async fn status_page_host_answers_before_everything_the_host_also_routes_to() {
    let mut f = fixture();
    f.deny_all_ips();
    f.route_host(|_, env| password_walled(env));
    f.routes.insert_status_page_host_for_test(HOST, None);

    let reply = send(&f.lb, &get("/anything"), CLEAN_IP).await;

    reply.assert_answered("status_page_host_not_found", "404");
    assert!(reply.ctx.project.is_none(), "project routing must not run");
}

/// A connection negotiated for a status hostname carries no other host. The
/// SNI can only be set by a real handshake, so this drives the check directly:
/// its place in the stages, right after the status host's own, is not pinned.
#[tokio::test]
async fn a_connection_negotiated_for_a_status_hostname_carries_no_other_host() {
    let f = fixture();
    f.routes
        .insert_status_page_host_for_test("status.example.test", None);
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    client
        .write_all(get("/").as_bytes())
        .await
        .expect("write request");
    let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
    assert!(session.read_request().await.expect("read request"));
    let mut ctx = f.lb.new_ctx();

    let flow =
        f.lb.refuse_misdirected_connection(&mut session, &mut ctx, Some(HOST))
            .await
            .expect("no status hostname");
    assert!(matches!(flow, super::Flow::Continue));

    let flow =
        f.lb.refuse_misdirected_connection(&mut session, &mut ctx, Some("status.example.test"))
            .await
            .expect("misdirected");
    assert!(matches!(flow, super::Flow::Answered));
    assert_eq!(ctx.routing_status, "status_page_host_misdirected");
}

// ── Sandbox preview ─────────────────────────────────────────────────────────

/// A preview-shaped host is the sandbox's, whatever else claims the name.
#[tokio::test]
async fn preview_host_answers_before_the_gate_and_project_routing() {
    let mut f = fixture();
    f.deny_all_ips();
    let preview = "ws-7702c56bfb804b49-3000.localho.st";
    f.routes
        .insert_route_for_test(preview, route_for(ENVIRONMENT, |_, _| {}));
    f.sign_in_gate(preview);

    let reply = send(&f.lb, &get_on(preview, "/"), CLEAN_IP).await;

    reply.assert_answered("preview_not_found", "404");
    assert!(!reply.ctx.gated_host, "the gate must not run");
    assert!(reply.ctx.project.is_none(), "project routing must not run");
}

/// Let's Encrypt never signs in to a preview: the challenge stored for its
/// hostname is answered before the preview's own check. Any other token meets
/// that check, so the path is no way past it.
#[tokio::test]
async fn a_stored_challenge_is_answered_before_the_previews_sign_in() {
    let mut f = fixture();
    let preview = "ws-7702c56bfb804b49-3000.localho.st";
    f.lb.acme_challenges = Arc::new(AcmeChallengeCache::with_pending_for_tests(vec![
        PendingChallenge {
            domain: preview.to_string(),
            token: ACME_TOKEN.to_string(),
            key_authorization: "stored-token.thumbprint".to_string(),
        },
    ]));
    let reply = send(&f.lb, &get_on(preview, ACME_PATH), CLEAN_IP).await;
    reply.assert_answered("acme_challenge", "200");
    assert_eq!(reply.body, "stored-token.thumbprint");

    let other = "/.well-known/acme-challenge/other-token";
    send(&f.lb, &get_on(preview, other), CLEAN_IP)
        .await
        .assert_answered("preview_not_found", "404");
}

/// A running proxy takes the local gateway address and credential from the
/// same settings snapshot on each newly admitted preview request.
#[tokio::test]
async fn local_preview_follows_the_saved_gateway_port() {
    let f = fixture();
    let preview = "ws-7702c56bfb804b49-3000.localho.st";
    let mut settings = temps_config::AppSettings::default();
    settings.preview_gateway.shared_secret = "test-gateway-token".into();
    let host = crate::preview_auth::parse_preview_host(preview, "localho.st").unwrap();
    f.lb.sandbox_lookup_cache.seed_public_local(&host.hex).await;
    for port in [8090, 18090] {
        settings.preview_gateway.host_port = port;
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(get_on(preview, "/").as_bytes())
            .await
            .unwrap();
        let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
        assert!(session.read_request().await.unwrap());
        let mut ctx = f.lb.new_ctx();
        assert!(!f
            .lb
            .handle_preview_request(&mut session, &mut ctx, host.clone(), &settings)
            .await
            .unwrap());
        assert_eq!(
            session.req_header().headers["X-Temps-Preview-Token"],
            "test-gateway-token"
        );
        f.lb.upstream_peer(&mut session, &mut ctx).await.unwrap();
        assert_eq!(ctx.upstream_host, Some(format!("127.0.0.1:{port}")));
    }
}

/// A preview this host serves is answered, not forwarded, while the gateway is
/// turned off: a complete 503 naming the setting (no body on `HEAD`), and the
/// generic page when platform identity is hidden.
#[tokio::test]
async fn local_preview_with_the_gateway_turned_off_is_answered_with_its_page() {
    let f = fixture();
    let preview = "ws-7702c56bfb804b49-3000.localho.st";
    let mut settings = temps_config::AppSettings::default();
    settings.preview_gateway.enabled = false;
    let host = crate::preview_auth::parse_preview_host(preview, "localho.st").unwrap();
    f.lb.sandbox_lookup_cache.seed_public_local(&host.hex).await;
    for (method, identity) in [("GET", true), ("HEAD", true), ("GET", false)] {
        f.lb.expose_platform_identity
            .store(identity, Ordering::Relaxed);
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        client
            .write_all(format!("{method} / HTTP/1.1\r\nHost: {preview}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
        assert!(session.read_request().await.unwrap());
        let mut ctx = f.lb.new_ctx();
        ctx.method = method.to_string();
        assert!(
            f.lb.handle_preview_request(&mut session, &mut ctx, host.clone(), &settings)
                .await
                .unwrap(),
            "must be answered, not forwarded"
        );
        drop(session);
        let mut raw = Vec::new();
        client.read_to_end(&mut raw).await.unwrap();
        let response = String::from_utf8(raw).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let header = |name: &str| {
            head.lines().find_map(|line| {
                let (key, value) = line.split_once(": ")?;
                key.eq_ignore_ascii_case(name).then(|| value.to_string())
            })
        };

        let page = crate::proxy::preview_disabled_page(identity);
        assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
        assert_eq!(ctx.routing_status, "preview_disabled");
        assert_eq!(
            header("content-type").as_deref(),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            header("cache-control").as_deref(),
            Some("private, no-store")
        );
        assert_eq!(
            header("content-length"),
            Some(page.len().to_string()),
            "{method}"
        );
        assert_eq!(body, if method == "HEAD" { "" } else { page }, "{method}");
        assert_eq!(
            body.contains("Previews Turned Off"),
            method == "GET" && identity
        );
    }
}

/// A status page's hostname stays one, even shaped like a sandbox preview.
#[tokio::test]
async fn status_page_host_answers_before_a_preview_of_the_same_name() {
    let f = fixture();
    let host = "ws-7702c56bfb804b49-3000.localho.st";
    f.routes.insert_status_page_host_for_test(host, None);

    send(&f.lb, &get_on(host, "/anything"), CLEAN_IP)
        .await
        .assert_answered("status_page_host_not_found", "404");
}

/// The public ingress hostname is never a preview, even shaped like one.
#[tokio::test]
async fn public_ingress_host_is_never_treated_as_a_preview() {
    let f = fixture();
    let ingress = "ws-7702c56bfb804b49-3000.localho.st";
    f.routes.reserve_public_ingress_hostname_for_test(ingress);

    let reply = send(&f.lb, &get_on(ingress, "/"), CLEAN_IP).await;

    assert_ne!(reply.status(), "preview_not_found");
    assert_eq!(reply.ctx.preview_route, None);
}

// ── Signed-in gate and wake ─────────────────────────────────────────────────

fn signed_in_policy() -> GatePolicy {
    let key = temps_core::gate::generate_signing_key().expect("signing key");
    GatePolicy {
        address_id: "custom:7".into(),
        gate: GateKind::Temps,
        temps: Some(TempsGate {
            public_key: temps_core::gate::encode_public_key(&key.verifying_key()),
            authorize_url: "https://console.example.test/_temps/gate/authorize".into(),
            not_before: 0,
            revoked: vec![],
        }),
        access: None,
    }
}

/// A visitor who has not signed in must not be able to wake the environment
/// behind a signed-in address.
#[tokio::test]
async fn gate_answers_before_a_sleeping_environment_wakes() {
    let lifecycle = Arc::new(CountingLifecycle::default());
    let (mut f, manager) = fixture().with_on_demand(lifecycle.clone());
    manager.register_sleeping_domain(HOST.to_string(), sleeping(ENVIRONMENT));
    f.sign_in_gate(HOST);

    let reply = send(&f.lb, &get("/"), CLEAN_IP).await;

    assert!(reply.answered, "the gate answers: {}", reply.head);
    assert!(reply.ctx.gated_host);
    assert!(
        !reply.status().starts_with("wake"),
        "the gate must answer, not the wake path: {}",
        reply.status()
    );
    assert_eq!(lifecycle.starts.load(Ordering::SeqCst), 0);
}

/// The wake path parks requests; without a slot it must refuse, not park.
#[tokio::test]
async fn a_wake_slot_is_reserved_before_a_sleeping_host_parks_the_request() {
    let lifecycle = Arc::new(CountingLifecycle::default());
    let (f, manager) = fixture().with_on_demand(lifecycle.clone());
    manager.register_sleeping_domain(HOST.to_string(), sleeping(ENVIRONMENT));
    let _held = all_wake_slots(&manager);

    let reply = send(&f.lb, &get("/"), CLEAN_IP).await;

    reply.assert_answered("wake_throttled", "503");
    assert_eq!(lifecycle.starts.load(Ordering::SeqCst), 0);
}

/// Sleeping environments have no route, so no project check can run before
/// the wake: a request policy that denies everyone does not stop it.
#[tokio::test]
async fn a_sleeping_host_is_woken_before_any_project_check_can_run() {
    let lifecycle = Arc::new(CountingLifecycle::default());
    let (mut f, manager) = fixture().with_on_demand(lifecycle);
    manager.register_sleeping_domain(HOST.to_string(), sleeping(ENVIRONMENT));
    f.fix_request_policy(POLICY_DENY);

    let reply = send(&f.lb, &get("/"), CLEAN_IP).await;

    // The mock database has no such environment, so the wake fails.
    reply.assert_answered("wake_failed", "503");
}

/// An awake route wins over a sleeping wildcard, so a host belonging to
/// another project cannot wake the wildcard's environment.
#[tokio::test]
async fn an_awake_route_wins_over_a_sleeping_wildcard() {
    let lifecycle = Arc::new(CountingLifecycle::default());
    let (f, manager) = fixture().with_on_demand(lifecycle.clone());
    manager.register_sleeping_domain("*.example.test".to_string(), sleeping(OTHER_ENVIRONMENT));
    f.route_host(|_, _| {});

    let reply = send(&f.lb, &get("/"), CLEAN_IP).await;

    reply.assert_forwarded("routed");
    assert_eq!(lifecycle.starts.load(Ordering::SeqCst), 0);
}

// ── Path routes ─────────────────────────────────────────────────────────────

fn path_route(target: Option<RouteInfo>, sleeping_environment_id: Option<i32>) -> PathRoute {
    PathRoute {
        prefix: "/api".to_string(),
        strip_prefix: false,
        target_service: "api".to_string(),
        target,
        sleeping_environment_id,
    }
}

/// A path route without a target answers 502: the host's own project, whose
/// checks would pass, must not serve the path in the target's place.
#[tokio::test]
async fn a_path_route_without_a_target_answers_before_the_hosts_own_project() {
    let f = fixture();
    f.route_host(|_, _| {});
    f.routes
        .insert_path_routes_for_test(ENVIRONMENT, vec![path_route(None, None)]);

    let reply = send(&f.lb, &get("/api/users"), CLEAN_IP).await;

    reply.assert_answered("path_route_unavailable", "502");
    assert!(reply.ctx.project.is_none());
}

/// A sleeping path target gets a wake slot before the request parks.
#[tokio::test]
async fn a_wake_slot_is_reserved_before_a_sleeping_path_target_parks_the_request() {
    let lifecycle = Arc::new(CountingLifecycle::default());
    let (f, manager) = fixture().with_on_demand(lifecycle.clone());
    f.route_host(|_, _| {});
    f.routes
        .insert_path_routes_for_test(ENVIRONMENT, vec![path_route(None, Some(OTHER_ENVIRONMENT))]);
    manager.register_sleeping_domain(
        "sleeping-target.example.test".to_string(),
        sleeping(OTHER_ENVIRONMENT),
    );
    let _held = all_wake_slots(&manager);

    let reply = send(&f.lb, &get("/api/users"), CLEAN_IP).await;

    reply.assert_answered("wake_throttled", "503");
    assert_eq!(lifecycle.starts.load(Ordering::SeqCst), 0);
}

/// A routed path is policed as its target: a target that refuses the client
/// answers even though the host's own environment would admit it.
#[tokio::test]
async fn a_routed_path_is_policed_by_its_target_not_the_host() {
    let mut f = fixture();
    f.lb.project_ip_gate = Arc::new(DenyEnvironment(Some(OTHER_ENVIRONMENT)));
    f.route_host(|_, _| {});
    f.routes.insert_path_routes_for_test(
        ENVIRONMENT,
        vec![path_route(
            Some(route_for(OTHER_ENVIRONMENT, |_, _| {})),
            None,
        )],
    );

    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_forwarded("routed");
    send(&f.lb, &get("/api/users"), CLEAN_IP)
        .await
        .assert_answered("project_ip_restricted", "403");
}

// ── The project chain ───────────────────────────────────────────────────────

#[tokio::test]
async fn connection_cap_answers_before_the_request_policy() {
    let mut f = fixture();
    f.fix_request_policy(POLICY_DENY);
    f.route_host(|_, env| {
        env.deployment_config = Some(DeploymentConfig {
            max_concurrent_connections: Some(1),
            ..Default::default()
        });
    });
    let _held =
        f.lb.connection_limiter
            .try_acquire(ENVIRONMENT, 1)
            .expect("free slot");

    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("connection_limit_exceeded", "503");
}

/// The settings row can be read once, and never again.
async fn fixture_losing_its_database(app_settings: temps_config::AppSettings) -> Fixture {
    let row = settings::Model {
        id: 1,
        data: serde_json::to_value(app_settings).expect("settings serialize"),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([[row]])
        .into_connection();
    let f = fixture_with_db(ProxyConfig::default(), Arc::new(db));
    f.lb.config_service.settings().await.expect("first read");
    f.lb.config_service.invalidate_settings_cache().await;
    assert!(f.lb.config_service.get_settings().await.is_err());
    f
}

#[tokio::test]
async fn an_app_is_served_with_the_last_known_settings_while_they_cannot_be_read() {
    let f = fixture_losing_its_database(temps_config::AppSettings {
        connection_limits: temps_config::ConnectionLimitSettings {
            default_max_concurrent_connections: 1,
        },
        ..Default::default()
    })
    .await;
    f.route_host(|_, _| {});
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_forwarded("routed");

    // The instance's own limit, not the default of none.
    let _held =
        f.lb.connection_limiter
            .try_acquire(ENVIRONMENT, 1)
            .expect("free slot");
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("connection_limit_exceeded", "503");
}

/// An HTTP-only install has no certificate to send its visitors to, and
/// browsers remember a 301 after the database is back.
#[tokio::test]
async fn an_http_only_app_is_not_sent_to_https_while_the_settings_cannot_be_read() {
    for (external_url, routing_status) in [
        ("http://console.example.com", "routed"),
        ("https://console.example.com", "http_to_https_redirect"),
    ] {
        let f = fixture_losing_its_database(temps_config::AppSettings {
            external_url: Some(external_url.to_string()),
            ..Default::default()
        })
        .await;
        f.route_host(|_, env| env.force_https = None);
        let reply = send(&f.lb, &get("/"), CLEAN_IP).await;
        if routing_status == "routed" {
            reply.assert_forwarded(routing_status);
        } else {
            reply.assert_answered(routing_status, "301");
        }
    }
}

#[tokio::test]
async fn an_app_is_refused_when_no_settings_can_be_used() {
    let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
    let f = fixture_with_db(ProxyConfig::default(), Arc::new(db));
    f.route_host(|_, _| {});
    let asked = std::time::Instant::now();
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("settings_unavailable", "503");
    assert!(asked.elapsed() < std::time::Duration::from_secs(5));

    // The operator sees why at the default level. The second refusal, because
    // the first one also logs the failed reload.
    let recorder = Arc::new(LevelRecorder::default());
    let _recording = tracing::subscriber::set_default(recorder.clone());
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("settings_unavailable", "503");
    let levels = recorder.levels.lock().unwrap().clone();
    assert!(levels.contains(&tracing::Level::WARN), "got {levels:?}");
}

#[tokio::test]
async fn request_policy_answers_before_edge_rules() {
    let mut f = fixture().with_edge_rules(block_rule());
    f.fix_request_policy(POLICY_DENY);
    f.route_host(|_, _| {});
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("request_policy_denied", "403");

    f.fix_request_policy(RequestPolicyDecision::Unavailable { reason: "test" });
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("request_policy_unavailable", "503");
}

/// The IP restriction is decided with the request policy, but answered with
/// the access decision, after the edge rules.
#[tokio::test]
async fn edge_rules_answer_before_the_ip_restriction_and_rate_limit() {
    let mut f = fixture().with_edge_rules(block_rule());
    f.deny_all_ips();
    f.route_host(|_, env| rate_limited(env));

    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("edge_rule_blocked", "403");
}

/// `allow` only ends the edge rules: every later check still runs.
#[tokio::test]
async fn an_edge_rule_allow_skips_none_of_the_later_checks() {
    let mut f = fixture().with_edge_rules(allow_rule());
    f.deny_all_ips();
    f.route_host(|_, _| {});
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("project_ip_restricted", "403");

    let f = fixture().with_edge_rules(allow_rule());
    f.route_host(|_, env| rate_limited(env));
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_forwarded("routed");
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("rate_limited", "429");

    let f = fixture().with_edge_rules(allow_rule());
    f.route_host(|project, _| project.shield_mode = "selective".to_string());
    send(&f.lb, &get("/"), SHIELD_BLOCKED_IP)
        .await
        .assert_answered("shield_block", "403");

    let f = fixture().with_edge_rules(allow_rule());
    f.route_host(|_, env| password_walled(env));
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("password_wall", "200");
}

/// A rule must not stop visitors from unlocking a wall; with no wall the path
/// is the app's and the rules apply to it.
#[tokio::test]
async fn edge_rules_skip_the_password_form_post_only_when_there_is_a_wall() {
    let f = fixture().with_edge_rules(block_rule());
    f.route_host(|_, env| password_walled(env));
    send(
        &f.lb,
        &post(PASSWORD_VERIFY_PATH, "password=wrong"),
        CLEAN_IP,
    )
    .await
    .assert_answered("password_wrong", "200");

    let f = fixture().with_edge_rules(block_rule());
    f.route_host(|_, _| {});
    send(
        &f.lb,
        &post(PASSWORD_VERIFY_PATH, "password=wrong"),
        CLEAN_IP,
    )
    .await
    .assert_answered("edge_rule_blocked", "403");
}

#[tokio::test]
async fn ip_restriction_answers_before_the_rate_limit() {
    let mut f = fixture();
    f.deny_all_ips();
    f.route_host(|_, env| rate_limited(env));
    for _ in 0..3 {
        send(&f.lb, &get("/"), CLEAN_IP)
            .await
            .assert_answered("project_ip_restricted", "403");
    }
}

/// The verify endpoint, the solver files and a stored ACME challenge are
/// exempt from Shield, never from the operator's IP restriction.
#[tokio::test]
async fn ip_restriction_answers_before_shields_paths_and_stored_challenges() {
    let mut f = fixture();
    f.deny_all_ips();
    f.route_host(|_, _| {});
    for path in [
        crate::shield::VERIFY_PATH,
        temps_shield::assets::SOLVER_JS_PATH,
        temps_shield::assets::SOLVER_WASM_PATH,
        ACME_PATH,
    ] {
        send(&f.lb, &get(path), CLEAN_IP)
            .await
            .assert_answered("project_ip_restricted", "403");
    }
}

/// A spent rate budget is not a Shield decision.
#[tokio::test]
async fn rate_limit_answers_before_shield() {
    let f = fixture();
    f.route_host(|project, env| {
        project.shield_mode = "selective".to_string();
        rate_limited(env);
    });
    send(&f.lb, &get("/"), SHIELD_BLOCKED_IP)
        .await
        .assert_answered("shield_block", "403");
    send(&f.lb, &get("/"), SHIELD_BLOCKED_IP)
        .await
        .assert_answered("rate_limited", "429");
}

/// Publishes one compiled endpoint for the environment, carrying `stored`,
/// and makes the proxy decide with it.
fn enforce_endpoint(
    f: &mut Fixture,
    env: &environments::Model,
    stored: Vec<temps_workload_ingress::AccessPolicy>,
) {
    use temps_routes::ingress::{environment_endpoint, EnvironmentAccess, IngressSnapshot};
    let project = project(PROJECT);
    let instance = temps_config::RateLimitSettings::default();
    let access = EnvironmentAccess {
        environment: env,
        project: &project,
        instance_rate_limiting: &instance,
        ip_rules: &[],
    };
    f.routes
        .set_ingress_snapshot_for_test(IngressSnapshot::build(
            vec![environment_endpoint(1, &access, None, stored)],
            Default::default(),
            Default::default(),
        ));
    f.lb.route_table = Some(f.routes.clone());
    f.lb.project_ip_gate = Arc::new(ReadsRuleTable);
}

/// An IP gate the compiled endpoint may stand in for.
struct ReadsRuleTable;

impl ProjectIpGate for ReadsRuleTable {
    fn is_allowed(&self, _project_id: i32, _environment_id: i32, _ip: IpAddr) -> bool {
        true
    }

    fn reads_project_ip_access_rules(&self) -> bool {
        true
    }
}

fn temps_login() -> temps_workload_ingress::AccessPolicy {
    temps_workload_ingress::AccessPolicy::TempsLogin {
        permission: temps_routes::ingress::ENVIRONMENT_LOGIN_PERMISSION.into(),
    }
}

fn enforcing_login_route(f: &mut Fixture) {
    let mut env = environment(ENVIRONMENT, PROJECT);
    env.ingress_mode = IngressMode::Enforce;
    enforce_endpoint(f, &env, vec![temps_login()]);
    f.route_host(|project, env| {
        project.shield_mode = "selective".to_string();
        env.ingress_mode = IngressMode::Enforce;
    });
}

#[tokio::test]
async fn a_temps_login_answers_before_shield() {
    let mut f = fixture();
    enforcing_login_route(&mut f);
    send(&f.lb, &get("/"), SHIELD_BLOCKED_IP)
        .await
        .assert_answered("ingress_login_required", "403");
}

/// The challenge page must load and verify before sign-in: a login leaves
/// Shield's own paths to Shield, and nothing else.
#[tokio::test]
async fn a_temps_login_leaves_shields_own_paths_to_shield() {
    let mut f = fixture();
    enforcing_login_route(&mut f);
    let reply = send(
        &f.lb,
        &get(temps_shield::assets::SOLVER_JS_PATH),
        SHIELD_BLOCKED_IP,
    )
    .await;
    assert!(reply.answered);
    assert!(reply.head.starts_with("HTTP/1.1 200"), "{}", reply.head);
    assert_ne!(reply.status(), "ingress_login_required");
}

/// A compiled endpoint the snapshot cannot provide refuses the request:
/// nothing after it may serve an environment whose policy is unknown.
#[tokio::test]
async fn an_unavailable_ingress_endpoint_answers_before_shield_and_the_upstream() {
    let mut f = fixture();
    f.lb.route_table = Some(f.routes.clone());
    f.lb.project_ip_gate = Arc::new(ReadsRuleTable);
    f.route_host(|project, env| {
        project.shield_mode = "selective".to_string();
        env.ingress_mode = IngressMode::Enforce;
    });
    send(&f.lb, &get("/"), SHIELD_BLOCKED_IP)
        .await
        .assert_answered("ingress_endpoint_unavailable", "503");
}

/// Let's Encrypt never solves a challenge, and never unlocks a wall.
#[tokio::test]
async fn a_stored_challenge_answers_before_shield_and_the_password_wall() {
    let f = fixture();
    f.route_host(|project, env| {
        project.shield_mode = "selective".to_string();
        password_walled(env);
    });
    let reply = send(&f.lb, &get(ACME_PATH), SHIELD_BLOCKED_IP).await;
    reply.assert_answered("acme_challenge", "200");
    assert_eq!(reply.body, "stored-token.thumbprint");
}

/// Only a stored challenge skips Shield: the prefix itself is no way past it.
#[tokio::test]
async fn an_unstored_challenge_path_meets_shield() {
    let f = fixture();
    f.route_host(|project, _| project.shield_mode = "selective".to_string());
    send(
        &f.lb,
        &get("/.well-known/acme-challenge/not-stored"),
        SHIELD_BLOCKED_IP,
    )
    .await
    .assert_answered("shield_block", "403");
}

/// The challenge page's own files are answered before Shield could challenge
/// the request that loads them, and before the wall behind it.
#[tokio::test]
async fn solver_files_answer_before_shield_and_the_password_wall() {
    let f = fixture();
    f.route_host(|project, env| {
        project.shield_mode = "selective".to_string();
        password_walled(env);
    });
    let reply = send(
        &f.lb,
        &get(temps_shield::assets::SOLVER_JS_PATH),
        SHIELD_BLOCKED_IP,
    )
    .await;
    assert!(reply.answered);
    assert!(reply.head.starts_with("HTTP/1.1 200"), "{}", reply.head);
}

#[tokio::test]
async fn shield_answers_before_the_password_wall() {
    let f = fixture();
    f.route_host(|project, env| {
        project.shield_mode = "selective".to_string();
        password_walled(env);
    });
    send(&f.lb, &get("/"), SHIELD_BLOCKED_IP)
        .await
        .assert_answered("shield_block", "403");
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("password_wall", "200");
}

/// Guesses are limited before the password is checked: even the right
/// password is refused once the allowance is spent.
#[tokio::test]
async fn a_password_guess_is_counted_before_the_password_is_checked() {
    use argon2::PasswordHasher;
    let hash = argon2::Argon2::default()
        .hash_password(b"right")
        .expect("hash")
        .to_string();
    let f = fixture();
    let walled_hash = hash.clone();
    f.route_host(move |_, env| password_walled_with(env, &walled_hash));
    let client: IpAddr = CLEAN_IP.parse().expect("ip");
    while f
        .lb
        .preview_auth_limiter
        .try_admit_password_wall(client, ENVIRONMENT)
    {}

    send(
        &f.lb,
        &post(PASSWORD_VERIFY_PATH, "password=right"),
        CLEAN_IP,
    )
    .await
    .assert_answered("password_rate_limited", "429");

    f.lb.preview_auth_limiter
        .clear_password_wall(client, ENVIRONMENT);
    send(
        &f.lb,
        &post(PASSWORD_VERIFY_PATH, "password=right"),
        CLEAN_IP,
    )
    .await
    .assert_answered("password_verified", "303");
}

/// A post whose password cannot be checked in time is refused as busy, and
/// the same post is accepted once a check can run again.
#[tokio::test]
async fn a_password_post_is_refused_as_busy_while_no_check_can_start() {
    use argon2::PasswordHasher;
    let hash = argon2::Argon2::default()
        .hash_password(b"right")
        .expect("hash")
        .to_string();
    let f = fixture();
    let walled_hash = hash.clone();
    f.route_host(move |_, env| password_walled_with(env, &walled_hash));

    let slots = Arc::new(crate::password_check::CheckSlots::new(
        1,
        std::time::Duration::from_millis(40),
    ));
    let _own = crate::password_check::test_support::use_slots(Arc::clone(&slots));
    let in_flight = slots.occupy();

    let reply = send(
        &f.lb,
        &post(PASSWORD_VERIFY_PATH, "password=right"),
        CLEAN_IP,
    )
    .await;
    reply.assert_answered("password_check_busy", "503");
    let head = reply.head.to_ascii_lowercase();
    assert!(head.contains("retry-after: 5"), "{}", reply.head);
    assert!(head.contains("cache-control: no-store"), "{}", reply.head);
    assert!(!head.contains("set-cookie"), "{}", reply.head);

    drop(in_flight);
    send(
        &f.lb,
        &post(PASSWORD_VERIFY_PATH, "password=right"),
        CLEAN_IP,
    )
    .await
    .assert_answered("password_verified", "303");
}

/// Posts a password to a sandbox preview's login form and returns the
/// routing status with the raw response.
async fn sandbox_login(f: &Fixture, preview: &str, password: &str) -> (String, String) {
    use crate::handler::preview_wall::PREVIEW_LOGIN_PATH;
    let settings = temps_config::AppSettings::default();
    let host = crate::preview_auth::parse_preview_host(preview, "localho.st").unwrap();
    let body = format!("password={password}");
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    client
        .write_all(
            format!(
                "POST {PREVIEW_LOGIN_PATH} HTTP/1.1\r\nHost: {preview}\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
    assert!(session.read_request().await.unwrap());
    let mut ctx = f.lb.new_ctx();
    ctx.method = "POST".to_string();
    ctx.path = PREVIEW_LOGIN_PATH.to_string();
    ctx.ip_address = Some(CLEAN_IP.to_string());
    assert!(
        f.lb.handle_preview_request(&mut session, &mut ctx, host, &settings)
            .await
            .unwrap(),
        "a login post is answered, not forwarded"
    );
    drop(session);
    let mut raw = Vec::new();
    client.read_to_end(&mut raw).await.unwrap();
    (ctx.routing_status, String::from_utf8(raw).unwrap())
}

/// A sandbox preview login whose password cannot be checked in time is
/// refused as busy, and the same post is accepted once a check can run.
#[tokio::test]
async fn a_sandbox_login_is_refused_as_busy_while_no_check_can_start() {
    use argon2::PasswordHasher;
    let hash = argon2::Argon2::default()
        .hash_password(b"right")
        .expect("hash")
        .to_string();
    let f = fixture();
    let preview = "ws-7702c56bfb804b49-3000.localho.st";
    let host = crate::preview_auth::parse_preview_host(preview, "localho.st").unwrap();
    f.lb.sandbox_lookup_cache
        .seed_password_local(&host.hex, &hash)
        .await;

    let slots = Arc::new(crate::password_check::CheckSlots::new(
        1,
        std::time::Duration::from_millis(40),
    ));
    let _own = crate::password_check::test_support::use_slots(Arc::clone(&slots));
    let in_flight = slots.occupy();

    let (status, response) = sandbox_login(&f, preview, "right").await;
    assert_eq!(status, "preview_check_busy");
    let head = response.to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 503 "), "{response}");
    assert!(head.contains("retry-after: 5"), "{response}");
    assert!(head.contains("cache-control: no-store"), "{response}");
    assert!(!head.contains("set-cookie"), "{response}");

    drop(in_flight);
    let (status, response) = sandbox_login(&f, preview, "right").await;
    assert_eq!(status, "preview_login_ok", "{response}");
    assert!(response.starts_with("HTTP/1.1 303 "), "{response}");
    assert!(
        response.to_ascii_lowercase().contains("set-cookie"),
        "{response}"
    );
}

/// Sandbox login guesses are counted before the password is checked. A
/// burst of posts from one address that are all still waiting for a check
/// cannot outrun the limit: only the window's allowance is let through to a
/// check, the rest are refused at once, and so is the right password until
/// the window has passed.
#[tokio::test]
async fn a_burst_of_sandbox_logins_cannot_outrun_the_guess_limit() {
    use argon2::PasswordHasher;
    let hash = argon2::Argon2::default()
        .hash_password(b"right")
        .expect("hash")
        .to_string();
    let f = fixture();
    let preview = "ws-7702c56bfb804b49-3000.localho.st";
    let host = crate::preview_auth::parse_preview_host(preview, "localho.st").unwrap();
    f.lb.sandbox_lookup_cache
        .seed_password_local(&host.hex, &hash)
        .await;

    // No check can start, so every admitted post is still waiting for one
    // while the others arrive.
    let slots = Arc::new(crate::password_check::CheckSlots::new(
        1,
        std::time::Duration::from_millis(200),
    ));
    let _own = crate::password_check::test_support::use_slots(Arc::clone(&slots));
    let in_flight = slots.occupy();

    let allowance = crate::preview_auth::MAX_FAILURES as usize;
    let burst = futures::future::join_all(
        (0..allowance * 3).map(|_| sandbox_login(&f, preview, "a-guess")),
    )
    .await;
    let count = |wanted: &str| burst.iter().filter(|(status, _)| status == wanted).count();
    assert_eq!(count("preview_check_busy"), allowance, "{burst:#?}");
    assert_eq!(count("preview_rate_limited"), allowance * 2, "{burst:#?}");

    drop(in_flight);
    let (status, response) = sandbox_login(&f, preview, "right").await;
    assert_eq!(status, "preview_rate_limited", "{response}");
    assert!(response.starts_with("HTTP/1.1 429 "), "{response}");
}

/// The wall decides first; a cookie opens it for the HTTPS redirect after it.
#[tokio::test]
async fn the_password_wall_answers_before_the_https_redirect() {
    let f = fixture();
    f.route_host(|_, env| {
        password_walled(env);
        env.force_https = Some(true);
    });
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("password_wall", "200");

    let cookie = crate::handler::password_wall::build_set_cookie_header(
        ENVIRONMENT,
        "not-a-real-hash",
        HOST,
    );
    let pair = cookie.split(';').next().expect("cookie pair");
    let request = format!("GET / HTTP/1.1\r\nHost: {HOST}\r\nCookie: {pair}\r\n\r\n");
    send(&f.lb, &request, CLEAN_IP)
        .await
        .assert_answered("http_to_https_redirect", "301");
}

// ── After the project chain ─────────────────────────────────────────────────

fn redirect_route() -> RouteInfo {
    RouteInfo {
        backend: upstream(),
        redirect_to: Some("https://new.example.test".to_string()),
        status_code: Some(301),
        project: None,
        environment: None,
        deployment: None,
        cert_eligible: false,
    }
}

/// A domain configured as a redirect can still prove ownership.
#[tokio::test]
async fn a_stored_challenge_answers_before_the_domain_redirect() {
    let f = fixture();
    f.routes.insert_route_for_test(HOST, redirect_route());
    let reply = send(&f.lb, &get(ACME_PATH), CLEAN_IP).await;
    reply.assert_answered("acme_challenge", "200");
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("redirected", "301");
}

/// #2505: a redirect saved without a status code redirects with 301 instead
/// of serving the environment as if there were no redirect.
#[tokio::test]
async fn a_redirect_without_a_status_code_answers_301() {
    let f = fixture();
    f.routes.insert_route_for_test(
        HOST,
        RouteInfo {
            status_code: None,
            ..redirect_route()
        },
    );
    let reply = send(&f.lb, &get("/docs?page=2"), CLEAN_IP).await;
    reply.assert_answered("redirected", "301");
    assert!(
        reply
            .head
            .to_ascii_lowercase()
            .contains("location: https://new.example.test/docs?page=2\r\n"),
        "{}",
        reply.head
    );
}

/// `*.example.test` → `https://www.example.test`: the target's own name
/// matches the wildcard, and is served instead of redirected to itself.
#[tokio::test]
async fn a_wildcard_redirect_does_not_loop_on_its_target() {
    for status_code in [None, Some(302)] {
        let f = fixture();
        f.routes.insert_route_for_test(
            "*.example.test",
            RouteInfo {
                redirect_to: Some("https://www.example.test".to_string()),
                status_code,
                ..route_for(ENVIRONMENT, |_, _| {})
            },
        );
        let status = if status_code.is_some() { "302" } else { "301" };
        send(&f.lb, &get_on("shop.example.test", "/"), CLEAN_IP)
            .await
            .assert_answered("redirected", status);
        send(&f.lb, &get_on("www.example.test", "/"), CLEAN_IP)
            .await
            .assert_forwarded("routed");
    }
}

struct NeverIssues;

#[async_trait]
impl OnDemandCertProvisioner for NeverIssues {
    async fn provision(
        &self,
        _hostname: &str,
        _email: &str,
        _budget: &dyn crate::on_demand_cert::AcmeOrderBudget,
    ) -> Result<(), CertProvisionFailure> {
        Ok(())
    }
}

/// A host whose certificate is still provisioning gets the 503, not a
/// redirect to a certificate that does not exist; a challenge still completes.
#[tokio::test]
async fn on_demand_tls_answers_after_the_challenge_and_before_the_https_redirect() {
    let f = fixture();
    f.route_host(|_, env| env.force_https = Some(true));
    let manager = OnDemandCertManager::new(
        OnDemandCertConfig {
            zone: "example.test".to_string(),
            email: "ops@example.test".to_string(),
            max_concurrent: 1,
            hourly_cap: 1,
            console_host: None,
        },
        f.routes.clone(),
        Arc::new(NeverIssues),
    );
    manager.seed_state(vec![(HOST.to_string(), OnDemandCertState::Pending)]);
    let lb = f.lb.with_on_demand_cert_manager(manager, f.routes.clone());

    send(&lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("on_demand_cert_provisioning", "503");
    send(&lb, &get(ACME_PATH), CLEAN_IP)
        .await
        .assert_answered("acme_challenge", "200");
}

/// The uptime probe asks whether the app answers. A certificate that is
/// still being issued (or failed) is the visitor's answer, not the app's: a
/// signed probe goes past it, a visitor and a forged probe do not.
#[tokio::test]
async fn a_signed_probe_reaches_the_app_while_its_certificate_is_being_issued() {
    let f = fixture();
    f.route_host(|_, env| env.force_https = Some(true));
    let manager = OnDemandCertManager::new(
        OnDemandCertConfig {
            zone: "example.test".to_string(),
            email: "ops@example.test".to_string(),
            max_concurrent: 1,
            hourly_cap: 1,
            console_host: None,
        },
        f.routes.clone(),
        Arc::new(NeverIssues),
    );
    manager.seed_state(vec![(HOST.to_string(), OnDemandCertState::Pending)]);
    let key =
        f.lb.config_service
            .get_server_config()
            .encryption_key
            .clone();
    let lb = f.lb.with_on_demand_cert_manager(manager, f.routes.clone());
    let signed = |host: &str| {
        format!(
            "GET /health HTTP/1.1\r\nHost: {HOST}\r\n{}: {}\r\n\r\n",
            temps_core::probe_auth::HEADER,
            temps_core::probe_auth::sign(&key, host, temps_core::probe_auth::now()),
        )
    };

    send(&lb, &get("/health"), CLEAN_IP)
        .await
        .assert_answered("on_demand_cert_provisioning", "503");
    send(&lb, &signed(HOST), CLEAN_IP)
        .await
        .assert_forwarded("routed");
    send(&lb, &signed("other.example.test"), CLEAN_IP)
        .await
        .assert_answered("on_demand_cert_provisioning", "503");
}

#[tokio::test]
async fn the_https_redirect_answers_before_the_domain_redirect() {
    let f = fixture();
    let mut route = route_for(ENVIRONMENT, |_, env| env.force_https = Some(true));
    route.redirect_to = Some("https://new.example.test".to_string());
    route.status_code = Some(301);
    f.routes.insert_route_for_test(HOST, route);
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("http_to_https_redirect", "301");
}

/// Runs the request hooks over a real loopback socket, so the session knows
/// the listener it arrived on: what tells the control plane's tunnel origin
/// (ADR-107 D3) from the public listeners.
async fn send_on_socket(
    lb: &LoadBalancer,
    listener: &tokio::net::TcpListener,
    raw_request: &str,
    ip: &str,
) -> Reply {
    use pingora_core::protocols::GetSocketDigest;
    use std::os::fd::AsRawFd;
    let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    client.write_all(raw_request.as_bytes()).await.unwrap();
    let digest = pingora_core::protocols::SocketDigest::from_raw_fd(server.as_raw_fd());
    let mut stream = pingora_core::protocols::l4::stream::Stream::from(server);
    stream.set_socket_digest(digest);
    let mut session = Session::new_h1(Box::new(stream));
    assert!(session.read_request().await.unwrap(), "request must parse");
    let mut ctx = lb.new_ctx();
    lb.early_request_filter(&mut session, &mut ctx)
        .await
        .expect("early_request_filter");
    ctx.ip_address = Some(ip.to_string());
    let answered = lb
        .request_filter(&mut session, &mut ctx)
        .await
        .expect("request_filter");
    let request = session.req_header().clone();
    drop(session);
    let mut raw = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.read_to_end(&mut raw),
    )
    .await
    .expect("response in time")
    .expect("read response");
    let response = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = response
        .split_once("\r\n\r\n")
        .map(|(head, body)| (head.to_string(), body.to_string()))
        .unwrap_or((response.clone(), String::new()));
    Reply {
        answered,
        head,
        body,
        ctx: *ctx,
        request,
    }
}

/// A proxy whose tunnel origin is bound on `port`.
fn with_tunnel_origin(lb: LoadBalancer, port: u16) -> LoadBalancer {
    let origin = temps_core::tunnel_origin::ControlPlaneTunnelOrigin::new();
    origin.mark_bound(port);
    lb.with_tunnel_origin(Some(origin))
}

/// ADR-107 D3: a tunnel's visitor reached the provider's edge over HTTPS and
/// arrives here in plain HTTP on loopback. Redirecting it to HTTPS would
/// send it back to the same URL forever.
#[tokio::test]
async fn a_request_through_the_control_planes_tunnel_is_not_redirected_to_https() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let f = fixture();
    f.route_host(|_, env| env.force_https = Some(true));
    let lb = with_tunnel_origin(f.lb, port);
    let reply = send_on_socket(&lb, &listener, &get("/"), CLEAN_IP).await;
    reply.assert_forwarded("routed");
    assert_eq!(reply.upstream_header("x-forwarded-proto"), Some("https"));
}

/// The exception is the listener's, never the request's: plain HTTP on any
/// other listener is still upgraded.
#[tokio::test]
async fn plain_http_off_the_tunnel_origin_is_still_redirected_to_https() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let f = fixture();
    f.route_host(|_, env| env.force_https = Some(true));
    let lb = with_tunnel_origin(f.lb, port.wrapping_add(1).max(1));
    send_on_socket(&lb, &listener, &get("/"), CLEAN_IP)
        .await
        .assert_answered("http_to_https_redirect", "301");
}

fn get_forwarded_as(proto: &str) -> String {
    format!(
        "GET / HTTP/1.1\r\nHost: {HOST}\r\nAccept: text/html\r\nX-Forwarded-Proto: {proto}\r\n\r\n"
    )
}

/// A hostname whose edge policy lets plain HTTP through forwards the
/// visitor's `http` scheme through the tunnel: that visitor still gets the
/// app's HTTPS redirect (ADR-107 D3). The header can only downgrade.
#[tokio::test]
async fn a_plain_http_visitor_through_the_control_planes_tunnel_is_redirected_to_https() {
    for proto in ["http", "HTTP", "http, https"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let f = fixture();
        f.route_host(|_, env| env.force_https = Some(true));
        let lb = with_tunnel_origin(f.lb, port);
        send_on_socket(&lb, &listener, &get_forwarded_as(proto), CLEAN_IP)
            .await
            .assert_answered("http_to_https_redirect", "301");
    }
}

/// The edge's `https`, or any value that is not `http`, keeps the tunnel's
/// request secure: no redirect back to the URL the visitor already used.
#[tokio::test]
async fn an_https_visitor_through_the_control_planes_tunnel_is_forwarded_as_https() {
    for proto in ["https", "wss", ""] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let f = fixture();
        f.route_host(|_, env| env.force_https = Some(true));
        let lb = with_tunnel_origin(f.lb, port);
        let reply = send_on_socket(&lb, &listener, &get_forwarded_as(proto), CLEAN_IP).await;
        reply.assert_forwarded("routed");
        assert_eq!(
            reply.upstream_header("x-forwarded-proto"),
            Some("https"),
            "{proto}"
        );
    }
}

/// A forged `X-Forwarded-Proto: https` on a public plain-HTTP listener is
/// still ignored (SEC-12): only the tunnel origin reads the header.
#[tokio::test]
async fn a_forged_https_scheme_off_the_tunnel_origin_is_still_redirected() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let f = fixture();
    f.route_host(|_, env| env.force_https = Some(true));
    let lb = with_tunnel_origin(f.lb, port.wrapping_add(1).max(1));
    send_on_socket(&lb, &listener, &get_forwarded_as("https"), CLEAN_IP)
        .await
        .assert_answered("http_to_https_redirect", "301");
}

/// Shield's clearance cookie is `Secure`: a tunnel's HTTPS visitor gets the
/// challenge, where plain HTTP is told to use HTTPS first (ADR-107 D3).
#[tokio::test]
async fn shield_challenges_a_visitor_through_the_control_planes_tunnel() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let f = fixture();
    f.route_host(|project, _| project.shield_mode = "attack".to_string());
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("shield_https_required", "426");

    let f = fixture();
    f.route_host(|project, _| project.shield_mode = "attack".to_string());
    let lb = with_tunnel_origin(f.lb, port);
    let reply = send_on_socket(&lb, &listener, &get("/"), CLEAN_IP).await;
    assert!(reply.answered, "{}", reply.head);
    assert_eq!(reply.status(), "shield_challenge", "{}", reply.head);
}

/// A published status page loads through the control plane's tunnel: the
/// visitor is on HTTPS already, so no upgrade, and the console is told so.
#[tokio::test]
async fn a_status_page_host_through_the_control_planes_tunnel_is_not_redirected() {
    let ingress = || ProxyConfig {
        console_ingress_address: Some("127.0.0.1:1".to_string()),
        ..ProxyConfig::default()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let f = fixture_with(ingress());
    f.routes
        .insert_status_page_host_for_test(HOST, Some("my-app"));
    send(&f.lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("status_page_host_https_redirect", "301");

    let f = fixture_with(ingress());
    f.routes
        .insert_status_page_host_for_test(HOST, Some("my-app"));
    let lb = with_tunnel_origin(f.lb, port);
    let reply = send_on_socket(&lb, &listener, &get("/"), CLEAN_IP).await;
    assert!(!reply.answered, "{} {}", reply.status(), reply.head);
    assert!(reply.ctx.status_page_host);
    assert_eq!(reply.upstream_header("x-forwarded-proto"), Some("https"));
}

/// The redirect keeps a request from ever reaching the upstream preparation.
#[tokio::test]
async fn a_redirect_answers_before_the_upstream_request_is_prepared() {
    let f = fixture();
    f.routes.insert_route_for_test(HOST, redirect_route());
    let reply = send(&f.lb, &get("/"), CLEAN_IP).await;
    reply.assert_answered("redirected", "301");
    assert!(reply.ctx.request_headers.is_none());
    assert_eq!(reply.upstream_header("x-forwarded-for"), None);
}

fn admin_gated(lb: LoadBalancer) -> LoadBalancer {
    let hosts = ["admin.example.test".to_string()];
    lb.with_admin_gate(AdminGateHandle::new(
        AdminGateConfig::from_parts(&[], &hosts, false, AdminGateSource::Db)
            .expect("admin gate config"),
    ))
}

/// The admin gate decides only what is about to reach the console: whatever
/// the proxy answers first is unaffected by it.
#[tokio::test]
async fn the_admin_gate_runs_after_everything_else_on_a_host_without_a_route() {
    let f = fixture();
    let lb = admin_gated(f.lb);
    send(&lb, &get("/"), CLEAN_IP)
        .await
        .assert_answered("admin_gate_denied", "404");
    send(&lb, &get(ACME_PATH), CLEAN_IP)
        .await
        .assert_answered("acme_challenge", "200");
    let solver = send(&lb, &get(temps_shield::assets::SOLVER_JS_PATH), CLEAN_IP).await;
    assert!(solver.answered);
    assert!(solver.head.starts_with("HTTP/1.1 200"), "{}", solver.head);
}

/// A host with a route never meets the admin gate.
#[tokio::test]
async fn the_admin_gate_does_not_consider_a_host_with_a_route() {
    let f = fixture();
    f.route_host(|_, _| {});
    let lb = admin_gated(f.lb);
    send(&lb, &get("/"), CLEAN_IP)
        .await
        .assert_forwarded("routed");
}

/// A denied client with a public-only listener available is pinned to it.
#[tokio::test]
async fn the_admin_gate_hands_a_denied_client_to_the_public_only_listener() {
    let f = fixture_with(ProxyConfig {
        console_ingress_address: Some("127.0.0.1:1".to_string()),
        ..ProxyConfig::default()
    });
    let lb = admin_gated(f.lb);
    let reply = send(&lb, &get("/"), CLEAN_IP).await;
    reply.assert_forwarded("no_project");
    assert!(reply.ctx.public_surface_only);
}

// ── Unrouted application hosts ──────────────────────────────────────────────

const APP_DOMAIN: &str = "apps.example.test";
const CONSOLE_HOST: &str = "temps.apps.example.test";

fn app_domain_fixture() -> Fixture {
    fixture_with_settings(
        ProxyConfig::default(),
        temps_config::AppSettings {
            external_url: Some(format!("https://{CONSOLE_HOST}")),
            preview_domain: format!("*.{APP_DOMAIN}"),
            ..temps_config::AppSettings::default()
        },
    )
}

/// A name under the application domain that routes to nothing is a 404, not
/// the console, and without any admin gate configured.
#[tokio::test]
async fn an_unrouted_host_under_the_application_domain_is_a_404() {
    let f = app_domain_fixture();
    for host in ["gone.apps.example.test", "a.b.apps.example.test"] {
        let reply = send(&f.lb, &get_on(host, "/"), CLEAN_IP).await;
        reply.assert_answered("unrouted_application_host", "404");
        assert!(
            reply.head.contains("Cache-Control: no-store"),
            "{}",
            reply.head
        );
        assert!(!reply.ctx.public_surface_only);
    }
}

/// The unrouted-application-host stage answers before the admin gate: with
/// a gate that would hand this client to the public-only listener, an
/// unrouted host under the application domain is still a 404, and a host
/// outside it still meets the gate.
#[tokio::test]
async fn an_unrouted_application_host_is_refused_before_the_admin_gate() {
    let f = fixture_with_settings(
        ProxyConfig {
            console_ingress_address: Some("127.0.0.1:1".to_string()),
            ..ProxyConfig::default()
        },
        temps_config::AppSettings {
            external_url: Some(format!("https://{CONSOLE_HOST}")),
            preview_domain: format!("*.{APP_DOMAIN}"),
            ..temps_config::AppSettings::default()
        },
    );
    let lb = admin_gated(f.lb);

    let refused = send(&lb, &get_on("gone.apps.example.test", "/"), CLEAN_IP).await;
    refused.assert_answered("unrouted_application_host", "404");
    assert!(!refused.ctx.public_surface_only);

    let gated = send(&lb, &get_on("other.example.test", "/"), CLEAN_IP).await;
    gated.assert_forwarded("no_project");
    assert!(
        gated.ctx.public_surface_only,
        "a host outside the application domain still meets the admin gate"
    );
}

/// First access by IP, the console's own host (even under the application
/// domain), the domain's apex, the host containers use to reach Temps and
/// any host outside the domain keep reaching the console.
#[tokio::test]
async fn hosts_that_are_not_application_hosts_still_reach_the_console() {
    let f = app_domain_fixture();
    for host in [
        "203.0.113.10",
        CONSOLE_HOST,
        APP_DOMAIN,
        "host.docker.internal",
        "other.example.test",
    ] {
        send(&f.lb, &get_on(host, "/"), CLEAN_IP)
            .await
            .assert_forwarded("no_project");
    }
}

/// The internal URL's host and the hosts the operator allows reach the
/// console under the application domain; an unlisted name does not.
#[tokio::test]
async fn the_internal_host_and_allowed_hosts_reach_the_console() {
    let f = fixture_with_settings(
        ProxyConfig::default(),
        temps_config::AppSettings {
            external_url: Some(format!("https://{CONSOLE_HOST}")),
            internal_url: Some(format!("https://temps-internal.{APP_DOMAIN}")),
            preview_domain: format!("*.{APP_DOMAIN}"),
            unrouted_hosts: temps_config::UnroutedHostSettings {
                block: true,
                allowed_hosts: vec![format!("workers.{APP_DOMAIN}")],
            },
            ..temps_config::AppSettings::default()
        },
    );
    for host in [
        "temps-internal.apps.example.test",
        "workers.apps.example.test",
    ] {
        send(
            &f.lb,
            &get_on(host, "/api/internal/nodes/1/heartbeat"),
            CLEAN_IP,
        )
        .await
        .assert_forwarded("no_project");
    }
    send(&f.lb, &get_on("gone.apps.example.test", "/"), CLEAN_IP)
        .await
        .assert_answered("unrouted_application_host", "404");
}

/// With the block turned off every unrouted name reaches the console.
#[tokio::test]
async fn a_disabled_block_lets_unrouted_hosts_reach_the_console() {
    let f = fixture_with_settings(
        ProxyConfig::default(),
        temps_config::AppSettings {
            external_url: Some(format!("https://{CONSOLE_HOST}")),
            preview_domain: format!("*.{APP_DOMAIN}"),
            unrouted_hosts: temps_config::UnroutedHostSettings {
                block: false,
                allowed_hosts: Vec::new(),
            },
            ..temps_config::AppSettings::default()
        },
    );
    send(&f.lb, &get_on("gone.apps.example.test", "/"), CLEAN_IP)
        .await
        .assert_forwarded("no_project");
}

/// A fresh install without an external URL answers its console on whatever
/// name under the application domain the operator opens it with.
#[tokio::test]
async fn unrouted_hosts_reach_the_console_until_the_external_url_is_set() {
    let f = fixture_with_settings(
        ProxyConfig::default(),
        temps_config::AppSettings {
            preview_domain: format!("*.{APP_DOMAIN}"),
            ..temps_config::AppSettings::default()
        },
    );
    send(&f.lb, &get_on(CONSOLE_HOST, "/"), CLEAN_IP)
        .await
        .assert_forwarded("no_project");
}

/// A host the admin gate lists is not an application's, even under the
/// application domain; the gate still applies to it.
#[tokio::test]
async fn a_host_the_admin_gate_lists_reaches_the_console() {
    let f = app_domain_fixture();
    let admin_host = format!("admin.{APP_DOMAIN}");
    let gate = |networks: &[String]| {
        AdminGateHandle::new(
            AdminGateConfig::from_parts(
                networks,
                std::slice::from_ref(&admin_host),
                false,
                AdminGateSource::Db,
            )
            .expect("admin gate config"),
        )
    };
    let lb = f.lb.with_admin_gate(gate(&[]));
    send(&lb, &get_on(&admin_host, "/"), CLEAN_IP)
        .await
        .assert_forwarded("no_project");
    send(&lb, &get_on("gone.apps.example.test", "/"), CLEAN_IP)
        .await
        .assert_answered("unrouted_application_host", "404");

    let lb = lb.with_admin_gate(gate(&["192.0.2.99/32".to_string()]));
    send(&lb, &get_on(&admin_host, "/"), CLEAN_IP)
        .await
        .assert_answered("admin_gate_denied", "404");
}

// ── The other spelling of an IP-based domain ────────────────────────────────

const IP_DOMAIN: &str = "203-0-113-7.sslip.io";

/// What a quick install stores: the domain with the IP spelled with dashes.
fn ip_domain_fixture() -> Fixture {
    fixture_with_settings(ProxyConfig::default(), ip_domain_settings())
}

fn ip_domain_settings() -> temps_config::AppSettings {
    temps_config::AppSettings {
        external_url: Some(format!("http://console.{IP_DOMAIN}")),
        preview_domain: IP_DOMAIN.to_string(),
        ..temps_config::AppSettings::default()
    }
}

/// #2475: `my-app.203.0.113.7.sslip.io` reaches this server as well, and the
/// console answered there with a 200 although the app was running.
#[tokio::test]
async fn an_app_address_with_the_ip_spelled_the_other_way_leads_to_the_app() {
    let f = ip_domain_fixture();
    f.routes.insert_route_for_test(
        &format!("my-app.{IP_DOMAIN}"),
        route_for(ENVIRONMENT, |_, _| {}),
    );
    send(
        &f.lb,
        &get_on(&format!("my-app.{IP_DOMAIN}"), "/api/hello"),
        CLEAN_IP,
    )
    .await
    .assert_forwarded("routed");

    for (host, path, location) in [
        (
            "my-app.203.0.113.7.sslip.io",
            "/api/hello?a=1&b=%2F",
            "http://my-app.203-0-113-7.sslip.io/api/hello?a=1&b=%2F",
        ),
        (
            "My-App.203.0.113.7.sslip.io:8080",
            "/",
            "http://my-app.203-0-113-7.sslip.io:8080/",
        ),
        // Nothing there: the configured address is what says so.
        (
            "gone.203.0.113.7.sslip.io",
            "/",
            "http://gone.203-0-113-7.sslip.io/",
        ),
    ] {
        let reply = send(&f.lb, &get_on(host, path), CLEAN_IP).await;
        reply.assert_answered("respelled_ip_host_redirect", "307");
        assert!(
            reply
                .head
                .to_ascii_lowercase()
                .contains(&format!("location: {}\r\n", location.to_ascii_lowercase())),
            "{}",
            reply.head
        );
        assert!(reply
            .head
            .to_ascii_lowercase()
            .contains("cache-control: no-store"));
    }
}

/// The app is found even when unrouted names may reach the console.
#[tokio::test]
async fn the_other_spelling_leads_to_the_app_with_the_unrouted_block_off() {
    let mut settings = ip_domain_settings();
    settings.unrouted_hosts.block = false;
    let f = fixture_with_settings(ProxyConfig::default(), settings);
    f.routes.insert_route_for_test(
        &format!("my-app.{IP_DOMAIN}"),
        route_for(ENVIRONMENT, |_, _| {}),
    );
    send(&f.lb, &get_on("my-app.203.0.113.7.sslip.io", "/"), CLEAN_IP)
        .await
        .assert_answered("respelled_ip_host_redirect", "307");
    send(&f.lb, &get_on("gone.203.0.113.7.sslip.io", "/"), CLEAN_IP)
        .await
        .assert_forwarded("no_project");
}

/// The console answers on both spellings of its own name, and what workers
/// and analytics scripts call is never moved to another host.
#[tokio::test]
async fn the_console_and_machine_calls_stay_on_the_spelling_they_came_on() {
    let f = ip_domain_fixture();
    for (host, path) in [
        ("console.203.0.113.7.sslip.io", "/"),
        ("203.0.113.7.sslip.io", "/"),
        ("my-app.203.0.113.7.sslip.io", "/api/_temps/event"),
        (
            "workers.203.0.113.7.sslip.io",
            "/api/internal/nodes/7/heartbeat",
        ),
        // Another machine's address is any other host outside the domain.
        ("my-app.203.0.113.8.sslip.io", "/"),
    ] {
        send(&f.lb, &get_on(host, path), CLEAN_IP)
            .await
            .assert_forwarded("no_project");
    }
}

/// A name written out in the settings or added as a domain is itself.
#[tokio::test]
async fn a_configured_name_is_not_taken_for_the_other_spelling() {
    let mut settings = ip_domain_settings();
    settings.external_url = Some("http://console.203.0.113.7.sslip.io".to_string());
    settings.internal_url = Some("http://internal.203.0.113.7.sslip.io".to_string());
    let f = fixture_with_settings(ProxyConfig::default(), settings);
    for host in [
        "console.203.0.113.7.sslip.io",
        "internal.203.0.113.7.sslip.io",
    ] {
        send(&f.lb, &get_on(host, "/"), CLEAN_IP)
            .await
            .assert_forwarded("no_project");
    }

    f.routes.insert_route_for_test(
        "shop.203.0.113.7.sslip.io",
        route_for(ENVIRONMENT, |_, _| {}),
    );
    send(&f.lb, &get_on("shop.203.0.113.7.sslip.io", "/"), CLEAN_IP)
        .await
        .assert_forwarded("routed");

    let lb = f.lb.with_admin_gate(AdminGateHandle::new(
        AdminGateConfig::from_parts(
            &[],
            &["admin.203.0.113.7.sslip.io".to_string()],
            false,
            AdminGateSource::Db,
        )
        .expect("admin gate config"),
    ));
    send(&lb, &get_on("admin.203.0.113.7.sslip.io", "/"), CLEAN_IP)
        .await
        .assert_forwarded("no_project");
}

/// The CA validates the certificate of the other spelling on that name, so a
/// stored challenge is answered before the redirect.
#[tokio::test]
async fn a_stored_challenge_is_answered_before_the_respelled_host_redirect() {
    let mut f = ip_domain_fixture();
    let host = "my-app.203.0.113.7.sslip.io";
    f.lb.acme_challenges = Arc::new(AcmeChallengeCache::with_pending_for_tests(vec![
        PendingChallenge {
            domain: host.to_string(),
            token: ACME_TOKEN.to_string(),
            key_authorization: "stored-token.thumbprint".to_string(),
        },
    ]));
    let reply = send(&f.lb, &get_on(host, ACME_PATH), CLEAN_IP).await;
    reply.assert_answered("acme_challenge", "200");
    assert_eq!(reply.body, "stored-token.thumbprint");
}

/// Public ingest under `/api/_temps` works from any host, as it does through
/// the admin gate.
#[tokio::test]
async fn public_ingest_paths_are_not_refused_on_an_unrouted_application_host() {
    let f = app_domain_fixture();
    send(
        &f.lb,
        &get_on("gone.apps.example.test", "/api/_temps/event"),
        CLEAN_IP,
    )
    .await
    .assert_forwarded("no_project");
}

/// A worker keeps the address it joined with, so its calls reach the control
/// plane on an unrouted application host. The console does not.
#[tokio::test]
async fn worker_calls_are_not_refused_on_an_unrouted_application_host() {
    let f = app_domain_fixture();
    let host = "gone.apps.example.test";
    for path in [
        "/api/internal/nodes/register",
        "/api/internal/nodes/7/heartbeat",
        "/api/internal/nodes/7/dns/changes?since=2",
    ] {
        send(&f.lb, &get_on(host, path), CLEAN_IP)
            .await
            .assert_forwarded("no_project");
    }
    for path in [
        "/api/internal/nodes",
        "/api/internal/nodes/7",
        "/api/internal/nodes/7/drain",
        "/api/internal/nodes/7/heartbeat/..%2f..%2f..%2fusers",
        "/api/users",
    ] {
        send(&f.lb, &get_on(host, path), CLEAN_IP)
            .await
            .assert_answered("unrouted_application_host", "404");
    }
}

/// Skipping the unrouted-host check skips nothing else: the admin gate still
/// decides who may reach a worker's route.
#[tokio::test]
async fn worker_calls_on_an_unrouted_application_host_meet_the_admin_gate() {
    let lb = admin_gated(app_domain_fixture().lb);
    send(
        &lb,
        &get_on("gone.apps.example.test", "/api/internal/nodes/7/heartbeat"),
        CLEAN_IP,
    )
    .await
    .assert_answered("admin_gate_denied", "404");
}

/// A routed application host is forwarded to its application.
#[tokio::test]
async fn a_routed_host_under_the_application_domain_is_forwarded() {
    let f = app_domain_fixture();
    let host = "shop-production.apps.example.test";
    f.routes
        .insert_route_for_test(host, route_for(ENVIRONMENT, |_, _| {}));
    send(&f.lb, &get_on(host, "/"), CLEAN_IP)
        .await
        .assert_forwarded("routed");
}

#[tokio::test]
async fn platform_identity_exposure_preserves_application_headers() {
    for expose in [false, true] {
        let fixture = fixture_with(ProxyConfig::default());
        fixture
            .lb
            .expose_platform_identity
            .store(expose, Ordering::Relaxed);
        let (mut client, server) = tokio::io::duplex(4096);
        client.write_all(get("/").as_bytes()).await.unwrap();
        let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
        assert!(session.read_request().await.unwrap());
        let mut ctx = fixture.lb.new_ctx();
        let mut response = pingora_http::ResponseHeader::build(200, None).unwrap();
        for (name, value) in [
            ("Server", "application-server"),
            ("X-Powered-By", "application"),
            ("X-Upstream-Custom", "app-diagnostic"),
            ("X-Temps-Custom", "app-value"),
        ] {
            response.insert_header(name, value).unwrap();
        }
        fixture
            .lb
            .upstream_response_filter(&mut session, &mut response, &mut ctx)
            .await
            .unwrap();
        for (name, value) in [
            ("Server", "application-server"),
            ("X-Powered-By", "application"),
            ("X-Upstream-Custom", "app-diagnostic"),
            ("X-Temps-Custom", "app-value"),
        ] {
            assert_eq!(response.headers.get(name).unwrap(), value);
        }
        assert_eq!(
            response.headers.contains_key("X-Temps-Proxy-Probe-Capable"),
            expose
        );
        ctx.upstream_write_pending_time_ms = Some(12);
        fixture.lb.add_response_timing(&mut response, &ctx).unwrap();
        assert_eq!(
            response.headers.contains_key("X-Upstream-Write-Pending"),
            expose
        );
        assert_eq!(response.headers.contains_key("X-Response-Time"), expose);
    }
}

#[tokio::test]
async fn platform_identity_exposure_keeps_app_timing_headers() {
    for expose in [false, true] {
        let fixture = fixture_with(ProxyConfig::default());
        fixture
            .lb
            .expose_platform_identity
            .store(expose, Ordering::Relaxed);
        let mut response = pingora_http::ResponseHeader::build(200, None).unwrap();
        response
            .insert_header("X-Upstream-Write-Pending", "app-owned")
            .unwrap();
        response
            .insert_header("X-Response-Time", "app-owned")
            .unwrap();
        fixture
            .lb
            .add_response_timing(&mut response, &fixture.lb.new_ctx())
            .unwrap();
        assert_eq!(
            response.headers.get("X-Upstream-Write-Pending").unwrap(),
            "app-owned"
        );
        assert_eq!(
            response.headers.get("X-Response-Time").unwrap(),
            "app-owned"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn hidden_platform_identity_requires_authentication_even_on_loopback() {
    let fixture = fixture_with(ProxyConfig::default());
    fixture
        .lb
        .expose_platform_identity
        .store(false, Ordering::Relaxed);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    client.write_all(get("/").as_bytes()).await.unwrap();
    use pingora_core::protocols::GetSocketDigest;
    use std::os::fd::AsRawFd;
    let digest = pingora_core::protocols::SocketDigest::from_raw_fd(server.as_raw_fd());
    let mut stream = pingora_core::protocols::l4::stream::Stream::from(server);
    stream.set_socket_digest(digest);
    let mut session = Session::new_h1(Box::new(stream));
    assert!(session.read_request().await.unwrap());
    assert!(!fixture.lb.expose_probe_markers(&session));
    session
        .req_header_mut()
        .insert_header("User-Agent", "Temps-Reachability/1.0")
        .unwrap();
    assert!(!fixture.lb.expose_probe_markers(&session));
    session
        .req_header_mut()
        .insert_header(temps_core::probe_auth::HEADER, "invalid")
        .unwrap();
    assert!(!fixture.lb.expose_probe_markers(&session));
    let host = session
        .req_header()
        .headers
        .get("host")
        .unwrap()
        .to_str()
        .unwrap();
    let token = temps_core::probe_auth::sign(
        &fixture.lb.config_service.get_server_config().encryption_key,
        host,
        temps_core::probe_auth::now(),
    );
    session
        .req_header_mut()
        .insert_header(temps_core::probe_auth::HEADER, token)
        .unwrap();
    assert!(fixture.lb.expose_probe_markers(&session));
    let mut ctx = fixture.lb.new_ctx();
    let mut upstream = pingora_http::RequestHeader::build("GET", b"/", None).unwrap();
    upstream
        .insert_header(temps_core::probe_auth::HEADER, "credential")
        .unwrap();
    upstream.insert_header("X-App-Header", "preserved").unwrap();
    fixture
        .lb
        .upstream_request_filter(&mut session, &mut upstream, &mut ctx)
        .await
        .unwrap();
    assert!(!upstream
        .headers
        .contains_key(temps_core::probe_auth::HEADER));
    assert_eq!(upstream.headers.get("X-App-Header").unwrap(), "preserved");
    let mut app_response = pingora_http::ResponseHeader::build(200, None).unwrap();
    app_response.insert_header("Server", "app-owned").unwrap();
    fixture
        .lb
        .upstream_response_filter(&mut session, &mut app_response, &mut ctx)
        .await
        .unwrap();
    assert_eq!(
        app_response
            .headers
            .get("X-Temps-Proxy-Probe-Capable")
            .unwrap(),
        "1"
    );
    assert_eq!(app_response.headers.get("Server").unwrap(), "app-owned");
    let mut response = crate::proxy::https_redirect_response(
        "https://app.example.test/",
        "probe-request",
        fixture.lb.expose_probe_markers(&session),
    )
    .unwrap();
    fixture
        .lb
        .protect_probe_response(&session, &mut response)
        .unwrap();
    assert_eq!(
        response.headers.get("cache-control").unwrap(),
        "private, no-store"
    );
    assert_eq!(
        response.headers.get("vary").unwrap(),
        temps_core::probe_auth::HEADER
    );
    assert_eq!(
        response
            .headers
            .get("X-Temps-Proxy-Https-Redirect")
            .unwrap(),
        "1"
    );
    assert_eq!(
        response.headers.get("X-Temps-Proxy-Probe-Capable").unwrap(),
        "1"
    );
}

#[tokio::test]
async fn platform_identity_controls_error_and_challenge_responses() {
    for expose in [false, true] {
        for outcome in [
            None,
            Some(temps_shield::Outcome::HttpsRequired),
            Some(temps_shield::Outcome::Block),
            Some(temps_shield::Outcome::Unavailable),
            Some(temps_shield::Outcome::Challenge {
                token: "token".to_string(),
                difficulty: 20,
            }),
        ] {
            let fixture = fixture_with(ProxyConfig::default());
            fixture
                .lb
                .expose_platform_identity
                .store(expose, Ordering::Relaxed);
            let (mut client, server) = tokio::io::duplex(65536);
            client.write_all(get("/").as_bytes()).await.unwrap();
            let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
            assert!(session.read_request().await.unwrap());
            let mut ctx = fixture.lb.new_ctx();
            let failed_upstream = outcome.is_none();
            ctx.shield_header = Some("challenge");
            if let Some(outcome) = outcome {
                fixture
                    .lb
                    .answer_shield(&mut session, &mut ctx, outcome, None)
                    .await
                    .unwrap();
            } else {
                fixture
                    .lb
                    .fail_to_proxy(
                        &mut session,
                        &pingora::Error::new(pingora::ErrorType::ConnectRefused),
                        &mut ctx,
                    )
                    .await;
            }
            drop(session);
            let mut raw = Vec::new();
            client.read_to_end(&mut raw).await.unwrap();
            let response = String::from_utf8(raw).unwrap();
            assert!(response
                .to_lowercase()
                .contains(&format!("x-request-id: {}", ctx.request_id)));
            if !expose {
                assert!(!response.to_lowercase().contains("temps"), "{response}");
            } else if failed_upstream {
                assert!(response.contains("Temps"));
            }
        }
    }
}

#[tokio::test]
async fn hidden_identity_replaces_cached_upstream_responses_without_changing_app_headers() {
    for expose in [false, true] {
        for method in ["GET", "HEAD", "PUT"] {
            let f = fixture();
            f.lb.expose_platform_identity
                .store(expose, Ordering::Relaxed);
            let (mut client, server) = tokio::io::duplex(4096);
            client.write_all(get("/").as_bytes()).await.unwrap();
            let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
            assert!(session.read_request().await.unwrap());
            let mut ctx = f.lb.new_ctx();
            ctx.project = Some(Arc::new(project(PROJECT)));
            ctx.upstream_host = Some("127.0.0.1:9000".into());
            let mut request =
                pingora_http::RequestHeader::build(method, b"/api/asset", None).unwrap();
            request.insert_header("If-None-Match", "\"v1\"").unwrap();
            request
                .insert_header("If-Modified-Since", "Wed, 21 Oct 2015 07:28:00 GMT")
                .unwrap();
            request
                .insert_header("If-Match", "\"write-version\"")
                .unwrap();
            request
                .insert_header("If-Unmodified-Since", "Wed, 21 Oct 2015 07:28:00 GMT")
                .unwrap();
            f.lb.upstream_request_filter(&mut session, &mut request, &mut ctx)
                .await
                .unwrap();
            let refresh = !expose && method != "PUT";
            assert_eq!(request.headers.contains_key("If-None-Match"), !refresh);
            assert_eq!(request.headers.contains_key("If-Modified-Since"), !refresh);
            assert!(request.headers.contains_key("If-Match"));
            assert!(request.headers.contains_key("If-Unmodified-Since"));
            // Model an unchanged app that returns 304 only for a conditional read.
            if method != "PUT" {
                let status = if request.headers.contains_key("If-None-Match") {
                    304
                } else {
                    200
                };
                let mut response = pingora_http::ResponseHeader::build(status, None).unwrap();
                response.insert_header("ETag", "\"v1\"").unwrap();
                response
                    .insert_header("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT")
                    .unwrap();
                response
                    .insert_header("Cache-Control", "public, max-age=0")
                    .unwrap();
                response.insert_header("Server", "application").unwrap();
                f.lb.upstream_response_filter(&mut session, &mut response, &mut ctx)
                    .await
                    .unwrap();
                assert_eq!(response.status.as_u16(), if !expose { 200 } else { 304 });
                assert_eq!(response.headers.get("ETag").unwrap(), "\"v1\"");
                assert_eq!(
                    response.headers.get("Cache-Control").unwrap(),
                    "public, max-age=0"
                );
                assert_eq!(response.headers.get("Server").unwrap(), "application");
                assert_eq!(
                    response.headers.contains_key("X-Temps-Proxy-Probe-Capable"),
                    expose
                );
            }
        }
    }
}

#[tokio::test]
async fn platform_identity_exposure_preserves_console_and_public_api_conditional_reads() {
    for expose in [false, true] {
        for public_surface in [false, true] {
            for method in ["GET", "HEAD"] {
                let f = fixture_with(ProxyConfig {
                    console_ingress_address: Some("127.0.0.1:3001".into()),
                    ..ProxyConfig::default()
                });
                f.lb.expose_platform_identity
                    .store(expose, Ordering::Relaxed);
                let (mut client, server) = tokio::io::duplex(4096);
                client
                    .write_all(get("/api/flags/snapshot").as_bytes())
                    .await
                    .unwrap();
                let mut session =
                    Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
                assert!(session.read_request().await.unwrap());
                let mut ctx = f.lb.new_ctx();
                ctx.public_surface_only = public_surface;
                // Resolve the real console peer, as Pingora does before filtering
                // its request. Cover both the full and public-only listeners.
                let _peer = f.lb.upstream_peer(&mut session, &mut ctx).await.unwrap();
                assert_eq!(
                    ctx.upstream_host.as_deref(),
                    Some(if public_surface {
                        "127.0.0.1:3001"
                    } else {
                        "127.0.0.1:3000"
                    })
                );
                let mut request =
                    RequestHeader::build(method, b"/api/flags/snapshot", None).unwrap();
                request
                    .insert_header("If-None-Match", "\"snapshot-v1\"")
                    .unwrap();
                request
                    .insert_header("If-Modified-Since", "Wed, 21 Oct 2015 07:28:00 GMT")
                    .unwrap();
                f.lb.upstream_request_filter(&mut session, &mut request, &mut ctx)
                    .await
                    .unwrap();
                assert_eq!(
                    request.headers.get("If-None-Match").unwrap(),
                    "\"snapshot-v1\""
                );
                assert_eq!(
                    request.headers.get("If-Modified-Since").unwrap(),
                    "Wed, 21 Oct 2015 07:28:00 GMT"
                );
                let mut response = pingora_http::ResponseHeader::build(304, None).unwrap();
                response.insert_header("ETag", "\"snapshot-v1\"").unwrap();
                f.lb.upstream_response_filter(&mut session, &mut response, &mut ctx)
                    .await
                    .unwrap();
                assert_eq!(response.status.as_u16(), 304);
                assert_eq!(response.headers.get("ETag").unwrap(), "\"snapshot-v1\"");
                assert_eq!(
                    response.headers.contains_key("X-Temps-Proxy-Probe-Capable"),
                    expose
                );
            }
        }
    }
}

#[tokio::test]
async fn probe_authentication_uses_the_routed_authority() {
    let f = fixture();
    f.lb.expose_platform_identity
        .store(false, Ordering::Relaxed);
    let token = temps_core::probe_auth::sign(
        &f.lb.config_service.get_server_config().encryption_key,
        HOST,
        temps_core::probe_auth::now(),
    );
    for (host, uri, authenticated) in [
        (None, "https://app.example.test/", true),
        (None, "https://APP.example.test:8443/", true),
        (Some("APP.example.test:8443"), "/", true),
        (None, "https://other.example.test/", false),
        (None, "/", false),
        (Some("bad@host"), "https://app.example.test/", false),
        (
            Some("other.example.test"),
            "https://app.example.test/",
            false,
        ),
        (Some(HOST), "https://other.example.test/", true),
    ] {
        let (mut client, server) = tokio::io::duplex(4096);
        client.write_all(get("/").as_bytes()).await.unwrap();
        let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
        assert!(session.read_request().await.unwrap());
        // Model Pingora's parsed HTTP/2 header shape: :authority is carried
        // by the URI and Host may be absent. The hook uses the same header
        // representation for both downstream protocols.
        session.req_header_mut().remove_header("Host");
        session.req_header_mut().set_uri(uri.parse().unwrap());
        if let Some(host) = host {
            session
                .req_header_mut()
                .insert_header("Host", host)
                .unwrap();
        }
        session
            .req_header_mut()
            .insert_header(temps_core::probe_auth::HEADER, token.clone())
            .unwrap();
        assert_eq!(
            f.lb.authenticated_probe(&session),
            authenticated,
            "host={host:?} uri={uri}"
        );
        let mut ctx = f.lb.new_ctx();
        let mut response = pingora_http::ResponseHeader::build(200, None).unwrap();
        f.lb.upstream_response_filter(&mut session, &mut response, &mut ctx)
            .await
            .unwrap();
        assert_eq!(
            response.headers.contains_key("X-Temps-Proxy-Probe-Capable"),
            authenticated
        );
        assert_eq!(
            response
                .headers
                .get("Cache-Control")
                .map(|v| v.to_str().unwrap()),
            authenticated.then_some("private, no-store")
        );
    }
}

#[tokio::test]
async fn upstream_cannot_supply_a_shield_verdict_in_either_branding_mode() {
    for expose in [false, true] {
        for verdict in [None, Some("challenge")] {
            let f = fixture();
            f.lb.expose_platform_identity
                .store(expose, Ordering::Relaxed);
            let (mut client, server) = tokio::io::duplex(4096);
            client.write_all(get("/").as_bytes()).await.unwrap();
            let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
            assert!(session.read_request().await.unwrap());
            let mut ctx = f.lb.new_ctx();
            ctx.shield_header = verdict;
            let mut response = pingora_http::ResponseHeader::build(200, None).unwrap();
            response
                .insert_header(temps_shield::RESPONSE_HEADER, "fabricated-verdict")
                .unwrap();
            response.insert_header("X-App-Header", "preserved").unwrap();
            f.lb.upstream_response_filter(&mut session, &mut response, &mut ctx)
                .await
                .unwrap();
            f.lb.response_filter(&mut session, &mut response, &mut ctx)
                .await
                .unwrap();
            let expected = verdict
                .filter(|_| expose)
                .map(|verdict| temps_shield::response_header_value(verdict, &ctx.request_id));
            assert_eq!(
                response
                    .headers
                    .get(temps_shield::RESPONSE_HEADER)
                    .map(|v| v.to_str().unwrap()),
                expected.as_deref()
            );
            assert_eq!(response.headers.get("X-App-Header").unwrap(), "preserved");
        }
    }
}

#[tokio::test]
async fn workflow_executor_block_precedes_gate_wake_and_routing() {
    let lifecycle = Arc::new(CountingLifecycle::default());
    let (mut f, manager) = fixture().with_on_demand(lifecycle.clone());
    manager.register_sleeping_domain(HOST.to_string(), sleeping(ENVIRONMENT));
    f.sign_in_gate(HOST);
    for path in [
        "/.well-known/temps/workflows/manifest",
        "/%2ewell-known/temps/workflows/invoke",
        "/mount/.well-known/temps/workflows/invoke",
    ] {
        for method in ["GET", "POST", "OPTIONS"] {
            let request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}\r\nAuthorization: Bearer forged\r\nX-Forwarded-For: 127.0.0.1\r\nX-Temps-Internal: true\r\nContent-Length: 0\r\n\r\n");
            let reply = send(&f.lb, &request, CLEAN_IP).await;
            assert!(reply.answered);
            assert!(reply.head.starts_with("HTTP/1.1 404"), "{}", reply.head);
            assert_eq!(reply.status(), "workflow_executor_blocked");
            assert!(!reply.ctx.gated_host);
        }
    }
    assert_eq!(lifecycle.starts.load(Ordering::SeqCst), 0);
}

const PRIVATE_HOST: &str = "internal.example.test";

/// A proxy serving node 0's private addresses on `serving`, whose private
/// view holds `PRIVATE_HOST` bounded by `range`. The public table routes
/// `HOST` as usual.
fn with_private_ingress(
    f: Fixture,
    serving: Option<temps_core::private_ingress::PrivateIngressServing>,
    range: &str,
) -> LoadBalancer {
    f.route_host(|_, _| {});
    f.routes.insert_private_route_for_test(
        PRIVATE_HOST,
        temps_routes::PrivateRoute {
            route: route_for(OTHER_ENVIRONMENT, |_, _| {}),
            address: temps_routes::PrivateAddress {
                address_id: format!("environment:{OTHER_ENVIRONMENT}"),
                range: Some(range.to_string()),
                node_id: Some(temps_core::CONTROL_PLANE_NODE_ID),
                listener: Some("127.0.0.1".into()),
                via: Some("listener".into()),
                principals: None,
            },
        },
    );
    let runtime = temps_core::private_ingress::ControlPlanePrivateIngress::new();
    runtime.set_serving(serving);
    f.lb.with_private_ingress(Some(Arc::new(crate::proxy::PrivateIngressPath::new(
        runtime,
        f.routes.private_view(),
    ))))
}

/// Loopback stands in for the Tailscale address: the test socket's local
/// address and peer are both 127.0.0.1.
fn loopback_serving(range: &'static str) -> temps_core::private_ingress::PrivateIngressServing {
    temps_core::private_ingress::PrivateIngressServing {
        address: "127.0.0.1".parse().unwrap(),
        admit: vec![range.parse().unwrap()],
    }
}

/// ADR-115 D3: on the private address, plain HTTP for a private host only
/// redirects to HTTPS, as on a worker's private listener.
#[tokio::test]
async fn a_private_host_on_the_private_address_is_redirected_to_https() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lb = with_private_ingress(
        fixture(),
        Some(loopback_serving("127.0.0.0/8")),
        "127.0.0.0/8",
    );
    let reply = send_on_socket(&lb, &listener, &get_on(PRIVATE_HOST, "/a?b=1"), CLEAN_IP).await;
    reply.assert_answered("private_https_redirect", "308");
    assert!(
        reply
            .head
            .to_ascii_lowercase()
            .contains(&format!("location: https://{PRIVATE_HOST}/a?b=1")),
        "{}",
        reply.head
    );
}

/// ADR-115 D3: a public host is unknown on the private address. It is never
/// matched against the public maps there, and never falls through to the
/// console.
#[tokio::test]
async fn a_public_host_on_the_private_address_has_no_route() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lb = with_private_ingress(
        fixture(),
        Some(loopback_serving("127.0.0.0/8")),
        "127.0.0.0/8",
    );
    let reply = send_on_socket(&lb, &listener, &get("/"), CLEAN_IP).await;
    reply.assert_answered("private_no_route", "404");
    assert!(reply
        .head
        .to_ascii_lowercase()
        .contains("x-temps-private-ingress: no-route"));
}

/// ADR-115 D3: a TCP peer outside the listener's range is refused, whatever
/// host it asks for; so is one outside the address's own range.
#[tokio::test]
async fn a_peer_outside_the_range_is_refused_on_the_private_address() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    // The listener's block is not loopback: the peer is outside it.
    let lb = with_private_ingress(
        fixture(),
        Some(loopback_serving("10.0.0.0/8")),
        "127.0.0.0/8",
    );
    let reply = send_on_socket(&lb, &listener, &get_on(PRIVATE_HOST, "/"), CLEAN_IP).await;
    reply.assert_answered("private_outside_range", "403");
    assert!(reply
        .head
        .to_ascii_lowercase()
        .contains("x-temps-private-ingress: outside-range"));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lb = with_private_ingress(
        fixture(),
        Some(loopback_serving("127.0.0.0/8")),
        "10.0.0.0/8",
    );
    send_on_socket(&lb, &listener, &get_on(PRIVATE_HOST, "/"), CLEAN_IP)
        .await
        .assert_answered("private_outside_range", "403");
}

/// ADR-115 D3: the file stage serves a private static route only when the
/// project stage admitted the request for that route's environment. Here
/// the stage itself runs, so it cannot go back to the public resolver
/// (which does not know the host) or skip the admission check unnoticed.
#[tokio::test]
async fn the_file_stage_refuses_a_private_static_route_its_environment_did_not_admit() {
    let f = fixture();
    let mut route = route_for(OTHER_ENVIRONMENT, |_, _| {});
    route.backend = BackendType::StaticDir {
        path: "projects/site/production/deploy-1".to_string(),
    };
    for (environment_id, admitted) in [
        (None, false),
        (Some(ENVIRONMENT), false),
        (Some(OTHER_ENVIRONMENT), true),
    ] {
        let (mut client, server) = tokio::io::duplex(1024 * 1024);
        client
            .write_all(get_on(PRIVATE_HOST, "/").as_bytes())
            .await
            .expect("write request");
        let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
        assert!(session.read_request().await.expect("read request"));
        let mut ctx = f.lb.new_ctx();
        ctx.host = PRIVATE_HOST.to_string();
        ctx.path = "/".to_string();
        ctx.private_route = Some(route.clone());
        if let Some(id) = environment_id {
            ctx.project = Some(Arc::new(project(PROJECT)));
            ctx.environment = Some(Arc::new(environment(id, PROJECT)));
        }
        let flow =
            f.lb.static_files_stage(&mut session, &mut ctx)
                .await
                .expect("static_files_stage");
        if admitted {
            // Served from the route's own directory: not refused, and not
            // passed on as though the host had no static files.
            assert_ne!(ctx.routing_status, "private_route_unadmitted");
            assert!(
                matches!(flow, super::Flow::Answered),
                "{}",
                ctx.routing_status
            );
        } else {
            assert!(matches!(flow, super::Flow::Answered));
            assert_eq!(ctx.routing_status, "private_route_unadmitted");
            drop(session);
            let mut raw = Vec::new();
            client.read_to_end(&mut raw).await.expect("read response");
            assert!(String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 404"));
        }
    }
}

/// Without consent nothing changes: the public host is routed as before,
/// and the private host is still unknown to the public maps.
#[tokio::test]
async fn without_a_served_private_address_the_public_path_is_unchanged() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lb = with_private_ingress(fixture(), None, "127.0.0.0/8");
    send_on_socket(&lb, &listener, &get("/"), CLEAN_IP)
        .await
        .assert_forwarded("routed");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reply = send_on_socket(&lb, &listener, &get_on(PRIVATE_HOST, "/"), CLEAN_IP).await;
    assert_ne!(reply.status(), "routed", "{}", reply.head);
    assert!(reply.ctx.private_route.is_none());
}

// ── Proxy identity (host facts) ─────────────────────────────────────────────

/// This machine asks its proxy who it is with a signed challenge; only the
/// proxy holding the installation key can answer it, and to anyone else the
/// path is an ordinary request.
#[tokio::test]
async fn the_proxy_proves_who_it_is_only_to_a_signed_identity_probe() {
    use temps_core::probe_auth;
    let f = fixture();
    f.lb.expose_platform_identity
        .store(false, Ordering::Relaxed);
    let key =
        f.lb.config_service
            .get_server_config()
            .encryption_key
            .clone();
    let nonce = probe_auth::identity_nonce();
    let request = |host: &str, token: Option<String>, nonce: &str| {
        let token = token
            .map(|t| format!("{}: {t}\r\n", probe_auth::HEADER))
            .unwrap_or_default();
        format!(
            "GET {} HTTP/1.1\r\nHost: {host}\r\n{token}{}: {nonce}\r\n\r\n",
            probe_auth::PROXY_IDENTITY_PATH,
            probe_auth::PROXY_IDENTITY_NONCE_HEADER,
        )
    };
    let signed = |host: &str| Some(probe_auth::sign(&key, host, probe_auth::now()));

    let reply = send(
        &f.lb,
        &request(
            probe_auth::PROXY_IDENTITY_HOST,
            signed(probe_auth::PROXY_IDENTITY_HOST),
            &nonce,
        ),
        CLEAN_IP,
    )
    .await;
    reply.assert_answered("proxy_identity", "204");
    let answer = reply
        .head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case(probe_auth::PROXY_IDENTITY_HEADER)
                .then(|| value.trim().to_string())
        })
        .expect("the identity answer");
    assert!(probe_auth::verify_identity(&key, &nonce, &answer));

    // Unsigned, signed for another host, or with no real challenge: an
    // ordinary request, which says nothing about the proxy.
    for request in [
        request(probe_auth::PROXY_IDENTITY_HOST, None, &nonce),
        request(probe_auth::PROXY_IDENTITY_HOST, signed(HOST), &nonce),
        request(
            probe_auth::PROXY_IDENTITY_HOST,
            signed(probe_auth::PROXY_IDENTITY_HOST),
            "short",
        ),
    ] {
        let reply = send(&f.lb, &request, CLEAN_IP).await;
        assert_ne!(reply.status(), "proxy_identity", "{request}");
        assert!(
            !reply
                .head
                .to_ascii_lowercase()
                .contains(probe_auth::PROXY_IDENTITY_HEADER),
            "{}",
            reply.head
        );
    }
}

// ── Who answered a monitor's probe ──────────────────────────────────────────

/// `raw` as a monitor of this installation sends it: signed for its host.
fn signed(f: &Fixture, host: &str, raw: &str) -> String {
    let token = temps_core::probe_auth::sign(
        &f.lb.config_service.get_server_config().encryption_key,
        host,
        temps_core::probe_auth::now(),
    );
    raw.replacen(
        "\r\n\r\n",
        &format!("\r\n{}: {token}\r\n\r\n", temps_core::probe_auth::HEADER),
        1,
    )
}

fn source_in(head: &str) -> Option<ResponseSource> {
    head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case(temps_core::probe_auth::RESPONSE_SOURCE_HEADER)
            .then(|| ResponseSource::parse(value.trim()))?
    })
}

/// Sends `raw` signed and unsigned: the same answer both times, named only
/// to the signed one.
async fn assert_answered_by(
    f: &Fixture,
    host: &str,
    path: &str,
    ip: &str,
    routing_status: &str,
    status_line: &str,
    source: ResponseSource,
) {
    let raw = get_on(host, path);
    let probe = send(&f.lb, &signed(f, host, &raw), ip).await;
    probe.assert_answered(routing_status, status_line);
    assert_eq!(source_in(&probe.head), Some(source), "{}", probe.head);
    let visitor = send(&f.lb, &raw, ip).await;
    visitor.assert_answered(routing_status, status_line);
    assert!(
        !visitor
            .head
            .to_ascii_lowercase()
            .contains(temps_core::probe_auth::RESPONSE_SOURCE_HEADER),
        "{}",
        visitor.head
    );
}

/// Every refusal the proxy answers itself is named as its own, whatever its
/// status, so a monitor never takes one for the application's.
#[tokio::test]
async fn a_signed_probe_is_told_which_answers_are_not_the_applications() {
    let mut f = fixture();
    f.deny_all_ips();
    f.route_host(|_, _| {});
    assert_answered_by(
        &f,
        HOST,
        "/api/health",
        CLEAN_IP,
        "project_ip_restricted",
        "403",
        ResponseSource::AccessRules,
    )
    .await;

    let mut f = fixture();
    f.fix_request_policy(POLICY_DENY);
    f.route_host(|_, _| {});
    assert_answered_by(
        &f,
        HOST,
        "/",
        CLEAN_IP,
        "request_policy_denied",
        "403",
        ResponseSource::AccessRules,
    )
    .await;

    let f = fixture().with_edge_rules(block_rule());
    f.route_host(|_, _| {});
    assert_answered_by(
        &f,
        HOST,
        "/",
        CLEAN_IP,
        "edge_rule_blocked",
        "403",
        ResponseSource::EdgeRule,
    )
    .await;

    let mut f = fixture();
    enforcing_login_route(&mut f);
    assert_answered_by(
        &f,
        HOST,
        "/",
        CLEAN_IP,
        "ingress_login_required",
        "403",
        ResponseSource::SignIn,
    )
    .await;

    let f = fixture();
    f.route_host(|project, env| {
        project.shield_mode = "selective".to_string();
        password_walled(env);
    });
    assert_answered_by(
        &f,
        HOST,
        "/",
        SHIELD_BLOCKED_IP,
        "shield_block",
        "403",
        ResponseSource::Shield,
    )
    .await;
    assert_answered_by(
        &f,
        HOST,
        "/",
        CLEAN_IP,
        "password_wall",
        "200",
        ResponseSource::Password,
    )
    .await;

    let f = fixture();
    f.route_host(|_, env| rate_limited(env));
    send(&f.lb, &get("/"), CLEAN_IP).await;
    assert_answered_by(
        &f,
        HOST,
        "/",
        CLEAN_IP,
        "rate_limited",
        "429",
        ResponseSource::RateLimit,
    )
    .await;

    let f = app_domain_fixture();
    let gone = "gone.apps.example.test";
    assert_answered_by(
        &f,
        gone,
        "/",
        CLEAN_IP,
        "unrouted_application_host",
        "404",
        ResponseSource::NoRoute,
    )
    .await;
}

/// A sign-in or password page answers the same in front of a dead
/// application, so a signed probe is told that nothing runs behind it. The
/// visitor meets the same page either way.
#[tokio::test]
async fn a_signed_probe_is_told_when_nothing_runs_behind_the_gate() {
    let unavailable = |configure: fn(&mut environments::Model)| {
        let mut env = environment(ENVIRONMENT, PROJECT);
        configure(&mut env);
        temps_routes::UnavailableRoute {
            project: Arc::new(project(PROJECT)),
            environment: Arc::new(env),
            deployment: Arc::new(deployment(1, PROJECT, ENVIRONMENT)),
            reason: temps_routes::UnavailableReason::NoLiveBackend,
        }
    };

    let f = fixture();
    f.routes
        .insert_unavailable_route_for_test(HOST, unavailable(password_walled));
    assert_answered_by(
        &f,
        HOST,
        "/",
        CLEAN_IP,
        "password_wall",
        "200",
        ResponseSource::NoBackend,
    )
    .await;

    let mut f = fixture();
    let mut env = environment(ENVIRONMENT, PROJECT);
    env.ingress_mode = IngressMode::Enforce;
    enforce_endpoint(&mut f, &env, vec![temps_login()]);
    f.routes.insert_unavailable_route_for_test(
        HOST,
        unavailable(|env| env.ingress_mode = IngressMode::Enforce),
    );
    assert_answered_by(
        &f,
        HOST,
        "/",
        CLEAN_IP,
        "ingress_login_required",
        "403",
        ResponseSource::NoBackend,
    )
    .await;

    // A signed-in address decides before any route is looked up.
    for (live, expected) in [(false, Some(ResponseSource::NoBackend)), (true, None)] {
        let mut f = fixture();
        f.sign_in_gate(HOST);
        f.lb.route_table = Some(f.routes.clone());
        f.routes
            .insert_unavailable_route_for_test(HOST, unavailable(|_| {}));
        if live {
            f.route_host(|_, _| {});
        }
        let raw = get_on(HOST, "/");
        let probe = send(&f.lb, &signed(&f, HOST, &raw), CLEAN_IP).await;
        assert_eq!(source_in(&probe.head), expected, "{}", probe.head);
        assert!(
            probe
                .head
                .to_ascii_lowercase()
                .contains(temps_core::gate::GATE_HEADER),
            "{}",
            probe.head
        );
        let visitor = send(&f.lb, &raw, CLEAN_IP).await;
        assert_eq!(source_in(&visitor.head), None, "{}", visitor.head);
    }
}

/// A response of the upstream the proxy really selects for `host`, as a
/// signed or an unsigned client receives it.
async fn forwarded_response(
    f: &Fixture,
    host: &str,
    path: &str,
    sign: bool,
    mut response: pingora_http::ResponseHeader,
) -> pingora_http::ResponseHeader {
    let raw = get_on(host, path);
    let raw = if sign { signed(f, host, &raw) } else { raw };
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    client.write_all(raw.as_bytes()).await.unwrap();
    let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
    assert!(session.read_request().await.unwrap());
    let mut ctx = f.lb.new_ctx();
    f.lb.early_request_filter(&mut session, &mut ctx)
        .await
        .unwrap();
    ctx.ip_address = Some(CLEAN_IP.to_string());
    assert!(!f.lb.request_filter(&mut session, &mut ctx).await.unwrap());
    f.lb.upstream_peer(&mut session, &mut ctx).await.unwrap();
    f.lb.upstream_response_filter(&mut session, &mut response, &mut ctx)
        .await
        .unwrap();
    response
}

fn forwarded_source(response: &pingora_http::ResponseHeader) -> Option<ResponseSource> {
    ResponseSource::parse(
        response
            .headers
            .get(temps_core::probe_auth::RESPONSE_SOURCE_HEADER)?
            .to_str()
            .unwrap(),
    )
}

/// The application's own 404 and Temps' console answering the same path on a
/// host with no route differ only in who answered, and the probe is told.
#[tokio::test]
async fn a_signed_probe_tells_the_applications_404_from_the_consoles() {
    let f = fixture();
    f.route_host(|_, _| {});
    for status in [200, 301, 401, 404, 503] {
        let response = pingora_http::ResponseHeader::build(status, None).unwrap();
        let response = forwarded_response(&f, HOST, "/api/health", true, response).await;
        assert_eq!(
            forwarded_source(&response),
            Some(ResponseSource::Application),
            "HTTP {status}"
        );
    }

    let response = pingora_http::ResponseHeader::build(404, None).unwrap();
    let response =
        forwarded_response(&f, "unrouted.example.test", "/api/health", true, response).await;
    assert_eq!(forwarded_source(&response), Some(ResponseSource::NoRoute));
}

/// Temps' own API answers `/api/_temps` on an application's host.
#[tokio::test]
async fn temps_api_on_an_applications_host_is_not_the_application() {
    let f = fixture();
    let mut ctx = f.lb.new_ctx();
    ctx.project = Some(Arc::new(project(PROJECT)));
    ctx.upstream_host = Some("127.0.0.1:3000".into());
    assert_eq!(f.lb.upstream_source(&ctx), ResponseSource::Platform);
    ctx.upstream_host = Some("127.0.0.1:9".into());
    assert_eq!(f.lb.upstream_source(&ctx), ResponseSource::Application);
    // Nothing was selected: never the application.
    ctx.upstream_host = None;
    assert_eq!(f.lb.upstream_source(&ctx), ResponseSource::Platform);
}

/// Whatever the application sends, the header says what the proxy knows, and
/// a visitor never sees it.
#[tokio::test]
async fn an_application_cannot_name_the_source_of_its_response() {
    let f = fixture();
    f.route_host(|_, _| {});
    for forged in ["application", "access-rules", "no-route"] {
        for (sign, expected) in [(true, Some(ResponseSource::Application)), (false, None)] {
            let mut response = pingora_http::ResponseHeader::build(403, None).unwrap();
            response
                .insert_header(temps_core::probe_auth::RESPONSE_SOURCE_HEADER, forged)
                .unwrap();
            let response = forwarded_response(&f, HOST, "/", sign, response).await;
            assert_eq!(
                forwarded_source(&response),
                expected,
                "{forged} signed={sign}"
            );
        }
    }
}

/// What the proxy does to one response header for a client that accepts gzip,
/// in Pingora's order: `adjust_upstream_modules`, then the compression ctx.
async fn compress_for_gzip_client(content_length: &str) -> pingora_http::ResponseHeader {
    compress_for_client("gzip", content_length).await
}

/// The same for a client that sends `accept_encoding`.
async fn compress_for_client(
    accept_encoding: &str,
    content_length: &str,
) -> pingora_http::ResponseHeader {
    compress_for_fields(&[accept_encoding], content_length).await
}

/// The same for a client that sends one `Accept-Encoding` field per entry,
/// through `response_filter`, which writes what the client receives.
async fn compress_for_fields(
    accept_encoding: &[&str],
    content_length: &str,
) -> pingora_http::ResponseHeader {
    let fixture = fixture();
    let (mut client, server) = tokio::io::duplex(4096);
    let fields: String = accept_encoding
        .iter()
        .map(|value| format!("Accept-Encoding: {value}\r\n"))
        .collect();
    client
        .write_all(format!("GET / HTTP/1.1\r\nHost: {HOST}\r\n{fields}\r\n").as_bytes())
        .await
        .unwrap();
    let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
    assert!(session.read_request().await.unwrap());
    let request = session.req_header().clone();
    session.upstream_compression.adjust_level(6);
    session.upstream_compression.request_filter(&request);
    let mut ctx = fixture.lb.new_ctx();

    let mut response = pingora_http::ResponseHeader::build(200, None).unwrap();
    response
        .insert_header("Content-Type", "application/json")
        .unwrap();
    response
        .insert_header("Content-Length", content_length)
        .unwrap();
    fixture
        .lb
        .adjust_upstream_modules(&mut session, &response, false, &mut ctx)
        .await
        .unwrap();
    session
        .upstream_compression
        .response_header_filter(&mut response, false);
    fixture
        .lb
        .response_filter(&mut session, &mut response, &mut ctx)
        .await
        .unwrap();
    response
}

#[tokio::test]
async fn a_small_response_reaches_the_client_uncompressed() {
    let response = compress_for_gzip_client("512").await;
    assert!(response.headers.get("content-encoding").is_none());
    assert_eq!(response.headers.get("content-length").unwrap(), "512");
}

#[tokio::test]
async fn a_response_of_1_kb_or_more_is_still_compressed() {
    let response = compress_for_gzip_client("2338").await;
    assert_eq!(response.headers.get("content-encoding").unwrap(), "gzip");
}

#[tokio::test]
async fn a_small_response_is_compressed_for_a_client_that_refuses_identity() {
    let response = compress_for_client("gzip, identity;q=0", "300").await;
    assert_eq!(response.headers.get("content-encoding").unwrap(), "gzip");
}

/// A client may split `Accept-Encoding` over several fields; a refusal in the
/// second one counts as much as in the first.
#[tokio::test]
async fn identity_refused_in_a_second_accept_encoding_field_still_compresses() {
    let response = compress_for_fields(&["gzip", "identity;q=0"], "300").await;
    assert_eq!(response.headers.get("content-encoding").unwrap(), "gzip");
}

/// The uncompressed small body depends on `Accept-Encoding` (a client that
/// refuses identity gets it compressed), so a shared cache must key on it.
#[tokio::test]
async fn a_small_uncompressed_response_varies_on_accept_encoding() {
    let response = compress_for_gzip_client("512").await;
    assert!(response.headers.get("content-encoding").is_none());
    let vary: Vec<_> = response.headers.get_all("vary").iter().collect();
    assert_eq!(vary, ["Accept-Encoding"]);

    // A compressed response carries Pingora's own Vary, once.
    let response = compress_for_gzip_client("2338").await;
    let vary: Vec<_> = response.headers.get_all("vary").iter().collect();
    assert_eq!(vary.len(), 1, "{vary:?}");
}

#[tokio::test]
async fn a_browser_gets_zstd_although_it_lists_gzip_first() {
    let response = compress_for_client("gzip, deflate, br, zstd", "4096").await;
    assert_eq!(response.headers.get("content-encoding").unwrap(), "zstd");
}

/// Records the level of every event emitted while it is the current
/// subscriber, so a test can see what a call would have logged.
#[derive(Default)]
struct LevelRecorder {
    levels: std::sync::Mutex<Vec<tracing::Level>>,
    next_span: std::sync::atomic::AtomicU64,
}

impl tracing::Subscriber for LevelRecorder {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(self.next_span.fetch_add(1, Ordering::Relaxed) + 1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        self.levels
            .lock()
            .expect("level recorder lock")
            .push(*event.metadata().level());
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The per-request access line is DEBUG: at INFO every proxy thread wrote it
/// to stdout under the stdout lock, which serialised the data plane. It still
/// exists for an operator who turns on debug logging.
#[tokio::test]
async fn the_per_request_access_line_is_logged_at_debug_not_info() {
    let fixture = fixture();
    let mut ctx = fixture.lb.new_ctx();
    ctx.method = "GET".to_string();
    ctx.host = "app.example.test".to_string();
    ctx.path = "/".to_string();
    ctx.ip_address = Some("192.0.2.10".to_string());
    let mut response = pingora_http::ResponseHeader::build(200, None).unwrap();

    let recorder = Arc::new(LevelRecorder::default());
    tracing::subscriber::with_default(recorder.clone(), || {
        fixture.lb.add_response_timing(&mut response, &ctx).unwrap();
    });

    let levels = recorder.levels.lock().unwrap().clone();
    assert!(
        levels.iter().all(|level| *level > tracing::Level::INFO),
        "a proxied response must log nothing at INFO or above, got {levels:?}"
    );
    assert!(levels.contains(&tracing::Level::DEBUG), "got {levels:?}");
}

/// A connect to a container's verified Docker network address fails: the
/// retry goes to the same replica's published port, keeping its in-flight
/// slot, instead of selecting a backend again (which could hand it another
/// replica's direct address).
#[tokio::test]
async fn a_failed_direct_connect_retries_the_same_replicas_published_port() {
    use temps_routes::direct_dial::{DirectBackend, DirectDial, DirectDialUsed};

    let fixture = fixture();
    let (mut client, server) = tokio::io::duplex(4096);
    client
        .write_all(format!("GET / HTTP/1.1\r\nHost: {HOST}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
    assert!(session.read_request().await.unwrap());
    let mut ctx = fixture.lb.new_ctx();

    let slot = Arc::new(DirectDial::default());
    slot.set("172.17.0.2:3000".parse().unwrap());
    let backend = DirectBackend {
        slot: slot.clone(),
        published: "127.0.0.1:32768".parse().unwrap(),
    };
    ctx.direct_dial = DirectDialUsed::pick(&backend, &[]);
    // The first attempt selected this replica's container.
    ctx.deployment = Some(Arc::new(deployment(1, PROJECT, ENVIRONMENT)));
    ctx.container_id = Some("abc123def456".to_string());
    ctx.container_name = Some("app-1".to_string());
    let state = Arc::new(temps_routes::replica_policy::ReplicaState::default());
    ctx.replica_in_flight = Some(temps_routes::replica_policy::InFlightGuard::acquire(
        state.clone(),
    ));

    let peer =
        pingora_core::upstreams::peer::HttpPeer::new("172.17.0.2:3000", false, String::new());
    let error = pingora_core::Error::new(pingora_core::ErrorType::ConnectRefused);
    let error = fixture
        .lb
        .fail_to_connect(&mut session, &peer, &mut ctx, error);
    assert!(error.retry(), "a failed direct connect is retried");
    assert_eq!(slot.get(), None, "the direct address is forgotten");
    assert_eq!(
        state.in_flight.load(Ordering::Relaxed),
        1,
        "the retry keeps the replica's in-flight slot"
    );

    let retry = fixture
        .lb
        .upstream_peer(&mut session, &mut ctx)
        .await
        .unwrap();
    assert_eq!(
        pingora_core::upstreams::peer::Peer::address(retry.as_ref()).to_string(),
        "127.0.0.1:32768"
    );
    assert!(ctx.direct_dial.is_none());
    assert!(ctx.direct_fallback.is_none());
    assert_eq!(state.in_flight.load(Ordering::Relaxed), 1);
    // The retry is logged against the same container, not the deployment.
    assert_eq!(ctx.container_id.as_deref(), Some("abc123def456"));
    assert_eq!(ctx.container_name.as_deref(), Some("app-1"));
}

/// An established connection to a container's Docker network address stops
/// answering (the address went away, not the host): the replica stays in
/// rotation and the request retries once on its published port, instead of
/// the replica being ejected and the retry going to another one.
#[tokio::test]
async fn a_dead_direct_address_keeps_the_replica_and_retries_its_published_port() {
    use temps_routes::direct_dial::{DirectBackend, DirectDial, DirectDialUsed};

    let fixture = fixture();
    let (mut client, server) = tokio::io::duplex(4096);
    client
        .write_all(format!("GET / HTTP/1.1\r\nHost: {HOST}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
    assert!(session.read_request().await.unwrap());
    let mut ctx = fixture.lb.new_ctx();

    let slot = Arc::new(DirectDial::default());
    slot.set("172.17.0.2:3000".parse().unwrap());
    let backend = DirectBackend {
        slot: slot.clone(),
        published: "127.0.0.1:32768".parse().unwrap(),
    };
    ctx.direct_dial = DirectDialUsed::pick(&backend, &[]);
    let state = Arc::new(temps_routes::replica_policy::ReplicaState::default());
    ctx.replica_in_flight = Some(temps_routes::replica_policy::InFlightGuard::acquire(
        state.clone(),
    ));

    let peer =
        pingora_core::upstreams::peer::HttpPeer::new("172.17.0.2:3000", false, String::new());
    let error = pingora_core::Error::because(
        pingora_core::ErrorType::ReadError,
        "upstream",
        std::io::Error::from(std::io::ErrorKind::TimedOut),
    )
    .into_up();
    let error = fixture
        .lb
        .error_while_proxy(&peer, &mut session, error, &mut ctx, false);
    assert!(error.retry(), "an idempotent request is replayed");
    assert!(!state.out_of_rotation(), "the replica stays in rotation");
    assert_eq!(slot.get(), None, "the direct address is forgotten");
    assert_eq!(state.in_flight.load(Ordering::Relaxed), 1);

    let retry = fixture
        .lb
        .upstream_peer(&mut session, &mut ctx)
        .await
        .unwrap();
    assert_eq!(
        pingora_core::upstreams::peer::Peer::address(retry.as_ref()).to_string(),
        "127.0.0.1:32768"
    );

    // The published port failing the same way is the replica's host: that
    // one is counted against it.
    let peer =
        pingora_core::upstreams::peer::HttpPeer::new("127.0.0.1:32768", false, String::new());
    let error = pingora_core::Error::because(
        pingora_core::ErrorType::ReadError,
        "upstream",
        std::io::Error::from(std::io::ErrorKind::TimedOut),
    )
    .into_up();
    let error = fixture
        .lb
        .error_while_proxy(&peer, &mut session, error, &mut ctx, false);
    assert!(!error.retry(), "a request is replayed once");
    assert!(state.out_of_rotation());
}
