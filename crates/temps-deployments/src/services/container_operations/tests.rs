// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use temps_test_containers::TestContainerExt;
use testcontainers::{runners::AsyncRunner, ContainerAsync, GenericImage, ImageExt};

/// A sleeping container, removed when dropped however its test ends, or
/// `None` without Docker.
async fn sleeping_container() -> Option<(Arc<bollard::Docker>, ContainerAsync<GenericImage>)> {
    let docker = bollard::Docker::connect_with_defaults().ok()?;
    if docker.ping().await.is_err() {
        println!("Docker not available, skipping");
        return None;
    }
    let container = GenericImage::new("busybox", "1.36")
        .with_cmd(["sleep", "300"])
        .with_test_labels()
        .start()
        .await
        .expect("start the test container");
    Some((Arc::new(docker), container))
}

async fn open_local_terminal(
    operations: &LocalContainerOperations,
    container_id: &str,
) -> (TerminalSession, String) {
    let terminal = operations
        .open_terminal(container_id.to_string())
        .await
        .unwrap_or_else(|error| panic!("open the terminal: {error}"));
    let TerminalBackend::Local(local) = &terminal.0 else {
        panic!("a local container opened a remote terminal");
    };
    let exec_id = local.shell.exec_id.clone();
    (terminal, exec_id)
}

/// An exit code, not only "not running": the shell may be yet to start.
async fn exit_code(docker: &bollard::Docker, exec_id: &str) -> Option<i64> {
    docker
        .inspect_exec(exec_id)
        .await
        .expect("inspect the shell")
        .exit_code
}

/// A browser with a terminal open, its shell showing a prompt. Its access
/// ends when `access_ended` says so.
async fn open_in_browser(
    terminal: TerminalSession,
    access_ended: impl Future<Output = String> + Send + 'static,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let terminal = Arc::new(std::sync::Mutex::new(Some((terminal, access_ended))));
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(move |ws: axum::extract::ws::WebSocketUpgrade| async move {
            let (terminal, access_ended) =
                terminal.lock().expect("lock").take().expect("one browser");
            ws.on_upgrade(move |socket| terminal.serve(socket, access_ended))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (mut browser, _) = tokio_tungstenite::connect_async(format!("ws://{address}/"))
        .await
        .expect("connect");
    // Bytes: a shell that is already over is told in text.
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), browser.next())
        .await
        .expect("the shell prints a prompt");
    assert!(
        matches!(
            first,
            Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(_)))
        ),
        "{first:?}"
    );
    browser
}

