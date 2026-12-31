// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

/// #2490: `--wait` matched `state == "running"`, while the API reports a
/// finished deployment as `status: "completed"`. Every wait therefore ran
/// to its timeout on a deployment that had already succeeded.
#[test]
fn a_completed_deployment_ends_the_wait_successfully() {
    assert_eq!(
        classify_deployment_status("completed"),
        DeploymentOutcome::Succeeded
    );
    assert_eq!(
        classify_deployment_status("deployed"),
        DeploymentOutcome::Succeeded
    );
    assert_eq!(
        classify_deployment_status("success"),
        DeploymentOutcome::Succeeded
    );
}

/// `running` is the state of a deployment whose job is still running, not
/// a finished one: treating it as success reported a build in progress as
/// a completed deploy.
#[test]
fn a_deployment_still_rolling_out_keeps_the_wait_going() {
    for status in [
        "pending",
        "queued",
        "building",
        "built",
        "running",
        "deploying",
    ] {
        assert_eq!(
            classify_deployment_status(status),
            DeploymentOutcome::InProgress,
            "{status} must not end the wait"
        );
    }
}

#[test]
fn a_terminal_failure_ends_the_wait_with_an_error() {
    for status in ["failed", "error", "cancelled", "stopped"] {
        assert_eq!(
            classify_deployment_status(status),
            DeploymentOutcome::Failed,
            "{status} must end the wait"
        );
    }
}

#[test]
fn a_failure_reason_names_the_cause_when_the_server_recorded_one() {
    assert_eq!(
        failure_reason("failed", Some("Build step exited with code 1")),
        "Deployment failed: Build step exited with code 1"
    );
    // An empty `cancelled_reason` is no reason at all.
    assert_eq!(
        failure_reason("failed", Some("  ")),
        "Deployment failed with status: failed"
    );
    assert!(failure_reason("stopped", None).contains("superseded"));
}

/// A 404 right after a trigger is the deployment row not being there yet;
/// a 401 or 403 never becomes anything else, so it must not be retried
/// until the timeout. The old loop retried every non-success alike.
#[test]
fn only_transient_http_statuses_are_retried() {
    use reqwest::StatusCode;
    assert!(is_retryable(StatusCode::NOT_FOUND));
    assert!(is_retryable(StatusCode::TOO_MANY_REQUESTS));
    assert!(is_retryable(StatusCode::INTERNAL_SERVER_ERROR));
    assert!(!is_retryable(StatusCode::UNAUTHORIZED));
    assert!(!is_retryable(StatusCode::FORBIDDEN));
    assert!(!is_retryable(StatusCode::BAD_REQUEST));
}

/// The API answers a project's deployments under `deployments`. The git
/// `--wait` loop read a `data` key, found nothing and reported the state
/// as "unknown" forever.
#[test]
fn a_deployment_list_is_read_from_the_deployments_key() {
    let page: DeploymentListResponse = serde_json::from_str(
        r#"{"deployments":[{"id":9,"status":"running"},{"id":8,"status":"completed"}],"total":2,"page":1,"per_page":20}"#,
    )
    .expect("the committed response shape parses");
    assert_eq!(
        page.deployments.iter().map(|d| d.id).collect::<Vec<_>>(),
        vec![9, 8]
    );
}

/// The deployment detail response carries `status`, and no `state` at
/// all; a struct requiring `state` failed to parse every poll.
#[test]
fn a_deployment_response_is_read_from_the_status_key() {
    let deployment: DeploymentStatusResponse = serde_json::from_str(
        r#"{"id":2,"project_id":2,"environment_id":2,"status":"completed","url":"https://app.example.com","created_at":"2026-12-03T06:07:15Z","is_current":true}"#,
    )
    .expect("the committed response shape parses");
    assert_eq!(deployment.status, "completed");
    assert_eq!(deployment.cancelled_reason, None);
}

/// A local API that serves only the routes the real server has, with the
/// payloads it answers. Anything else is the server's 404.
async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local port");
    let addr = listener.local_addr().expect("local address");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

