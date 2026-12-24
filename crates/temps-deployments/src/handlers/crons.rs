// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Cron Jobs API Handlers
//!
//! API endpoints for managing scheduled tasks and cron jobs

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_auth::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use tracing::info;
use utoipa::{OpenApi, ToSchema};

use crate::handlers::types::AppState;
use crate::services::cron_jobs::pending_run_due_at;
use crate::services::database_cron_service::{
    interrupted_call_message, interrupted_run_message, HTTP_CALL_STALE_AFTER,
};

#[derive(OpenApi)]
#[openapi(
    paths(
        get_environment_crons,
        get_cron_by_id,
        get_cron_executions
    ),
    components(
        schemas(CronInfo, CronExecutionInfo, CronRunState, PaginationParams)
    ),
    info(
        title = "Cron Jobs API",
        description = "API endpoints for managing scheduled tasks and cron jobs. \
        Handles creation, monitoring, and execution history of scheduled operations.",
        version = "1.0.0"
    ),
    tags(
        (name = "Crons", description = "Cron jobs management API")
    )
)]
pub struct CronApiDoc;

pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/environments/{env_id}/crons",
            get(get_environment_crons),
        )
        .route(
            "/projects/{project_id}/environments/{env_id}/crons/{cron_id}",
            get(get_cron_by_id),
        )
        .route(
            "/projects/{project_id}/environments/{env_id}/crons/{cron_id}/executions",
            get(get_cron_executions),
        )
}

#[derive(Serialize, ToSchema)]
pub struct CronInfo {
    id: i32,
    project_id: i32,
    environment_id: i32,
    path: String,
    schedule: String,
    next_run: Option<String>,
    created_at: String,
    updated_at: String,
    deleted_at: Option<String>,
    /// `http` (a GET to `path` on the running deployment), `job`
    /// (`command` run in the environment's image until it exits) or
    /// `workflow` (a run of the durable workflow `workflow` started). For a
    /// `job`, `path` is the cron's key, `job:<name>`; for a `workflow`,
    /// `workflow:<name>`.
    #[schema(example = "http")]
    mode: String,
    /// The argv a `job` cron runs. Absent for `http`.
    command: Option<Vec<String>>,
    /// `allow | forbid | replace`: what a `job` run does while the previous
    /// one is still active.
    #[schema(example = "forbid")]
    concurrency_policy: String,
    /// A `job` run that cannot start within this many seconds of its
    /// scheduled time is skipped.
    starting_deadline_seconds: Option<i32>,
    /// Attempts after the first when a `job` run fails.
    retry_limit: i32,
    /// Maximum run time of a `job` run; absent takes the default (3600).
    timeout_seconds: Option<i32>,
    /// How long a finished `job` run's container is kept; absent takes the
    /// default (600).
    ttl_seconds_after_finished: Option<i32>,
    /// The durable workflow a `workflow` cron starts. Absent otherwise.
    workflow: Option<String>,
    /// Whether a `workflow` cron gives its runs an input (set in
    /// `.temps.yaml`).
    has_workflow_input: bool,
}

impl From<temps_entities::crons::Model> for CronInfo {
    fn from(cron: temps_entities::crons::Model) -> Self {
        let command = cron
            .command
            .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok());
        Self {
            id: cron.id,
            project_id: cron.project_id,
            environment_id: cron.environment_id,
            path: cron.path,
            schedule: cron.schedule,
            next_run: cron.next_run.map(|dt| dt.to_rfc3339()),
            created_at: cron.created_at.to_rfc3339(),
            updated_at: cron.updated_at.to_rfc3339(),
            deleted_at: cron.deleted_at.map(|dt| dt.to_rfc3339()),
            mode: cron.mode,
            command,
            concurrency_policy: cron.concurrency_policy,
            starting_deadline_seconds: cron.starting_deadline_seconds,
            retry_limit: cron.retry_limit,
            timeout_seconds: cron.timeout_seconds,
            ttl_seconds_after_finished: cron.ttl_seconds_after_finished,
            workflow: cron.workflow_name,
            has_workflow_input: cron.workflow_input.is_some(),
        }
    }
}

/// Where a cron run is: still going, or how it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CronRunState {
    /// Started and not finished: an `http` call waiting for its answer, a
    /// `job` run executing, a `workflow` run in progress.
    Running,
    /// An `http` call answered with a 2xx status, or a run that succeeded.
    Succeeded,
    /// An `http` call answered with another status or not at all (its
    /// server stopped before recording the answer), or a run that failed.
    Failed,
    /// Not started, `error_message` says why (the previous run had not
    /// finished, the starting deadline had passed).
    Skipped,
}

