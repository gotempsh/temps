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
use super::deploy_target::refusal_reason;

/// How often a `--wait` loop asks the API for the deployment again.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Longest one poll may take, response body included. The client the CLI
/// passes in sets no timeout, so without this a server that sent headers and
/// stalled would hold the loop. Inside a `--wait`, a poll is further capped at
/// the time left before the deadline ([`request_budget`]).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest the body of a refused request (a 401, a 403) is read for the
/// error message, once its status is known. The status alone ends the wait;
/// the body only adds detail, so a server that stalls it cannot turn the
/// refusal into a retry.
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(3);

/// How much of a refused request's body is kept: enough for a whole Problem,
/// of which only the explanation is shown.
const ERROR_BODY_CHARS: usize = 4000;

/// The longest wait a deadline is set for when `--timeout` is too large for
/// the clock to represent (`--timeout 18446744073709551615`): a hundred
/// years, which is waiting until the deployment ends.
const LONGEST_WAIT: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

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

/// The exit status of a deploy that was started and whose outcome is unknown.
/// Not 0, because the release may not have shipped; not the 1 of a deployment
/// that failed, because it may have, and a pipeline that deploys again or
/// rolls back on a failure must be able to tell. Not 2, which is a usage
/// error. `@temps-sdk/cli` exits with the same number.
pub(crate) const EXIT_OUTCOME_UNKNOWN: i32 = 3;

/// The deployment was started, and the API would not say how it is going: it
/// may still succeed or fail. Ends the command with [`EXIT_OUTCOME_UNKNOWN`].
#[derive(Debug, thiserror::Error)]
pub(crate) enum OutcomeUnknown {
    /// The deployment is known and its status could not be read.
    #[error("Deployment {deployment_id} was started, but its status could not be read: {reason}\nIt may still succeed or fail. Check it in project {project_id} before you deploy again.")]
    Status {
        project_id: i32,
        deployment_id: i32,
        reason: String,
    },
    /// The pipeline was triggered and its deployment could not be looked for.
    #[error("The pipeline was triggered, but the deployments of project {project_id} could not be read: {reason}")]
    Triggered { project_id: i32, reason: String },
}

/// What a 403 on one deployment takes.
const STATUS_ADVICE: &str = "Reading it needs the deployments:read permission. An older Temps server also refuses it to an API key limited to one environment: update the server, use a key for the whole project, or leave out --wait.";

/// What a 403 on the list of deployments takes.
pub(crate) const LIST_ADVICE: &str = "Listing them needs the deployments:read permission, and an API key limited to one environment may not: use a key for the whole project, or leave out --wait.";

/// A refused read as a reason: what the API answered, and `advice` when it
/// refused the token itself (403).
fn refused_read(status: reqwest::StatusCode, body: &str, advice: &str) -> anyhow::Error {
    let reason = refusal_reason(body);
    if status == reqwest::StatusCode::FORBIDDEN {
        anyhow::anyhow!("the API answered {status}: {reason}\n{advice}")
    } else {
        anyhow::anyhow!("the API answered {status}: {reason}")
    }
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
/// budget of the read it belongs to, so it cannot stall the wait.
async fn error_body(response: reqwest::Response) -> String {
    response
        .text()
        .await
        .unwrap_or_default()
        .chars()
        .take(ERROR_BODY_CHARS)
        .collect()
}

/// What one read of the API produced.
enum Poll<T> {
    /// The server answered in full, within the budget.
    Ready(T),
    /// The server was briefly unable to answer, or did not answer within the
    /// budget; asking again can work. Carries what went wrong, for the
    /// message if the wait runs out of time.
    Retry(String),
}

/// The deadline `timeout_secs` from now. A timeout too large to add to the
/// clock waits [`LONGEST_WAIT`] instead of panicking on the overflow.
fn deadline_after(timeout_secs: u64) -> Instant {
    let now = Instant::now();
    now.checked_add(Duration::from_secs(timeout_secs))
        .or_else(|| now.checked_add(LONGEST_WAIT))
        .unwrap_or(now)
}

/// What a read produced before any error body was read: a [`Poll`], or a
/// status that will never change, kept with its response so the body can be
/// read for the message once the status is already settled.
enum Answer<T> {
    Poll(Poll<T>),
    Refused(reqwest::StatusCode, reqwest::Response),
}

/// How long the next read may take: the time left before `deadline`, capped
/// at [`REQUEST_TIMEOUT`]. Zero once the deadline has passed.
fn request_budget(deadline: Instant) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .min(REQUEST_TIMEOUT)
}