/// A browser that leaves while its terminal opens, or during the upgrade,
/// drops the session without ever serving it.
#[tokio::test]
async fn a_local_terminal_dropped_before_it_is_served_ends_its_shell() {
    let Some((docker, container)) = sleeping_container().await else {
        return;
    };
    let operations = local_operations(docker.as_ref().clone());
    let (terminal, exec_id) = open_local_terminal(&operations, container.id()).await;

    drop(terminal);

    let mut ended = false;
    for _ in 0..100 {
        ended = exit_code(&docker, &exec_id).await.is_some();
        if ended {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(ended, "the shell must end with its terminal");
}

/// Nothing hangs a shell up once this process is gone, so an exit closes
/// its terminals and waits for their shells, whichever way it comes.
#[tokio::test]
async fn an_exit_waits_until_the_shells_of_its_terminals_have_ended() {
    const EXIT_WAITS: std::time::Duration = std::time::Duration::from_secs(20);
    let Some((docker, container)) = sleeping_container().await else {
        return;
    };
    type Signal = fn(&HandoffGates) -> &temps_core::ReleaseSignal;
    let exits: [(&str, Signal); 2] = [
        ("shutdown", |gates| &gates.drain),
        ("handoff", |gates| &gates.stop),
    ];
    for (exit, signal) in exits {
        let gates = HandoffGates::standalone();
        let operations = local_operations(docker.as_ref().clone()).with_exit(gates.clone());
        let (open, open_exec) = open_local_terminal(&operations, container.id()).await;
        let mut browser = open_in_browser(open, std::future::pending()).await;
        // Open and never served, as while its audit record is written.
        let (_unserved, unserved_exec) = open_local_terminal(&operations, container.id()).await;
        // Closed a moment earlier, its hang-up still under way.
        let (closed, closed_exec) = open_local_terminal(&operations, container.id()).await;
        drop(closed);
        assert_eq!(exit_code(&docker, &open_exec).await, None, "{exit}");

        let outstanding = signal(&gates).release(EXIT_WAITS).await;

        assert!(outstanding.is_empty(), "{exit}: {outstanding:?}");
        assert!(
            exit_code(&docker, &open_exec).await.is_some(),
            "{exit}: the shell of an open terminal must not outlive the server"
        );
        assert!(
            exit_code(&docker, &closed_exec).await.is_some(),
            "{exit}: a hang-up under way must finish"
        );
        assert!(
            exit_code(&docker, &unserved_exec).await.is_some(),
            "{exit}: a shell must not have to be served to be ended"
        );
        assert!(last_text(&mut browser).await.contains("server is stopping"));

        // Nothing waits for it any more, so nothing new is started.
        let Err(error) = operations.open_terminal(container.id().to_string()).await else {
            panic!("{exit}: a shell was started during the exit");
        };
        assert!(error.to_string().contains("stopping"), "{error}");
    }
}

/// A worker's shell ends with this server's connection to it. An exit closes
/// that itself, and says why, instead of leaving it to the end of the process.
#[tokio::test]
async fn an_exit_closes_the_terminals_on_workers() {
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    type Signal = fn(&HandoffGates) -> &temps_core::ReleaseSignal;
    let exits: [(&str, Signal); 2] = [
        ("shutdown", |gates| &gates.drain),
        ("handoff", |gates| &gates.stop),
    ];
    for (exit, signal) in exits {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // Its shell shows a prompt and runs until the connection closes.
        let worker = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut shell = tokio_tungstenite::accept_async(socket).await.unwrap();
            shell
                .send(WsMessage::Binary(b"$ ".to_vec().into()))
                .await
                .unwrap();
            while let Some(Ok(_)) = shell.next().await {}
        });
        let gates = HandoffGates::standalone();
        let operations = remote_operations(address).with_exit(gates.clone());
        let terminal = operations
            .open_terminal("replica-1".to_string())
            .await
            .unwrap_or_else(|error| panic!("{exit}: {error}"));
        let mut browser = open_in_browser(terminal, std::future::pending()).await;

        let release = signal(&gates).release(std::time::Duration::from_secs(20));
        let (outstanding, told) = tokio::join!(release, last_text(&mut browser));

        assert!(outstanding.is_empty(), "{exit}: {outstanding:?}");
        assert!(told.contains("server is stopping"), "{exit}: {told}");
        tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .unwrap_or_else(|_| panic!("{exit}: the worker's side must be closed"))
            .unwrap();

        let Err(error) = operations.open_terminal("replica-1".to_string()).await else {
            panic!("{exit}: a terminal was opened during the exit");
        };
        assert!(error.to_string().contains("stopping"), "{error}");
    }
}

/// The last text a terminal sent before its connection was closed.
async fn last_text(
    browser: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> String {
    let mut last = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(Ok(message)) = browser.next().await {
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                last = text.to_string();
            }
        }
    })
    .await
    .expect("the terminal is closed");
    last
}

