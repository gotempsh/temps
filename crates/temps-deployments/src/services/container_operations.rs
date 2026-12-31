// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Location-aware operations for an already-scheduled container.
//!
//! Callers resolve this interface once from `deployment_containers.node_id`
//! and then perform lifecycle, log, exec, or terminal operations without
//! knowing whether the Docker daemon is local or exposed by a worker agent.

use async_trait::async_trait;
use axum::extract::ws::{Message, WebSocket};
use bollard::exec::StartExecResults;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use std::future::Future;
use std::sync::Arc;
use temps_core::{HandoffGates, ReleaseHold};
use temps_docker_util::terminal_session;
use tokio::io::AsyncWriteExt;
use tracing::{debug, error, info, warn};

use super::{ContainerLogParams, ContainerLogStream, DeploymentError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerExecResult {
    pub exit_code: Option<i64>,
    pub stdout: String,
    pub stderr: String,
}

/// Operations against the runtime that owns a container.
///
/// `deployer` covers lifecycle and inspection operations shared by the local
/// Docker and remote-agent implementations. The remaining methods cover the
/// richer transports that cannot be represented by `ContainerDeployer`.
#[async_trait]
pub trait ContainerOperations: Send + Sync {
    fn deployer(&self) -> Arc<dyn temps_deployer::ContainerDeployer>;

    fn runtime_health_remote(&self) -> Option<Arc<temps_deployer::remote::RemoteNodeDeployer>> {
        None
    }

    async fn stream_logs(
        &self,
        container_id: &str,
        params: ContainerLogParams,
    ) -> Result<ContainerLogStream, DeploymentError>;

    async fn exec(
        &self,
        container_id: &str,
        command: Vec<String>,
        timeout_seconds: u64,
    ) -> Result<ContainerExecResult, DeploymentError>;

    /// Reach the far end of a terminal before the caller's WebSocket is
    /// accepted, so that whatever refuses it is still answered over HTTP.
    async fn open_terminal(&self, container_id: String)
        -> Result<TerminalSession, DeploymentError>;
}

/// A terminal ready to be joined to the caller's WebSocket.
pub struct TerminalSession(TerminalBackend);

enum TerminalBackend {
    /// The shell is running in the container.
    Local(Box<LocalTerminal>),
    /// The worker accepted the terminal: its own host policy allows it.
    Remote(Box<RemoteTerminal>),
}

/// A shell started in a container of this server's Docker, attached.
struct LocalTerminal {
    shell: LocalShell,
    output: std::pin::Pin<
        Box<
            dyn futures::Stream<
                    Item = Result<bollard::container::LogOutput, bollard::errors::Error>,
                > + Send,
        >,
    >,
    input: std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>,
}

/// A shell on a worker, which hangs it up once this connection closes.
struct RemoteTerminal {
    agent: AgentTerminalStream,
    /// Ends the terminal when this process is about to exit.
    exit: HandoffGates,
    /// Keeps this process from exiting before the browser is told why.
    _holds: [ReleaseHold; 2],
}

/// A shell in a container. It is hung up when this is dropped or when this
/// process is about to exit, whichever comes first: Docker leaves it running
/// when its client goes away, and either can happen before the terminal is
/// served, while it opens or during the WebSocket upgrade.
struct LocalShell {
    docker: Arc<bollard::Docker>,
    container_id: String,
    exec_id: String,
    /// Ends the terminal when this process is about to exit.
    exit: HandoffGates,
    /// Dropped with the shell, which tells the task that hangs it up.
    _open: tokio::sync::oneshot::Sender<std::convert::Infallible>,
}

/// What an exit that waits for a terminal says it is waiting for.
const TERMINAL_HOLD: &str = "container terminal";

/// Why no terminal is opened once this process has begun to exit.
const SERVER_STOPPING: &str = "the server is stopping; try again once it is back";

/// Resolves when this process stops or hands over to its successor.
async fn exiting(exit: &HandoffGates) {
    tokio::select! {
        () = exit.stop.wait() => {}
        () = exit.drain.wait() => {}
    }
}

/// Keeps this process from exiting before a terminal it opens is closed, or
/// `None` once it has begun to: an exit that found nothing to wait for may be
/// over at any moment.
fn hold_exit(exit: &HandoffGates) -> Option<[ReleaseHold; 2]> {
    let holds = [
        exit.stop.hold(TERMINAL_HOLD),
        exit.drain.hold(TERMINAL_HOLD),
    ];
    // Held first: an exit that begins after this look waits for the hold.
    let exiting = exit.stop.is_fired() || exit.drain.is_fired();
    (!exiting).then_some(holds)
}

impl LocalShell {
    fn new(
        docker: Arc<bollard::Docker>,
        container_id: String,
        exec_id: String,
        session_id: String,
        exit: HandoffGates,
        holds: [ReleaseHold; 2],
    ) -> Self {
        let (open, closed) = tokio::sync::oneshot::channel();
        let shell = Self {
            docker: docker.clone(),
            container_id: container_id.clone(),
            exec_id: exec_id.clone(),
            exit: exit.clone(),
            _open: open,
        };
        tokio::spawn(async move {
            let _holds = holds;
            tokio::select! {
                _ = closed => {}
                () = exiting(&exit) => {}
            }
            match terminal_session::hang_up(&docker, &container_id, &exec_id, &session_id).await {
                Ok(true) => {}
                Ok(false) => {
                    warn!(container_id = %container_id, exec_id = %exec_id, "A closed terminal's shell did not confirm its exit after it was hung up; it may still be running");
                }
                Err(error) => {
                    warn!(container_id = %container_id, exec_id = %exec_id, %error, "Could not hang up a closed terminal; its shell may still be running");
                }
            }
        });
        shell
    }
}

type AgentTerminalStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

impl TerminalSession {
    /// Relay between `socket` and the container until either side ends, this
    /// process is about to exit, or `access_ended` resolves with why the
    /// caller may not go on.
    pub async fn serve(self, socket: WebSocket, access_ended: impl Future<Output = String>) {
        let exit = match &self.0 {
            TerminalBackend::Local(terminal) => terminal.shell.exit.clone(),
            TerminalBackend::Remote(terminal) => terminal.exit.clone(),
        };
        let must_close = async {
            tokio::select! {
                reason = access_ended => reason,
                () = exiting(&exit) => {
                    "The server is stopping. Open a new terminal once it is back.".to_string()
                }
            }
        };
        match self.0 {
            TerminalBackend::Local(terminal) => {
                serve_local_terminal(socket, *terminal, must_close).await;
            }
            TerminalBackend::Remote(terminal) => {
                relay_remote_terminal(socket, *terminal, must_close).await;
            }
        }
    }
}

pub struct LocalContainerOperations {
    docker: Arc<bollard::Docker>,
    log_service: Arc<temps_deployment_logs::DockerLogService>,
    deployer: Arc<dyn temps_deployer::ContainerDeployer>,
    /// The workload plane, for the replicas Docker cannot see (a microVM).
    plane: Option<Arc<temps_workload_plane::WorkloadPlane>>,
    /// Tells the terminals opened here that this process is about to exit.
    exit: HandoffGates,
}

impl LocalContainerOperations {
    pub fn new(
        docker: Arc<bollard::Docker>,
        log_service: Arc<temps_deployment_logs::DockerLogService>,
        deployer: Arc<dyn temps_deployer::ContainerDeployer>,
    ) -> Self {
        Self {
            docker,
            log_service,
            deployer,
            plane: None,
            exit: HandoffGates::standalone(),
        }
    }

    /// End the terminals opened here when `exit` says this process stops, and
    /// have that exit wait for their shells to be hung up.
    pub fn with_exit(mut self, exit: HandoffGates) -> Self {
        self.exit = exit;
        self
    }

    /// Serve a microVM replica's logs from the workload plane instead of
    /// Docker, which has no such container.
    pub fn with_plane(mut self, plane: Option<Arc<temps_workload_plane::WorkloadPlane>>) -> Self {
        self.plane = plane;
        self
    }

    fn operation_error(
        container_id: &str,
        operation: &'static str,
        reason: impl ToString,
    ) -> DeploymentError {
        DeploymentError::ContainerOperation {
            container_id: container_id.to_string(),
            operation,
            location: "local Docker runtime".to_string(),
            reason: reason.to_string(),
        }
    }
}

#[async_trait]
impl ContainerOperations for LocalContainerOperations {
    fn deployer(&self) -> Arc<dyn temps_deployer::ContainerDeployer> {
        self.deployer.clone()
    }

    async fn stream_logs(
        &self,
        container_id: &str,
        params: ContainerLogParams,
    ) -> Result<ContainerLogStream, DeploymentError> {
        // A microVM is not a Docker container: its logs come from the plane,
        // which reads them from the guest.
        if let Some(plane) = self.plane.as_deref() {
            match super::plane_deployer::micro_vm_replica_logs(plane, container_id, &params).await {
                Ok(Some(stream)) => return Ok(stream),
                Ok(None) => {}
                // This runs for every local container: a plane that cannot
                // classify one must not take a healthy Docker container's logs
                // with it. A real microVM then gets Docker's "no such container".
                Err(error @ DeploymentError::InvalidInput(_)) => {
                    // A request the plane understood and refused (a date range
                    // on a microVM) is answered, not retried against Docker.
                    return Err(error);
                }
                Err(error) => {
                    warn!(
                        container_id,
                        %error,
                        "Workload plane could not serve the logs; trying Docker"
                    );
                }
            }
        }
        let stream = self
            .log_service
            .get_container_logs(
                container_id,
                temps_deployment_logs::docker_logs::ContainerLogOptions {
                    start_date: params
                        .start_date
                        .and_then(|timestamp| chrono::DateTime::from_timestamp(timestamp, 0)),
                    end_date: params
                        .end_date
                        .and_then(|timestamp| chrono::DateTime::from_timestamp(timestamp, 0)),
                    tail: params.tail,
                    timestamps: params.timestamps,
                    follow: params.follow,
                },
            )
            .await
            .map_err(|error| match error {
                // Preserve the typed "no local daemon" signal instead of
                // stringifying it into a generic container-operation failure:
                // the handler maps it to the shared 409 that names the remedy.
                temps_deployment_logs::DockerLogError::DockerUnavailable(unavailable) => {
                    DeploymentError::DockerUnavailable(unavailable)
                }
                error => Self::operation_error(container_id, "log stream", error),
            })?;

        let mapped =
            stream.map(|item| item.map_err(|error| std::io::Error::other(error.to_string())));
        Ok(Box::pin(mapped))
    }

    async fn exec(
        &self,
        container_id: &str,
        command: Vec<String>,
        timeout_seconds: u64,
    ) -> Result<ContainerExecResult, DeploymentError> {
        let config = bollard::models::ExecConfig {
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            cmd: Some(command),
            ..Default::default()
        };
        let output = temps_docker_util::exec_capture(
            &self.docker,
            container_id,
            config,
            temps_docker_util::ExecCaptureOptions::separate(
                temps_docker_util::OutputLimit::Unbounded,
                temps_docker_util::OutputLimit::Unbounded,
            )
            .exit_code(temps_docker_util::ExitCodePolicy::BestEffort)
            .timeout(std::time::Duration::from_secs(timeout_seconds)),
        )
        .await
        .map_err(|error| match error {
            temps_docker_util::DockerUtilError::ExecTimedOut { .. } => {
                DeploymentError::ContainerExecTimeout {
                    container_id: container_id.to_string(),
                    timeout_seconds,
                }
            }
            temps_docker_util::DockerUtilError::ExecCreate { .. } => {
                Self::operation_error(container_id, "exec creation", error.cause_text())
            }
            other => Self::operation_error(container_id, "exec", other.cause_text()),
        })?;

        Ok(ContainerExecResult {
            exit_code: output.exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    async fn open_terminal(
        &self,
        container_id: String,
    ) -> Result<TerminalSession, DeploymentError> {
        let holds = hold_exit(&self.exit).ok_or_else(|| {
            Self::operation_error(&container_id, "terminal creation", SERVER_STOPPING)
        })?;
        let session_id = uuid::Uuid::new_v4().to_string();
        let exec = self
            .docker
            .create_exec(&container_id, terminal_session::exec_config(&session_id))
            .await
            .map_err(|error| {
                error!(container_id = %container_id, %error, "Failed to create terminal exec");
                Self::operation_error(&container_id, "terminal creation", error)
            })?;
        // From here on, however this ends, the shell ends with it.
        let shell = LocalShell::new(
            self.docker.clone(),
            container_id.clone(),
            exec.id,
            session_id,
            self.exit.clone(),
            holds,
        );
        let started = self
            .docker
            .start_exec(
                &shell.exec_id,
                Some(bollard::exec::StartExecOptions {
                    detach: false,
                    tty: true,
                    ..Default::default()
                }),
            )
            .await
            .map_err(|error| {
                error!(container_id = %container_id, %error, "Failed to start terminal exec");
                Self::operation_error(&container_id, "terminal start", error)
            })?;
        let StartExecResults::Attached { output, input } = started else {
            error!(container_id = %container_id, "Terminal exec unexpectedly detached");
            return Err(Self::operation_error(
                &container_id,
                "terminal start",
                "the shell was started without a connection to it",
            ));
        };
        Ok(TerminalSession(TerminalBackend::Local(Box::new(
            LocalTerminal {
                shell,
                output,
                input,
            },
        ))))
    }
}

pub struct RemoteContainerOperations {
    node_id: i32,
    node_name: String,
    deployer: Arc<temps_deployer::remote::RemoteNodeDeployer>,
    http_client: reqwest::Client,
    terminal_connector: Option<tokio_tungstenite::Connector>,
    /// Always [`AGENT_TERMINAL_CONNECT_TIMEOUT`] outside tests, which shorten it.
    terminal_connect_timeout: std::time::Duration,
    /// Tells the terminals opened here that this process is about to exit.
    exit: HandoffGates,
}

impl RemoteContainerOperations {
    pub fn new(
        node_id: i32,
        node_name: String,
        deployer: Arc<temps_deployer::remote::RemoteNodeDeployer>,
        http_client: reqwest::Client,
        terminal_connector: Option<tokio_tungstenite::Connector>,
    ) -> Self {
        Self {
            node_id,
            node_name,
            deployer,
            http_client,
            terminal_connector,
            terminal_connect_timeout: AGENT_TERMINAL_CONNECT_TIMEOUT,
            exit: HandoffGates::standalone(),
        }
    }

    /// End the terminals opened here when `exit` says this process stops, and
    /// have that exit wait until they are closed.
    pub fn with_exit(mut self, exit: HandoffGates) -> Self {
        self.exit = exit;
        self
    }

    fn location(&self) -> String {
        format!("worker {} ({})", self.node_name, self.node_id)
    }

    /// A failed operation on this worker, as the caller is told of it.
    ///
    /// The cause often quotes the address the worker's agent was dialled at
    /// (a request error names its URL). That address stays in this server's
    /// log: the answer names the worker by name and id, never where it is.
    fn operation_error(
        &self,
        container_id: &str,
        operation: &'static str,
        reason: impl ToString,
    ) -> DeploymentError {
        let reason = reason.to_string();
        error!(
            node_id = self.node_id,
            node = %self.node_name,
            container_id,
            operation,
            reason = %reason,
            "Container operation on a worker failed"
        );
        DeploymentError::ContainerOperation {
            container_id: container_id.to_string(),
            operation,
            location: self.location(),
            reason: without_agent_address(&reason, self.deployer.agent_url()),
        }
    }

    fn log_stream_url(&self, container_id: &str, params: &ContainerLogParams) -> String {
        let mut url = format!(
            "{}/agent/containers/{}/logs/stream",
            self.deployer.agent_url().trim_end_matches('/'),
            container_id
        );
        let mut query = Vec::new();
        if let Some(value) = params.start_date {
            query.push(("start_date", value.to_string()));
        }
        if let Some(value) = params.end_date {
            query.push(("end_date", value.to_string()));
        }
        if let Some(value) = &params.tail {
            query.push(("tail", value.clone()));
        }
        query.push(("timestamps", params.timestamps.to_string()));
        query.push(("follow", params.follow.to_string()));
        let encoded = query
            .into_iter()
            .map(|(key, value)| format!("{}={}", key, urlencoding::encode(&value)))
            .collect::<Vec<_>>()
            .join("&");
        url.push('?');
        url.push_str(&encoded);
        url
    }

    fn terminal_url(&self, container_id: &str) -> Result<String, DeploymentError> {
        let base = self.deployer.agent_url().trim_end_matches('/');
        let ws_base = terminal_base(base).ok_or_else(|| {
            // Which address it is goes to the log only, like any other.
            error!(
                node_id = self.node_id,
                node = %self.node_name,
                agent_url = %base,
                "The worker's registered address is not an http:// or https:// URL"
            );
            self.operation_error(
                container_id,
                "terminal setup",
                "the address this server has for the worker's agent is not an http:// or \
                 https:// URL, so no terminal can be opened through it; correct the node's \
                 address",
            )
        })?;
        Ok(format!(
            "{ws_base}/agent/containers/{container_id}/terminal"
        ))
    }
}

/// What stands in an answer where a cause quoted the worker's address.
const AGENT_ADDRESS_WITHHELD: &str = "[the worker's agent address]";

/// `reason` without the address a worker's agent is dialled at: the whole
/// `agent_url`, its `host:port`, and its host when that is an IP address (a
/// host name is left alone, since a worker is often named after it).
fn without_agent_address(reason: &str, agent_url: &str) -> String {
    let base = agent_url.trim().trim_end_matches('/');
    let authority = base.split_once("://").map_or(base, |(_, rest)| rest);
    let authority = authority.split('/').next().unwrap_or(authority);
    let host = match authority.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(bracketed),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    };
    let ip_host = host.parse::<std::net::IpAddr>().is_ok().then_some(host);
    let mut shown = reason.to_string();
    for part in [Some(base), Some(authority), ip_host].into_iter().flatten() {
        if !part.is_empty() {
            shown = shown.replace(part, AGENT_ADDRESS_WITHHELD);
        }
    }
    shown
}

fn terminal_base(base: &str) -> Option<String> {
    base.strip_prefix("https://")
        .map(|rest| format!("wss://{rest}"))
        .or_else(|| {
            base.strip_prefix("http://")
                .map(|rest| format!("ws://{rest}"))
        })
}

#[async_trait]
impl ContainerOperations for RemoteContainerOperations {
    fn runtime_health_remote(&self) -> Option<Arc<temps_deployer::remote::RemoteNodeDeployer>> {
        Some(self.deployer.clone())
    }

    fn deployer(&self) -> Arc<dyn temps_deployer::ContainerDeployer> {
        self.deployer.clone()
    }

    async fn stream_logs(
        &self,
        container_id: &str,
        params: ContainerLogParams,
    ) -> Result<ContainerLogStream, DeploymentError> {
        let url = self.log_stream_url(container_id, &params);
        let response = self
            .http_client
            .get(&url)
            .bearer_auth(self.deployer.token())
            .send()
            .await
            .map_err(|error| self.operation_error(container_id, "log stream", error))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(self.operation_error(
                container_id,
                "log stream",
                format!("agent returned {status}: {body}"),
            ));
        }

        // A stream that breaks is told to the reader too, without the URL its
        // request error quotes.
        let agent_url = self.deployer.agent_url().to_string();
        let stream = response
            .bytes_stream()
            .map(move |chunk| match chunk {
                Ok(bytes) => Ok(bytes
                    .iter()
                    .copied()
                    .filter(|byte| *byte != 0)
                    .collect::<Vec<_>>()),
                Err(error) => Err(std::io::Error::other(without_agent_address(
                    &format!("Remote log stream error: {error}"),
                    &agent_url,
                ))),
            })
            .filter_map(|result| async move {
                match result {
                    Ok(bytes) if bytes.is_empty() => None,
                    Ok(bytes) => Some(Ok(String::from_utf8_lossy(&bytes).to_string())),
                    Err(error) => Some(Err(error)),
                }
            });
        Ok(Box::pin(stream))
    }

    async fn exec(
        &self,
        container_id: &str,
        command: Vec<String>,
        timeout_seconds: u64,
    ) -> Result<ContainerExecResult, DeploymentError> {
        let result = self
            .deployer
            .exec_command(container_id, command, Some(timeout_seconds))
            .await
            .map_err(|error| match error {
                // ADR-135: the worker's own host policy denies exec there.
                temps_deployer::DeployerError::HostPolicyDenied { source } => {
                    DeploymentError::HostPolicyDenied { source }
                }
                error => self.operation_error(container_id, "exec", error),
            })?;
        Ok(ContainerExecResult {
            exit_code: result.exit_code,
            stdout: result.stdout,
            stderr: result.stderr,
        })
    }

    async fn open_terminal(
        &self,
        container_id: String,
    ) -> Result<TerminalSession, DeploymentError> {
        let holds = hold_exit(&self.exit).ok_or_else(|| {
            self.operation_error(&container_id, "terminal creation", SERVER_STOPPING)
        })?;
        let url = self.terminal_url(&container_id)?;
        let connecting =
            connect_agent_terminal(&url, self.deployer.token(), self.terminal_connector.clone());
        let connected = tokio::time::timeout(self.terminal_connect_timeout, connecting)
            .await
            .map_err(|_| {
                error!(url = %url, "Agent terminal connection timed out");
                DeploymentError::WorkerTerminalTimeout {
                    container_id: container_id.clone(),
                    node: self.node_name.clone(),
                    timeout_seconds: self.terminal_connect_timeout.as_secs(),
                }
            })?;
        match connected {
            Ok(agent) => Ok(TerminalSession(TerminalBackend::Remote(Box::new(
                RemoteTerminal {
                    agent,
                    exit: self.exit.clone(),
                    _holds: holds,
                },
            )))),
            Err(error) => {
                // The address stays in the log: the caller's answer names the
                // worker and what went wrong, never where it was dialled.
                error!(url = %url, %error, "Agent terminal connection failed");
                Err(match worker_host_policy_refusal(&error) {
                    // ADR-135: the worker's own host policy denies exec
                    // there. The caller gets the same typed 403 as for an
                    // exec, naming the worker.
                    Some(WorkerTerminalRefusal::Denied(source)) => {
                        DeploymentError::HostPolicyDenied { source }
                    }
                    Some(WorkerTerminalRefusal::Unreadable) => {
                        DeploymentError::WorkerTerminalRefused {
                            container_id,
                            node: self.node_name.clone(),
                        }
                    }
                    None => DeploymentError::WorkerTerminalUnavailable {
                        container_id,
                        node: self.node_name.clone(),
                        reason: terminal_failure_reason(&error),
                    },
                })
            }
        }
    }
}

/// Why a worker's terminal could not be opened, for the caller: the kind of
/// failure only. The error's own text can hold the address that was dialled.
fn terminal_failure_reason(error: &tokio_tungstenite::tungstenite::Error) -> String {
    use tokio_tungstenite::tungstenite::Error;
    match error {
        Error::Http(response) => format!("its agent answered {}", response.status()),
        Error::Io(error) => format!("the connection failed ({})", error.kind()),
        Error::Tls(_) => "the TLS handshake with its agent failed".to_string(),
        _ => "the terminal handshake with its agent failed".to_string(),
    }
}

/// How long a worker's agent may take to accept a terminal. The caller's
/// request waits for it, so a worker that does not answer fails the request
/// instead of holding it open.
const AGENT_TERMINAL_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// A worker's answer to a terminal its host policy (ADR-135) refuses.
#[derive(Debug, PartialEq, Eq)]
enum WorkerTerminalRefusal {
    /// The capability and the worker, as the worker named them.
    Denied(temps_host_policy::HostPolicyDenied),
    /// A `403` whose reason this binary cannot read (a capability it does
    /// not know). On the agent's terminal route a `403` comes only from its
    /// host policy gate (bad credentials are `401`), so it is still a refusal.
    Unreadable,
}

/// The refusal of a worker's host policy in a failed terminal handshake. It
/// is read from a header: the client keeps only the body bytes that arrived
/// with the headers.
fn worker_host_policy_refusal(
    error: &tokio_tungstenite::tungstenite::Error,
) -> Option<WorkerTerminalRefusal> {
    let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
        return None;
    };
    if response.status() != axum::http::StatusCode::FORBIDDEN {
        return None;
    }
    Some(
        temps_host_policy::HostPolicyDenialBody::from_headers(response.headers())
            .and_then(temps_host_policy::HostPolicyDenialBody::into_denied)
            .map_or(
                WorkerTerminalRefusal::Unreadable,
                WorkerTerminalRefusal::Denied,
            ),
    )
}

/// Open the terminal WebSocket of a worker's agent.
async fn connect_agent_terminal(
    agent_ws_url: &str,
    agent_token: &str,
    connector: Option<tokio_tungstenite::Connector>,
) -> Result<AgentTerminalStream, tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;

    let mut request = agent_ws_url.into_client_request()?;
    let authorization = format!("Bearer {agent_token}")
        .parse()
        .map_err(tokio_tungstenite::tungstenite::http::Error::from)?;
    request.headers_mut().insert(AUTHORIZATION, authorization);
    let (agent_stream, _) =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, connector).await?;
    Ok(agent_stream)
}

