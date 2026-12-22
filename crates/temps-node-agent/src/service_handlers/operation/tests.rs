// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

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
            (Method::GET, ["containers", id, "json"]) if *id == NAME || *id == canonical_id() => {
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
    let (status, body) = call(app(docker, denied), NAME, operation).await;
    server.abort();
    let execs = daemon.execs.lock().unwrap().clone();
    (status, body, execs)
}

fn drop_node() -> Value {
    json!({"name": "drop_cluster_node", "node_name": "postgres-orders-2", "force": false})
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
            let (status, body, execs) = ask(service_labels(NAME), denied, operation.clone()).await;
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
    for name in [&service, &other] {
        let _ = docker
            .remove_container(
                name,
                Some(RemoveContainerOptionsBuilder::new().force(true).build()),
            )
            .await;
    }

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