/// Whoever loses access is told so and loses the shell with it, however
/// their client behaves.
#[tokio::test]
async fn a_local_terminal_ends_with_its_caller_s_access() {
    let Some((docker, container)) = sleeping_container().await else {
        return;
    };
    let operations = local_operations(docker.as_ref().clone());
    let (terminal, exec_id) = open_local_terminal(&operations, container.id()).await;
    let (revoke, revoked) = tokio::sync::oneshot::channel::<String>();
    let mut browser = open_in_browser(terminal, async { revoked.await.expect("a reason") }).await;
    assert_eq!(exit_code(&docker, &exec_id).await, None);

    revoke
        .send("Exec was turned off.".to_string())
        .expect("revoke");

    let event: serde_json::Value =
        serde_json::from_str(&last_text(&mut browser).await).expect("an event");
    assert_eq!(event["type"], "error", "{event}");
    assert_eq!(event["message"], "Exec was turned off.", "{event}");
    let mut ended = false;
    for _ in 0..50 {
        ended = exit_code(&docker, &exec_id).await.is_some();
        if ended {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(ended, "the shell must end with the caller's access");
}

/// Docker keeps an exec running when its client goes away, so a closed
/// browser tab would leave its shell and its commands in the container.
#[tokio::test]
async fn closing_a_local_terminal_ends_what_it_was_running() {
    let Some((docker, container)) = sleeping_container().await else {
        return;
    };
    let operations = local_operations(docker.as_ref().clone());
    let (terminal, _) = open_local_terminal(&operations, container.id()).await;
    let mut browser = open_in_browser(terminal, std::future::pending()).await;
    browser
        .send(tokio_tungstenite::tungstenite::Message::Binary(
            // By path: busybox runs a bare `sleep` inside the shell.
            "/bin/sleep 251\n".into(),
        ))
        .await
        .expect("type");
    let running = || async {
        docker
            .top_processes(
                container.id(),
                None::<bollard::query_parameters::TopOptions>,
            )
            .await
            .expect("list processes")
            .processes
            .unwrap_or_default()
            .iter()
            .any(|process| process.iter().any(|field| field.contains("sleep 251")))
    };
    let mut started = false;
    for _ in 0..50 {
        started = running().await;
        if started {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    drop(browser);
    let mut ended = false;
    for _ in 0..50 {
        ended = !running().await;
        if ended {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(started, "the command must run while the terminal is open");
    assert!(ended, "the command must end with its terminal");
}

/// A worker's agent that answers one terminal handshake with `status_line`
/// and, when given, the host policy denial header. The body follows the
/// headers only once the client has given up on it, as it can on a real
/// network: the handshake error then does not hold it.
async fn refusing_worker(
    status_line: &'static str,
    denial: Option<&'static str>,
) -> (
    std::net::SocketAddr,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let body = r#"{"success":false,"error":"no"}"#;
    let header = denial
        .map(|denial| {
            format!(
                "{}: {denial}\r\n",
                temps_host_policy::HOST_POLICY_DENIED_HEADER
            )
        })
        .unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {status_line}\r\n{header}content-length: {}\r\n\r\n",
        body.len()
    );
    let (client_done, wait_for_client) = tokio::sync::oneshot::channel::<()>();
    let worker = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let _ = socket.read(&mut request).await.unwrap();
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();
        let _ = wait_for_client.await;
        let _ = socket.write_all(body.as_bytes()).await;
    });
    (address, client_done, worker)
}

const WORKER_DENIES_EXEC: &str = r#"{"capability":"container_exec","node":"worker-1"}"#;
const NEWER_CAPABILITY: &str = r#"{"capability":"something_newer","node":"worker-1"}"#;

/// ADR-135: a worker that refuses a terminal because of its host policy
/// is recognised however the response reaches the client. Any other
/// failed handshake is not a refusal.
#[tokio::test]
async fn a_worker_host_policy_refusal_is_read_from_the_terminal_handshake() {
    async fn refused_with(
        status_line: &'static str,
        denial: Option<&'static str>,
    ) -> Option<WorkerTerminalRefusal> {
        let (address, client_done, worker) = refusing_worker(status_line, denial).await;
        let error = tokio_tungstenite::connect_async(format!("ws://{address}/"))
            .await
            .unwrap_err();
        let _ = client_done.send(());
        worker.await.unwrap();
        worker_host_policy_refusal(&error)
    }

    assert_eq!(
        refused_with("403 Forbidden", Some(WORKER_DENIES_EXEC)).await,
        Some(WorkerTerminalRefusal::Denied(
            temps_host_policy::HostPolicyDenied {
                capability: temps_host_policy::HostCapability::ContainerExec,
                node: "worker-1".to_string(),
            }
        ))
    );

    // Bad credentials are not a policy refusal.
    assert_eq!(refused_with("401 Unauthorized", None).await, None);

    // A capability only a newer worker knows, or no reason at all: still
    // a refusal.
    for unreadable in [Some(NEWER_CAPABILITY), Some("not json"), None] {
        assert_eq!(
            refused_with("403 Forbidden", unreadable).await,
            Some(WorkerTerminalRefusal::Unreadable)
        );
    }
}

fn remote_operations(agent: std::net::SocketAddr) -> RemoteContainerOperations {
    RemoteContainerOperations::new(
        7,
        "worker-1".to_string(),
        Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                format!("http://{agent}"),
                "token".to_string(),
                "worker-1".to_string(),
            )
            .expect("building the client does not connect"),
        ),
        reqwest::Client::new(),
        None,
    )
}

/// ADR-135: when only the worker's host policy denies `container_exec`,
/// opening a terminal fails with the typed refusal naming that worker,
/// before the caller's WebSocket exists. The handler opens the terminal
/// before it upgrades, so the caller gets the same `403` as for an exec.
#[tokio::test]
async fn a_terminal_the_worker_refuses_is_a_typed_refusal_before_any_upgrade() {
    async fn opened_against(
        status_line: &'static str,
        denial: Option<&'static str>,
    ) -> DeploymentError {
        let (address, client_done, worker) = refusing_worker(status_line, denial).await;
        let outcome = remote_operations(address)
            .open_terminal("replica-1".to_string())
            .await;
        let _ = client_done.send(());
        worker.await.unwrap();
        match outcome {
            Ok(_) => panic!("a refused handshake must not yield a terminal"),
            Err(error) => error,
        }
    }

    match opened_against("403 Forbidden", Some(WORKER_DENIES_EXEC)).await {
        DeploymentError::HostPolicyDenied { source } => {
            assert_eq!(
                source.capability,
                temps_host_policy::HostCapability::ContainerExec
            );
            assert_eq!(source.node, "worker-1");
        }
        other => panic!("expected the worker's host policy refusal, got {other:?}"),
    }

    // A refusal whose reason cannot be read is still a refusal by that
    // worker.
    match opened_against("403 Forbidden", Some(NEWER_CAPABILITY)).await {
        DeploymentError::WorkerTerminalRefused { container_id, node } => {
            assert_eq!(container_id, "replica-1");
            assert_eq!(node, "worker-1");
        }
        other => panic!("expected a refused terminal, got {other:?}"),
    }

    // Bad credentials and a missing container are a worker that could
    // not open the terminal, not a policy refusal.
    for (status_line, status) in [("401 Unauthorized", "401"), ("404 Not Found", "404")] {
        match opened_against(status_line, None).await {
            DeploymentError::WorkerTerminalUnavailable { node, reason, .. } => {
                assert_eq!(node, "worker-1");
                assert!(reason.contains(status), "{reason}");
            }
            other => panic!("expected an unavailable worker, got {other:?}"),
        }
    }
}

/// What the caller is told about a worker that could not be reached
/// names the worker and the kind of failure, never the address that was
/// dialled or the token sent to it.
#[tokio::test]
async fn an_unreachable_worker_is_reported_without_its_address_or_token() {
    // A port nothing listens on: bound, then released.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);

    let error = match remote_operations(address)
        .open_terminal("replica-1".to_string())
        .await
    {
        Ok(_) => panic!("nothing listens there"),
        Err(error) => error,
    };
    assert!(
        matches!(error, DeploymentError::WorkerTerminalUnavailable { .. }),
        "{error:?}"
    );
    let told = error.to_string();
    assert!(told.contains("worker-1"), "{told}");
    assert!(!told.contains(&address.port().to_string()), "{told}");
    assert!(!told.contains("127.0.0.1"), "{told}");
    assert!(!told.contains("token"), "{told}");
}

/// A worker that accepts the connection and then says nothing fails the
/// request at the deadline instead of holding it open.
#[tokio::test]
async fn a_worker_that_never_answers_the_handshake_times_out() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let silent = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        // Held open, never answered.
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        drop(socket);
    });
    let mut operations = remote_operations(address);
    operations.terminal_connect_timeout = std::time::Duration::from_millis(200);

    let error = match operations.open_terminal("replica-1".to_string()).await {
        Ok(_) => panic!("the worker never answered"),
        Err(error) => error,
    };
    silent.abort();
    match error {
        DeploymentError::WorkerTerminalTimeout { node, .. } => assert_eq!(node, "worker-1"),
        other => panic!("expected a timeout, got {other:?}"),
    }
}