/// Run one read, response body included, within `budget`, so a read that
/// started before the deadline cannot finish after it. A refused status is
/// final as soon as its headers arrive: its body is then read for the message
/// within what is left of the budget (at most [`ERROR_BODY_TIMEOUT`]), and
/// `refused` builds the error with or without it, so a stalled body cannot
/// turn a 401 into a retry.
async fn within_budget<T>(
    budget: Duration,
    read: impl std::future::Future<Output = anyhow::Result<Answer<T>>>,
    refused: impl FnOnce(reqwest::StatusCode, String) -> anyhow::Error,
) -> anyhow::Result<Poll<T>> {
    let started = Instant::now();
    match tokio::time::timeout(budget, read).await {
        Ok(Ok(Answer::Poll(poll))) => Ok(poll),
        Ok(Ok(Answer::Refused(status, response))) => {
            let left = budget
                .saturating_sub(started.elapsed())
                .min(ERROR_BODY_TIMEOUT);
            let body = tokio::time::timeout(left, error_body(response))
                .await
                .unwrap_or_default();
            Err(refused(status, body))
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Ok(Poll::Retry(format!(
            "no complete answer within {}ms",
            budget.as_millis()
        ))),
    }
}

/// Read one deployment within `budget`. `Retry` when the API answered a
/// status worth retrying or did not answer in time; `Err` when it answered one
/// that never will (401, 403, a 4xx that is not transient), so a wrong token
/// or project fails at once instead of waiting out the timeout.
async fn read_deployment(
    client: &reqwest::Client,
    url: &str,
    api_token: &str,
    budget: Duration,
) -> anyhow::Result<Poll<DeploymentStatusResponse>> {
    within_budget(
        budget,
        async {
            let response = match client
                .get(url)
                .header("Authorization", format!("Bearer {api_token}"))
                .timeout(budget)
                .send()
                .await
            {
                Ok(response) => response,
                Err(error) if is_transient_send_error(&error) => {
                    return Ok(Answer::Poll(Poll::Retry(format!(
                        "request failed: {error}"
                    ))))
                }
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
                    return Ok(Answer::Poll(Poll::Retry(format!(
                        "the API answered {status}"
                    ))));
                }
                return Ok(Answer::Refused(status, response));
            }

            match response.json().await {
                Ok(deployment) => Ok(Answer::Poll(Poll::Ready(deployment))),
                Err(error) if is_transient_body_error(&error) => Ok(Answer::Poll(Poll::Retry(
                    format!("the response body could not be read: {error}"),
                ))),
                Err(error) => Err(anyhow::anyhow!(
                    "Failed to parse deployment status response: {}",
                    error
                )),
            }
        },
        |status, body| refused_read(status, &body, STATUS_ADVICE),
    )
    .await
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
    let deadline = deadline_after(timeout_secs);
    wait_for_deployment_until(
        client,
        api_url,
        api_token,
        project_id,
        deployment_id,
        deadline,
        timeout_secs,
    )
    .await
}

/// The timeout error of a status wait: the last status seen, or, when no read
/// succeeded, that the outcome is unknown and why nothing was read.
fn status_wait_timed_out(
    timeout_secs: u64,
    project_id: i32,
    deployment_id: i32,
    last_seen: Option<String>,
    last_error: Option<String>,
) -> anyhow::Error {
    if let Some(status) = last_seen {
        return anyhow::anyhow!(
            "Deployment timed out after {timeout_secs}s (last status: {status})"
        );
    }
    let error = last_error.unwrap_or_else(|| "no time was left to ask".to_string());
    OutcomeUnknown::Status {
        project_id,
        deployment_id,
        reason: format!("timed out after {timeout_secs}s ({error})"),
    }
    .into()
}

