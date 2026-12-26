// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the audit log says about commands and terminals in containers.
//!
//! The rows come from a mock database and the runtime is a fake Docker
//! daemon or worker on a local port, so these tests need neither.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use sea_orm::{DatabaseBackend, MockDatabase, Value as DbValue};
use serde_json::{json, Value};
use temps_auth::{AuthContext, Permission, Role};
use temps_core::RequestMetadata;
use temps_entities::{deployment_containers, deployments, environments, nodes};
use temps_host_policy::{ComposePins, HostCapability, HostPolicy, LocalHostPolicy};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

use crate::handlers::deployments::tests::create_test_app_state_on;

const PROJECT: i32 = 5;
const ENVIRONMENT: i32 = 9;
const DEPLOYMENT: i32 = 41;
const NODE: i32 = 3;
const CONTAINER_ID: &str = "replica-1";
/// Stands for a secret on a command line, and one a command prints.
const ARGUMENT: &str = "--password=argument-example";
const OUTPUT: &str = "printed-example";

/// The request metadata the server's own middleware would have attached.
pub(super) fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "198.51.100.20".to_string(),
        user_agent: "container-audit-test".to_string(),
        headers: axum::http::HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://cp.example.test".to_string(),
        scheme: "https".to_string(),
        host: "cp.example.test".to_string(),
        is_secure: true,
    }
}

/// Keeps every record, or fails to.
#[derive(Default)]
struct RecordingAudit {
    entries: Mutex<Vec<(String, String)>>,
    fails: bool,
}

#[async_trait::async_trait]
impl temps_core::AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.entries
            .lock()
            .unwrap()
            .push((operation.operation_type(), operation.serialize()?));
        if self.fails {
            return Err(temps_core::AuditError::write(
                operation.operation_type(),
                "the audit log is unavailable",
            ));
        }
        Ok(())
    }
}

/// Lets a user into no project.
struct NoProjects;

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for NoProjects {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(false)
    }
}

fn user() -> temps_entities::users::Model {
    serde_json::from_value(json!({
        "id": 12, "name": "Example User", "email": "user@example.test",
        "email_verified": true, "must_change_password": false, "mfa_enabled": false,
        "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now(),
    }))
    .expect("a user row")
}

/// What is read while the application state is built: every row answers both
/// for the settings and for the check whether this installation is stateless.
fn configuration() -> sea_orm::DatabaseConnection {
    let now = chrono::Utc::now();
    let row = std::collections::BTreeMap::from([
        ("id", DbValue::from(1)),
        ("data", DbValue::from(json!({}))),
        ("created_at", DbValue::from(now)),
        ("updated_at", DbValue::from(now)),
        ("present", DbValue::from(false)),
    ]);
    MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![row]; 20])
        .into_connection()
}

/// An API key with id 7 that may use containers.
fn api_key() -> AuthContext {
    AuthContext::new_api_key(
        user(),
        None,
        Some(vec![Permission::ContainersExec]),
        "test-key".to_string(),
        7,
    )
}

/// One environment with one container, and what stands in for its runtime.
struct Setup {
    exec_enabled: bool,
    /// Whether the container is there to be found.
    container_exists: bool,
    /// The worker the container runs on; `None` is this server's Docker.
    worker: Option<SocketAddr>,
    docker: SocketAddr,
    host_policy: LocalHostPolicy,
    access_denied: bool,
    audit_fails: bool,
    auth: AuthContext,
}

impl Setup {
    fn new(docker: SocketAddr) -> Self {
        Self {
            exec_enabled: true,
            container_exists: true,
            worker: None,
            docker,
            host_policy: LocalHostPolicy::unrestricted(),
            access_denied: false,
            audit_fails: false,
            auth: api_key(),
        }
    }