/// A worker that accepts the handshake yields a terminal to relay.
#[tokio::test]
async fn a_terminal_the_worker_accepts_is_opened() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let worker = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut path = String::new();
        let callback = |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                        response| {
            path = request.uri().path().to_string();
            Ok(response)
        };
        let _stream = tokio_tungstenite::accept_hdr_async(socket, callback)
            .await
            .unwrap();
        path
    });
    let opened = remote_operations(address)
        .open_terminal("replica-1".to_string())
        .await;
    assert!(opened.is_ok(), "{:?}", opened.err());
    assert_eq!(
        worker.await.unwrap(),
        "/agent/containers/replica-1/terminal"
    );
}

fn local_operations(docker: bollard::Docker) -> LocalContainerOperations {
    let docker = Arc::new(docker);
    LocalContainerOperations::new(
        docker.clone(),
        Arc::new(temps_deployment_logs::DockerLogService::new(Arc::new(
            temps_core::DockerHandle::disabled("test", "no Docker in this test"),
        ))),
        Arc::new(temps_deployer::docker::DockerRuntime::new(
            docker,
            false,
            "test-network".to_string(),
        )),
    )
}

#[tokio::test]
async fn exec_on_an_unreachable_daemon_fails_at_exec_creation() {
    let docker =
        bollard::Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
            .expect("building the client does not connect");
    let error = local_operations(docker)
        .exec("replica-1", vec!["true".to_string()], 5)
        .await
        .expect_err("no daemon answers on that port");
    assert!(
        matches!(
            &error,
            DeploymentError::ContainerOperation { container_id, operation: "exec creation", .. }
                if container_id == "replica-1"
        ),
        "{error:?}"
    );
}

