// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The terminal route against a worker, through the public router.
//!
//! ADR-135: the control plane reaches the worker before it accepts the
//! caller's WebSocket, so whatever the worker answers is still an HTTP
//! answer: a refusal by its host policy is the typed `403`, a worker that
//! cannot open the terminal a gateway error, and only an accepted terminal a
//! `101`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use sea_orm::{ActiveModelTrait, Set};
use temps_entities::{deployment_containers, deployments, environments, nodes, projects};
use temps_host_policy::LocalHostPolicy;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

use crate::handlers::deployments::tests::{
    create_test_app_state_with_host_policy, create_test_auth_context,
};

pub(super) const CONTAINER_ID: &str = "replica-1";
const WORKER_DENIES_EXEC: &str = r#"{"capability":"container_exec","node":"worker-1"}"#;

/// A caller's place in the project, as the team checker answers it.
struct Membership {
    member: Arc<std::sync::atomic::AtomicBool>,
    role: ProjectRole,
    remembered: RememberedRole,
}

/// The role this server still answers from its cache, when another server
/// changed what is stored since.
pub(super) type RememberedRole = Arc<std::sync::Mutex<Option<temps_entities::TeamRole>>>;

/// What a member may do. `None` is a project nobody shared with a team: no role
/// narrows what they do. `Some(Err(()))` is a lookup that fails.
pub(super) type ProjectRole = Arc<std::sync::Mutex<Option<Result<temps_entities::TeamRole, ()>>>>;

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for Membership {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let remembered = self.remembered.lock().expect("remembered").is_some();
        Ok(remembered || self.member.load(std::sync::atomic::Ordering::SeqCst))
    }

    async fn effective_project_permissions(
        &self,
        user_id: i32,
        project_id: i32,
    ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
        let remembered = *self.remembered.lock().expect("remembered");
        match remembered {
            Some(role) => Ok(Some(permissions_of(role))),
            None => self.current_project_permissions(user_id, project_id).await,
        }
    }

    async fn current_project_permissions(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
        // Outside the project they have a role without permissions, not none.
        if !self.member.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(Some(Vec::new()));
        }
        match *self.role.lock().expect("role") {
            None => Ok(None),
            Some(Err(())) => Err("the role could not be read".into()),
            Some(Ok(role)) => Ok(Some(permissions_of(role))),
        }
    }
}