fn deployment_route(status: &'static str, cancelled_reason: Option<&'static str>) -> axum::Router {
    axum::Router::new().route(
        "/api/projects/2/deployments/7",
        axum::routing::get(move || async move {
            axum::Json(serde_json::json!({
                "id": 7,
                "project_id": 2,
                "environment_id": 3,
                "status": status,
                "cancelled_reason": cancelled_reason,
                "created_at": "2026-12-03T06:07:15Z",
            }))
        }),
    )
}

/// #2490 end to end: the deployment is already `completed` on the server,
/// and `--wait` must say so on its first poll instead of running out the
/// timeout on 404s from a route that does not exist.
#[tokio::test]
async fn waiting_on_a_completed_deployment_returns_at_once() {
    let api = serve(deployment_route("completed", None)).await;
    let started = Instant::now();

    let result = wait_for_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 7, 20).await;

    assert!(result.is_ok(), "expected success, got {result:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the wait took {:?}, as if it ran towards the timeout",
        started.elapsed()
    );
}

#[tokio::test]
async fn waiting_on_a_failed_deployment_reports_why_at_once() {
    let api = serve(deployment_route(
        "failed",
        Some("Build step exited with code 1"),
    ))
    .await;

    let error = wait_for_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 7, 20)
        .await
        .expect_err("a failed deployment ends the wait with an error");

    assert_eq!(
        error.to_string(),
        "Deployment failed: Build step exited with code 1"
    );
}