/// Output is separated and uncapped, the exit code comes back, and an exec
/// that outlasts its timeout is the typed timeout error.
#[tokio::test]
async fn exec_captures_output_and_reports_its_timeout() {
    use bollard::query_parameters::{
        CreateContainerOptionsBuilder, RemoveContainerOptions, StartContainerOptions,
    };

    let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
        println!("Docker not available, skipping");
        return;
    };
    if docker.ping().await.is_err() {
        println!("Docker not available, skipping");
        return;
    }
    temps_docker_util::pull_image(&docker, temps_docker_util::PullSpec::new("busybox:1.36"))
        .await
        .expect("pull the test image");
    let name = format!("temps-exec-test-{}", uuid::Uuid::new_v4().simple());
    docker
        .create_container(
            Some(CreateContainerOptionsBuilder::new().name(&name).build()),
            bollard::models::ContainerCreateBody {
                image: Some("busybox:1.36".to_string()),
                cmd: Some(vec!["sleep".to_string(), "300".to_string()]),
                ..Default::default()
            },
        )
        .await
        .expect("create the test container");
    if let Err(error) = docker
        .start_container(&name, None::<StartContainerOptions>)
        .await
    {
        // The panic ends the test before its own cleanup can run.
        let _ = docker
            .remove_container(
                &name,
                Some(RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;
        panic!("start the test container {name}: {error}");
    }

    let operations = local_operations(docker.clone());
    let sh = |script: &str| vec!["sh".to_string(), "-c".to_string(), script.to_string()];
    let finished = operations
        .exec(&name, sh("echo out; echo err >&2; exit 6"), 30)
        .await;
    let timed_out = operations.exec(&name, sh("sleep 60"), 1).await;
    let _ = docker
        .remove_container(
            &name,
            Some(RemoveContainerOptions {
                force: true,
                v: true,
                ..Default::default()
            }),
        )
        .await;

    let finished = finished.expect("exec");
    assert_eq!(finished.exit_code, Some(6));
    assert_eq!(finished.stdout, "out\n");
    assert_eq!(finished.stderr, "err\n");
    assert!(
        matches!(
            &timed_out,
            Err(DeploymentError::ContainerExecTimeout { container_id, timeout_seconds: 1 })
                if container_id == &name
        ),
        "{timed_out:?}"
    );
}

#[test]
fn terminal_url_maps_http_schemes() {
    assert_eq!(
        terminal_base("http://10.0.0.2:3100").expect("http URL"),
        "ws://10.0.0.2:3100"
    );
    assert_eq!(
        terminal_base("https://worker.example.test").expect("https URL"),
        "wss://worker.example.test"
    );
}

#[test]
fn terminal_url_rejects_unknown_scheme() {
    assert!(terminal_base("ftp://worker.example.test").is_none());
    assert!(terminal_base("10.0.0.2:3100").is_none());
}

/// A cause that quotes where the worker was dialled is told without it,
/// in each form an address takes: the URL, `host:port`, and a bare IP.
#[test]
fn a_cause_is_told_without_the_workers_address() {
    for (agent_url, reason) in [
        (
            "http://10.0.0.2:3100",
            "Failed to reach agent on node w1 at http://10.0.0.2:3100/agent/containers/c/exec: \
             error sending request for url (http://10.0.0.2:3100/agent/containers/c/exec)",
        ),
        (
            "http://10.0.0.2:3100/",
            "tcp connect error to 10.0.0.2:3100: connection refused",
        ),
        ("10.0.0.2:3100", "no route to host 10.0.0.2"),
        ("https://[fd00::2]:3100", "handshake with fd00::2 failed"),
        ("https://[fd00::2]", "handshake with fd00::2 failed"),
    ] {
        let shown = without_agent_address(reason, agent_url);
        assert!(!shown.contains("10.0.0.2"), "{shown}");
        assert!(!shown.contains("fd00::2"), "{shown}");
        assert!(!shown.contains("3100"), "{shown}");
        assert!(shown.contains(AGENT_ADDRESS_WITHHELD), "{shown}");
    }
    // A host name is not an address to hide on its own: workers are
    // named after it, and the answer names the worker.
    assert_eq!(
        without_agent_address(
            "worker-1 answered 500",
            "https://worker-1.example.test:3100"
        ),
        "worker-1 answered 500"
    );
    assert_eq!(without_agent_address("it timed out", ""), "it timed out");
}