impl CronRunState {
    /// The state of `exec` at `now`: stored for every run except an `http`
    /// call that finished, whose outcome is its status code. An `http` call
    /// or a claimed `job` occurrence still recorded as running past
    /// [`HTTP_CALL_STALE_AFTER`] is failed: its server stopped before
    /// recording the answer or starting the run, and the row is marked so
    /// when the cron next runs.
    fn at(
        exec: &temps_entities::cron_executions::Model,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        use temps_entities::cron_executions::{
            STATE_FAILED, STATE_RUNNING, STATE_SKIPPED, STATE_SUCCEEDED,
        };
        match exec.state.as_deref() {
            Some(STATE_RUNNING) if is_interrupted(exec, now) => Self::Failed,
            Some(STATE_RUNNING) => Self::Running,
            Some(STATE_SUCCEEDED) => Self::Succeeded,
            Some(STATE_SKIPPED) => Self::Skipped,
            Some(STATE_FAILED) => Self::Failed,
            // Not a state this server writes: report it as not succeeded
            // rather than guess.
            Some(_) => Self::Failed,
            None if (200..300).contains(&exec.status_code) => Self::Succeeded,
            None => Self::Failed,
        }
    }
}

/// A `running` row with no run behind it (an `http` call, or a `job`
/// occurrence that is claimed and not decided) for longer than a server
/// that is still there leaves one.
fn is_interrupted(
    exec: &temps_entities::cron_executions::Model,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    exec.workload_id.is_none()
        && exec.workflow_run_id.is_none()
        && chrono::Duration::from_std(HTTP_CALL_STALE_AFTER)
            .is_ok_and(|stale_after| exec.executed_at + stale_after <= now)
}

#[derive(Serialize, ToSchema)]
pub struct CronExecutionInfo {
    id: i32,
    cron_id: i32,
    executed_at: String,
    url: String,
    /// The `http` call's answer status. `0` while `state` is `running` and
    /// for a skipped occurrence; set by the gateway for `job` and `workflow`
    /// runs (200 succeeded, 500 failed).
    status_code: i32,
    headers: String,
    /// How long the `http` call took. `0` while `state` is `running`.
    response_time_ms: i32,
    error_message: Option<String>,
    /// Whether the run is still going, and how it ended: read this before
    /// `status_code`, which an `http` call only has once it is answered.
    state: CronRunState,
    /// Exit code of the run's last attempt.
    exit_code: Option<i32>,
    /// Attempts made (1 + retries).
    attempt: Option<i32>,
    /// When a `job` run finished, ISO 8601 UTC.
    finished_at: Option<String>,
    /// The last lines of the run's output, with secret values redacted.
    output_tail: Option<String>,
    /// The workload the `job` run executed as.
    workload_id: Option<i64>,
    /// The durable workflow run a `workflow` cron started.
    workflow_run_id: Option<uuid::Uuid>,
}

impl From<temps_entities::cron_executions::Model> for CronExecutionInfo {
    fn from(exec: temps_entities::cron_executions::Model) -> Self {
        let now = chrono::Utc::now();
        let state = CronRunState::at(&exec, now);
        let running = exec.state.as_deref() == Some(temps_entities::cron_executions::STATE_RUNNING);
        // A `job` occurrence that is claimed and not decided yet.
        let claimed = running
            && exec.workload_id.is_none()
            && exec.workflow_run_id.is_none()
            && pending_run_due_at(&exec.headers).is_some();
        let error_message = match (running && is_interrupted(&exec, now), claimed) {
            (true, true) => Some(interrupted_run_message()),
            (true, false) => Some(interrupted_call_message()),
            (false, _) => exec.error_message,
        };
        Self {
            id: exec.id,
            cron_id: exec.cron_id,
            executed_at: exec.executed_at.to_rfc3339(),
            url: exec.url,
            status_code: exec.status_code,
            // What a claimed `job` occurrence keeps there until it is
            // decided is the scheduler's, not an answer's headers.
            headers: if claimed {
                "{}".to_string()
            } else {
                exec.headers
            },
            response_time_ms: exec.response_time_ms,
            state,
            error_message,
            exit_code: exec.exit_code,
            attempt: exec.attempt,
            finished_at: exec
                .finished_at
                .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            output_tail: exec.output_tail,
            workload_id: exec.workload_id,
            workflow_run_id: exec.workflow_run_id,
        }
    }
}

