// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Waiting for a deployment to reach a terminal state, shared by every
//! `temps deploy ... --wait` path.
//!
//! The API exposes one deployment at
//! `GET /projects/{project_id}/deployments/{deployment_id}` and reports its
//! state in a field called `status`. `--wait` used to poll `/deployments/{id}`
//! — a route the server does not serve — and look for a `state` field that no
//! response carries, so every poll 404'd, the 404 was swallowed by a bare
//! `continue`, and the command ran out its whole `--timeout` on a deployment
//! that had finished in a fraction of a second (#2490).

use serde::Deserialize;
use std::time::{Duration, Instant};

use super::api_url::management_api_url;

/// How often a `--wait` loop asks the API for the deployment again.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Longest one poll may take, response body included. The client the CLI
/// passes in sets no timeout, so without this a server that sent headers and
/// stalled would hold the loop past its own deadline.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Attempts at reading the pre-trigger baseline before `--wait` gives up on
/// following the deployment.
const BASELINE_ATTEMPTS: u32 = 3;

/// What a `--wait` loop does with the status the API reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeploymentOutcome {
    /// Terminal and live: the deployment is serving.
    Succeeded,
    /// Terminal and not live: waiting any longer cannot change it.
    Failed,
    /// Still building or rolling out; ask again.
    InProgress,
}

/// Classify a `DeploymentResponse.status` the way the console and the
/// TypeScript CLI do.
///
/// `running` is *not* success: it is the state of a deployment whose job is
/// still running. The successful terminal states are `completed` and, for a
/// resumed deployment, `deployed`. `stopped` is where the server leaves a
/// deployment that was superseded mid-flight (a rollback or a newer deploy),
/// so it never went live and ends the wait as a failure rather than running
/// out the timeout.
pub(crate) fn classify_deployment_status(status: &str) -> DeploymentOutcome {
    match status {
        "success" | "completed" | "deployed" => DeploymentOutcome::Succeeded,
        "failed" | "error" | "cancelled" | "stopped" => DeploymentOutcome::Failed,
        _ => DeploymentOutcome::InProgress,
    }
}

/// Why a terminal failure failed, for the error the command returns.
pub(crate) fn failure_reason(status: &str, cancelled_reason: Option<&str>) -> String {
    if let Some(reason) = cancelled_reason.map(str::trim).filter(|r| !r.is_empty()) {
        return format!("Deployment {status}: {reason}");
    }
    if status == "stopped" {
        return
            "Deployment was stopped before it finished (superseded by another deployment or a rollback)"
                .to_string();
    }
    format!("Deployment failed with status: {status}")
}

/// The fields of `DeploymentResponse` a wait loop reads. Deserialized from the
/// same payload the console reads, so `status` is the server's field name.
#[derive(Debug, Deserialize)]
pub(crate) struct DeploymentStatusResponse {
    pub status: String,
    #[serde(default)]
    pub cancelled_reason: Option<String>,
}

/// `GET /projects/{id}/deployments` answers `{"deployments": [...], ...}`.
/// The wait loop that polls the list reads `deployments`; it used to read a
/// `data` key that no response has, so every poll fell through to "unknown".
#[derive(Debug, Deserialize)]
struct DeploymentListResponse {
    #[serde(default)]
    deployments: Vec<DeploymentListEntry>,
}

#[derive(Debug, Deserialize)]
struct DeploymentListEntry {
    id: i32,
}

/// Whether an HTTP status is the server being briefly unable to answer
/// (overloaded, restarting, rate limiting), so asking again can succeed.
fn is_transient(status: reqwest::StatusCode) -> bool {
    status.is_server_error() || matches!(status.as_u16(), 408 | 425 | 429)
}

/// Whether a status on one deployment means "ask again later" rather than
/// "this request will never work". A 404 is retried too, because the row can
/// appear a moment after the trigger; the deadline bounds it.
fn is_retryable(status: reqwest::StatusCode) -> bool {
    is_transient(status) || status == reqwest::StatusCode::NOT_FOUND
}

/// Whether a request failed before any answer in a way a retry can fix: a
/// timeout or a refused or dropped connection (a server restarting).
fn is_transient_send_error(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect()
}