fn permissions_of(role: temps_entities::TeamRole) -> Vec<String> {
    temps_teams::fixed_role_permissions(role)
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// A control plane with one container placed on a worker whose agent is at
/// `agent`, served on a local port.
pub(super) struct ControlPlane {
    pub(super) state: Arc<crate::handlers::types::AppState>,
    pub(super) project_id: i32,
    pub(super) environment_id: i32,
    address: SocketAddr,
    terminal_path: String,
    exec_path: String,
    /// The worker's row id, which an answer names it by beside its name.
    pub(super) node_id: i32,
    /// Who the server takes the next caller for.
    pub(super) caller: Arc<std::sync::Mutex<temps_auth::AuthContext>>,
    /// Whether everyone but instance admins may enter the project.
    pub(super) member: Arc<std::sync::atomic::AtomicBool>,
    /// The role everyone but instance admins has on the project.
    pub(super) role: ProjectRole,
    pub(super) remembered: RememberedRole,
    _database: temps_test_utils::TestDatabase,
}

impl ControlPlane {
    /// `None` when no test database is available.
    pub(super) async fn start(
        agent: SocketAddr,
        host_policy: LocalHostPolicy,
        exec_enabled: bool,
    ) -> Option<Self> {
        Self::start_registered_at(format!("http://{agent}"), host_policy, exec_enabled).await
    }

    /// [`Self::start`], with the worker registered under `agent_address` as
    /// written.
    async fn start_registered_at(
        agent_address: String,
        host_policy: LocalHostPolicy,
        exec_enabled: bool,
    ) -> Option<Self> {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if !temps_test_utils::external_database_configured()
                    && temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Skipping terminal route test: no container runtime");
                return None;
            }
            // Anything else is a failure: skipping would pass every test here
            // without running it. The error of a configured database can hold
            // its password.
            Err(_) if temps_test_utils::external_database_configured() => {
                panic!("the database in TEMPS_TEST_DATABASE_URL cannot be used")
            }
            Err(error) => panic!("the test database could not be set up: {error}"),
        };
        let db = database.connection_arc();
        let now = chrono::Utc::now();

        let project = projects::ActiveModel {
            name: Set("Terminal Project".to_string()),
            slug: Set("terminal-project".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Dockerfile),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("terminal-production".to_string()),
            host: Set("terminal-production.localhost".to_string()),
            upstreams: Set(Default::default()),
            deployment_config: Set(Some(temps_entities::deployment_config::DeploymentConfig {
                container_exec_enabled: exec_enabled,
                ..Default::default()
            })),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("environment");
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("terminal-deployment".to_string()),
            state: Set("running".to_string()),
            metadata: Set(Some(Default::default())),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("deployment");
        let mut current: environments::ActiveModel = environment.clone().into();
        current.current_deployment_id = Set(Some(deployment.id));
        current.update(&*db).await.expect("current deployment");

        // The key the test application state decrypts agent tokens with.
        let encryption = temps_core::EncryptionService::new(
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .expect("encryption service");
        let node = nodes::ActiveModel {
            name: Set("worker-row".to_string()),
            token_hash: Set("unused".to_string()),
            token_encrypted: Set(Some(encryption.encrypt(b"agent-token").expect("encrypt"))),
            address: Set(agent_address),
            // The key a command is sealed to on its way to an https worker.
            edge_public_key: Set(Some(
                temps_core::worker_ingress::generate_ingress_key()
                    .expect("worker key")
                    .1,
            )),
            private_address: Set("127.0.0.1".to_string()),
            role: Set("worker".to_string()),
            status: Set("active".to_string()),
            labels: Set(serde_json::json!({})),
            capacity: Set(serde_json::json!({})),
            dns_resolver_consecutive_failures: Set(0),
            build_limits: Set(None),
            public_ingress_enabled: Set(false),
            public_ingress_unsupported_reasons: Set(serde_json::json!([])),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("node");
        deployment_containers::ActiveModel {
            deployment_id: Set(deployment.id),
            container_id: Set(CONTAINER_ID.to_string()),
            container_name: Set("terminal-container".to_string()),
            container_port: Set(Some(8080)),
            image_name: Set(Some("example:latest".to_string())),
            status: Set(Some("running".to_string())),
            node_id: Set(Some(node.id)),
            created_at: Set(now),
            deployed_at: Set(now),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("container");

        let mut state = Arc::into_inner(
            create_test_app_state_with_host_policy(
                db,
                std::env::temp_dir().join(format!("terminal-route-{}", uuid::Uuid::new_v4())),
                host_policy,
            )
            .await,
        )
        .expect("nothing else holds the state yet");
        let member = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let role = ProjectRole::default();
        let remembered = RememberedRole::default();
        state.project_access_checker = Some(Arc::new(Membership {
            member: member.clone(),
            role: role.clone(),
            remembered: remembered.clone(),
        }));
        let state = Arc::new(state);
        let caller = Arc::new(std::sync::Mutex::new(create_test_auth_context()));
        let next_caller = caller.clone();
        let app = axum::Router::new()
            .route(
                "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/terminal",
                axum::routing::get(super::container_terminal),
            )
            .route(
                "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/exec",
                axum::routing::post(super::exec_command),
            )
            .layer(axum::middleware::from_fn(
                move |mut request: axum::extract::Request, next: axum::middleware::Next| {
                    let caller = next_caller.lock().expect("caller").clone();
                    async move {
                        request.extensions_mut().insert(caller);
                        request
                            .extensions_mut()
                            .insert(super::audit_tests::metadata());
                        next.run(request).await
                    }
                },
            ))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Some(Self {
            state,
            project_id: project.id,
            environment_id: environment.id,
            address,
            terminal_path: format!(
                "/projects/{}/environments/{}/containers/{CONTAINER_ID}/terminal",
                project.id, environment.id
            ),
            exec_path: format!(
                "/projects/{}/environments/{}/containers/{CONTAINER_ID}/exec",
                project.id, environment.id
            ),
            node_id: node.id,
            caller,
            member,
            role,
            remembered,
            _database: database,
        })
    }

    pub(super) fn set_role(&self, role: Option<Result<temps_entities::TeamRole, ()>>) {
        *self.role.lock().expect("role") = role;
    }

    /// Run a command through the exec route and read the answer.
    async fn exec(&self) -> (u16, serde_json::Value) {
        let response = reqwest::Client::new()
            .post(format!("http://{}{}", self.address, self.exec_path))
            .json(&serde_json::json!({ "command": ["true"] }))
            .send()
            .await
            .expect("exec request");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or_default())
    }

    pub(super) fn terminal_url(&self) -> String {
        format!("ws://{}{}", self.address, self.terminal_path)
    }

    /// Ask for the terminal as a WebSocket client would, and read the whole
    /// answer when it is not an upgrade.
    async fn refused_terminal(&self) -> (u16, serde_json::Value) {
        let mut stream = tokio::net::TcpStream::connect(self.address)
            .await
            .expect("connect");
        stream
            .write_all(self.upgrade_request().as_bytes())
            .await
            .expect("request");
        let mut answer = Vec::new();
        let (head_end, content_length) = loop {
            let mut chunk = [0u8; 4096];
            let read = stream.read(&mut chunk).await.expect("read");
            assert_ne!(read, 0, "the server closed before answering");
            answer.extend_from_slice(&chunk[..read]);
            let Some(end) = answer.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&answer[..end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map(|value| value.trim().parse::<usize>().expect("content-length"))
                .unwrap_or(0);
            break (end + 4, length);
        };
        while answer.len() < head_end + content_length {
            let mut chunk = [0u8; 4096];
            let read = stream.read(&mut chunk).await.expect("read body");
            assert_ne!(read, 0, "the server closed inside the body");
            answer.extend_from_slice(&chunk[..read]);
        }
        let status = String::from_utf8_lossy(&answer[..head_end])
            .split_whitespace()
            .nth(1)
            .and_then(|status| status.parse().ok())
            .expect("status line");
        let body = serde_json::from_slice(&answer[head_end..head_end + content_length])
            .unwrap_or(serde_json::Value::Null);
        (status, body)
    }

    fn upgrade_request(&self) -> String {
        format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            self.terminal_path, self.address
        )
    }
}

/// A worker's agent that answers every terminal handshake with `status_line`
/// and, when given, the host policy denial header. Returns its address and
/// how many connections it has taken.
async fn refusing_worker(
    status_line: &'static str,
    denial: Option<&'static str>,
) -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let taken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = taken.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let header = denial
                .map(|denial| {
                    format!(
                        "{}: {denial}\r\n",
                        temps_host_policy::HOST_POLICY_DENIED_HEADER
                    )
                })
                .unwrap_or_default();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(
                    format!("HTTP/1.1 {status_line}\r\n{header}content-length: 0\r\n\r\n")
                        .as_bytes(),
                )
                .await;
        }
    });
    (address, taken)
}