/// A rejected token never turns into anything else, so it fails the wait
/// immediately rather than being retried until the timeout.
#[tokio::test]
async fn a_rejected_token_fails_the_wait_without_waiting_out_the_timeout() {
    let api = serve(axum::Router::new().route(
        "/api/projects/2/deployments/7",
        axum::routing::get(|| async { (axum::http::StatusCode::UNAUTHORIZED, "invalid token") }),
    ))
    .await;
    let started = Instant::now();

    let error = wait_for_deployment(&reqwest::Client::new(), &api, "tk_wrong", 2, 7, 20)
        .await
        .expect_err("a 401 ends the wait");

    assert!(error.to_string().contains("401"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// The git path: the trigger answers no deployment id, so the wait finds
/// the deployment newer than the pre-trigger baseline in the
/// `deployments` list, and ignores the older completed one.
#[tokio::test]
async fn a_triggered_deployment_is_found_above_the_baseline_and_waited_on() {
    let router = deployment_route("completed", None).route(
        "/api/projects/2/deployments",
        axum::routing::get(|| async {
            axum::Json(serde_json::json!({
                "deployments": [{"id": 7, "status": "completed"}, {"id": 6, "status": "completed"}],
                "total": 2,
                "page": 1,
                "per_page": 20,
            }))
        }),
    );
    let api = serve(router).await;

    let result =
        wait_for_triggered_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 3, 6, 20).await;

    assert!(result.is_ok(), "expected success, got {result:?}");
}

/// A server that answers the deployment list with a 503 once (restarting,
/// overloaded) neither loses the baseline nor ends the wait: both ask
/// again within their deadline.
#[tokio::test]
async fn a_transient_list_failure_is_retried_for_the_baseline_and_the_wait() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let router = deployment_route("completed", None).route(
        "/api/projects/2/deployments",
        axum::routing::get(move || {
            let counter = counter.clone();
            async move {
                // Every other call fails: 1st (baseline) 503, 2nd ok,
                // 3rd (first poll after the trigger) 503, 4th ok.
                if counter.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
                    return axum::response::IntoResponse::into_response((
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        "restarting",
                    ));
                }
                axum::response::IntoResponse::into_response(axum::Json(serde_json::json!({
                    "deployments": [{"id": 7, "status": "completed"}],
                    "total": 1,
                    "page": 1,
                    "per_page": 20,
                })))
            }
        }),
    );
    let api = serve(router).await;
    let client = reqwest::Client::new();

    let baseline = latest_deployment_id(&client, &api, "tk_test", 2, 3).await;
    assert_eq!(baseline, Some(7), "the baseline survives one 503");

    let result = wait_for_triggered_deployment(&client, &api, "tk_test", 2, 3, 6, 20).await;
    assert!(result.is_ok(), "expected success, got {result:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

/// A local API that cuts the first response body short (headers promise
/// 100 bytes, one arrives, the socket drops) and answers every later
/// request in full. Returns the base URL and the connection count.
async fn serve_flaky_body(
    path: &'static str,
    body: &'static str,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local port");
    let addr = listener.local_addr().expect("local address");
    let accepted = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let nth = counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                if !request.starts_with(&format!("GET {path}")) {
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                }
                let response = if nth == 0 {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{".to_string()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });
    (format!("http://{addr}"), accepted)
}

/// A deployment status body that drops mid-read is retried by the wait
/// instead of failing it with a parse error.
#[tokio::test]
async fn a_dropped_deployment_body_is_retried_by_the_wait() {
    use std::sync::atomic::Ordering;

    let (api, accepted) = serve_flaky_body(
        "/api/projects/2/deployments/7",
        r#"{"id":7,"project_id":2,"environment_id":3,"status":"completed","created_at":"2026-12-03T06:07:15Z"}"#,
    )
    .await;

    let result = wait_for_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 7, 20).await;

    assert!(result.is_ok(), "expected success, got {result:?}");
    assert!(
        accepted.load(Ordering::SeqCst) >= 2,
        "the read was not retried"
    );
}

/// The same for the deployment list the baseline is read from.
#[tokio::test]
async fn a_dropped_list_body_is_retried_for_the_baseline() {
    use std::sync::atomic::Ordering;

    let (api, accepted) = serve_flaky_body(
        "/api/projects/2/deployments?environment_id=3",
        r#"{"deployments":[{"id":7,"status":"completed"}],"total":1,"page":1,"per_page":20}"#,
    )
    .await;

    let baseline = latest_deployment_id(&reqwest::Client::new(), &api, "tk_test", 2, 3).await;

    assert_eq!(baseline, Some(7));
    assert!(
        accepted.load(Ordering::SeqCst) >= 2,
        "the read was not retried"
    );
}

/// Serve one HTTP response on a local port: `head` is written as-is, then
/// `after` runs with the socket (to stall or drop it).
async fn serve_once<F, Fut>(head: &'static str, after: F) -> String
where
    F: FnOnce(tokio::net::TcpStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local port");
    let url = format!(
        "http://{}/deployment",
        listener.local_addr().expect("local address")
    );
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept a connection");
        let mut buf = [0u8; 1024];
        let _ = socket.read(&mut buf).await;
        socket
            .write_all(head.as_bytes())
            .await
            .expect("write the response head");
        socket.flush().await.expect("flush the response head");
        after(socket).await;
    });
    url
}

/// A 200 whose body stalls past the request timeout is retried, not fatal.
#[tokio::test]
async fn a_body_that_stalls_after_the_headers_is_retried() {
    let url = serve_once(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{",
        |socket| async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            drop(socket);
        },
    )
    .await;
    let client = reqwest::Client::new();
    let response = client
        .get(&url)
        .timeout(std::time::Duration::from_millis(200))
        .send()
        .await
        .expect("the headers arrive");
    let error = response
        .json::<serde_json::Value>()
        .await
        .expect_err("the body never completes");
    assert!(is_transient_body_error(&error), "{error:?}");
}

/// A body cut short by a dropped connection is retried.
#[tokio::test]
async fn a_body_cut_short_by_a_dropped_connection_is_retried() {
    let url = serve_once(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{",
        |socket| async move { drop(socket) },
    )
    .await;
    let response = reqwest::Client::new()
        .get(&url)
        .send()
        .await
        .expect("the headers arrive");
    let error = response
        .json::<serde_json::Value>()
        .await
        .expect_err("the body is truncated");
    assert!(is_transient_body_error(&error), "{error:?}");
}

/// A complete body that is not valid JSON stays a hard error.
#[tokio::test]
async fn a_body_that_is_not_json_is_not_retried() {
    let url = serve_once(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 8\r\nConnection: close\r\n\r\nnot json",
        |socket| async move { drop(socket) },
    )
    .await;
    let response = reqwest::Client::new()
        .get(&url)
        .send()
        .await
        .expect("the headers arrive");
    let error = response
        .json::<serde_json::Value>()
        .await
        .expect_err("the body is not JSON");
    assert!(!is_transient_body_error(&error), "{error:?}");
}

/// What a scripted server does with one request.
enum Reply {
    /// Headers promising 100 bytes, one byte, then the socket drops.
    DropBody,
    /// Headers at once, the full JSON body only after the delay.
    SlowBody(Duration, String),
    /// A bare status with an empty body.
    Status(u16),
    /// A status whose headers promise a body that then stalls for the
    /// delay before the socket drops.
    StalledStatus(u16, Duration),
}

/// A local API whose reply to each request is chosen by `script` from the
/// request path. Every reply closes its connection.
async fn serve_script<F>(script: F) -> String
where
    F: Fn(&str) -> Reply + Send + Sync + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local port");
    let addr = listener.local_addr().expect("local address");
    let script = std::sync::Arc::new(script);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let script = script.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                match script(&path) {
                    Reply::DropBody => {
                        let _ = socket
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{")
                            .await;
                    }
                    Reply::SlowBody(delay, body) => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.flush().await;
                        tokio::time::sleep(delay).await;
                        let _ = socket.write_all(body.as_bytes()).await;
                    }
                    Reply::StalledStatus(code, delay) => {
                        let head = format!(
                            "HTTP/1.1 {code} Status\r\nContent-Type: text/plain\r\nContent-Length: 100\r\n\r\nr"
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.flush().await;
                        tokio::time::sleep(delay).await;
                    }
                    Reply::Status(code) => {
                        let head = format!(
                            "HTTP/1.1 {code} Status\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                    }
                }
                let _ = socket.flush().await;
            });
        }
    });
    format!("http://{addr}")
}

