// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `POST /agent/services/operation`: run one managed-service operation in its
//! container (ADR-135 §5).
//!
//! The control plane names an operation; this agent validates its parameters
//! and builds the command itself, so what runs is always a command this
//! binary ships. That is why the route is not behind the `container_exec` gate
//! as a whole. While this worker's host policy denies `container_exec`, the
//! container must also be one this node recognizes as a managed service from
//! its own Docker: the labels never decide what may run, only where.

use super::*;
use crate::host_policy_gate::{refusal, HostPolicyGate};
use bollard::models::ContainerInspectResponse;
use temps_sandbox_providers::docker::SANDBOX_CONTAINER_LABEL;
use temps_service_protocol::{ServiceOperation, ServiceOperationRefusal, SERVICE_OPERATION_PATH};

/// [`temps_service_protocol::ServiceOperationRequest`] before its operation is
/// read, so one this agent does not know gets an answer that says so.
#[derive(serde::Deserialize)]
pub struct ReceivedOperation {
    container_name: String,
    operation: serde_json::Value,
}

/// Run a managed-service operation in its container.
#[utoipa::path(
    tag = "Services",
    post,
    path = "/agent/services/operation",
    request_body = temps_service_protocol::ServiceOperationRequest,
    responses(
        (status = 200, description = "The operation's command ran; its exit code and output", body = AgentResponse<ServiceExecResponse>),
        (status = 400, description = "A parameter was refused; nothing ran"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "This worker's host policy denies commands in containers, and the container is not one it recognizes as a managed service; nothing ran"),
        (status = 404, description = "Service container not found"),
        (status = 409, description = "Container identity changed before exec start"),
        (status = 429, description = "Exec or capture capacity exhausted; nothing ran"),
        (status = 501, description = "This agent does not know the operation; nothing ran"),
        (status = 504, description = "Exec deadline exceeded"),
        (status = 500, description = "Exec failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn service_operation(
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    Extension(exec_gate): Extension<HostPolicyGate>,
    Json(request): Json<ReceivedOperation>,
) -> axum::response::Response {
    let ReceivedOperation {
        container_name,
        operation,
    } = request;
    let built = ServiceOperation::from_wire(operation).and_then(|operation| {
        let command = state
            .service_runtime
            .service_operation_command(&operation)?;
        Ok((operation, command))
    });
    let (operation, built) = match built {
        Ok(built) => built,
        Err(refused) => {
            let status = match refused {
                ServiceOperationRefusal::Unsupported
                | ServiceOperationRefusal::Malformed { .. } => StatusCode::NOT_IMPLEMENTED,
                ServiceOperationRefusal::InvalidParameter { .. } => StatusCode::BAD_REQUEST,
            };
            tracing::warn!(container = %container_name, reason = %refused, "Refused a managed-service operation");
            return error_response(status, refused.to_string()).into_response();
        }
    };
    tracing::info!(
        container = %container_name,
        operation = operation.name(),
        "Running a managed-service operation in its container"
    );

    let Some(docker) = state.docker.as_ref() else {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Docker client not available".to_string(),
        )
        .into_response();
    };
    let container_id = match resolve_service_container(docker, &container_name).await {
        Ok(container_id) => container_id,
        Err(response) => return response,
    };
    if let Err(denied) = exec_gate.check() {
        // The resolved ID, which the command then runs in: a container
        // recreated under the same name in between is not the one checked.
        let container = match docker
            .inspect_container(&container_id, None::<InspectContainerOptions>)
            .await
        {
            Ok(container) => container,
            Err(error) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to inspect service container '{container_name}': {error}"),
                )
                .into_response();
            }
        };
        if let Err(reason) = recognized_managed_service(&container) {
            tracing::warn!(
                container = %container_name,
                operation = operation.name(),
                %reason,
                "This worker's host policy denies commands in containers, and this one is not \
                 recognized as a managed service"
            );
            return refusal(&denied, SERVICE_OPERATION_PATH);
        }
    }

    run_in_service_container(
        docker,
        &limits,
        container_id,
        ServiceExecRequest {
            container_name,
            command: built.command,
            environment: built.environment.into_iter().collect(),
            user: built.user.map(str::to_string),
            detach: false,
        },
        cleanup_of(&operation),
    )
    .await
}

/// What becomes of the container when the end of `operation`'s command is not
/// known: Docker's answer was lost, or the control plane stopped waiting.
/// Restarting it is the only way to be sure that nothing of a command still
/// runs, which matters for one that changes the server. Looking for installed
/// tools changes nothing and ends by itself, and the console asks for it to
/// show what a backup would use: that must never interrupt the database.
fn cleanup_of(operation: &ServiceOperation) -> ExecCleanupMode {
    match operation {
        ServiceOperation::CheckBackupTools { .. } => ExecCleanupMode::Wait,
        _ => ExecCleanupMode::Restart,
    }
}

