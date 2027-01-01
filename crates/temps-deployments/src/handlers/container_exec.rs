// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Container exec and terminal handlers.
//!
//! Provides one-shot exec (POST) and persistent terminal (WebSocket) access
//! to running containers. Both require the `ContainersExec` permission, from
//! the instance role or API key and from the caller's role on the project, and
//! the project must have `container_exec_enabled` set to true. A host policy
//! file that denies `container_exec` refuses both (ADR-135). Both are recorded
//! in the audit log, refused requests included, without the command.

use axum::{
    extract::{ws::WebSocketUpgrade, Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_auth::{
    permission_guard, project_access_guard, project_permission_guard, project_scope_guard,
    RequireAuth,
};
use temps_core::detached_write::run_to_completion;
use temps_core::problemdetails::{self, Problem};
use temps_core::websocket_origin::validate_websocket_origin;
use temps_core::RequestMetadata;
use tracing::info;
use utoipa::ToSchema;

use super::audit::{ContainerAccessAudit, ContainerAccessKind};
use super::types::AppState;
use crate::services::{ContainerExecResult, DeploymentError, TerminalSession};

mod access_record;
mod terminal_access;
pub(super) mod terminal_capability;

/// Container exec and terminal, and whether this server refuses them.
pub(super) fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/projects/{project_id}/environments/{environment_id}/container-exec",
            get(get_container_exec_availability),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/exec",
            post(exec_command),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/terminal",
            get(container_terminal),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/terminal/capability",
            get(terminal_capability::get_container_terminal_capability),
        )
}

/// A container as a request names it.
#[derive(Clone)]
struct RequestedContainer {
    project_id: i32,
    environment_id: i32,
    container_id: String,
}

/// Check that this caller may use the container `requested`. `found` is told
/// which one that is as soon as it is known, before the checks about it.
async fn verify_container_exec_access(
    state: &AppState,
    auth: &temps_auth::AuthContext,
    requested: RequestedContainer,
    found: impl FnOnce(&temps_entities::deployment_containers::Model),
) -> Result<temps_entities::deployment_containers::Model, Problem> {
    let RequestedContainer {
        project_id,
        environment_id,
        container_id,
    } = requested;
    project_scope_guard!(auth, project_id);
    // Asked first: the role check refuses somebody outside the project too,
    // but tells them that it is their role there.
    project_access_guard!(auth, project_id, state.project_access_checker);
    project_permission_guard!(
        auth,
        ContainersExec,
        project_id,
        state.project_access_checker
    );

    // ADR-135: a control plane whose host policy denies `container_exec`
    // opens no session anywhere, since it relays every one. Refused before
    // any lookup, with the typed 403 naming the capability and this server.
    state
        .deployment_service
        .ensure_container_exec_allowed()
        .map_err(Problem::from)?;

    // Verify the container belongs to this project/environment before using
    // the caller-supplied Docker ID against any Docker daemon. A DB lookup by
    // itself does not touch Docker, so resolving this first (to learn which
    // deployment the container belongs to) is safe ahead of the ADR-045 guard
    // below.
    let (container_record, _env) = state
        .deployment_service
        .get_container_detail(project_id, environment_id, container_id.clone())
        .await
        .map_err(|error| match error {
            DeploymentError::NotFound(_) => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Container Not Found")
                .with_detail(format!(
                    "Container {} not found in project {} environment {}",
                    container_id, project_id, environment_id
                )),
            error => Problem::from(error),
        })?;
    found(&container_record);

    // ADR 045, before the caller-supplied container id touches any Docker
    // daemon: a running container of a project this control plane declares
    // already has `/var/run/docker.sock` bound, so a shell inside it can drive
    // the engine. That is the same host root a malicious deployment would have
    // obtained, reached without deploying anything, so `ContainersExec` on its
    // own is not sufficient here.
    //
    // Checks two independent signals, because they can disagree: the
    // project's *current* slug (does this control plane declare it granted
    // right now) and this specific container's *recorded history* (was the
    // socket ever mounted into it). A rename away from a granted slug is
    // admin-only, but it does not stop or recreate the project's
    // already-running containers -- so the current-slug signal alone would
    // silently downgrade this guard the moment an admin renames the project
    // for an unrelated reason, while the container itself stays exactly as
    // root-equivalent as before.
    //
    // This helper — not the two handlers that call it — is the enforcement
    // point: `run_command` and `open_terminal` both funnel through it,
    // and unlike the deploy path there is no builder or planner downstream to
    // catch an omission.
    super::docker_socket::guard_exec(
        &state
            .deployment_service
            .project_slug(project_id)
            .await
            .map_err(Problem::from)?,
        state
            .deployment_service
            .deployment_docker_socket_mounted(container_record.deployment_id)
            .await
            .map_err(Problem::from)?,
        auth,
    )?;

    if let Some(token) = auth.deployment_token_info() {
        if token
            .environment_id
            .is_some_and(|token_environment_id| token_environment_id != environment_id)
            || token.deployment_id.is_some_and(|token_deployment_id| {
                token_deployment_id != container_record.deployment_id
            })
        {
            return Err(problemdetails::new(StatusCode::FORBIDDEN)
                .with_title("Deployment Token Scope Denied")
                .with_detail(
                    "This deployment token is not scoped to the requested container's environment or deployment",
                ));
        }
    }

    let exec_enabled = state
        .deployment_service
        .is_container_exec_enabled(project_id, environment_id)
        .await
        .map_err(|error| match error {
            DeploymentError::NotFound(_) => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Environment Not Found")
                .with_detail(format!(
                    "Environment {} was not found in project {}",
                    environment_id, project_id
                )),
            error => Problem::from(error),
        })?;

    if !exec_enabled {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Container Exec Disabled")
            .with_detail(
                "Container exec and terminal access must be enabled for this environment before use",
            ));
    }

    Ok(container_record)
}