/// Whether reading a response body failed in a way a retry can fix: the
/// request timeout fired, or the connection dropped mid-body. reqwest reports
/// those as decode errors too (the cause is a body error), so the check looks
/// for a JSON parse error in the cause chain instead: a body that arrived
/// whole but is not valid JSON is a real error and is not retried.
fn is_transient_body_error(error: &reqwest::Error) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if current.is::<serde_json::Error>() {
            return false;
        }
        cause = current.source();
    }
    error.is_timeout() || error.is_body() || error.is_decode()
}

/// The body of a refused request, for the error message. Bounded by the
/// request timeout set on the request, so it cannot stall the wait.
async fn error_body(response: reqwest::Response) -> String {
    response
        .text()
        .await
        .unwrap_or_default()
        .chars()
        .take(400)
        .collect()
}

/// Read one deployment. `Ok(None)` when the API answered a status worth
/// retrying; `Err` when it answered one that never will (401, 403, a 4xx that
/// is not transient), so a wrong token or project fails at once instead of
/// waiting out the timeout.
async fn read_deployment(
    client: &reqwest::Client,
    url: &str,
    api_token: &str,
) -> anyhow::Result<Option<DeploymentStatusResponse>> {
    let response = match client
        .get(url)
        .header("Authorization", format!("Bearer {api_token}"))
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) if is_transient_send_error(&error) => return Ok(None),
        Err(error) => {
            return Err(anyhow::anyhow!(
                "Failed to get deployment status: {}",
                error
            ))
        }
    };

    let status = response.status();
    if !status.is_success() {
        if is_retryable(status) {
            return Ok(None);
        }
        return Err(anyhow::anyhow!(
            "Reading the deployment failed with status {}: {}",
            status,
            error_body(response).await
        ));
    }

    match response.json().await {
        Ok(deployment) => Ok(Some(deployment)),
        Err(error) if is_transient_body_error(&error) => Ok(None),
        Err(error) => Err(anyhow::anyhow!(
            "Failed to parse deployment status response: {}",
            error
        )),
    }
}