const COMPLETED_DEPLOYMENT: &str = r#"{"id":7,"project_id":2,"environment_id":3,"status":"completed","created_at":"2026-12-03T06:07:15Z"}"#;

/// With `--timeout 6`, the first read drops its body and the retry at
/// t=2s gets headers at once and its body only at t=12s. The retry is
/// capped at the four seconds left, so the wait times out at the deadline
/// instead of reporting a `completed` that arrived six seconds late (and,
/// had the body never come, hanging for the fixed 30s request timeout).
/// The elapsed-time bound leaves slack for a loaded test runner.
#[tokio::test]
async fn a_retry_is_bounded_by_the_wait_deadline() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let reads = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = reads.clone();
    let api = serve_script(move |path| {
        if path != "/api/projects/2/deployments/7" {
            return Reply::Status(404);
        }
        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            Reply::DropBody
        } else {
            Reply::SlowBody(Duration::from_secs(10), COMPLETED_DEPLOYMENT.to_string())
        }
    })
    .await;
    let started = Instant::now();

    let error = wait_for_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 7, 6)
        .await
        .expect_err("a status that arrives after the deadline is not a success");

    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the wait ran {:?}, past its 6s deadline",
        started.elapsed()
    );
    let message = error.to_string();
    assert!(
        message.contains("could not be read: timed out after 6s"),
        "{message}"
    );
    assert!(error.is::<OutcomeUnknown>(), "{message}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        2,
        "the delayed retry was not made"
    );
}

/// The git path with `--timeout 6`: the first list read drops its body,
/// and the retry only delivers the new deployment's id at t=12s. That id is
/// not accepted after the deadline, and no status wait runs on the time
/// that is no longer there.
#[tokio::test]
async fn a_deployment_found_after_the_deadline_is_not_waited_on() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let list_reads = std::sync::Arc::new(AtomicUsize::new(0));
    let list_counter = list_reads.clone();
    let status_reads = std::sync::Arc::new(AtomicUsize::new(0));
    let status_counter = status_reads.clone();
    let api = serve_script(move |path| match path {
        "/api/projects/2/deployments?environment_id=3" => {
            if list_counter.fetch_add(1, Ordering::SeqCst) == 0 {
                Reply::DropBody
            } else {
                Reply::SlowBody(
                    Duration::from_secs(10),
                    r#"{"deployments":[{"id":7,"status":"completed"}],"total":1,"page":1,"per_page":20}"#
                        .to_string(),
                )
            }
        }
        "/api/projects/2/deployments/7" => {
            status_counter.fetch_add(1, Ordering::SeqCst);
            Reply::SlowBody(Duration::ZERO, COMPLETED_DEPLOYMENT.to_string())
        }
        _ => Reply::Status(404),
    })
    .await;
    let started = Instant::now();

    let error = wait_for_triggered_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 3, 6, 6)
        .await
        .expect_err("a deployment id that arrives after the deadline is not followed");

    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the wait ran {:?}, past its 6s deadline",
        started.elapsed()
    );
    assert!(error.to_string().contains("timed out after 6s"), "{error}");
    assert_eq!(
        status_reads.load(Ordering::SeqCst),
        0,
        "the late deployment was polled after the deadline"
    );
    assert_eq!(
        list_reads.load(Ordering::SeqCst),
        2,
        "the delayed list retry was not made"
    );
}

