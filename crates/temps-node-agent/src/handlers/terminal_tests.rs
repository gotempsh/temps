// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::time::Duration;
use temps_test_containers::TestContainerExt;
use testcontainers::{runners::AsyncRunner, GenericImage, ImageExt};
use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMessage};

/// Docker keeps a shell running after its client disconnects, and that
/// shell owns the container's only operation slot. A closed browser tab
/// must not refuse every later terminal on the container.
#[tokio::test]
async fn a_closed_terminal_releases_its_container() {
    let docker = match bollard::Docker::connect_with_defaults() {
        Ok(docker) if docker.ping().await.is_ok() => docker,
        _ => {
            println!("Docker not available, skipping");
            return;
        }
    };
    // Removed when dropped, however this test ends.
    let container = GenericImage::new("busybox", "1.36")
        .with_cmd(["sleep", "300"])
        .with_test_labels()
        .start()
        .await
        .expect("start the test container");

    let runtime = Arc::new(temps_deployer::docker::DockerRuntime::new(
        Arc::new(docker.clone()),
        false,
        "temps-test".to_string(),
    ));
    let state = Arc::new(AgentState {
        lifecycle_fence: Default::default(),
        service_runtime: crate::test_engines::service_runtime(),
        plugin_builder: crate::test_engines::plugin_builder(),
        container_deployer: runtime.clone(),
        image_builder: runtime,
        docker: Some(docker.clone()),
        overlay_bridge_address: Default::default(),
        overlay_peers: Default::default(),
        platform: Default::default(),
        host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".to_string())),
    });
    let app = axum::Router::new()
        .route(
            "/agent/containers/{id}/terminal",
            axum::routing::get(terminal_container),
        )
        .layer(Extension(Arc::new(AgentResourceLimits::new())))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test agent");
    let address = listener.local_addr().expect("test agent address");
    tokio::spawn(async move { axum::serve(listener, app).await });
    let url = format!(
        "ws://{address}/agent/containers/{}/terminal",
        container.id()
    );

    let (mut first, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("open the first terminal");
    tokio::time::timeout(Duration::from_secs(10), first.next())
        .await
        .expect("first terminal shows a prompt");
    first
        .send(WsMessage::Binary("sleep 250\n".into()))
        .await
        .expect("start a long-running command");
    let while_open = tokio_tungstenite::connect_async(&url).await;
    drop(first);

    let mut reopened = false;
    for _ in 0..50 {
        if tokio_tungstenite::connect_async(&url).await.is_ok() {
            reopened = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    assert!(
        matches!(while_open, Err(WsError::Http(ref response)) if response.status() == 429),
        "the slot is held while a terminal is open"
    );
    assert!(reopened, "a closed terminal must give its container back");
}

const CONTAINER_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A Docker that has the container but cannot create a shell in it, and
/// whose one exec has exited, which it says only the first time.
async fn failing_docker() -> (bollard::Docker, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let restarts = Arc::new(AtomicUsize::new(0));
    let inspections = Arc::new(AtomicUsize::new(0));
    let counted = restarts.clone();
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let (restarts, inspections) = (counted.clone(), inspections.clone());
        async move {
            let path = request.uri().path();
            let failure = || {
                let body = serde_json::json!({ "message": "the engine is out of order" });
                (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
            };
            if path.ends_with("/restart") {
                restarts.fetch_add(1, Ordering::SeqCst);
                return StatusCode::NO_CONTENT.into_response();
            }
            if path.ends_with(&format!("/containers/{CONTAINER_ID}/json")) {
                return Json(serde_json::json!({ "Id": CONTAINER_ID })).into_response();
            }
            if path.ends_with("/exec/exec-1/json")
                && inspections.fetch_add(1, Ordering::SeqCst) == 0
            {
                return Json(serde_json::json!({ "Running": false, "ExitCode": 0 }))
                    .into_response();
            }
            failure()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move { axum::serve(listener, app).await });
    let docker = bollard::Docker::connect_with_http(
        &format!("http://{address}"),
        5,
        bollard::API_DEFAULT_VERSION,
    )
    .expect("client");
    (docker, restarts)
}

/// The upgrade already succeeded, so the reason travels as the event the
/// console shows, and the container is free again.
#[tokio::test]
async fn a_terminal_without_a_shell_says_why_before_it_closes() {
    let (docker, _) = failing_docker().await;
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let taken = slots.clone();
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(move |ws: WebSocketUpgrade| async move {
            let permit = taken.acquire_owned().await.expect("slot");
            ws.on_upgrade(move |socket| {
                handle_terminal_session(socket, docker, CONTAINER_ID.to_string(), permit)
            })
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move { axum::serve(listener, app).await });

    let (mut terminal, _) = tokio_tungstenite::connect_async(format!("ws://{address}/"))
        .await
        .expect("the upgrade succeeds");
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(message)) = terminal.next().await {
            received.push(message);
        }
    })
    .await
    .expect("the terminal is closed");

    let Some(WsMessage::Text(event)) = received.first() else {
        panic!("expected the reason first, got {received:?}");
    };
    let event: serde_json::Value = serde_json::from_str(event.as_str()).expect("an event");
    assert_eq!(event["type"], "error", "{event}");
    let message = event["message"].as_str().unwrap_or_default();
    assert!(message.contains("Could not start a shell"), "{message}");
    assert!(message.contains("the engine is out of order"), "{message}");
    assert!(
        matches!(received[1..], [WsMessage::Close(_)]),
        "{received:?}"
    );
    assert_eq!(slots.available_permits(), 1);
}

/// Regression: the exit was looked up a second time, and a Docker error
/// then restarted the container a closed terminal had left alone.
#[tokio::test]
async fn a_shell_known_to_have_ended_never_restarts_its_container() {
    let (docker, restarts) = failing_docker().await;
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let permit = slots.clone().acquire_owned().await.expect("slot");
    let guard = ExecCleanupGuard::new_without_capture(
        docker.clone(),
        "exec-1".to_string(),
        CONTAINER_ID.to_string(),
        None,
        permit,
    );

    end_closed_terminal(
        docker,
        CONTAINER_ID.to_string(),
        "exec-1".to_string(),
        "session",
        guard,
    )
    .await;

    // A second look would release the slot too, after its restart.
    tokio::time::timeout(Duration::from_secs(10), slots.acquire())
        .await
        .expect("the slot is given back")
        .expect("the slot exists")
        .forget();
    assert_eq!(restarts.load(std::sync::atomic::Ordering::SeqCst), 0);
}
