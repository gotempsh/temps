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

/// Whether an HTTP status means "ask again later" rather than "this request
/// will never work". A 404 on the deployment is retried briefly, because the
/// row can appear a moment after the trigger; the deadline bounds it.
fn is_retryable(status: reqwest::StatusCode) -> bool {
    if status.is_server_error() {
        return true;
    }
    matches!(status.as_u16(), 404 | 408 | 425 | 429)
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
    let response = client
        .get(url)
        .header("Authorization", format!("Bearer {api_token}"))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to get deployment status: {}", e))?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        if is_retryable(status) {
            return Ok(None);
        }
        return Err(anyhow::anyhow!(
            "Reading the deployment failed with status {}: {}",
            status,
            body.chars().take(400).collect::<String>()
        ));
    }

    response
        .json()
        .await
        .map(Some)
        .map_err(|e| anyhow::anyhow!("Failed to parse deployment status response: {}", e))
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
/// next can be told from the one that was already there. `None` when the list
/// could not be read: the trigger still goes ahead, but `--wait` then has no
/// baseline and says so rather than latching onto an older deployment.
pub(crate) async fn latest_deployment_id(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    project_id: i32,
    environment_id: i32,
) -> Option<i32> {
    let page = read_deployment_page(client, api_url, api_token, project_id, environment_id)
        .await
        .ok()?;
    // Newest first: the API orders a project's deployments by `created_at`
    // descending. An empty history is a baseline of 0, not "unknown".
    Some(page.deployments.first().map(|entry| entry.id).unwrap_or(0))
}

async fn read_deployment_page(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    project_id: i32,
    environment_id: i32,
) -> anyhow::Result<DeploymentListResponse> {
    let url = management_api_url(
        api_url,
        &format!("/projects/{project_id}/deployments?environment_id={environment_id}"),
    );
    let response = client
        .get(&url)
        .header("Authorization", format!("Bearer {api_token}"))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to list deployments: {}", e))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow::anyhow!(
            "Listing the deployments failed with status {}: {}",
            status,
            body.chars().take(400).collect::<String>()
        ));
    }
    response
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to parse deployments response: {}", e))
}

/// Wait for the deployment a pipeline trigger created — the first one with an
/// id above `after_id` — then wait for it to finish.
///
/// `trigger-pipeline` only enqueues the work and answers no deployment id, so
/// the new deployment has to be found. Requiring an id above the pre-trigger
/// baseline is what keeps the wait off the previous, already completed
/// deployment, which would otherwise report instant success.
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
        let page =
            read_deployment_page(client, api_url, api_token, project_id, environment_id).await?;
        if let Some(id) = page
            .deployments
            .iter()
            .map(|entry| entry.id)
            .filter(|id| *id > after_id)
            .max()
        {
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
}