/// An address nothing listens on.
pub(super) async fn closed_port() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    listener.local_addr().expect("address")
}

pub(super) fn control_plane_denying_exec() -> LocalHostPolicy {
    LocalHostPolicy::control_plane(Arc::new(temps_host_policy::HostPolicy::from_denials(
        [temps_host_policy::HostCapability::ContainerExec],
        temps_host_policy::ComposePins::default(),
    )))
}

/// When only the worker's host policy denies `container_exec`, the caller is
/// refused with the same typed `403` as for an exec, naming that worker, and
/// no WebSocket is opened.
#[tokio::test]
async fn a_terminal_the_worker_denies_is_the_typed_403_naming_the_worker() {
    let (worker, _) = refusing_worker("403 Forbidden", Some(WORKER_DENIES_EXEC)).await;
    let Some(control_plane) =
        ControlPlane::start(worker, LocalHostPolicy::unrestricted(), true).await
    else {
        return;
    };

    let (status, body) = control_plane.refused_terminal().await;

    assert_eq!(status, 403, "{body}");
    assert_eq!(body["code"], "host_policy_denied", "{body}");
    assert_eq!(body["capability"], "container_exec", "{body}");
    assert_eq!(body["node"], "worker-1", "{body}");
}

/// A `403` whose reason this server cannot read is still a `403`, naming the
/// worker that was asked.
#[tokio::test]
async fn a_worker_refusal_without_a_readable_reason_is_still_a_403() {
    let (worker, _) = refusing_worker("403 Forbidden", None).await;
    let Some(control_plane) =
        ControlPlane::start(worker, LocalHostPolicy::unrestricted(), true).await
    else {
        return;
    };

    let (status, body) = control_plane.refused_terminal().await;

    assert_eq!(status, 403, "{body}");
    assert_eq!(body["title"], "Terminal Refused By Worker", "{body}");
    let detail = body["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("worker-row"), "{detail}");
    assert!(detail.contains("Host policy"), "{detail}");
}

/// A worker that cannot be reached, or that answers anything but an accepted
/// terminal, is a gateway error that names the worker and never the address
/// it was dialled at or the token sent to it.
#[tokio::test]
async fn a_worker_that_cannot_open_the_terminal_is_a_gateway_error_without_its_address() {
    let unreachable = closed_port().await;
    let (unauthorized, _) = refusing_worker("401 Unauthorized", None).await;
    let (missing, _) = refusing_worker("404 Not Found", None).await;

    for (worker, expected) in [
        (unreachable, "the connection failed"),
        (unauthorized, "401"),
        (missing, "404"),
    ] {
        let Some(control_plane) =
            ControlPlane::start(worker, LocalHostPolicy::unrestricted(), true).await
        else {
            return;
        };

        let (status, body) = control_plane.refused_terminal().await;

        assert_eq!(status, 502, "{body}");
        assert_eq!(body["title"], "Worker Terminal Unavailable", "{body}");
        let told = body.to_string();
        assert!(told.contains("worker-row"), "{told}");
        assert!(told.contains(expected), "{told}");
        assert!(!told.contains(&worker.port().to_string()), "{told}");
        assert!(!told.contains("127.0.0.1"), "{told}");
        assert!(!told.contains("agent-token"), "{told}");
    }
}

/// Regression: a worker registered without `http://` or `https://` cannot be
/// dialled for a terminal, and the refusal used to quote the address it was
/// registered under. The answer names the worker by name and id, and the
/// address is nowhere in it.
#[tokio::test]
async fn a_terminal_on_a_worker_registered_without_a_scheme_is_told_without_its_address() {
    let worker = closed_port().await;
    let Some(control_plane) = ControlPlane::start_registered_at(
        worker.to_string(),
        LocalHostPolicy::unrestricted(),
        true,
    )
    .await
    else {
        return;
    };

    let (status, body) = control_plane.refused_terminal().await;

    assert_eq!(status, 500, "{body}");
    assert_eq!(body["title"], "Container Operation Failed", "{body}");
    let told = body.to_string();
    assert!(
        told.contains(&format!("worker worker-row ({})", control_plane.node_id)),
        "{told}"
    );
    assert!(told.contains("not an http:// or https:// URL"), "{told}");
    assert!(!told.contains(&worker.port().to_string()), "{told}");
    assert!(!told.contains("127.0.0.1"), "{told}");
    assert!(!told.contains("agent-token"), "{told}");
}

/// The same for a command: a worker that cannot be reached fails the exec
/// with an error that names the worker, and the request error's URL, which
/// holds the worker's address, is kept out of the answer.
#[tokio::test]
async fn an_exec_on_a_worker_that_cannot_be_reached_is_told_without_its_address() {
    temps_core::tls_provider::install_default();
    let worker = closed_port().await;
    // Over https: a command is not sent to a worker reachable only over
    // plain http, so that one is never dialled.
    let Some(control_plane) = ControlPlane::start_registered_at(
        format!("https://{worker}"),
        LocalHostPolicy::unrestricted(),
        true,
    )
    .await
    else {
        return;
    };

    let (status, body) = control_plane.exec().await;

    assert_eq!(status, 500, "{body}");
    assert_eq!(body["title"], "Container Operation Failed", "{body}");
    let told = body.to_string();
    assert!(
        told.contains(&format!("worker worker-row ({})", control_plane.node_id)),
        "{told}"
    );
    assert!(told.contains("Failed to reach agent"), "{told}");
    assert!(!told.contains(&worker.port().to_string()), "{told}");
    assert!(!told.contains("127.0.0.1"), "{told}");
    assert!(!told.contains("agent-token"), "{told}");
}

/// The checks that need no worker run before it is contacted: a control
/// plane that denies `container_exec`, and an environment where exec is
/// turned off, are answered without a connection to the worker.
#[tokio::test]
async fn nothing_reaches_the_worker_before_this_server_s_own_checks_pass() {
    for (host_policy, exec_enabled, expected) in [
        (control_plane_denying_exec(), true, 403),
        (LocalHostPolicy::unrestricted(), false, 400),
    ] {
        let (worker, taken) = refusing_worker("403 Forbidden", Some(WORKER_DENIES_EXEC)).await;
        let Some(control_plane) = ControlPlane::start(worker, host_policy, exec_enabled).await
        else {
            return;
        };

        let (status, body) = control_plane.refused_terminal().await;

        assert_eq!(status, expected, "{body}");
        if expected == 403 {
            assert_eq!(body["node"], "control-plane", "{body}");
        }
        assert_eq!(
            taken.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the worker was contacted: {body}"
        );
    }
}

/// A viewer or deployer whose key may open terminals is refused on both routes
/// before the worker matters; an admin or owner gets as far as the worker.
#[tokio::test]
async fn commands_and_terminals_follow_the_project_role() {
    use temps_entities::TeamRole;

    let (worker, taken) = refusing_worker("403 Forbidden", Some(WORKER_DENIES_EXEC)).await;
    let Some(control_plane) =
        ControlPlane::start(worker, LocalHostPolicy::unrestricted(), true).await
    else {
        return;
    };
    *control_plane.caller.lock().expect("caller") =
        super::availability_tests::key_with(vec![temps_auth::Permission::ContainersExec]);

    for (role, enters) in [
        (TeamRole::Viewer, false),
        (TeamRole::Deployer, false),
        (TeamRole::Admin, true),
        (TeamRole::Owner, true),
    ] {
        control_plane.set_role(Some(Ok(role)));
        for route in ["exec", "terminal"] {
            let (status, body) = match route {
                "exec" => control_plane.exec().await,
                _ => control_plane.refused_terminal().await,
            };
            let reached = taken.swap(0, std::sync::atomic::Ordering::SeqCst) > 0;
            let refused_for_role = status == 403 && body["title"] == "Project Permission Denied";
            assert_eq!(refused_for_role, !enters, "{role:?} {route}: {body}");
            // A command is not sent to this worker, whose address is plain
            // http, but the answer then is about the worker.
            let about_the_worker = body.to_string().contains("worker");
            assert_eq!(about_the_worker, enters, "{role:?} {route}: {body}");
            assert_eq!(reached, enters && route == "terminal", "{role:?} {route}");
        }
    }
}

/// A terminal the worker accepts is a `101`, and bytes travel both ways.
#[tokio::test]
async fn an_accepted_terminal_is_upgraded_and_relays_both_ways() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let worker = listener.local_addr().expect("address");
    let agent = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept");
        let mut path = String::new();
        let mut authorization = String::new();
        let read_request =
            |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
                path = request.uri().path().to_string();
                authorization = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                Ok(response)
            };
        let mut stream = tokio_tungstenite::accept_hdr_async(socket, read_request)
            .await
            .expect("handshake");
        stream
            .send(Message::Binary(b"from the container".to_vec().into()))
            .await
            .expect("send");
        let received = loop {
            match stream.next().await {
                Some(Ok(Message::Binary(bytes))) => break bytes.to_vec(),
                Some(Ok(_)) => continue,
                other => panic!("the worker expected bytes from the caller, got {other:?}"),
            }
        };
        (path, authorization, received)
    });
    let Some(control_plane) =
        ControlPlane::start(worker, LocalHostPolicy::unrestricted(), true).await
    else {
        return;
    };

    let (mut terminal, response) = tokio_tungstenite::connect_async(control_plane.terminal_url())
        .await
        .expect("the terminal is upgraded");
    assert_eq!(response.status().as_u16(), 101);
    terminal
        .send(Message::Binary(b"from the caller".to_vec().into()))
        .await
        .expect("send");
    let shown = loop {
        match tokio::time::timeout(Duration::from_secs(10), terminal.next())
            .await
            .expect("output arrives")
        {
            Some(Ok(Message::Binary(bytes))) => break bytes.to_vec(),
            Some(Ok(_)) => continue,
            other => panic!("the caller expected bytes from the container, got {other:?}"),
        }
    };
    assert_eq!(shown, b"from the container");

    let (path, authorization, received) = tokio::time::timeout(Duration::from_secs(10), agent)
        .await
        .expect("the worker finishes")
        .expect("the worker does not panic");
    assert_eq!(path, format!("/agent/containers/{CONTAINER_ID}/terminal"));
    assert_eq!(authorization, "Bearer agent-token");
    assert_eq!(received, b"from the caller");
}