/// Poll one deployment until it reaches a terminal state, printing each state
/// it passes through. Succeeds when the deployment is live, errors when it
/// failed or when `timeout_secs` ran out.
pub(crate) async fn wait_for_deployment(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    project_id: i32,
    deployment_id: i32,
    timeout_secs: u64,
) -> anyhow::Result<()> {
    use colored::Colorize;

    let url = management_api_url(
        api_url,
        &format!("/projects/{project_id}/deployments/{deployment_id}"),
    );
    let start = Instant::now();
    let timeout = Duration::from_secs(timeout_secs);
    let mut last_seen: Option<String> = None;

    loop {
        if let Some(deployment) = read_deployment(client, &url, api_token).await? {
            if last_seen.as_deref() != Some(deployment.status.as_str()) {
                print!(
                    "\r  {} Current status: {}     ",
                    "⏳".bright_yellow(),
                    deployment.status
                );
                last_seen = Some(deployment.status.clone());
            }
            match classify_deployment_status(&deployment.status) {
                DeploymentOutcome::Succeeded => {
                    println!();
                    println!(
                        "  {} Deployment completed successfully!",
                        "✅".bright_green()
                    );
                    return Ok(());
                }
                DeploymentOutcome::Failed => {
                    println!();
                    return Err(anyhow::anyhow!(failure_reason(
                        &deployment.status,
                        deployment.cancelled_reason.as_deref()
                    )));
                }
                DeploymentOutcome::InProgress => {}
            }
        }

        if start.elapsed() + POLL_INTERVAL > timeout {
            println!();
            return Err(anyhow::anyhow!(
                "Deployment timed out after {}s{}",
                timeout_secs,
                last_seen
                    .map(|status| format!(" (last status: {status})"))
                    .unwrap_or_default()
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// The highest deployment id a project has now, so a deployment triggered
/// next can be told from the one that was already there. A transient failure
/// is retried a few times. `None` when the list still could not be read: the
/// trigger goes ahead, but `--wait` then has no baseline and says so rather
/// than latching onto an older deployment.
pub(crate) async fn latest_deployment_id(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    project_id: i32,
    environment_id: i32,
) -> Option<i32> {
    for attempt in 1..=BASELINE_ATTEMPTS {
        match read_deployment_page(client, api_url, api_token, project_id, environment_id).await {
            // Newest first: the API orders a project's deployments by
            // `created_at` descending. An empty history is a baseline of 0,
            // not "unknown".
            Ok(Some(page)) => {
                return Some(page.deployments.first().map(|entry| entry.id).unwrap_or(0))
            }
            Ok(None) if attempt < BASELINE_ATTEMPTS => tokio::time::sleep(POLL_INTERVAL).await,
            Ok(None) | Err(_) => return None,
        }
    }
    None
}

/// One page of an environment's deployments. `Ok(None)` when the server was
/// briefly unable to answer (a 5xx, 429, a timeout), so the caller asks again
/// within its own deadline; `Err` for an answer that will not change (401,
/// 403, a 404 for the project).
async fn read_deployment_page(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    project_id: i32,
    environment_id: i32,
) -> anyhow::Result<Option<DeploymentListResponse>> {
    let url = management_api_url(
        api_url,
        &format!("/projects/{project_id}/deployments?environment_id={environment_id}"),
    );
    let response = match client
        .get(&url)
        .header("Authorization", format!("Bearer {api_token}"))
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) if is_transient_send_error(&error) => return Ok(None),
        Err(error) => return Err(anyhow::anyhow!("Failed to list deployments: {}", error)),
    };
    let status = response.status();
    if !status.is_success() {
        if is_transient(status) {
            return Ok(None);
        }
        return Err(anyhow::anyhow!(
            "Listing the deployments failed with status {}: {}",
            status,
            error_body(response).await
        ));
    }
    match response.json().await {
        Ok(deployments) => Ok(Some(deployments)),
        Err(error) if is_transient_body_error(&error) => Ok(None),
        Err(error) => Err(anyhow::anyhow!(
            "Failed to parse deployments response: {}",
            error
        )),
    }
}

/// Wait for the deployment a pipeline trigger created, then wait for it to
/// finish.
///
/// `trigger-pipeline` only enqueues the work and answers no deployment id, so
/// the new deployment has to be found: the newest one with an id above the
/// pre-trigger baseline `after_id`. Requiring an id above the baseline keeps
/// the wait off the previous, already completed deployment, which would
/// otherwise report instant success. Taking the newest rather than the first
/// follows the deployment that will serve: a manual deploy started after this
/// one supersedes it and stops it. Without a deployment id from the trigger,
/// a deploy someone else starts in the same environment during the wait is
/// indistinguishable from this one.
pub(crate) async fn wait_for_triggered_deployment(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    project_id: i32,
    environment_id: i32,
    after_id: i32,
    timeout_secs: u64,
) -> anyhow::Result<()> {
    let start = Instant::now();
    let timeout = Duration::from_secs(timeout_secs);

    let deployment_id = loop {
        let newest = read_deployment_page(client, api_url, api_token, project_id, environment_id)
            .await?
            .and_then(|page| {
                page.deployments
                    .iter()
                    .map(|entry| entry.id)
                    .filter(|id| *id > after_id)
                    .max()
            });
        if let Some(id) = newest {
            break id;
        }
        if start.elapsed() + POLL_INTERVAL > timeout {
            return Err(anyhow::anyhow!(
                "Deployment timed out after {}s: the pipeline was triggered but no new deployment appeared for project {} environment {}",
                timeout_secs,
                project_id,
                environment_id
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    };

    let remaining = timeout.saturating_sub(start.elapsed()).as_secs();
    wait_for_deployment(
        client,
        api_url,
        api_token,
        project_id,
        deployment_id,
        remaining,
    )
    .await
}

#[cfg(test)]
mod tests {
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

    fn deployment_route(
        status: &'static str,
        cancelled_reason: Option<&'static str>,
    ) -> axum::Router {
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
            axum::routing::get(|| async {
                (axum::http::StatusCode::UNAUTHORIZED, "invalid token")
            }),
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
            wait_for_triggered_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 3, 6, 20)
                .await;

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
}