    /// The rows the handlers read, in the order they read them.
    fn database(&self) -> sea_orm::DatabaseConnection {
        let now = chrono::Utc::now();
        let environment: environments::Model = serde_json::from_value(json!({
            "id": ENVIRONMENT, "project_id": PROJECT, "name": "production",
            "slug": "production", "subdomain": "shop-production", "host": "shop.example.test",
            "upstreams": [], "created_at": now, "updated_at": now,
            "is_preview": false, "protected": false, "sleeping": false,
        }))
        .expect("an environment row");
        let environment = environments::Model {
            deployment_config: Some(temps_entities::deployment_config::DeploymentConfig {
                container_exec_enabled: self.exec_enabled,
                ..Default::default()
            }),
            ..environment
        };
        let mock = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[environment.clone()]]);
        if !self.container_exists {
            // By the id as given, then by its start.
            return mock
                .append_query_results([
                    Vec::<deployment_containers::Model>::new(),
                    Vec::<deployment_containers::Model>::new(),
                ])
                .into_connection();
        }
        let container: deployment_containers::Model = serde_json::from_value(json!({
            "id": 1, "deployment_id": DEPLOYMENT, "container_id": CONTAINER_ID,
            "container_name": "shop-1", "health_state": "healthy", "status": "running",
            "created_at": now, "deployed_at": now,
            "node_id": self.worker.map(|_| NODE),
        }))
        .expect("a container row");
        let deployment: deployments::Model = serde_json::from_value(json!({
            "id": DEPLOYMENT, "project_id": PROJECT, "environment_id": ENVIRONMENT,
            "slug": "shop-41", "state": "ready", "created_at": now, "updated_at": now,
            "docker_socket_mounted": false,
        }))
        .expect("a deployment row");
        let one = |column: &'static str, value: DbValue| {
            std::collections::BTreeMap::from([(column, value)])
        };
        let mock = mock
            .append_query_results([[container]])
            .append_query_results([[deployment]])
            .append_query_results([[one("slug", "shop".into())]])
            .append_query_results([[one("docker_socket_mounted", false.into())]])
            .append_query_results([[crate::test_utils::project_row(PROJECT, "shop")]])
            .append_query_results([[environment]]);
        let Some(worker) = self.worker else {
            return mock.into_connection();
        };
        // The key the test application state decrypts agent tokens with.
        let token = temps_core::EncryptionService::new(&"0".repeat(64))
            .expect("encryption service")
            .encrypt(b"agent-token")
            .expect("encrypt");
        let node: nodes::Model = serde_json::from_value(json!({
            "id": NODE, "name": "worker-row", "token_hash": "unused",
            "token_encrypted": token, "address": format!("http://{worker}"),
            "private_address": "127.0.0.1", "role": "worker", "status": "active",
            "labels": {}, "capacity": {}, "dns_resolver_consecutive_failures": 0,
            "public_ingress_enabled": false, "public_ingress_unsupported_reasons": [],
            "created_at": now, "updated_at": now,
        }))
        .expect("a node row");
        mock.append_query_results([[node]]).into_connection()
    }

    async fn serve(self) -> Server {
        let docker = bollard::Docker::connect_with_http(
            &format!("http://{}", self.docker),
            10,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a Docker client");
        let state = create_test_app_state_on(
            Arc::new(self.database()),
            Arc::new(configuration()),
            std::env::temp_dir().join(format!("container-audit-{}", uuid::Uuid::new_v4())),
            self.host_policy,
            Arc::new(docker),
        )
        .await;
        let audit = Arc::new(RecordingAudit {
            fails: self.audit_fails,
            ..Default::default()
        });
        let mut state = Arc::into_inner(state).expect("nothing else holds the state yet");
        state.audit_service = audit.clone();
        if self.access_denied {
            state.project_access_checker = Some(Arc::new(NoProjects));
        }
        let auth = self.auth;
        let app = super::routes()
            .layer(axum::middleware::from_fn(
                move |mut request: axum::extract::Request, next: axum::middleware::Next| {
                    let auth = auth.clone();
                    async move {
                        request.extensions_mut().insert(auth);
                        request.extensions_mut().insert(metadata());
                        next.run(request).await
                    }
                },
            ))
            .with_state(Arc::new(state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Server { address, audit }
    }
}

struct Server {
    address: SocketAddr,
    audit: Arc<RecordingAudit>,
}

impl Server {
    fn url(&self, scheme: &str, container: &str, action: &str) -> String {
        format!(
            "{scheme}://{}/projects/{PROJECT}/environments/{ENVIRONMENT}/containers/{container}/{action}",
            self.address
        )
    }

    fn command(&self, container: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .post(self.url("http", container, "exec"))
            .json(&json!({ "command": ["migrate", ARGUMENT] }))
    }

    async fn run_command(&self) -> (u16, Value) {
        let response = self
            .command(CONTAINER_ID)
            .send()
            .await
            .expect("exec request");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or_default())
    }

    /// The status a WebSocket client is answered with.
    async fn open_terminal(&self) -> u16 {
        let url = self.url("ws", CONTAINER_ID, "terminal");
        match tokio_tungstenite::connect_async(url).await {
            Ok((_, response)) => response.status().as_u16(),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                response.status().as_u16()
            }
            Err(error) => panic!("the server did not answer: {error}"),
        }
    }

    /// The records written so far. None may hold the command or its output.
    fn records(&self) -> Vec<(String, Value)> {
        let entries = self.audit.entries.lock().unwrap();
        for (_, data) in entries.iter() {
            for hidden in ["migrate", ARGUMENT, OUTPUT] {
                assert!(!data.contains(hidden), "{hidden} is in the record: {data}");
            }
        }
        entries
            .iter()
            .map(|(kind, data)| (kind.clone(), serde_json::from_str(data).expect("JSON")))
            .collect()
    }

    /// The one record there must be.
    fn record(&self) -> (String, Value) {
        let mut records = self.records();
        assert_eq!(records.len(), 1, "{records:?}");
        records.remove(0)
    }
}