/// A refused read of the deployment, or of the list it is looked for in,
/// leaves the outcome unknown and gives the API's explanation. A 403 also
/// says what the token needs; a 401 is about the token itself.
#[tokio::test]
async fn a_refused_read_says_what_the_token_needs() {
    use axum::http::StatusCode;

    let client = reqwest::Client::new();
    for status in [StatusCode::FORBIDDEN, StatusCode::UNAUTHORIZED] {
        let problem = serde_json::json!({
            "title": "Refused",
            "detail": "d".repeat(600),
        });
        let api = serve(
            axum::Router::new().fallback(move || async move { (status, axum::Json(problem)) }),
        )
        .await;
        let deployment = wait_for_deployment(&client, &api, "tk_test", 2, 7, 20).await;
        let list = wait_for_triggered_deployment(&client, &api, "tk_test", 2, 3, 6, 20).await;
        for (result, started, advice) in [
            (
                deployment,
                "Deployment 7 was started, but its status could not be read",
                "An older Temps server also refuses it to an API key limited to one environment",
            ),
            (
                list,
                "The pipeline was triggered, but the deployments of project 2 could not be read",
                "an API key limited to one environment may not: use a key for the whole project",
            ),
        ] {
            let error = result.expect_err("a refused read ends the wait");
            assert!(error.is::<OutcomeUnknown>(), "{error}");
            let message = error.to_string();
            let answer = format!("{started}: the API answered {status}: {}", "d".repeat(400));
            assert!(message.starts_with(&answer), "{message}");
            assert!(!message.contains(&"d".repeat(401)), "{message}");
            for part in ["needs the deployments:read permission", advice] {
                assert_eq!(
                    message.contains(part),
                    status == StatusCode::FORBIDDEN,
                    "{message}"
                );
            }
        }
    }
}

/// A 401 whose body stalls is still a 401: the status ends the wait at
/// once with the refusal, instead of the stalled body turning it into a
/// retry that runs out the timeout and reports the deployment unreadable.
#[tokio::test]
async fn a_refusal_whose_body_stalls_still_fails_with_its_status() {
    let api = serve_script(|path| match path {
        "/api/projects/2/deployments/7" => Reply::StalledStatus(401, Duration::from_secs(20)),
        _ => Reply::Status(404),
    })
    .await;

    let error = wait_for_deployment(&reqwest::Client::new(), &api, "tk_wrong", 2, 7, 3)
        .await
        .expect_err("a 401 ends the wait");

    let message = error.to_string();
    assert!(
        message.starts_with(
            "Deployment 7 was started, but its status could not be read: the API answered 401"
        ) && error.is::<OutcomeUnknown>(),
        "{message}"
    );
}

/// The same refusal on the list makes the baseline lookup stop after one
/// request instead of retrying it.
#[tokio::test]
async fn a_refused_baseline_whose_body_stalls_is_not_retried() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let requests = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let api = serve_script(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        Reply::StalledStatus(401, Duration::from_secs(60))
    })
    .await;

    let baseline = tokio::time::timeout(
        Duration::from_secs(20),
        latest_deployment_id(&reqwest::Client::new(), &api, "tk_wrong", 2, 3),
    )
    .await
    .expect("a refused baseline returns without waiting out the request timeout");

    assert_eq!(baseline, None);
    assert_eq!(requests.load(Ordering::SeqCst), 1, "the 401 was retried");
}