/// Why a container is not recognized as a managed service's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
enum NotAManagedService {
    #[error("it belongs to an application, a Compose stack or a sandbox")]
    OtherWorkload,
    #[error("it does not carry this agent's managed-service labels")]
    NoServiceLabels,
}

/// Whether this node's Docker says `container` is a managed service's: it
/// carries the labels this agent gives one, naming that very container, and
/// nothing that marks it as another workload. `Err` says what is wrong.
///
/// The control plane asked for the container's labels when it was created,
/// so they prove no permission. They keep a service's maintenance commands,
/// the only ones there are, out of the containers of applications, Compose
/// stacks and sandboxes.
fn recognized_managed_service(
    container: &ContainerInspectResponse,
) -> Result<(), NotAManagedService> {
    /// Labels only another kind of workload has. Docker Compose sets its own
    /// on every container it creates.
    const OTHER_WORKLOADS: [&str; 4] = [
        "com.docker.compose.project",
        "sh.temps.project_id",
        "sh.temps.deploy_id",
        SANDBOX_CONTAINER_LABEL,
    ];
    let labels = container
        .config
        .as_ref()
        .and_then(|config| config.labels.as_ref());
    if labels.is_some_and(|labels| OTHER_WORKLOADS.iter().any(|key| labels.contains_key(*key))) {
        return Err(NotAManagedService::OtherWorkload);
    }
    let name = container
        .name
        .as_deref()
        .unwrap_or_default()
        .trim_start_matches('/');
    if name.is_empty() || !created_as_managed_service(container, name) {
        return Err(NotAManagedService::NoServiceLabels);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use axum::body::Body;
    use axum::http::{Method, Request, Uri};
    use axum::routing::post;
    use axum::Router;
    use serde_json::{json, Value};
    use temps_host_policy::{ComposePins, HostCapability, HostPolicy, LocalHostPolicy};
    use tower::ServiceExt;

    use super::*;

    const NAME: &str = "postgres-orders-1";

    fn canonical_id() -> String {
        "a1".repeat(32)
    }

    /// The labels this agent gives a managed service's container.
    fn service_labels(name: &str) -> HashMap<String, String> {
        [
            ("sh.temps.managed", "true"),
            ("sh.temps.service", "true"),
            ("sh.temps.service.type", "postgres"),
            ("sh.temps.service.name", name),
        ]
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .into()
    }

    /// A Docker daemon with one container. It records every exec it is asked to
    /// create, and then fails it: what would run, and where, is the question.
    struct StubDaemon {
        labels: HashMap<String, String>,
        execs: Mutex<Vec<(String, Value)>>,
    }

    impl StubDaemon {
        async fn answer(
            State(daemon): State<Arc<Self>>,
            method: Method,
            uri: Uri,
            body: axum::body::Bytes,
        ) -> axum::response::Response {
            let path: Vec<&str> = uri
                .path()
                .split('/')
                .filter(|part| !part.is_empty() && !part.starts_with("v1."))
                .collect();
            match (method, path.as_slice()) {
                (Method::GET, ["containers", id, "json"])
                    if *id == NAME || *id == canonical_id() =>
                {
                    Json(json!({
                        "Id": canonical_id(),
                        "Name": format!("/{NAME}"),
                        "Config": {"Labels": daemon.labels},
                    }))
                    .into_response()
                }
                (Method::POST, ["containers", id, "exec"]) => {
                    let body = serde_json::from_slice(&body).unwrap();
                    daemon.execs.lock().unwrap().push((id.to_string(), body));
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"message": "stub: nothing runs"})),
                    )
                        .into_response()
                }
                _ => (
                    StatusCode::NOT_FOUND,
                    Json(json!({"message": "No such container"})),
                )
                    .into_response(),
            }
        }
    }

    fn policy(denied: bool) -> LocalHostPolicy {
        if denied {
            LocalHostPolicy::new(
                Arc::new(HostPolicy::from_denials(
                    [HostCapability::ContainerExec],
                    ComposePins::default(),
                )),
                "worker-1",
            )
        } else {
            LocalHostPolicy::unrestricted()
        }
    }

    /// The route on an agent with the real command builder.
    fn app(docker: bollard::Docker, denied: bool) -> Router {
        let state = crate::test_engines::agent_state_with_docker(
            Arc::new(temps_providers::node_runtime::ProvidersNodeRuntime),
            crate::test_engines::plugin_builder(),
            docker,
        );
        Router::new()
            .route(SERVICE_OPERATION_PATH, post(service_operation))
            .layer(Extension(Arc::new(AgentResourceLimits::new())))
            .layer(Extension(HostPolicyGate::new(
                policy(denied),
                HostCapability::ContainerExec,
            )))
            .with_state(state)
    }

    async fn call(app: Router, container: &str, operation: Value) -> (StatusCode, Value) {
        let response = app
            .oneshot(
                Request::post(SERVICE_OPERATION_PATH)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"container_name": container, "operation": operation}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// Send `operation` to an agent whose only container carries `labels`.
    /// Returns its answer and the execs its Docker was asked for.
    async fn ask(
        labels: HashMap<String, String>,
        denied: bool,
        operation: Value,
    ) -> (StatusCode, Value, Vec<(String, Value)>) {
        ask_in(NAME, labels, denied, operation).await
    }

    /// [`ask`], naming `container`.
    async fn ask_in(
        container: &str,
        labels: HashMap<String, String>,
        denied: bool,
        operation: Value,
    ) -> (StatusCode, Value, Vec<(String, Value)>) {
        let daemon = Arc::new(StubDaemon {
            labels,
            execs: Mutex::default(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new()
            .fallback(StubDaemon::answer)
            .with_state(daemon.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let docker = bollard::Docker::connect_with_http(
            &format!("http://{address}"),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        let (status, body) = call(app(docker, denied), container, operation).await;
        server.abort();
        let execs = daemon.execs.lock().unwrap().clone();
        (status, body, execs)
    }

    /// The control plane names a cluster's monitor by Docker's ID of it. A drop
    /// that arrives after the monitor was rebuilt under its name runs nowhere;
    /// one that names the container that is there runs in it.
    #[tokio::test]
    async fn an_operation_for_a_container_that_is_gone_never_runs_in_its_successor() {
        for denied in [false, true] {
            let labels = || service_labels(NAME);
            let gone = "b2".repeat(32);
            let (status, body, execs) = ask_in(&gone, labels(), denied, drop_node()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert!(!body["error"].as_str().unwrap_or_default().is_empty());
            assert!(execs.is_empty(), "{execs:?}");

            let (_, _, execs) = ask_in(&canonical_id(), labels(), denied, drop_node()).await;
            assert_eq!(execs.len(), 1, "{execs:?}");
            assert_eq!(execs[0].0, canonical_id());
        }
    }

    fn drop_node() -> Value {
        json!({"name": "drop_cluster_node", "node_name": "postgres-orders-2", "force": false})
    }

    /// A Docker daemon that runs the command to its end and then cannot say how
    /// it ended. It counts the container's restarts and stops.
    #[derive(Default)]
    struct ForgetfulDaemon {
        exec_inspected: std::sync::atomic::AtomicBool,
        interruptions: std::sync::atomic::AtomicUsize,
    }

    impl ForgetfulDaemon {
        async fn answer(
            State(daemon): State<Arc<Self>>,
            request: axum::extract::Request,
        ) -> axum::response::Response {
            use std::sync::atomic::Ordering;
            let uri = request.uri().clone();
            let path: Vec<&str> = uri
                .path()
                .split('/')
                .filter(|part| !part.is_empty() && !part.starts_with("v1."))
                .collect();
            match path.as_slice() {
                ["containers", _, "json"] => Json(json!({
                    "Id": canonical_id(),
                    "Name": format!("/{NAME}"),
                    "Config": {"Labels": service_labels(NAME)},
                }))
                .into_response(),
                ["containers", _, "exec"] => {
                    (StatusCode::CREATED, Json(json!({"Id": "exec-1"}))).into_response()
                }
                // Known before it starts, not after it ended.
                ["exec", "exec-1", "json"] => {
                    if daemon.exec_inspected.swap(true, Ordering::SeqCst) {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    Json(json!({"ContainerID": canonical_id(), "Running": false})).into_response()
                }
                ["exec", "exec-1", "start"] => {
                    // The command's output, which ends at once.
                    tokio::spawn(async move { hyper::upgrade::on(request).await.map(drop) });
                    (
                        StatusCode::SWITCHING_PROTOCOLS,
                        [("connection", "Upgrade"), ("upgrade", "tcp")],
                    )
                        .into_response()
                }
                ["containers", _, "restart" | "stop"] => {
                    daemon.interruptions.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    }

    /// The console looks for a service's backup tools before anyone asks for a
    /// backup. When Docker cannot say how that check ended, the database goes on
    /// running. A command that changes the server still has its container
    /// restarted, the only way to know nothing of it runs on.
    #[tokio::test]
    async fn looking_for_backup_tools_never_interrupts_the_service() {
        use std::sync::atomic::Ordering;
        for (operation, interruptions) in [
            (json!({"name": "check_backup_tools", "tools": "wal_g"}), 0),
            (
                json!({"name": "check_backup_tools", "tools": "mariadb_pitr"}),
                0,
            ),
            (drop_node(), 1),
        ] {
            let daemon = Arc::new(ForgetfulDaemon::default());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let router = Router::new()
                .fallback(ForgetfulDaemon::answer)
                .with_state(daemon.clone());
            let server = tokio::spawn(async move { axum::serve(listener, router).await });
            let docker = bollard::Docker::connect_with_http(
                &format!("http://{address}"),
                5,
                bollard::API_DEFAULT_VERSION,
            )
            .unwrap();

            let (status, body) = call(app(docker, false), NAME, operation.clone()).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
            let error = body["error"].as_str().unwrap_or_default();
            assert!(
                error.contains("Failed to inspect completed Docker exec"),
                "{operation}: {error}"
            );
            assert_eq!(
                error.contains("its container was left running"),
                interruptions == 0,
                "{operation}: {error}"
            );
            // The clean-up runs after the answer.
            let waited = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while daemon.interruptions.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await;
            assert_eq!(waited.is_ok(), interruptions > 0, "{operation}");
            assert_eq!(
                daemon.interruptions.load(Ordering::SeqCst),
                interruptions,
                "{operation}"
            );
            server.abort();
        }
    }

    /// Policy or not, a managed service's container gets the command this agent
    /// builds, in the container whose identity was checked.
    #[tokio::test]
    async fn a_managed_service_gets_the_command_this_agent_builds() {
        for denied in [false, true] {
            let (_, body, execs) = ask(service_labels(NAME), denied, drop_node()).await;
            let [(container, exec)] = execs.as_slice() else {
                panic!("denied={denied}: {body} {execs:?}");
            };
            assert_eq!(*container, canonical_id());
            assert_eq!(
                exec["Cmd"],
                json!([
                    "pg_autoctl",
                    "drop",
                    "node",
                    "--formation",
                    "default",
                    "--name",
                    "postgres-orders-2",
                    "--pgdata",
                    "/var/lib/postgresql/monitor"
                ])
            );
            assert_eq!(exec["User"], "postgres");
        }
    }

    /// While the policy denies `container_exec`, a container this node does not
    /// recognize as a managed service gets no command at all.
    #[tokio::test]
    async fn a_denying_worker_refuses_other_containers() {
        let with = |key: &str, value: &str| {
            let mut labels = service_labels(NAME);
            labels.insert(key.to_string(), value.to_string());
            labels
        };
        let without = |key: &str| {
            let mut labels = service_labels(NAME);
            labels.remove(key);
            labels
        };
        for labels in [
            HashMap::new(),
            without("sh.temps.managed"),
            without("sh.temps.service"),
            without("sh.temps.service.type"),
            // Another container's labels, copied.
            service_labels("postgres-orders-9"),
            // A service's labels on something else's container.
            with("com.docker.compose.project", "shop"),
            with("sh.temps.project_id", "4"),
            with("sh.temps.deploy_id", "9"),
            with(SANDBOX_CONTAINER_LABEL, "true"),
        ] {
            let context = format!("{labels:?}");
            let (status, body, execs) = ask(labels.clone(), true, drop_node()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{context}: {body}");
            assert_eq!(
                body["host_policy_denied"]["capability"], "container_exec",
                "{context}: {body}"
            );
            assert!(execs.is_empty(), "{context}: {execs:?}");

            // Without the policy the same container is served, as before.
            let (_, body, execs) = ask(labels, false, drop_node()).await;
            assert_eq!(execs.len(), 1, "{context}: {body}");
        }
    }

    /// Neither text of the sender's nor an operation this agent does not know
    /// reaches Docker, whether or not a policy is present, and the answer does
    /// not repeat what was sent.
    #[tokio::test]
    async fn what_this_agent_cannot_verify_never_runs() {
        for denied in [false, true] {
            for (operation, expected) in [
                (
                    json!({"name": "run_command", "command": ["sh", "-c", "sent-text"]}),
                    StatusCode::NOT_IMPLEMENTED,
                ),
                (
                    json!({"command": ["sh", "-c", "sent-text"]}),
                    StatusCode::NOT_IMPLEMENTED,
                ),
                // A known operation with a command of the sender's beside it.
                (
                    json!({"name": "repair_data_ownership", "command": ["sent-text"]}),
                    StatusCode::NOT_IMPLEMENTED,
                ),
                (
                    json!({"name": "drop_cluster_node", "node_name": "x; sent-text", "force": true}),
                    StatusCode::BAD_REQUEST,
                ),
                (
                    json!({"name": "check_s3_reach", "host": "$(sent-text)", "port": 443}),
                    StatusCode::BAD_REQUEST,
                ),
            ] {
                let (status, body, execs) =
                    ask(service_labels(NAME), denied, operation.clone()).await;
                assert_eq!(status, expected, "{operation}: {body}");
                assert!(!body.to_string().contains("sent-text"), "{body}");
                assert!(body.get("host_policy_denied").is_none(), "{body}");
                assert!(execs.is_empty(), "{operation}: {execs:?}");
            }
        }
    }

    /// A container that is not there keeps its 404 in the agent's envelope: the
    /// control plane tells it from a route an older agent does not have.
    #[tokio::test]
    async fn a_missing_container_is_reported_as_missing() {
        for denied in [false, true] {
            let daemon = Router::new().fallback(|| async {
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({"message": "No such container"})),
                )
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, daemon).await });
            let docker = bollard::Docker::connect_with_http(
                &format!("http://{address}"),
                5,
                bollard::API_DEFAULT_VERSION,
            )
            .unwrap();
            let (status, body) = call(app(docker, denied), NAME, drop_node()).await;
            server.abort();
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert_eq!(body["success"], false);
        }
    }

    /// On a real Docker: a denying agent runs an operation in a container with
    /// its managed-service labels and returns its exit code and output, and
    /// refuses the same operation in one without them.
    #[tokio::test]
    async fn a_denying_worker_runs_an_operation_in_a_real_service_container() {
        use bollard::models::ContainerCreateBody;
        use bollard::query_parameters::{
            CreateContainerOptionsBuilder, RemoveContainerOptionsBuilder, StartContainerOptions,
        };

        const IMAGE: &str = "busybox:1.36";
        let docker = match bollard::Docker::connect_with_local_defaults() {
            Ok(docker) if docker.ping().await.is_ok() => docker,
            _ => {
                println!("Docker not available, skipping");
                return;
            }
        };
        temps_docker_util::pull_image(&docker, temps_docker_util::PullSpec::new(IMAGE))
            .await
            .expect("pull the test image");
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let service = format!("agent-operation-{}", &suffix[..12]);
        let other = format!("{service}-other");
        // On a task of its own: whatever fails or panics in it, the containers it
        // created are removed before the test ends.
        let ran = tokio::spawn({
            let (docker, service, other) = (docker.clone(), service.clone(), other.clone());
            async move {
                for (name, labels) in [
                    (&service, service_labels(&service)),
                    (&other, HashMap::new()),
                ] {
                    docker
                        .create_container(
                            Some(CreateContainerOptionsBuilder::new().name(name).build()),
                            ContainerCreateBody {
                                image: Some(IMAGE.to_string()),
                                cmd: Some(vec!["sleep".to_string(), "120".to_string()]),
                                labels: Some(labels),
                                ..Default::default()
                            },
                        )
                        .await
                        .expect("create a test container");
                    docker
                        .start_container(name, None::<StartContainerOptions>)
                        .await
                        .expect("start a test container");
                }

                let check = || json!({"name": "check_backup_tools", "tools": "wal_g"});
                let served = call(app(docker.clone(), true), &service, check()).await;
                let refused = call(app(docker.clone(), true), &other, check()).await;
                let unrestricted = call(app(docker.clone(), false), &other, check()).await;
                (served, refused, unrestricted)
            }
        })
        .await;
        let mut left_behind = Vec::new();
        for name in [&service, &other] {
            let options = RemoveContainerOptionsBuilder::new().force(true).build();
            match docker.remove_container(name, Some(options)).await {
                // Not created: the setup failed before it.
                Ok(())
                | Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => {}
                Err(error) => left_behind.push(format!("{name}: {error}")),
            }
        }
        let (served, refused, unrestricted) = ran.expect("the operations ran");
        assert!(left_behind.is_empty(), "not removed: {left_behind:?}");

        // The image has no wal-g: the command ran and said so.
        for (status, body) in [served, unrestricted] {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["data"]["exit_code"], 1, "{body}");
        }
        assert_eq!(refused.0, StatusCode::FORBIDDEN, "{}", refused.1);
        assert_eq!(
            refused.1["host_policy_denied"]["capability"],
            "container_exec"
        );
    }
}