/// How the fake Docker daemon treats a command.
#[derive(Clone)]
enum Daemon {
    /// Runs it: it prints [`OUTPUT`] and exits with 3. Creating the exec
    /// waits for a permit.
    Runs(Arc<Semaphore>),
    /// Cannot create it, with an answer that quotes the command.
    QuotesTheCommand,
    /// Creates it and cannot start it.
    CannotStart,
}

impl Daemon {
    fn runs() -> Self {
        Self::Runs(Arc::new(Semaphore::new(1)))
    }

    /// Serve one request per connection. Returns the address.
    async fn start(self) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let daemon = self.clone();
                tokio::spawn(async move {
                    let request = read_request(&mut socket).await;
                    let answer = daemon.answer(&request).await;
                    let _ = socket.write_all(&answer).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        address
    }

    async fn answer(&self, request: &str) -> Vec<u8> {
        let line = request.lines().next().unwrap_or_default();
        let permits = match self {
            Self::QuotesTheCommand => {
                return http_answer(
                    "400 Bad Request",
                    json!({ "message": format!("exec: \"migrate {ARGUMENT}\": not found") }),
                );
            }
            Self::CannotStart if line.contains("/start") => {
                return http_answer("400 Bad Request", json!({ "message": "no shell" }));
            }
            Self::CannotStart => return http_answer("201 Created", json!({ "Id": "exec-1" })),
            Self::Runs(permits) => permits,
        };
        if line.contains("/start") {
            // One stdout frame of Docker's multiplexed stream.
            let mut answer =
                b"HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n".to_vec();
            answer.extend([1, 0, 0, 0]);
            answer.extend((OUTPUT.len() as u32).to_be_bytes());
            answer.extend(OUTPUT.as_bytes());
            answer
        } else if line.starts_with("POST") {
            let _permit = permits.acquire().await;
            http_answer("201 Created", json!({ "Id": "exec-1" }))
        } else {
            http_answer("200 OK", json!({ "ID": "exec-1", "ExitCode": 3 }))
        }
    }
}

fn http_answer(status: &str, body: Value) -> Vec<u8> {
    let body = body.to_string();
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Read one request, head and body.
async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut request = Vec::new();
    loop {
        let mut chunk = [0u8; 4096];
        let read = socket.read(&mut chunk).await.unwrap_or(0);
        request.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&request).into_owned();
        let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
            let length = head
                .to_ascii_lowercase()
                .lines()
                .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
                .unwrap_or(0);
            body.len() >= length
        });
        if read == 0 || complete {
            return text;
        }
    }
}

/// A worker whose agent answers every request with `status_line`.
async fn worker_answering(status_line: &'static str) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            read_request(&mut socket).await;
            let _ = socket.write_all(&http_answer(status_line, json!({}))).await;
        }
    });
    address
}

fn denying_exec() -> LocalHostPolicy {
    LocalHostPolicy::control_plane(Arc::new(HostPolicy::from_denials(
        [HostCapability::ContainerExec],
        ComposePins::default(),
    )))
}

#[tokio::test]
async fn a_command_that_ran_is_recorded_without_the_command_or_its_output() {
    let server = Setup::new(Daemon::runs().start().await).serve().await;

    let (status, body) = server.run_command().await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["stdout"], OUTPUT, "the caller still gets the output");
    let (kind, record) = server.record();
    assert_eq!(kind, "CONTAINER_COMMAND");
    assert_eq!(
        record,
        json!({
            "context": {
                "user_id": 12,
                "ip_address": "198.51.100.20",
                "user_agent": "container-audit-test",
            },
            "auth_source": "api_key",
            "credential_id": 7,
            "project_id": PROJECT,
            "environment_id": ENVIRONMENT,
            "container_id": CONTAINER_ID,
            "deployment_id": DEPLOYMENT,
            "node_id": null,
            "outcome": "allowed",
            "reached_container": true,
            "reason": null,
            "exit_code": 3,
        })
    );
}