#[derive(Deserialize, ToSchema)]
pub struct ContainerExecRequest {
    /// Command to execute (e.g. ["sh", "-c", "ls -la"])
    pub command: Vec<String>,
    /// Timeout in seconds (default: 30, max: 300)
    pub timeout_seconds: Option<u64>,
}

#[derive(Serialize, ToSchema)]
pub struct ContainerExecResponse {
    pub exit_code: Option<i64>,
    pub stdout: String,
    pub stderr: String,
}

/// Whether container exec can work on this server at all, for the people who
/// see an environment's "Container exec" setting. Only that: which machines
/// deny what is `GET /host-policy`, for `settings:read`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ContainerExecAvailabilityResponse {
    /// `true` when this server's host policy file denies `container_exec`:
    /// every exec and terminal request is refused, whatever the environment's
    /// setting says. The setting is kept and can still be changed.
    pub denied_by_host_policy: bool,
    /// Why, and how an operator changes it. Absent when it is not denied.
    #[schema(
        example = "Host policy on control-plane denies `container_exec` (opening an exec session or terminal in a workload)."
    )]
    pub reason: Option<String>,
}

/// Whether this server refuses container exec whatever an environment's
/// setting says
///
/// An environment keeps its "Container exec" setting when the host policy
/// file of this server denies `container_exec` (ADR-135), but the setting
/// then has no effect. This says so, to anyone who can read the environment.
#[utoipa::path(
    tag = "Containers",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/container-exec",
    operation_id = "get_container_exec_availability",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
    ),
    responses(
        (status = 200, description = "Whether this server's host policy refuses container exec", body = ContainerExecAvailabilityResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Environment not found in this project"),
        (status = 500, description = "The environment could not be read")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_container_exec_availability(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    state
        .deployment_service
        .ensure_environment_in_project(project_id, environment_id)
        .await
        .map_err(Problem::from)?;

    let reason = state
        .deployment_service
        .ensure_container_exec_allowed()
        .err()
        .map(|denied| denied.to_string());
    Ok(Json(ContainerExecAvailabilityResponse {
        denied_by_host_policy: reason.is_some(),
        reason,
    }))
}

/// Run `command` in the container `record` is about, noting in `record` what
/// was found and how far the request got.
async fn run_command(
    state: &AppState,
    auth: &temps_auth::AuthContext,
    container_id: String,
    command: Vec<String>,
    timeout_seconds: u64,
    record: &mut ContainerAccessAudit,
) -> Result<ContainerExecResult, Problem> {
    if command.is_empty() {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Command")
            .with_detail("Command cannot be empty"));
    }
    let requested = RequestedContainer {
        project_id: record.project_id,
        environment_id: record.environment_id,
        container_id,
    };
    let container =
        verify_container_exec_access(state, auth, requested, |found| record.found(found)).await?;
    let operations = state
        .deployment_service
        .container_exec_operations(container.node_id)
        .await
        .map_err(Problem::from)?;
    record.reached_container = true;
    let result = operations
        .exec(&container.container_id, command, timeout_seconds)
        .await
        .map_err(Problem::from)?;
    record.exit_code = result.exit_code;
    Ok(result)
}

/// Open a terminal in the container `record` is about, noting in `record`
/// what was found and how far the request got.
async fn open_terminal(
    state: &AppState,
    auth: &temps_auth::AuthContext,
    container_id: String,
    record: &mut ContainerAccessAudit,
) -> Result<TerminalSession, Problem> {
    let requested = RequestedContainer {
        project_id: record.project_id,
        environment_id: record.environment_id,
        container_id,
    };
    let container =
        verify_container_exec_access(state, auth, requested, |found| record.found(found)).await?;
    let operations = state
        .deployment_service
        .container_exec_operations(container.node_id)
        .await
        .map_err(Problem::from)?;
    record.reached_container = true;
    operations
        .open_terminal(container.container_id)
        .await
        .map_err(Problem::from)
}

/// One-shot command execution in a container
#[utoipa::path(
    tag = "Containers",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/exec",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID"),
    ),
    request_body = ContainerExecRequest,
    responses(
        (status = 200, description = "Command executed", body = ContainerExecResponse),
        (status = 400, description = "Exec not enabled for this project"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or a host policy denies `container_exec` on this server or on the container's node (`code`: `host_policy_denied`)"),
        (status = 404, description = "Container not found"),
        (status = 500, description = "Exec failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn exec_command(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id)): Path<(i32, i32, String)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<ContainerExecRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ContainersExec);

    let timeout = std::cmp::min(request.timeout_seconds.unwrap_or(30), 300);
    let mut record = ContainerAccessAudit::requested(
        ContainerAccessKind::Command,
        &auth,
        &metadata,
        project_id,
        environment_id,
        &container_id,
    );
    // The command and its record run on a task of their own, so a client that
    // disconnects cannot leave a command that ran without its record.
    let result = run_to_completion(
        format!("run a command in container {}", record.container_id),
        async move {
            let result = run_command(
                &state,
                &auth,
                container_id,
                request.command,
                timeout,
                &mut record,
            )
            .await;
            if let Ok(result) = &result {
                info!(
                    container_id = %record.container_id,
                    user = %auth.user_id(),
                    node_id = ?record.node_id,
                    exit_code = ?result.exit_code,
                    "Container exec completed"
                );
            }
            record
                .write(state.audit_service.as_ref(), result.as_ref().err())
                .await;
            result
        },
    )
    .await?;

    Ok(Json(ContainerExecResponse {
        exit_code: result.exit_code,
        stdout: result.stdout,
        stderr: result.stderr,
    }))
}

/// Persistent terminal session via WebSocket (xterm.js compatible)
///
/// Protocol:
/// - Client sends binary frames -> written to container stdin (PTY)
/// - Server sends binary frames -> raw PTY output for xterm.js
/// - Client sends text `{"type":"resize","cols":N,"rows":N}` -> resize PTY
/// - Server sends text `{"type":"exit","code":N}` when exec ends
/// - Server sends text `{"type":"error","message":"..."}` when a worker
///   accepted the terminal but could not start its shell
///
/// Sessions end after 15 minutes without client input. A shell whose client
/// disconnects is hung up (SIGHUP), not left running.
#[utoipa::path(
    tag = "Containers",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/terminal",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID"),
    ),
    responses(
        (status = 101, description = "WebSocket connection established for terminal"),
        (status = 400, description = "Exec not enabled"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or a host policy denies `container_exec` on this server or on the container's node (`code`: `host_policy_denied`)"),
        (status = 404, description = "Container not found"),
        (status = 500, description = "The terminal could not be opened"),
        (status = 502, description = "The container's node did not open the terminal"),
        (status = 504, description = "The container's node did not answer in time"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn container_terminal(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id)): Path<(i32, i32, String)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, Problem> {
    let authenticated_at = chrono::Utc::now();
    // Checked before any work; a refusal is recorded below like any other.
    let origin = validate_websocket_origin(&headers);
    permission_guard!(auth, ContainersExec);

    let mut record = ContainerAccessAudit::requested(
        ContainerAccessKind::Terminal,
        &auth,
        &metadata,
        project_id,
        environment_id,
        &container_id,
    );
    let access = terminal_access::TerminalAccess {
        state: state.clone(),
        caller: auth.clone(),
        authenticated_at,
        requested: RequestedContainer {
            project_id,
            environment_id,
            container_id: container_id.clone(),
        },
    };
    // Before the upgrade: a worker whose own host policy denies
    // `container_exec` (ADR-135), or one that cannot be reached, is answered
    // with a typed error instead of a WebSocket that opens and closes. On a
    // task of its own, so an opened terminal always has its record.
    let terminal = run_to_completion(
        format!("open a terminal in container {}", record.container_id),
        async move {
            let result = match origin {
                Ok(()) => open_terminal(&state, &auth, container_id, &mut record).await,
                Err(problem) => Err(problem),
            };
            if result.is_ok() {
                info!(
                    container_id = %record.container_id,
                    user = %auth.user_id(),
                    node_id = ?record.node_id,
                    "Terminal session opened"
                );
            }
            record
                .write(state.audit_service.as_ref(), result.as_ref().err())
                .await;
            result
        },
    )
    .await?;

    Ok(ws.on_upgrade(move |socket| terminal.serve(socket, access.ended())))
}

#[cfg(test)]
mod audit_tests;

#[cfg(test)]
mod availability_tests;

#[cfg(test)]
mod terminal_access_tests;

#[cfg(test)]
mod terminal_capability_tests;

#[cfg(test)]
mod terminal_tests;

#[cfg(test)]
mod tests {

    /// A cross-origin page must not be able to open this socket with the
    /// user's cookie (browsers apply no CORS to WebSocket handshakes), so the
    /// Origin check has to run before any lookup or upgrade work.
    #[test]
    fn websocket_handlers_validate_origin_before_any_work() {
        let source = include_str!("container_exec.rs");
        let name = "container_terminal";
        let start = source
            .find(&format!("pub async fn {name}("))
            .unwrap_or_else(|| panic!("{name} handler not found in source"));
        let body_start = start + source[start..].find(") -> ").unwrap_or(0);
        let body = &source[body_start..];
        let check = body
            .find("validate_websocket_origin(&headers)")
            .unwrap_or_else(|| panic!("{name} must call validate_websocket_origin"));
        let first_await = body.find(".await").unwrap_or(usize::MAX);
        assert!(
            check < first_await,
            "{name} must validate the Origin before its first await"
        );
    }

    /// The exec routes are part of the published API, so generated clients
    /// have them. Their request and response are named for containers: the
    /// sandbox API publishes its own `ExecResponse`, with another shape, and
    /// two schemas of one name would silently become one.
    #[test]
    fn the_exec_routes_and_their_schemas_are_in_the_api_document() {
        use utoipa::OpenApi;
        let document =
            serde_json::to_value(crate::handlers::deployments::DeploymentsApiDoc::openapi())
                .expect("the document serializes");
        let base = "/projects/{project_id}/environments/{environment_id}";
        for (path, method) in [
            (format!("{base}/container-exec"), "get"),
            (format!("{base}/containers/{{container_id}}/exec"), "post"),
            (
                format!("{base}/containers/{{container_id}}/terminal"),
                "get",
            ),
        ] {
            assert!(
                document["paths"][&path][method].is_object(),
                "{method} {path} is not documented"
            );
        }
        let schemas = document["components"]["schemas"]
            .as_object()
            .expect("schemas");
        for schema in [
            "ContainerExecAvailabilityResponse",
            "ContainerExecRequest",
            "ContainerExecResponse",
        ] {
            assert!(schemas.contains_key(schema), "{schema}");
        }
        assert!(!schemas.contains_key("ExecResponse"));
        assert!(!schemas.contains_key("ExecRequest"));
        // A terminal the worker refuses or cannot open is an HTTP answer.
        let terminal = &document["paths"][format!("{base}/containers/{{container_id}}/terminal")]
            ["get"]["responses"];
        for status in ["101", "403", "502", "504"] {
            assert!(terminal[status].is_object(), "{status}");
        }
    }

    /// POST an exec request as an administrator to a server with
    /// `host_policy`, against a database with no containers.
    async fn exec_as_admin(
        db: std::sync::Arc<sea_orm::DatabaseConnection>,
        host_policy: temps_host_policy::LocalHostPolicy,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let temp_dir = std::env::temp_dir().join(format!("exec-policy-{}", uuid::Uuid::new_v4()));
        let state = crate::handlers::deployments::tests::create_test_app_state_with_host_policy(
            db,
            temp_dir,
            host_policy,
        )
        .await;
        let app = axum::Router::new()
            .route(
                "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/exec",
                axum::routing::post(super::exec_command),
            )
            .with_state(state);
        let mut request =
            axum::http::Request::post("/projects/1/environments/2/containers/abc/exec")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"command":["id"]}"#))
                .unwrap();
        request
            .extensions_mut()
            .insert(crate::handlers::deployments::tests::create_test_auth_context());
        request
            .extensions_mut()
            .insert(super::audit_tests::metadata());
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// ADR-135: with `container_exec` denied, the request is a typed 403 that
    /// names the capability and this server, before the container is even
    /// looked up. Without the file the same request passes the policy and
    /// reaches the lookup (a 404 here: there is no such container).
    #[tokio::test]
    async fn a_host_policy_that_denies_container_exec_refuses_before_any_lookup() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Skipping exec host policy test: no test database");
            return;
        };
        let denying = temps_host_policy::LocalHostPolicy::control_plane(std::sync::Arc::new(
            temps_host_policy::HostPolicy::from_denials(
                [temps_host_policy::HostCapability::ContainerExec],
                temps_host_policy::ComposePins::default(),
            ),
        ));
        let (status, body) = exec_as_admin(test_db.connection_arc(), denying).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "host_policy_denied");
        assert_eq!(body["capability"], "container_exec");
        assert_eq!(body["node"], "control-plane");

        let (status, body) = exec_as_admin(
            test_db.connection_arc(),
            temps_host_policy::LocalHostPolicy::unrestricted(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{body}");
        assert_ne!(body["code"], "host_policy_denied");
    }

    /// Live mutual-TLS check of the terminal **WebSocket** transport (ADR-020
    /// WS-2.1). The terminal proxy dials the agent with tokio-tungstenite (not
    /// reqwest), so this exercises that distinct stack: a rustls `Connector`
    /// built from a CA-signed client identity, the TLS handshake, and the WS
    /// upgrade. A bogus container id is fine — any completed HTTP response (even
    /// 4xx) proves TLS + client-cert auth succeeded; only a transport/TLS error
    /// means mTLS failed. Skips unless `TEMPS_MTLS_*` is set; run inside a
    /// cluster container that can reach the agent.
    #[tokio::test]
    async fn test_terminal_ws_mtls_live() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use std::io::BufReader;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;

        let (url, token, cert, key, ca) = match (
            std::env::var("TEMPS_MTLS_WS_URL"),
            std::env::var("TEMPS_MTLS_TOKEN"),
            std::env::var("TEMPS_MTLS_CERT"),
            std::env::var("TEMPS_MTLS_KEY"),
            std::env::var("TEMPS_MTLS_CA"),
        ) {
            (Ok(u), Ok(t), Ok(c), Ok(k), Ok(a)) => (u, t, c, k, a),
            _ => {
                eprintln!("TEMPS_MTLS_* not set — skipping terminal WS mTLS live test");
                return;
            }
        };
        // Tests don't run the CLI bootstrap that installs the crypto provider.
        temps_core::tls_provider::install_default();

        let cert_pem = std::fs::read(&cert).expect("read client cert");
        let key_pem = std::fs::read(&key).expect("read client key");
        let ca_pem = std::fs::read(&ca).expect("read cluster CA");

        let cert_chain: Vec<CertificateDer<'static>> =
            rustls_pemfile::certs(&mut BufReader::new(&cert_pem[..]))
                .collect::<Result<_, _>>()
                .expect("parse cert chain");
        let pkey: PrivateKeyDer<'static> =
            rustls_pemfile::private_key(&mut BufReader::new(&key_pem[..]))
                .expect("parse key")
                .expect("key present");
        let mut roots = rustls::RootCertStore::empty();
        for c in rustls_pemfile::certs(&mut BufReader::new(&ca_pem[..])) {
            roots.add(c.expect("parse CA")).expect("add CA root");
        }
        let cfg = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_client_auth_cert(cert_chain, pkey)
            .expect("build client config");

        let mut req = url.as_str().into_client_request().expect("build request");
        req.headers_mut().insert(
            AUTHORIZATION,
            format!("Bearer {}", token).parse().expect("auth header"),
        );

        let connector = tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(cfg));
        let res =
            tokio_tungstenite::connect_async_tls_with_config(req, None, false, Some(connector))
                .await;
        match res {
            Ok(_) => eprintln!("✓ terminal WS mTLS: handshake + upgrade OK ({url})"),
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => eprintln!(
                "✓ terminal WS mTLS: TLS + client-cert auth OK, agent returned HTTP {} ({url})",
                resp.status()
            ),
            Err(e) => panic!("terminal WS mTLS FAILED at transport/TLS layer: {e}"),
        }
    }
}