/// A list read once, then failing: at the deadline the message says the
/// list could not be refreshed and why, since the good read only shows
/// nothing new had appeared when it was made.
#[tokio::test]
async fn a_discovery_timeout_after_a_later_failed_read_reports_it() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let reads = AtomicUsize::new(0);
    let api = serve_script(move |_| {
        if reads.fetch_add(1, Ordering::SeqCst) == 0 {
            Reply::SlowBody(
                Duration::ZERO,
                r#"{"deployments":[{"id":6,"status":"completed"}],"total":1,"page":1,"per_page":20}"#
                    .to_string(),
            )
        } else {
            Reply::Status(503)
        }
    })
    .await;

    let error = wait_for_triggered_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 3, 6, 6)
        .await
        .expect_err("no deployment above the baseline");

    let message = error.to_string();
    assert!(
        message.contains("could not be refreshed") && message.contains("503"),
        "{message}"
    );
    assert!(error.is::<OutcomeUnknown>(), "{message}");
}

/// `--timeout 18446744073709551615` is accepted by the argument parser;
/// adding it to the clock used to panic after the deployment had already
/// been started.
#[tokio::test]
async fn a_timeout_too_large_for_the_clock_does_not_panic() {
    assert!(deadline_after(u64::MAX) > Instant::now() + Duration::from_secs(86_400));

    let api = serve(deployment_route("completed", None)).await;
    let result =
        wait_for_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 7, u64::MAX).await;
    assert!(result.is_ok(), "expected success, got {result:?}");
}

/// When no list read succeeded before the deadline, the timeout says the
/// deployments could not be read, not that no new deployment appeared: the
/// wait never saw the list at all.
#[tokio::test]
async fn a_discovery_timeout_with_no_readable_list_says_so() {
    let api = serve_script(|_| Reply::Status(503)).await;

    let error = wait_for_triggered_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 3, 6, 1)
        .await
        .expect_err("the list never answers");

    let message = error.to_string();
    assert!(
        message.contains("never readable") && message.contains("503"),
        "{message}"
    );
    assert!(!message.contains("no new deployment appeared"), "{message}");
    assert!(error.is::<OutcomeUnknown>(), "{message}");
}

/// A deadline that passes without one readable status leaves the outcome
/// unknown; one that passes on a deployment still rolling out is a
/// timeout, which fails the command.
#[tokio::test]
async fn a_timeout_is_unknown_only_when_no_status_was_read() {
    let client = reqwest::Client::new();
    let api = serve_script(|_| Reply::Status(404)).await;
    let error = wait_for_deployment(&client, &api, "tk_test", 2, 7, 1)
        .await
        .expect_err("the status is never readable");
    assert!(error.is::<OutcomeUnknown>(), "{error}");
    let message = error.to_string();
    assert!(
        message.starts_with(
            "Deployment 7 was started, but its status could not be read: timed out after 1s"
        ) && message.contains("404"),
        "{message}"
    );

    let api = serve(deployment_route("running", None)).await;
    let error = wait_for_deployment(&client, &api, "tk_test", 2, 7, 1)
        .await
        .expect_err("the deployment never finishes");
    assert!(!error.is::<OutcomeUnknown>(), "{error}");
    assert_eq!(
        error.to_string(),
        "Deployment timed out after 1s (last status: running)"
    );
}

/// A list that was read but holds nothing newer than the baseline keeps
/// the existing message.
#[tokio::test]
async fn a_discovery_timeout_after_reading_the_list_says_nothing_appeared() {
    let api = serve_script(|_| {
        Reply::SlowBody(
            Duration::ZERO,
            r#"{"deployments":[{"id":6,"status":"completed"}],"total":1,"page":1,"per_page":20}"#
                .to_string(),
        )
    })
    .await;

    let error = wait_for_triggered_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 3, 6, 1)
        .await
        .expect_err("no deployment above the baseline");

    assert!(
        error.to_string().contains("no new deployment appeared"),
        "{error}"
    );
    assert!(!error.is::<OutcomeUnknown>(), "{error}");
}

/// The budget of a read is the time left, capped at the request timeout,
/// and nothing once the deadline has passed.
#[test]
fn a_read_budget_never_exceeds_the_time_left() {
    assert_eq!(
        request_budget(Instant::now() + Duration::from_secs(600)),
        REQUEST_TIMEOUT
    );
    assert!(request_budget(Instant::now() + Duration::from_secs(1)) <= Duration::from_secs(1));
    assert_eq!(
        request_budget(Instant::now() - Duration::from_secs(1)),
        Duration::ZERO
    );
}