#[tokio::test]
async fn an_opened_terminal_is_recorded() {
    let mut setup = Setup::new(Daemon::runs().start().await);
    setup.auth = AuthContext::new_session(user(), Role::Admin);
    let server = setup.serve().await;

    let url = server.url("ws", CONTAINER_ID, "terminal");
    let (mut terminal, response) = tokio_tungstenite::connect_async(url)
        .await
        .expect("the terminal opens");
    assert_eq!(response.status().as_u16(), 101);
    let shown = tokio::time::timeout(Duration::from_secs(10), terminal.next())
        .await
        .expect("output arrives")
        .expect("the terminal is open")
        .expect("a message");
    assert_eq!(shown.into_data(), OUTPUT.as_bytes());

    let (kind, record) = server.record();
    assert_eq!(kind, "CONTAINER_TERMINAL");
    assert_eq!(record["outcome"], "allowed", "{record}");
    assert_eq!(record["auth_source"], "session", "{record}");
    assert_eq!(record["credential_id"], Value::Null, "{record}");
    assert_eq!(record["container_id"], CONTAINER_ID, "{record}");
    assert_eq!(record["context"]["user_id"], 12, "{record}");
}

/// Every check that turns a request away leaves a record that says so, for a
/// command and for a terminal.
#[tokio::test]
async fn a_refused_request_is_recorded_as_refused() {
    type Change = fn(&mut Setup);
    let cases: [(Change, u16, &str, bool); 4] = [
        (
            |setup| setup.exec_enabled = false,
            400,
            "Container Exec Disabled",
            true,
        ),
        (
            |setup| setup.host_policy = denying_exec(),
            403,
            "Denied by host policy",
            false,
        ),
        (|setup| setup.access_denied = true, 403, "", false),
        (
            |setup| setup.container_exists = false,
            404,
            "Container Not Found",
            false,
        ),
    ];
    for (change, expected, reason, container_found) in cases {
        for terminal in [false, true] {
            let mut setup = Setup::new(Daemon::runs().start().await);
            change(&mut setup);
            let server = setup.serve().await;

            let status = if terminal {
                server.open_terminal().await
            } else {
                server.run_command().await.0
            };

            assert_eq!(status, expected, "{reason}");
            let (kind, record) = server.record();
            assert_eq!(kind == "CONTAINER_TERMINAL", terminal, "{kind}");
            assert_eq!(record["outcome"], "refused", "{record}");
            assert_eq!(record["reached_container"], false, "{record}");
            assert_eq!(record["container_id"], CONTAINER_ID, "{record}");
            assert_eq!(record["project_id"], PROJECT, "{record}");
            assert_eq!(record["environment_id"], ENVIRONMENT, "{record}");
            assert_eq!(record["credential_id"], 7, "{record}");
            assert_eq!(
                record["deployment_id"].is_number(),
                container_found,
                "{record}"
            );
            assert_eq!(record["exit_code"], Value::Null, "{record}");
            let told = record["reason"].as_str().expect("a reason");
            assert!(!told.is_empty() && told.contains(reason), "{record}");
        }
    }
}

/// A worker's own host policy can refuse what this server allowed. That is a
/// refusal; a worker that fails is not.
#[tokio::test]
async fn a_workers_answer_is_recorded_with_the_worker() {
    for (status_line, expected, outcome) in [
        ("403 Forbidden", 403, "refused"),
        ("404 Not Found", 502, "failed"),
    ] {
        let mut setup = Setup::new(Daemon::runs().start().await);
        setup.worker = Some(worker_answering(status_line).await);
        let server = setup.serve().await;

        assert_eq!(server.open_terminal().await, expected);

        let (_, record) = server.record();
        assert_eq!(record["node_id"], NODE, "{record}");
        assert_eq!(record["outcome"], outcome, "{record}");
        assert_eq!(record["reached_container"], true, "{record}");
    }
}

/// The runtime's error can quote the command, so the record holds the title
/// of the answer and not its detail.
#[tokio::test]
async fn a_failed_command_is_recorded_without_the_runtimes_message() {
    let server = Setup::new(Daemon::QuotesTheCommand.start().await)
        .serve()
        .await;

    let (status, body) = server.run_command().await;

    assert_eq!(status, 500, "{body}");
    assert!(body.to_string().contains(ARGUMENT), "{body}");
    let (_, record) = server.record();
    assert_eq!(record["outcome"], "failed", "{record}");
    assert_eq!(record["reached_container"], true, "{record}");
    assert_eq!(record["reason"], "Container Operation Failed", "{record}");
}