#[derive(Deserialize, ToSchema)]
pub struct PaginationParams {
    #[serde(default = "default_page")]
    page: i64,
    #[serde(default = "default_per_page")]
    per_page: i64,
}

fn default_page() -> i64 {
    1
}

fn default_per_page() -> i64 {
    20
}

/// Convert database errors to Problem Details
impl From<crate::jobs::configure_crons::CronConfigError> for Problem {
    fn from(error: crate::jobs::configure_crons::CronConfigError) -> Self {
        match error {
            crate::jobs::configure_crons::CronConfigError::DatabaseError(msg) => {
                ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .type_("https://temps.sh/probs/cron-database-error")
                    .title("Database Error")
                    .detail(&msg)
                    .build()
            }
            crate::jobs::configure_crons::CronConfigError::InvalidSchedule(msg) => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .type_("https://temps.sh/probs/invalid-cron-schedule")
                    .title("Invalid Cron Schedule")
                    .detail(&msg)
                    .build()
            }
            crate::jobs::configure_crons::CronConfigError::ConfigError(msg) => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .type_("https://temps.sh/probs/cron-config-error")
                    .title("Configuration Error")
                    .detail(&msg)
                    .build()
            }
        }
    }
}

#[utoipa::path(
    get,
    path = "/projects/{project_id}/environments/{env_id}/crons",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("env_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 200, description = "List of cron jobs", body = Vec<CronInfo>),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Crons"
)]
async fn get_environment_crons(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path((project_id, env_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, CronsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker);

    info!(
        "Getting cron jobs for project {} environment {}",
        project_id, env_id
    );

    let crons = app_state
        .cron_service
        .get_environment_crons(project_id, env_id)
        .await?;

    let cron_infos: Vec<CronInfo> = crons.into_iter().map(CronInfo::from).collect();

    Ok(Json(cron_infos))
}

#[utoipa::path(
    get,
    path = "/projects/{project_id}/environments/{env_id}/crons/{cron_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("env_id" = i32, Path, description = "Environment ID"),
        ("cron_id" = i32, Path, description = "Cron Job ID")
    ),
    responses(
        (status = 200, description = "Cron job details", body = CronInfo),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Cron job not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Crons"
)]
async fn get_cron_by_id(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path((project_id, env_id, cron_id)): Path<(i32, i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, CronsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker);

    info!(
        "Getting cron job {} for project {} environment {}",
        cron_id, project_id, env_id
    );

    let cron = app_state
        .cron_service
        .get_cron_by_id(project_id, env_id, cron_id)
        .await?;

    let cron_info = CronInfo::from(cron);

    Ok(Json(cron_info))
}