/// [`wait_for_deployment`] against an absolute deadline, so the wait after a
/// git trigger shares the budget its discovery already used. Every read is
/// capped at the time left, and an answer that only completes after the
/// deadline is not accepted: `--timeout` bounds the whole command.
async fn wait_for_deployment_until(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    project_id: i32,
    deployment_id: i32,
    deadline: Instant,
    timeout_secs: u64,
) -> anyhow::Result<()> {
    use colored::Colorize;

    let url = management_api_url(
        api_url,
        &format!("/projects/{project_id}/deployments/{deployment_id}"),
    );
    let mut last_seen: Option<String> = None;
    let mut last_error: Option<String> = None;

    loop {
        let budget = request_budget(deadline);
        if budget.is_zero() {
            println!();
            return Err(status_wait_timed_out(
                timeout_secs,
                project_id,
                deployment_id,
                last_seen,
                last_error,
            ));
        }
        let read = read_deployment(client, &url, api_token, budget)
            .await
            .map_err(|error| OutcomeUnknown::Status {
                project_id,
                deployment_id,
                reason: error.to_string(),
            })?;
        match read {
            // Read within the budget, but the deadline passed while it
            // completed: too late to count.
            Poll::Ready(_) if Instant::now() > deadline => {}
            Poll::Ready(deployment) => {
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
            Poll::Retry(reason) => last_error = Some(reason),
        }

        if Instant::now() + POLL_INTERVAL > deadline {
            println!();
            return Err(status_wait_timed_out(
                timeout_secs,
                project_id,
                deployment_id,
                last_seen,
                last_error,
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
        match read_deployment_page(
            client,
            api_url,
            api_token,
            project_id,
            environment_id,
            REQUEST_TIMEOUT,
        )
        .await
        {
            // Newest first: the API orders a project's deployments by
            // `created_at` descending. An empty history is a baseline of 0,
            // not "unknown".
            Ok(Poll::Ready(page)) => {
                return Some(page.deployments.first().map(|entry| entry.id).unwrap_or(0))
            }
            Ok(Poll::Retry(_)) if attempt < BASELINE_ATTEMPTS => {
                tokio::time::sleep(POLL_INTERVAL).await
            }
            Ok(Poll::Retry(_)) | Err(_) => return None,
        }
    }
    None
}

/// One page of an environment's deployments, read within `budget`. `Retry`
/// when the server was briefly unable to answer (a 5xx, 429, a timeout, a
/// dropped body), so the caller asks again within its own deadline; `Err` for
/// an answer that will not change (401, 403, a 404 for the project).
async fn read_deployment_page(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    project_id: i32,
    environment_id: i32,
    budget: Duration,
) -> anyhow::Result<Poll<DeploymentListResponse>> {
    let url = management_api_url(
        api_url,
        &format!("/projects/{project_id}/deployments?environment_id={environment_id}"),
    );
    within_budget(
        budget,
        async {
            let response = match client
                .get(&url)
                .header("Authorization", format!("Bearer {api_token}"))
                .timeout(budget)
                .send()
                .await
            {
                Ok(response) => response,
                Err(error) if is_transient_send_error(&error) => {
                    return Ok(Answer::Poll(Poll::Retry(format!(
                        "request failed: {error}"
                    ))))
                }
                Err(error) => return Err(anyhow::anyhow!("Failed to list deployments: {}", error)),
            };
            let status = response.status();
            if !status.is_success() {
                if is_transient(status) {
                    return Ok(Answer::Poll(Poll::Retry(format!(
                        "the API answered {status}"
                    ))));
                }
                return Ok(Answer::Refused(status, response));
            }
            match response.json().await {
                Ok(deployments) => Ok(Answer::Poll(Poll::Ready(deployments))),
                Err(error) if is_transient_body_error(&error) => Ok(Answer::Poll(Poll::Retry(
                    format!("the response body could not be read: {error}"),
                ))),
                Err(error) => Err(anyhow::anyhow!(
                    "Failed to parse deployments response: {}",
                    error
                )),
            }
        },
        |status, body| refused_read(status, &body, LIST_ADVICE),
    )
    .await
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
///
/// Finding the deployment and waiting for it share one deadline: every list
/// read is capped at the time left, a page that completes after the deadline
/// is not accepted, and the status wait gets only what discovery left over.
pub(crate) async fn wait_for_triggered_deployment(
    client: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    project_id: i32,
    environment_id: i32,
    after_id: i32,
    timeout_secs: u64,
) -> anyhow::Result<()> {
    let deadline = deadline_after(timeout_secs);
    let mut listed = false;
    let mut last_error: Option<String> = None;

    let deployment_id = loop {
        let budget = request_budget(deadline);
        if !budget.is_zero() {
            match read_deployment_page(
                client,
                api_url,
                api_token,
                project_id,
                environment_id,
                budget,
            )
            .await
            .map_err(|error| OutcomeUnknown::Triggered {
                project_id,
                reason: error.to_string(),
            })? {
                // Completed after the deadline: too late to count.
                Poll::Ready(_) if Instant::now() > deadline => {}
                Poll::Ready(page) => {
                    listed = true;
                    // This read succeeded: an earlier failure no longer
                    // describes the list.
                    last_error = None;
                    let newest = page
                        .deployments
                        .iter()
                        .map(|entry| entry.id)
                        .filter(|id| *id > after_id)
                        .max();
                    if let Some(id) = newest {
                        break id;
                    }
                }
                Poll::Retry(reason) => last_error = Some(reason),
            }
        }
        if Instant::now() + POLL_INTERVAL > deadline {
            if listed && last_error.is_none() {
                return Err(anyhow::anyhow!(
                    "Deployment timed out after {timeout_secs}s: the pipeline was triggered but no new deployment appeared for project {project_id} environment {environment_id}"
                ));
            }
            // An earlier good read only shows nothing new had appeared by
            // then: the deployment may exist unseen.
            let when = if listed {
                "when the list was last read there was no new one, and it could not be refreshed after that"
            } else {
                "the list was never readable"
            };
            let error = last_error.unwrap_or_else(|| "no time was left to ask".to_string());
            return Err(OutcomeUnknown::Triggered {
                project_id,
                reason: format!(
                    "timed out after {timeout_secs}s looking for the new one in environment {environment_id}: {when} ({error})"
                ),
            }
            .into());
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    };

    wait_for_deployment_until(
        client,
        api_url,
        api_token,
        project_id,
        deployment_id,
        deadline,
        timeout_secs,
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

    /// With `--timeout 3`, the first read drops its body and the retry at
    /// t=2s gets headers at once and its body only at t=7s. The retry is
    /// capped at the second left, so the wait times out at the deadline
    /// instead of reporting a `completed` that arrived four seconds late (and,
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
                Reply::SlowBody(Duration::from_secs(5), COMPLETED_DEPLOYMENT.to_string())
            }
        })
        .await;
        let started = Instant::now();

        let error = wait_for_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 7, 3)
            .await
            .expect_err("a status that arrives after the deadline is not a success");

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait ran {:?}, past its 3s deadline",
            started.elapsed()
        );
        let message = error.to_string();
        assert!(
            message.contains("could not be read: timed out after 3s"),
            "{message}"
        );
        assert!(error.is::<OutcomeUnknown>(), "{message}");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "the delayed retry was not made"
        );
    }

    /// The git path with `--timeout 3`: the first list read drops its body,
    /// and the retry only delivers the new deployment's id at t=7s. That id is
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
                        Duration::from_secs(5),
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

        let error =
            wait_for_triggered_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 3, 6, 3)
                .await
                .expect_err("a deployment id that arrives after the deadline is not followed");

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait ran {:?}, past its 3s deadline",
            started.elapsed()
        );
        assert!(error.to_string().contains("timed out after 3s"), "{error}");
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

        let error =
            wait_for_triggered_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 3, 6, 3)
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

        let error =
            wait_for_triggered_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 3, 6, 1)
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

        let error =
            wait_for_triggered_deployment(&reqwest::Client::new(), &api, "tk_test", 2, 3, 6, 1)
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
}