/// A caller that leaves before its upgrade completes leaves no session on
/// the worker: the connection the control plane opened there is closed.
#[tokio::test]
async fn a_caller_that_abandons_the_upgrade_closes_the_worker_s_connection() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let worker = listener.local_addr().expect("address");
    let (caller_gone, wait_for_caller) = tokio::sync::oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept");
        // Accept the terminal only once the caller has left.
        let _ = wait_for_caller.await;
        let Ok(mut stream) = tokio_tungstenite::accept_async(socket).await else {
            // The control plane had already dropped the connection.
            return true;
        };
        // Closed: a close frame, an error or the end of the stream.
        loop {
            match stream.next().await {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return true,
                Some(Ok(_)) => continue,
            }
        }
    });
    let Some(control_plane) =
        ControlPlane::start(worker, LocalHostPolicy::unrestricted(), true).await
    else {
        return;
    };

    let mut caller = tokio::net::TcpStream::connect(control_plane.address)
        .await
        .expect("connect");
    caller
        .write_all(control_plane.upgrade_request().as_bytes())
        .await
        .expect("request");
    // Long enough for the control plane to have dialled the worker.
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(caller);
    let _ = caller_gone.send(());

    let closed = tokio::time::timeout(Duration::from_secs(10), agent)
        .await
        .expect("the worker's connection is closed, not left open")
        .expect("the worker does not panic");
    assert!(closed);
}