#[utoipa::path(
    get,
    path = "/projects/{project_id}/environments/{env_id}/crons/{cron_id}/executions",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("env_id" = i32, Path, description = "Environment ID"),
        ("cron_id" = i32, Path, description = "Cron Job ID"),
        ("page" = Option<i64>, Query, description = "Page number (default: 1)"),
        ("per_page" = Option<i64>, Query, description = "Items per page (default: 20, maximum: 100)")
    ),
    responses(
        (status = 200, description = "List of cron job executions", body = Vec<CronExecutionInfo>),
        (status = 400, description = "per_page is above the maximum of 100"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Cron job not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Crons"
)]
async fn get_cron_executions(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path((project_id, env_id, cron_id)): Path<(i32, i32, i32)>,
    Query(pagination): Query<PaginationParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, CronsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker);

    info!(
        "Getting executions for cron job {} (page {}, per_page {})",
        cron_id, pagination.page, pagination.per_page
    );

    let executions = app_state
        .cron_service
        .get_cron_executions(
            project_id,
            env_id,
            cron_id,
            pagination.page,
            pagination.per_page,
        )
        .await?;

    let execution_infos: Vec<CronExecutionInfo> = executions
        .into_iter()
        .map(CronExecutionInfo::from)
        .collect();

    Ok(Json(execution_infos))
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_entities::cron_executions;

    fn execution(state: Option<&str>, status_code: i32) -> cron_executions::Model {
        cron_executions::Model {
            id: 1,
            cron_id: 2,
            executed_at: chrono::Utc::now(),
            url: "/tick".to_string(),
            status_code,
            headers: "{}".to_string(),
            response_time_ms: 0,
            error_message: None,
            workload_id: None,
            state: state.map(str::to_string),
            exit_code: None,
            attempt: None,
            finished_at: None,
            output_tail: None,
            workflow_run_id: None,
        }
    }

    /// An `http` call still waiting for its answer is reported as running,
    /// not as a call that answered with status 0; one that finished is
    /// reported by its status.
    #[test]
    fn an_http_call_reports_its_state() {
        let state = |state, status| CronRunState::at(&execution(state, status), chrono::Utc::now());
        assert_eq!(
            state(Some(cron_executions::STATE_RUNNING), 0),
            CronRunState::Running
        );
        assert_eq!(state(None, 204), CronRunState::Succeeded);
        assert_eq!(state(None, 503), CronRunState::Failed);
        assert_eq!(state(None, 0), CronRunState::Failed);
        assert_eq!(
            state(Some(cron_executions::STATE_SKIPPED), 0),
            CronRunState::Skipped
        );
        assert_eq!(
            state(Some(cron_executions::STATE_FAILED), 0),
            CronRunState::Failed
        );
        assert_eq!(
            state(Some(cron_executions::STATE_SUCCEEDED), 200),
            CronRunState::Succeeded
        );

        let running = serde_json::to_value(CronExecutionInfo::from(execution(
            Some(cron_executions::STATE_RUNNING),
            0,
        )))
        .expect("serialize");
        assert_eq!(running["state"], "running");
    }

    /// A call recorded as running for longer than any call can take lost its
    /// server: it is reported as failed, with why, not as running forever.
    #[test]
    fn an_http_call_running_past_the_stale_cutoff_is_reported_failed() {
        let mut call = execution(Some(cron_executions::STATE_RUNNING), 0);
        call.executed_at = chrono::Utc::now()
            - chrono::Duration::from_std(HTTP_CALL_STALE_AFTER).expect("duration")
            - chrono::Duration::seconds(1);
        let reported =
            serde_json::to_value(CronExecutionInfo::from(call.clone())).expect("serialize");
        assert_eq!(reported["state"], "failed");
        assert!(reported["error_message"]
            .as_str()
            .is_some_and(|message| message.starts_with("Interrupted")));

        // A job run is not an HTTP call: its finalizer settles it.
        call.workload_id = Some(9);
        assert_eq!(
            CronRunState::at(&call, chrono::Utc::now()),
            CronRunState::Running
        );
    }

    /// A `job` occurrence that is claimed and not decided yet is reported
    /// as running, and what it keeps in `headers` meanwhile is not shown as
    /// an answer's headers. Once it has been so for longer than a server
    /// that is still there takes, it is reported as failed, with why: the
    /// row itself is only closed by the cron's next claim, which a cron
    /// that was removed or has no further occurrence never makes.
    #[test]
    fn a_claimed_job_occurrence_is_reported_as_running_until_its_server_is_gone() {
        let mut claimed = execution(Some(cron_executions::STATE_RUNNING), 0);
        claimed.headers = crate::services::cron_jobs::pending_run_headers(chrono::Utc::now());
        claimed.executed_at = chrono::Utc::now() - chrono::Duration::minutes(5);

        let reported =
            serde_json::to_value(CronExecutionInfo::from(claimed.clone())).expect("serialize");
        assert_eq!(reported["state"], "running");
        assert_eq!(reported["error_message"], serde_json::Value::Null);
        assert_eq!(reported["headers"], "{}");

        claimed.executed_at = chrono::Utc::now()
            - chrono::Duration::from_std(HTTP_CALL_STALE_AFTER).expect("duration")
            - chrono::Duration::seconds(1);
        let reported = serde_json::to_value(CronExecutionInfo::from(claimed)).expect("serialize");
        assert_eq!(reported["state"], "failed");
        assert!(
            reported["error_message"]
                .as_str()
                .is_some_and(|message| message.starts_with("Interrupted: the run was not started")),
            "{reported}"
        );
        assert_eq!(reported["headers"], "{}");
    }

    /// Only a claimed occurrence's `headers` are the scheduler's. The
    /// headers an endpoint answered with are shown as they are, whatever
    /// they are called.
    #[test]
    fn the_headers_of_an_answered_call_are_shown_whatever_they_are_called() {
        let mut answered = execution(None, 200);
        answered.headers =
            r#"{"pending_run_due_at":"2030-03-04T12:00:00Z","content-type":"text/plain"}"#
                .to_string();

        let reported =
            serde_json::to_value(CronExecutionInfo::from(answered.clone())).expect("serialize");

        assert_eq!(reported["state"], "succeeded");
        assert_eq!(reported["headers"], answered.headers.as_str());
    }
}
