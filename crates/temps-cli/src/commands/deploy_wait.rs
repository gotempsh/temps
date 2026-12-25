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
mod tests;