/// How long the far ends of a terminal get to take what closes it.
const TERMINAL_FAREWELL: std::time::Duration = std::time::Duration::from_secs(2);

/// The last message of a terminal that is closed for `reason`.
fn terminal_closed(reason: &str) -> Message {
    let event = serde_json::json!({ "type": "error", "message": reason });
    Message::Text(event.to_string().into())
}

/// The reason sent through `told`, and nothing else: a terminal that ends in
/// any other way drops the sender.
async fn told_reason(told: tokio::sync::oneshot::Receiver<String>) -> String {
    match told.await {
        Ok(reason) => reason,
        Err(_) => std::future::pending().await,
    }
}

async fn relay_remote_terminal(
    browser_socket: WebSocket,
    terminal: RemoteTerminal,
    must_close: impl Future<Output = String>,
) {
    use tokio_tungstenite::tungstenite::protocol::Message as AgentMessage;

    let RemoteTerminal { agent, _holds, .. } = terminal;
    let (mut agent_tx, mut agent_rx) = agent.split();
    let (mut browser_tx, mut browser_rx) = browser_socket.split();
    let (tell, told) = tokio::sync::oneshot::channel();
    let mut to_browser = tokio::spawn(async move {
        let told = told_reason(told);
        tokio::pin!(told);
        loop {
            let message = tokio::select! {
                biased;
                reason = &mut told => {
                    let _ = browser_tx.send(terminal_closed(&reason)).await;
                    break;
                }
                message = agent_rx.next() => message,
            };
            let message = match message {
                Some(Ok(AgentMessage::Binary(value))) => Message::Binary(value.to_vec().into()),
                Some(Ok(AgentMessage::Text(value))) => Message::Text(value.to_string().into()),
                Some(Ok(AgentMessage::Ping(value))) => Message::Ping(value.to_vec().into()),
                Some(Ok(AgentMessage::Pong(value))) => Message::Pong(value.to_vec().into()),
                Some(Ok(AgentMessage::Frame(_))) => continue,
                Some(Ok(AgentMessage::Close(_)) | Err(_)) | None => break,
            };
            if browser_tx.send(message).await.is_err() {
                break;
            }
        }
        let _ = browser_tx.close().await;
    });
    let to_agent = async {
        while let Some(Ok(message)) = browser_rx.next().await {
            let message = match message {
                Message::Binary(value) => AgentMessage::Binary(value),
                Message::Text(value) => AgentMessage::Text(value.to_string().into()),
                Message::Close(_) => break,
                Message::Ping(value) => AgentMessage::Ping(value),
                Message::Pong(value) => AgentMessage::Pong(value),
            };
            if agent_tx.send(message).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        () = to_agent => {}
        _ = &mut to_browser => {}
        reason = must_close => {
            let _ = tell.send(reason);
        }
    }
    // The worker hangs the shell up once its connection closes. What the
    // browser still sends is read and dropped, or closing its connection would
    // discard the messages it has not taken yet.
    let _ = tokio::time::timeout(TERMINAL_FAREWELL, async {
        tokio::join!(agent_tx.close(), async {
            if !to_browser.is_finished() {
                let _ = (&mut to_browser).await;
            }
            while let Some(Ok(_)) = browser_rx.next().await {}
        })
    })
    .await;
    to_browser.abort();
}

async fn serve_local_terminal(
    socket: WebSocket,
    terminal: LocalTerminal,
    must_close: impl Future<Output = String>,
) {
    let LocalTerminal {
        shell,
        output: mut docker_output,
        input: mut docker_input,
    } = terminal;
    let LocalShell {
        docker,
        container_id,
        exec_id,
        ..
    } = &shell;
    debug!(container_id = %container_id, "Terminal session started");

    let (mut ws_sender, mut ws_receiver) = socket.split();
    let output_exec_id = exec_id.clone();
    let output_docker = docker.clone();
    let (tell, told) = tokio::sync::oneshot::channel();
    let mut output_task = tokio::spawn(async move {
        let told = told_reason(told);
        tokio::pin!(told);
        let last = loop {
            let message = tokio::select! {
                biased;
                reason = &mut told => break terminal_closed(&reason),
                message = docker_output.next() => message,
            };
            let Some(Ok(message)) = message else {
                let exit_code = output_docker
                    .inspect_exec(&output_exec_id)
                    .await
                    .ok()
                    .and_then(|inspection| inspection.exit_code)
                    .unwrap_or(-1);
                break Message::Text(format!(r#"{{"type":"exit","code":{exit_code}}}"#).into());
            };
            let bytes: Bytes = match message {
                bollard::container::LogOutput::StdOut { message }
                | bollard::container::LogOutput::StdErr { message }
                | bollard::container::LogOutput::Console { message } => message,
                _ => continue,
            };
            if ws_sender
                .send(Message::Binary(bytes.to_vec().into()))
                .await
                .is_err()
            {
                return;
            }
        };
        let _ = ws_sender.send(last).await;
        let _ = ws_sender.close().await;
    });

    let idle_timeout = tokio::time::Duration::from_secs(15 * 60);
    let relay_input = async {
        loop {
            match tokio::time::timeout(idle_timeout, ws_receiver.next()).await {
                Ok(Some(Ok(Message::Binary(data)))) => {
                    if docker_input.write_all(&data).await.is_err()
                        || docker_input.flush().await.is_err()
                    {
                        break;
                    }
                }
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Ok(control) = serde_json::from_str::<TerminalControl>(&text) {
                        match control.r#type.as_str() {
                            "resize" => {
                                if let (Some(cols), Some(rows)) = (control.cols, control.rows) {
                                    if let Err(error) = docker
                                        .resize_exec(
                                            exec_id,
                                            bollard::exec::ResizeExecOptions {
                                                width: cols,
                                                height: rows,
                                            },
                                        )
                                        .await
                                    {
                                        warn!(container_id = %container_id, %error, "Failed to resize terminal");
                                    }
                                }
                            }
                            "input" => {
                                if let Some(data) = control.data {
                                    if docker_input.write_all(data.as_bytes()).await.is_err() {
                                        break;
                                    }
                                    let _ = docker_input.flush().await;
                                }
                            }
                            _ => {}
                        }
                    } else if docker_input.write_all(text.as_bytes()).await.is_err() {
                        break;
                    }
                }
                Ok(Some(Ok(Message::Close(_)))) | Ok(None) => break,
                Err(_) => {
                    info!(container_id = %container_id, "Terminal timed out after 15 idle minutes");
                    break;
                }
                _ => {}
            }
        }
    };
    let closed_because = tokio::select! {
        () = relay_input => None,
        reason = must_close => Some(reason),
    };
    info!(container_id = %container_id, reason = ?closed_because, "Terminal session ended");
    if let Some(reason) = closed_because {
        // Told before the shell ends, or its exit would be the reason given.
        let _ = tell.send(reason);
        drop(shell);
        // What the browser still sends is read and dropped, or closing its
        // connection would discard the reason before it is taken.
        let _ = tokio::time::timeout(TERMINAL_FAREWELL, async {
            let _ = (&mut output_task).await;
            while let Some(Ok(_)) = ws_receiver.next().await {}
        })
        .await;
    }
    output_task.abort();
}

#[derive(serde::Deserialize)]
struct TerminalControl {
    r#type: String,
    cols: Option<u16>,
    rows: Option<u16>,
    data: Option<String>,
}

#[cfg(test)]
mod tests;