/// A terminal is opened once its shell runs: one that cannot be created or
/// started is an HTTP answer, and a failed record.
#[tokio::test]
async fn a_terminal_without_a_shell_is_an_error_and_recorded_as_failed() {
    for daemon in [Daemon::QuotesTheCommand, Daemon::CannotStart] {
        let server = Setup::new(daemon.start().await).serve().await;

        assert_eq!(server.open_terminal().await, 500);

        let (kind, record) = server.record();
        assert_eq!(kind, "CONTAINER_TERMINAL");
        assert_eq!(record["outcome"], "failed", "{record}");
        assert_eq!(record["reached_container"], true, "{record}");
        assert_eq!(record["reason"], "Container Operation Failed", "{record}");
    }
}

/// What is refused before the container is looked up is recorded as well.
#[tokio::test]
async fn an_empty_command_and_a_foreign_origin_are_recorded_as_refused() {
    let server = Setup::new(Daemon::runs().start().await).serve().await;
    let response = reqwest::Client::new()
        .post(server.url("http", CONTAINER_ID, "exec"))
        .json(&json!({ "command": [] }))
        .send()
        .await
        .expect("answer");
    assert_eq!(response.status().as_u16(), 400);
    let (kind, record) = server.record();
    assert_eq!(kind, "CONTAINER_COMMAND");
    assert_eq!(record["outcome"], "refused", "{record}");
    assert_eq!(record["reason"], "Invalid Command", "{record}");

    let server = Setup::new(Daemon::runs().start().await).serve().await;
    let mut request =
        tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(server.url(
            "ws",
            CONTAINER_ID,
            "terminal",
        ))
        .expect("request");
    request.headers_mut().insert(
        "origin",
        "https://other.example.test".parse().expect("origin"),
    );
    let Err(tokio_tungstenite::tungstenite::Error::Http(response)) =
        tokio_tungstenite::connect_async(request).await
    else {
        panic!("a terminal for another origin must be refused");
    };
    assert_eq!(response.status().as_u16(), 403);
    let (kind, record) = server.record();
    assert_eq!(kind, "CONTAINER_TERMINAL");
    assert_eq!(record["outcome"], "refused", "{record}");
    assert_eq!(record["reached_container"], false, "{record}");
    assert_eq!(record["container_id"], CONTAINER_ID, "{record}");
}

#[tokio::test]
async fn a_record_that_cannot_be_written_changes_nothing_for_the_caller() {
    let mut setup = Setup::new(Daemon::runs().start().await);
    setup.audit_fails = true;
    let server = setup.serve().await;

    let (status, body) = server.run_command().await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["exit_code"], 3, "{body}");
    // It was tried, once.
    server.record();

    let mut setup = Setup::new(Daemon::runs().start().await);
    setup.audit_fails = true;
    let server = setup.serve().await;
    assert_eq!(server.open_terminal().await, 101);
    server.record();
}

/// A client that leaves while its command runs does not leave the command
/// without a record.
#[tokio::test]
async fn a_command_is_recorded_even_when_the_client_leaves_first() {
    let release = Arc::new(Semaphore::new(0));
    let server = Setup::new(Daemon::Runs(release.clone()).start().await)
        .serve()
        .await;

    let request = server
        .command(CONTAINER_ID)
        .timeout(Duration::from_millis(500))
        .send()
        .await;
    assert!(request.is_err(), "the command is still held");
    assert!(server.records().is_empty());
    release.add_permits(1);

    for _ in 0..500 {
        if !server.records().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (_, record) = server.record();
    assert_eq!(record["outcome"], "allowed", "{record}");
    assert_eq!(record["exit_code"], 3, "{record}");
}

/// What a caller sends as the container id is kept short, and need not be
/// ASCII to be refused and recorded like any other.
#[tokio::test]
async fn an_unknown_container_id_is_recorded_cut_to_length() {
    let mut setup = Setup::new(Daemon::runs().start().await);
    setup.container_exists = false;
    let server = setup.serve().await;

    // One byte, then two each: byte 12 is inside a character.
    let requested = format!("x{}", "é".repeat(300));
    let response = server.command(&requested).send().await.expect("answer");

    assert_eq!(response.status().as_u16(), 404);
    let (_, record) = server.record();
    assert_eq!(record["outcome"], "refused", "{record}");
    assert_eq!(
        record["container_id"],
        format!("x{}", "é".repeat(63)),
        "{record}"
    );
}
