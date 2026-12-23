// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Database Cron Configuration Service
//!
//! Implements cron job configuration using the database

use async_trait::async_trait;
use chrono::{DateTime, TimeZone as _, Timelike as _, Utc};
use cron::Schedule;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseBackend, DatabaseConnection,
    DatabaseTransaction, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Select,
    Set, Statement, TransactionTrait,
};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use temps_core::{EncryptionService, UtcDateTime};
use temps_database::DbConnection;
use temps_entities::{cron_executions, crons, deployment_containers, deployment_jobs, deployments};
use temps_monitoring::alarm_service::{AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest};
use thiserror::Error;
use tokio::sync::Semaphore;
use tokio::task::{self, JoinSet};
use tokio::time::{self, Duration};
use tracing::{debug, error, info, warn};

use crate::jobs::configure_crons::{CronConfig, CronConfigError, CronConfigService};
use crate::services::cron_jobs::{
    deployment_container_import, insert_running, is_due_after, job_dispatch_decision, job_spec,
    run_name, CronJobColumns, JobDispatch, CRON_OWNER_KIND, RECORD_RUN_FINALIZER,
};
use crate::services::deployment_token_service::{DeploymentTokenForDeploy, DeploymentTokenService};
use crate::services::image_check::{explained_when_slow, ImageCheck, ImageCheckError, ImageUse};
use crate::services::sensitive_envelope::{read_sealed_optional, SensitiveEnvelopeError};
use temps_core::CronConcurrencyPolicy;
use temps_entities::{environments, nodes, projects};
use temps_workload_plane::{ApplyRequest, Owner, WorkloadPlane};

mod pending_completions;
use pending_completions::{PendingCompletion, PendingCompletions};

#[derive(Error, Debug)]
pub enum CronServiceError {
    #[error("Database error: {0}")]
    DatabaseError(#[from] sea_orm::DbErr),

    #[error("Invalid cron schedule '{schedule}': {message}")]
    InvalidSchedule { schedule: String, message: String },

    #[error("Maximum number of crons ({max}) reached for environment {env_id}")]
    MaxCronsReached { max: i64, env_id: i32 },

    #[error("Couldn't execute cron {cron_id} at URL {url}: {message}")]
    ExecutionError {
        cron_id: i32,
        url: String,
        message: String,
    },

    #[error("Failed to execute cron {cron_id} at URL {url}: {message}")]
    ExecutionFailed {
        cron_id: i32,
        url: String,
        /// HTTP status the endpoint answered with.
        status: u16,
        message: String,
    },

    #[error("No active deployment found for environment {env_id}")]
    NoActiveDeployment { env_id: i32 },

    /// The deployment has replicas, but none the control plane can call:
    /// none publishes a port, or every one is on a node whose row is gone.
    #[error(
        "Cron {cron_id} was not run: none of the {replicas} replica(s) of deployment \
         {deployment_id} (environment {env_id}) has an address the control plane can call \
         (a published port on its node)"
    )]
    NoReachableReplica {
        cron_id: i32,
        deployment_id: i32,
        env_id: i32,
        replicas: usize,
    },

    /// A stored HTTP cron whose path would not stay on the app's own address.
    /// The row is kept but never run; the repository's `.temps.yaml` has to be
    /// fixed and redeployed.
    #[error(
        "Cron {cron_id} was not run: its path '{path}' is not accepted ({reason}); fix the \
         `path` in .temps.yaml and redeploy"
    )]
    InvalidCronPath {
        cron_id: i32,
        path: String,
        reason: String,
    },

    #[error("Could not build the HTTP client for cron requests: {reason}")]
    HttpClient { reason: String },

    #[error("HTTP request failed: {0}")]
    HttpError(#[from] reqwest::Error),

    #[error("Cron {cron_id} not found in project {project_id}, environment {env_id}")]
    CronNotFound {
        cron_id: i32,
        project_id: i32,
        env_id: i32,
    },

    #[error("Failed to get database connection: {0}")]
    ConnectionError(String),

    #[error("Failed to notify about cron error: {0}")]
    NotificationError(String),

    #[error("Workload plane {operation} for job cron {cron_id} failed: {message}")]
    WorkloadPlane {
        cron_id: i32,
        operation: &'static str,
        message: String,
    },

    #[error(
        "Job cron {cron_id} cannot run: deployment {deployment_id} of environment {env_id} \
         has no container image (a job runs in the environment's current deployment image)"
    )]
    NoJobImage {
        cron_id: i32,
        deployment_id: i32,
        env_id: i32,
    },

    /// Another scheduler held the cron's turn
    /// ([`DatabaseCronConfigService::lock_job_decision`]) for the whole wait.
    #[error(
        "Job cron {cron_id}: the run due at {due_at} was not started: after {waited_ms}ms \
         another Temps server sharing the database was still deciding a run of this cron, so \
         whether this one may start could not be decided"
    )]
    JobDecisionLockTimeout {
        cron_id: i32,
        due_at: DateTime<Utc>,
        waited_ms: u128,
    },
}

/// Floor for the cron scheduler's between-tick sleep.
///
/// See [`DatabaseCronConfigService::duration_until_next_minute`].
/// Most cron executions one request returns.
const MAX_CRON_EXECUTIONS_PER_PAGE: i64 = 100;

const MIN_SCHEDULER_SLEEP: Duration = Duration::from_secs(1);

/// Upper bound on raising and delivering one cron failure alarm. Delivery runs
/// off the scheduler, so this only bounds how long a stalled notification
/// provider can keep the task alive.
const ALARM_DELIVERY_TIMEOUT: Duration = Duration::from_secs(60);

/// How long connecting to a replica for an HTTP cron may take. A replica on
/// a node that stopped answering fails within this, with the cause, instead
/// of the operating system's much longer connect timeout.
const CRON_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Upper bound on one HTTP cron request, answer included. Each cron runs in
/// its own task, so a request that never completes (a pooled connection to a
/// node that died) holds only its own cron and one of the
/// [`MAX_CONCURRENT_CRON_RUNS`] slots, until this expires.
const CRON_REQUEST_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Upper bound on checking the image of one `job` run. The run waits for the
/// answer in one of the [`MAX_CONCURRENT_CRON_RUNS`] slots, so it may hold it
/// no longer than an HTTP call can.
const JOB_IMAGE_CHECK_TIMEOUT: Duration = CRON_REQUEST_TIMEOUT;

/// Longest a `job` run waits for its cron's turn
/// ([`DatabaseCronConfigService::lock_job_decision`]). Whoever has the turn
/// reads the cron's active runs and stores one: a few statements. A wait
/// this long means it is stuck, and the run fails with
/// [`CronServiceError::JobDecisionLockTimeout`] instead of waiting on in one
/// of the [`MAX_CONCURRENT_CRON_RUNS`] slots.
const JOB_DECISION_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Takes the turn of the cron `$1` until the transaction ends: an advisory
/// lock on that row of this database's `crons` table, which no statement
/// on the table itself waits for.
const JOB_DECISION_LOCK: &str = "SELECT pg_advisory_xact_lock('crons'::regclass::oid::integer, $1)";

/// Age past which an HTTP call still recorded as `running` no longer stops
/// the cron's next occurrence: the server making it stopped before it could
/// record the answer. Longer than any call can take, so a call that is
/// still going always counts.
pub(crate) const HTTP_CALL_STALE_AFTER: Duration =
    Duration::from_secs(CRON_REQUEST_TIMEOUT.as_secs() + 5 * 60);

/// Most crons processed at once (an HTTP request waiting for its answer, or
/// a `job`/`workflow` run being dispatched). A due cron beyond this waits in
/// its task for a slot; the scheduler itself never waits, so one slow
/// endpoint cannot delay the crons due after it. Ten matches the batch size
/// the scheduler used before and keeps the open connections and DB work of
/// a 1 vCPU / 2 GB server small.
const MAX_CONCURRENT_CRON_RUNS: usize = 10;

/// Node status of a node whose heartbeats stopped.
const NODE_STATUS_OFFLINE: &str = "offline";

/// The variable an app compares a cron call's `Authorization` header with.
const CRON_SECRET_VARIABLE: &str = "CRON_SECRET";

/// What a cron call to a deployment authenticates with.
#[derive(Debug, PartialEq, Eq)]
enum DeployedCronSecret {
    /// The `CRON_SECRET` its containers were started with.
    Recorded(String),
    /// Its variables are recorded but hold no `CRON_SECRET` (it was deployed
    /// by a version that took it from a withheld token), or cannot be read:
    /// nothing is sent.
    Unreadable,
    /// No variables are recorded (a version that stored none made it): its
    /// containers got the environment's injected token, which is sent if it
    /// is usable.
    Unrecorded,
}

/// What a deploy job's config says about its `CRON_SECRET`.
enum RecordedCronSecret {
    Secret(String),
    /// Variables are recorded, without one.
    NotAmongVariables,
    /// No variables are recorded.
    NoVariables,
}

/// The jobs that start a deployment's containers, and so hold in their config
/// the variables those containers got.
const CONTAINER_JOB_TYPES: [&str; 3] = ["DeployImageJob", "DeployContainerJob", "DeployComposeJob"];

/// The config fields those variables are sealed under: image deployments use
/// the first, Compose stacks the second.
const DEPLOYED_VARIABLE_FIELDS: [&str; 2] = ["environment_variables", "environment_vars"];

/// Database-backed cron configuration service
pub struct DatabaseCronConfigService {
    db: Arc<DatabaseConnection>,
    /// Never follows a redirect: a cron request goes to the app's own
    /// container and carries its `CRON_SECRET`, and the
    /// app (the repository's code) chooses what it answers with.
    http_client: reqwest::Client,
    queue: Arc<dyn temps_core::JobQueue>,
    deployment_token_service: Arc<DeploymentTokenService>,
    /// Opens the variables a deployment was started with.
    encryption_service: Arc<EncryptionService>,
    /// Raises an alarm (and its notifications) when an invocation fails.
    /// Late-bound: the monitoring plugin registers after this one, so it is
    /// set from `initialize_plugin_services`. Unset means failures are only
    /// recorded in the execution history.
    alarm_service: OnceLock<Arc<AlarmService>>,
    /// Runs `job` crons (ADR-055 §14). Late-bound like the alarm service:
    /// the plane needs the audit logger, which is only resolvable once
    /// every plugin has registered. Unset means `job` crons are recorded
    /// as failed with that reason; `http` crons never use it.
    plane: OnceLock<Arc<WorkloadPlane>>,
    /// Starts the runs of `workflow` crons (ADR-106 §9). Late-bound: set
    /// from `initialize_plugin_services` when the workflows plugin is
    /// loaded. Unset means `workflow` crons are recorded as failed with
    /// that reason.
    workflows: OnceLock<Arc<dyn temps_core::WorkflowControl>>,
    /// Asked before a `job` run starts a container from the deployment's
    /// image. Set from `initialize_plugin_services`, and only when a plugin
    /// checks images. Unset means there is nothing to ask.
    image_check: OnceLock<Arc<dyn ImageCheck>>,
    /// Longest a `job` run waits for its cron's turn:
    /// [`JOB_DECISION_LOCK_TIMEOUT`].
    job_decision_lock_timeout: Duration,
    /// Results and alarms of `http` calls the database could not take when
    /// the call ended, written again on every sweep before anything is
    /// claimed ([`pending_completions`]).
    pending: Arc<PendingCompletions>,
}

/// Whether a database error is one that clears without operator action (no
/// connection could be had, or it dropped, or the server is restarting),
/// so writing again can succeed.
fn is_transient_db_error(error: &sea_orm::DbErr) -> bool {
    use sea_orm::{sqlx, DbErr, RuntimeErr};
    match error {
        DbErr::ConnectionAcquire(_) | DbErr::Conn(_) => true,
        DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error)) => {
            match error {
                sqlx::Error::Io(_)
                | sqlx::Error::PoolTimedOut
                | sqlx::Error::PoolClosed
                | sqlx::Error::WorkerCrashed => true,
                // Connection exceptions (class 08), the server shutting
                // down or starting (57P01-57P03), and a serialization
                // failure or deadlock (40001, 40P01).
                sqlx::Error::Database(error) => error.code().is_some_and(|code| {
                    code.starts_with("08")
                        || matches!(&*code, "57P01" | "57P02" | "57P03" | "40001" | "40P01")
                }),
                _ => false,
            }
        }
        _ => false,
    }
}

/// Whether a database error is a wait for a lock that ran into the
/// transaction's `lock_timeout` (`lock_not_available`, SQLSTATE 55P03).
fn is_lock_timeout(error: &sea_orm::DbErr) -> bool {
    use sea_orm::{sqlx, DbErr, RuntimeErr};
    match error {
        DbErr::Exec(RuntimeErr::SqlxError(sqlx::Error::Database(error)))
        | DbErr::Query(RuntimeErr::SqlxError(sqlx::Error::Database(error))) => {
            error.code().as_deref() == Some("55P03")
        }
        _ => false,
    }
}

/// How an `http` call's answer is written again when the database fails
/// transiently: three attempts within about a second and a half, so a run
/// holds its slot only briefly.
fn answer_write_retry() -> temps_core::retry::RetryConfig {
    temps_core::retry::RetryConfig::new(3)
        .with_base_delay(Duration::from_millis(500))
        .with_max_delay(Duration::from_secs(1))
}

/// Why an `http` call recorded as running for longer than
/// [`HTTP_CALL_STALE_AFTER`] is reported as failed.
pub(crate) fn interrupted_call_message() -> String {
    format!(
        "Interrupted: no answer was recorded within {}s of the call; the Temps server \
         making it stopped (a restart, say) before it could record one",
        HTTP_CALL_STALE_AFTER.as_secs()
    )
}

/// What [`DatabaseCronConfigService::claim_occurrence`] did.
enum Claim {
    /// Claimed at `at`; for an `http` cron, the call's `running` row. The
    /// claim also took `catch_up`, a later occurrence that has already
    /// come and can still start, which this run starts straight after.
    Claimed {
        at: DateTime<Utc>,
        http_call: Option<i32>,
        catch_up: Option<UtcDateTime>,
    },
    /// Claimed, and recorded as skipped: the cron's previous call has not
    /// finished.
    StillCalling,
    /// Another scheduler ran or skipped it, or the cron changed or was
    /// removed, since it was read.
    Elsewhere,
}

/// What the scheduler does with a due cron, given the runs it has started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    /// No run of this cron is in flight: start one.
    Start,
    /// The due occurrence is the one a task already holds, still waiting for
    /// a slot or running: it is neither started again nor skipped. A task
    /// advances `next_run` only once it has a slot, so until then every
    /// sweep reads the occurrence it is waiting to run.
    AlreadyHeld,
    /// A later occurrence came due while the previous run is still going:
    /// skip it, as the `forbid` policy says.
    Overlaps,
    /// The cron was rescheduled (a redeploy) while its run has not yet
    /// claimed an occurrence (it waits for a slot, or is reading the cron
    /// again). Nothing has run, so nothing is skipped: the run reads the
    /// cron once it has a slot and runs what is due then, or the next sweep
    /// after it ends starts it.
    Rescheduled,
    /// The run of this very occurrence ended after the due crons were read,
    /// before it advanced `next_run`: a stale read, not a new occurrence.
    JustRan,
}

/// The occurrence a cron run task holds.
struct HeldRun {
    /// Its due time (`None`: a never-scheduled cron being seeded).
    due_at: Option<UtcDateTime>,
    /// Set once the task has claimed an occurrence (moved `next_run` past
    /// it) and runs it; until then it waits for a slot or reads the cron.
    started: Arc<AtomicBool>,
}

/// The cron runs a scheduler has started and not yet reaped. Dropping it
/// aborts them.
///
/// Bounded: at most one task per cron (a cron still in flight is skipped,
/// not queued again), and at most [`MAX_CONCURRENT_CRON_RUNS`] of them
/// past the semaphore at once.
struct CronRuns {
    tasks: JoinSet<()>,
    /// The cron each task runs, so a finished (or panicked) task frees it.
    by_task: HashMap<task::Id, i32>,
    /// Crons with a task in `tasks`, with the occurrence that task holds.
    in_flight: HashMap<i32, HeldRun>,
    /// Crons whose task was reaped since the sweep began after claiming its
    /// occurrence, with the due time of that occurrence.
    finished: HashMap<i32, Option<UtcDateTime>>,
    permits: Arc<Semaphore>,
}

impl CronRuns {
    fn new(max_concurrent: usize) -> Self {
        Self {
            tasks: JoinSet::new(),
            by_task: HashMap::new(),
            in_flight: HashMap::new(),
            finished: HashMap::new(),
            permits: Arc::new(Semaphore::new(max_concurrent)),
        }
    }

    /// Start a sweep: forget the runs reaped during the previous one.
    fn begin_sweep(&mut self) {
        self.finished.clear();
    }

    /// Record the task `task_id` started to run `cron_id`'s occurrence due
    /// at `due_at`; it sets `started` once it has a slot.
    fn hold(
        &mut self,
        task_id: task::Id,
        cron_id: i32,
        due_at: Option<UtcDateTime>,
        started: Arc<AtomicBool>,
    ) {
        self.by_task.insert(task_id, cron_id);
        self.in_flight.insert(cron_id, HeldRun { due_at, started });
    }

    /// Decide what to do with `cron_id`, read as due at `due_at`.
    ///
    /// Reaps first, so a run that ended while the due crons were being read,
    /// or while an earlier cron of this sweep was handled, is not counted as
    /// still running.
    fn admit(&mut self, cron_id: i32, due_at: Option<UtcDateTime>) -> Admission {
        self.reap();
        match self.in_flight.get(&cron_id) {
            Some(held) if held.due_at == due_at => Admission::AlreadyHeld,
            Some(held) if !held.started.load(Ordering::Acquire) => Admission::Rescheduled,
            Some(_) => Admission::Overlaps,
            None if self.finished.get(&cron_id) == Some(&due_at) => Admission::JustRan,
            None => Admission::Start,
        }
    }

    /// Free the crons whose task has ended.
    fn reap(&mut self) {
        while let Some(joined) = self.tasks.try_join_next_with_id() {
            let task_id = match joined {
                Ok((task_id, ())) => task_id,
                Err(join_error) => {
                    let task_id = join_error.id();
                    error!(
                        cron_id = self.by_task.get(&task_id).copied(),
                        "Cron run task ended abnormally: {join_error}"
                    );
                    task_id
                }
            };
            if let Some(cron_id) = self.by_task.remove(&task_id) {
                // Only a run that claimed its occurrence ran it. One that
                // ended before (the cron could not be read again, or nothing
                // was due) ran nothing: a sweep still reading that occurrence
                // starts it again rather than taking it as just run, which
                // would leave it to a later sweep, possibly past its
                // starting deadline.
                if let Some(held) = self.in_flight.remove(&cron_id) {
                    if held.started.load(Ordering::Acquire) {
                        self.finished.insert(cron_id, held.due_at);
                    }
                }
            }
        }
    }
}

/// Where a `job` cron's run comes from: the environment's current
/// deployment.
struct JobTarget {
    image: String,
    deployment_id: i32,
    container_id: String,
    /// The node `container_id` runs on (`None`: the control plane). The run
    /// is pinned there: its variables are resolved for that node.
    container_node_id: Option<i32>,
    project_slug: String,
    /// The project's read-only root filesystem opt-in: the run starts from
    /// the same image as the deployment, so the same rule holds for it.
    read_only_root: Option<temps_workload::ReadOnlyRoot>,
}

impl JobTarget {
    fn image_use(&self, cron: &crons::Model) -> ImageUse {
        ImageUse {
            project_id: cron.project_id,
            environment_id: cron.environment_id,
            deployment_id: self.deployment_id,
            node_id: self.container_node_id,
        }
    }
}

impl DatabaseCronConfigService {
    pub fn new(
        db: Arc<DbConnection>,
        queue: Arc<dyn temps_core::JobQueue>,
        deployment_token_service: Arc<DeploymentTokenService>,
        encryption_service: Arc<EncryptionService>,
    ) -> Result<Self, CronServiceError> {
        // A 3xx answer is recorded as the cron's result. Following it would
        // send the request, and the deployment token, wherever the app points.
        let http_client = temps_core::http_client::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CRON_CONNECT_TIMEOUT)
            .timeout(CRON_REQUEST_TIMEOUT)
            .build()
            .map_err(|error| CronServiceError::HttpClient {
                reason: error.to_string(),
            })?;
        Ok(Self {
            db,
            http_client,
            queue,
            deployment_token_service,
            encryption_service,
            alarm_service: OnceLock::new(),
            plane: OnceLock::new(),
            workflows: OnceLock::new(),
            image_check: OnceLock::new(),
            job_decision_lock_timeout: JOB_DECISION_LOCK_TIMEOUT,
            pending: Arc::new(PendingCompletions::default()),
        })
    }

    /// Close `call`, the `running` row the claim recorded for `cron`, with
    /// `completed` (its answer, or why it was not made), retrying a
    /// transient database failure. If it still cannot be written, it is kept
    /// and written again by the next sweep, on this server, whoever claims
    /// the cron's next occurrence ([`pending_completions::flush`]); the HTTP
    /// request is never made again for it.
    async fn record_completion(
        &self,
        cron: &crons::Model,
        call: i32,
        completed: cron_executions::ActiveModel,
        at: DateTime<Utc>,
    ) -> Result<(), CronServiceError> {
        let written = answer_write_retry()
            .retry_if(
                || completed.clone().update(self.db.as_ref()),
                is_transient_db_error,
            )
            .await;
        match written {
            Ok(_) => Ok(()),
            Err(e) => {
                error!(
                    cron_id = cron.id,
                    project_id = cron.project_id,
                    execution_id = call,
                    "Could not record the result of cron {}'s call (execution {}); it is \
                     written again on the next sweep: {e}",
                    cron.id,
                    call
                );
                self.pending.keep(
                    call,
                    PendingCompletion {
                        cron_id: cron.id,
                        execution: Some(completed),
                        alarm: None,
                        at,
                    },
                );
                Err(CronServiceError::DatabaseError(e))
            }
        }
    }

    /// Write the kept completions of `cron_id`, or of every cron.
    async fn flush_pending_completions(&self, cron_id: Option<i32>) {
        pending_completions::flush(
            &self.pending,
            self.db.as_ref(),
            self.alarm_service.get(),
            cron_id,
        )
        .await;
    }

    /// Wire in the workflows engine that `workflow` crons start runs on.
    pub fn set_workflow_control(&self, control: Arc<dyn temps_core::WorkflowControl>) {
        let _ = self.workflows.set(control);
    }

    /// Wire in the workload plane that runs `job` crons.
    pub fn set_workload_plane(&self, plane: Arc<WorkloadPlane>) {
        let _ = self.plane.set(plane);
    }

    /// Wire in the check on the image of `job` runs.
    pub fn set_image_check(&self, check: Arc<dyn ImageCheck>) {
        let _ = self.image_check.set(check);
    }

    /// Wait at most `timeout` for a cron's turn, instead of
    /// [`JOB_DECISION_LOCK_TIMEOUT`].
    #[cfg(test)]
    fn with_job_decision_lock_timeout(mut self, timeout: Duration) -> Self {
        self.job_decision_lock_timeout = timeout;
        self
    }

    /// Wire in the alarm service once every plugin has registered.
    pub fn set_alarm_service(&self, alarm_service: Arc<AlarmService>) {
        let _ = self.alarm_service.set(alarm_service);
    }

    /// Normalize a cron schedule to the 6-field format required by the `cron` crate.
    ///
    /// Users write standard 5-field cron expressions in `.temps.yaml`:
    ///   "minute hour day month weekday"  (e.g. "0 0 * * *")
    ///
    /// The `cron` crate expects 6 fields (seconds prepended):
    ///   "second minute hour day month weekday"  (e.g. "0 0 0 * * *")
    ///
    /// This function detects 5-field expressions and prepends "0 " for seconds.
    /// 6-field and 7-field expressions are passed through unchanged.
    fn normalize_schedule(schedule: &str) -> String {
        let fields: Vec<&str> = schedule.split_whitespace().collect();
        if fields.len() == 5 {
            format!("0 {}", schedule)
        } else {
            schedule.to_string()
        }
    }

    /// Validate a cron schedule expression
    fn validate_cron_schedule(schedule: &str) -> Result<(), CronConfigError> {
        let normalized = Self::normalize_schedule(schedule);

        // Parse the cron schedule
        let parsed_schedule = cron::Schedule::from_str(&normalized).map_err(|e| {
            CronConfigError::InvalidSchedule(format!(
                "Invalid cron expression '{}': {}",
                schedule, e
            ))
        })?;

        // Validate minimum interval (1 minute)
        let upcoming = parsed_schedule.upcoming(Utc);
        let next_two: Vec<_> = upcoming.take(2).collect();

        if let [first, second] = next_two.as_slice() {
            let duration = *second - *first;
            if duration.num_seconds() < 60 {
                return Err(CronConfigError::InvalidSchedule(
                    "Cron schedule must be at least 1 minute apart".to_string(),
                ));
            }
        }

        Ok(())
    }

    /// Calculate the next run time for a cron schedule
    fn calculate_next_run(schedule: &str) -> Result<UtcDateTime, CronConfigError> {
        let normalized = Self::normalize_schedule(schedule);

        let parsed_schedule = cron::Schedule::from_str(&normalized).map_err(|e| {
            CronConfigError::InvalidSchedule(format!("Invalid cron expression: {}", e))
        })?;

        let next_run = parsed_schedule.upcoming(Utc).next().ok_or_else(|| {
            CronConfigError::InvalidSchedule("No upcoming execution time".to_string())
        })?;

        Ok(next_run)
    }
}

#[async_trait]
impl CronConfigService for DatabaseCronConfigService {
    async fn configure_crons(
        &self,
        project_id: i32,
        environment_id: i32,
        cron_configs: Vec<CronConfig>,
    ) -> Result<(), CronConfigError> {
        info!(
            "Configuring {} cron job(s) for project {} in environment {}",
            cron_configs.len(),
            project_id,
            environment_id
        );

        // Validate all cron schedules first
        for cron in &cron_configs {
            Self::validate_cron_schedule(&cron.schedule)?;
        }

        // Fetch existing crons for this project/environment
        let existing_crons = crons::Entity::find()
            .filter(crons::Column::ProjectId.eq(project_id))
            .filter(crons::Column::EnvironmentId.eq(environment_id))
            .filter(crons::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await
            .map_err(|e| {
                CronConfigError::DatabaseError(format!("Failed to fetch existing crons: {}", e))
            })?;

        // Check max crons limit per environment
        const MAX_CRONS_PER_ENV: usize = 10;
        let existing_paths: HashSet<_> = existing_crons.iter().map(|c| c.path.as_str()).collect();
        let new_crons_count = cron_configs
            .iter()
            .filter(|c| !existing_paths.contains(c.path.as_str()))
            .count();

        if existing_crons.len() + new_crons_count > MAX_CRONS_PER_ENV {
            return Err(CronConfigError::ConfigError(format!(
                "Maximum number of crons ({}) would be exceeded. Current: {}, New: {}",
                MAX_CRONS_PER_ENV,
                existing_crons.len(),
                new_crons_count
            )));
        }

        // Create a set of paths from repo crons for easier comparison
        let repo_cron_paths: HashSet<_> = cron_configs.iter().map(|c| c.path.as_str()).collect();

        // Mark crons as deleted if they're not in the repo config
        for existing_cron in &existing_crons {
            if !repo_cron_paths.contains(existing_cron.path.as_str()) {
                info!(
                    "Marking cron job '{}' as deleted (no longer in .temps.yaml)",
                    existing_cron.path
                );

                let mut cron_update: crons::ActiveModel = existing_cron.clone().into();
                cron_update.deleted_at = Set(Some(Utc::now()));
                cron_update.update(self.db.as_ref()).await.map_err(|e| {
                    CronConfigError::DatabaseError(format!("Failed to delete cron: {}", e))
                })?;
            }
        }

        // Process each cron from the repo
        for cron_config in cron_configs {
            // Check if cron already exists
            let existing_cron = existing_crons.iter().find(|c| c.path == cron_config.path);
            let job_columns = CronJobColumns::from_config(&cron_config);

            match existing_cron {
                Some(cron) if cron.schedule != cron_config.schedule => {
                    // Update schedule if it changed
                    info!(
                        "Updating cron job '{}': schedule changed from '{}' to '{}'",
                        cron.path, cron.schedule, cron_config.schedule
                    );

                    let next_run = Self::calculate_next_run(&cron_config.schedule)?;

                    let mut cron_update: crons::ActiveModel = cron.clone().into();
                    cron_update.schedule = Set(cron_config.schedule.clone());
                    cron_update.updated_at = Set(Utc::now());
                    cron_update.next_run = Set(Some(next_run));
                    job_columns.apply(&mut cron_update);
                    cron_update.update(self.db.as_ref()).await.map_err(|e| {
                        CronConfigError::DatabaseError(format!("Failed to update cron: {}", e))
                    })?;

                    info!(
                        "Updated cron job '{}' with schedule '{}', next run at {:?}",
                        cron.path, cron_config.schedule, next_run
                    );
                }
                // Same schedule, changed job settings (command, policy,
                // limits): update them without moving the next run. Never
                // true for an `http` cron, whose columns stay at their
                // defaults.
                Some(cron) if !job_columns.matches(cron) => {
                    info!(
                        "Updating job cron '{}' (cron {}): run settings changed",
                        cron.path, cron.id
                    );
                    let mut cron_update: crons::ActiveModel = cron.clone().into();
                    cron_update.updated_at = Set(Utc::now());
                    job_columns.apply(&mut cron_update);
                    cron_update.update(self.db.as_ref()).await.map_err(|e| {
                        CronConfigError::DatabaseError(format!(
                            "Failed to update job cron {} ('{}'): {}",
                            cron.id, cron.path, e
                        ))
                    })?;
                }
                Some(cron) => {
                    info!(
                        "✓ Cron job '{}' already exists with same schedule",
                        cron.path
                    );
                }
                None => {
                    // Create new cron
                    info!("Creating new cron job '{}'", cron_config.path);

                    let next_run = Self::calculate_next_run(&cron_config.schedule)?;
                    let now = Utc::now();

                    let mut new_cron = crons::ActiveModel {
                        project_id: Set(project_id),
                        environment_id: Set(environment_id),
                        path: Set(cron_config.path.clone()),
                        schedule: Set(cron_config.schedule.clone()),
                        created_at: Set(now),
                        updated_at: Set(now),
                        next_run: Set(Some(next_run)),
                        deleted_at: Set(None),
                        ..Default::default()
                    };
                    job_columns.apply(&mut new_cron);

                    match new_cron.insert(self.db.as_ref()).await {
                        Ok(cron) => {
                            info!(
                                "Created cron job '{}' with schedule '{}', next run at {:?}",
                                cron.path, cron.schedule, cron.next_run
                            );
                        }
                        Err(e) => {
                            error!("Failed to create cron job '{}': {}", cron_config.path, e);
                            return Err(CronConfigError::DatabaseError(format!(
                                "Failed to create cron: {}",
                                e
                            )));
                        }
                    }
                }
            }
        }

        info!(
            "Successfully configured cron jobs for project {} in environment {}",
            project_id, environment_id
        );

        Ok(())
    }
}

impl DatabaseCronConfigService {
    /// Get all cron jobs for a specific environment
    pub async fn get_environment_crons(
        &self,
        project_id: i32,
        env_id: i32,
    ) -> Result<Vec<crons::Model>, CronConfigError> {
        let crons_list = crons::Entity::find()
            .filter(crons::Column::ProjectId.eq(project_id))
            .filter(crons::Column::EnvironmentId.eq(env_id))
            .filter(crons::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await
            .map_err(|e| CronConfigError::DatabaseError(format!("Failed to fetch crons: {}", e)))?;

        Ok(crons_list)
    }

    /// Get a specific cron job by ID
    pub async fn get_cron_by_id(
        &self,
        project_id: i32,
        env_id: i32,
        cron_id: i32,
    ) -> Result<crons::Model, CronConfigError> {
        crons::Entity::find_by_id(cron_id)
            .filter(crons::Column::ProjectId.eq(project_id))
            .filter(crons::Column::EnvironmentId.eq(env_id))
            .filter(crons::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(|e| CronConfigError::DatabaseError(format!("Failed to fetch cron: {}", e)))?
            .ok_or_else(|| {
                CronConfigError::ConfigError(format!(
                    "Cron {} not found in project {}, environment {}",
                    cron_id, project_id, env_id
                ))
            })
    }

    /// Get execution history for a cron job
    pub async fn get_cron_executions(
        &self,
        project_id: i32,
        env_id: i32,
        cron_id: i32,
        page: i64,
        per_page: i64,
    ) -> Result<Vec<temps_entities::cron_executions::Model>, CronConfigError> {
        use temps_entities::cron_executions;

        // Refused rather than capped: this returns a bare array, so a client stopping
        // on a short page would miss the rest of the history.
        if per_page > MAX_CRON_EXECUTIONS_PER_PAGE {
            return Err(CronConfigError::ConfigError(format!(
                "per_page must be at most {MAX_CRON_EXECUTIONS_PER_PAGE} for the executions of \
                 cron {cron_id}, got {per_page}"
            )));
        }

        // First verify the cron exists and belongs to the project/environment
        let cron = self.get_cron_by_id(project_id, env_id, cron_id).await?;

        let query = cron_executions::Entity::find()
            .filter(cron_executions::Column::CronId.eq(cron_id))
            .order_by_desc(cron_executions::Column::ExecutedAt);

        let paginator = query.paginate(self.db.as_ref(), per_page.max(1) as u64);
        let mut executions = paginator
            .fetch_page(temps_core::config::page_index(page.max(1) as u64))
            .await
            .map_err(|e| {
                CronConfigError::DatabaseError(format!("Failed to fetch executions: {}", e))
            })?;

        // A workflow cron's runs finish on their own: settle the page's
        // finished ones, so the history never shows a done run as running.
        // Best effort: on failure the rows stay as they are.
        if let Some(control) = self.workflows.get() {
            if cron.mode == crons::MODE_WORKFLOW {
                if let Err(error) = super::cron_workflows::settle_workflow_executions(
                    self.db.as_ref(),
                    control.as_ref(),
                    &cron,
                    &mut executions,
                )
                .await
                {
                    warn!(cron_id, %error, "could not settle the finished runs of a workflow cron");
                }
            }
        }

        Ok(executions)
    }

    /// Time remaining until the top of the next minute.
    ///
    /// Replaces an `unwrap()`-based computation: `second()` and `nanosecond()`
    /// can exceed their usual range during a leap second, which made the old
    /// arithmetic capable of producing a negative `chrono::Duration` and
    /// panicking in `to_std()`. Clamping keeps the sleep inside one minute.
    ///
    /// Floored at [`MIN_SCHEDULER_SLEEP`]: during a leap second the clamp
    /// above can land a nanosecond short of the minute boundary, and a 1ns
    /// sleep would spin the scheduler loop — re-running the due query
    /// thousands of times in that second. One second of extra latency on a
    /// per-minute scheduler is not observable; a hot loop is.
    fn duration_until_next_minute(now: DateTime<Utc>) -> Duration {
        const NANOS_PER_MINUTE: u64 = 60 * 1_000_000_000;
        let into_minute = (u64::from(now.second()) * 1_000_000_000 + u64::from(now.nanosecond()))
            .min(NANOS_PER_MINUTE - 1);
        Duration::from_nanos(NANOS_PER_MINUTE - into_minute).max(MIN_SCHEDULER_SLEEP)
    }

    /// Select the crons that are due at `now`.
    ///
    /// The scheduler used to load the entire `crons` table every single
    /// minute and filter in Rust — 1,440 full scans a day, almost all of
    /// which decide to do nothing. `next_run` already existed and was already
    /// maintained; it just was not being used to narrow the query.
    ///
    /// `next_run IS NULL` is included so a row that has never been scheduled
    /// (or predates `next_run` being maintained) still gets picked up and
    /// seeded instead of sitting invisible forever. Soft-deleted rows are
    /// excluded here rather than in `process_cron` so they stop being fetched
    /// at all.
    fn due_crons_query(now: UtcDateTime) -> Select<crons::Entity> {
        crons::Entity::find()
            .filter(crons::Column::DeletedAt.is_null())
            .filter(
                Condition::any()
                    .add(crons::Column::NextRun.is_null())
                    .add(crons::Column::NextRun.lte(now)),
            )
    }

    /// Persist a cron's next occurrence.
    ///
    /// Uses `update_many` + `col_expr` rather than an ActiveModel save so the
    /// scheduler does not bump `updated_at` on every run — that column
    /// records when the *configuration* last changed, and the user sees it.
    async fn persist_next_run(
        &self,
        cron_id: i32,
        next_run: UtcDateTime,
    ) -> Result<(), CronServiceError> {
        crons::Entity::update_many()
            .col_expr(crons::Column::NextRun, Expr::value(next_run))
            .filter(crons::Column::Id.eq(cron_id))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Claim `cron`'s occurrence due at `due_at` for this scheduler, only
    /// while the row still names that occurrence and the configuration that
    /// was read; [`Claim::Elsewhere`] means another scheduler ran or skipped
    /// it, or a redeploy changed or removed the cron, since it was read.
    ///
    /// The claim first takes the cron's row lock, so claims of one cron by
    /// servers sharing the database take turns, and only then reads its
    /// time and decides what follows ([`after_due`]): a claim that waited on
    /// the lock past the starting deadline is seen as late, and the
    /// occurrence it catches up is one that can still start. `next_run`
    /// moves past that time (or onto the terminal sentinel when nothing is
    /// left), never onto an occurrence that is already due: the occurrence
    /// caught up is taken by this same claim, so no other scheduler can
    /// claim and run it too.
    ///
    /// Like [`Self::persist_next_run`], it leaves `updated_at` alone.
    ///
    /// An `http` cron, whose overlap is always forbidden, is not called
    /// while another call of it, from any server, is unfinished: the
    /// occurrence is recorded as skipped instead. A call that is made is
    /// recorded as `running` in the same commit.
    async fn claim_occurrence(
        &self,
        cron: &crons::Model,
        due_at: UtcDateTime,
        schedule: &Schedule,
        now: DateTime<Utc>,
    ) -> Result<Claim, CronServiceError> {
        let txn = self.db.begin().await?;
        // Locked only while it still names the occurrence that was read: a
        // claim that waited on another one re-reads the row, finds it moved
        // on and claims nothing.
        let locked = crons::Entity::find()
            .filter(crons::Column::Id.eq(cron.id))
            .filter(crons::Column::NextRun.eq(due_at))
            .filter(crons::Column::UpdatedAt.eq(cron.updated_at))
            .filter(crons::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(&txn)
            .await?;
        if locked.is_none() {
            return Ok(Claim::Elsewhere);
        }
        let at = Utc::now();
        // An `http` cron does not enforce a starting deadline: it is called
        // however late, so nothing after it is caught up.
        let deadline = if cron.mode == crons::MODE_HTTP {
            None
        } else {
            cron.starting_deadline_seconds
        };
        let after = after_due(schedule, due_at, now.max(at), deadline);
        crons::Entity::update_many()
            .col_expr(
                crons::Column::NextRun,
                Expr::value(after.next_run.unwrap_or_else(Self::retired_sentinel)),
            )
            .filter(crons::Column::Id.eq(cron.id))
            .exec(&txn)
            .await?;
        let mut http_call = None;
        if cron.mode == crons::MODE_HTTP {
            let stale_before = at
                - chrono::Duration::from_std(HTTP_CALL_STALE_AFTER)
                    .unwrap_or(chrono::Duration::MAX);
            // A call whose server stopped before recording its answer is
            // recorded as failed, not left running in the history.
            cron_executions::Entity::update_many()
                .col_expr(
                    cron_executions::Column::State,
                    Expr::value(cron_executions::STATE_FAILED),
                )
                .col_expr(
                    cron_executions::Column::ErrorMessage,
                    Expr::value(interrupted_call_message()),
                )
                .col_expr(cron_executions::Column::FinishedAt, Expr::value(at))
                .filter(cron_executions::Column::CronId.eq(cron.id))
                .filter(cron_executions::Column::State.eq(cron_executions::STATE_RUNNING))
                .filter(cron_executions::Column::WorkloadId.is_null())
                .filter(cron_executions::Column::WorkflowRunId.is_null())
                .filter(cron_executions::Column::ExecutedAt.lte(stale_before))
                .exec(&txn)
                .await?;
            let unfinished = cron_executions::Entity::find()
                .filter(cron_executions::Column::CronId.eq(cron.id))
                .filter(cron_executions::Column::State.eq(cron_executions::STATE_RUNNING))
                .filter(cron_executions::Column::WorkloadId.is_null())
                .filter(cron_executions::Column::WorkflowRunId.is_null())
                .filter(cron_executions::Column::ExecutedAt.gt(stale_before))
                .order_by_desc(cron_executions::Column::ExecutedAt)
                .one(&txn)
                .await?;
            if let Some(unfinished) = unfinished {
                let message = format!(
                    "ConcurrencyForbidden: the run due at {} was skipped because the call of \
                     cron {} started at {} (on this or another Temps server) has not finished; \
                     a call recorded as running for over {}s no longer counts",
                    due_at.to_rfc3339(),
                    cron.id,
                    unfinished.executed_at.to_rfc3339(),
                    HTTP_CALL_STALE_AFTER.as_secs()
                );
                Self::job_outcome(cron, at, cron_executions::STATE_SKIPPED, message)
                    .insert(&txn)
                    .await?;
                txn.commit().await?;
                warn!(
                    cron_id = cron.id,
                    project_id = cron.project_id,
                    environment_id = cron.environment_id,
                    due_at = %due_at.to_rfc3339(),
                    "Cron occurrence skipped: its previous call is still in progress"
                );
                return Ok(Claim::StillCalling);
            }
            let call = cron_executions::ActiveModel {
                cron_id: Set(cron.id),
                executed_at: Set(at),
                url: Set(cron.path.clone()),
                status_code: Set(0),
                headers: Set("{}".to_string()),
                response_time_ms: Set(0),
                state: Set(Some(cron_executions::STATE_RUNNING.to_string())),
                ..Default::default()
            }
            .insert(&txn)
            .await?;
            http_call = Some(call.id);
        }
        txn.commit().await?;
        if after.next_run.is_none() {
            info!(
                cron_id = cron.id,
                schedule = %cron.schedule,
                catch_up = ?after.catch_up.map(|at| at.to_rfc3339()),
                "Cron schedule has no further occurrences; retiring it once this run (and any \
                 occurrence it catches up) has started (redeploy with a live schedule to resume)"
            );
        }
        Ok(Claim::Claimed {
            at,
            http_call,
            catch_up: after.catch_up,
        })
    }

    /// Terminal `next_run` for a cron that can never fire again.
    ///
    /// The `crons` table has no `enabled` column, so `next_run` is the only
    /// place a "this will never run again" state can be recorded. `NULL` is
    /// already taken — [`Self::due_crons_query`] reads it as "never scheduled,
    /// seed me" — and any realistic timestamp is eventually reached by the
    /// `next_run <= now` predicate, so the sentinel is a fixed far-future
    /// instant. A retired cron is simply never selected by the due query
    /// again; the row stays visible, listable and editable, and re-deploying
    /// with a live schedule overwrites the sentinel through
    /// `configure_crons`'s normal `calculate_next_run` path.
    fn retired_sentinel() -> UtcDateTime {
        Utc.with_ymd_and_hms(9999, 12, 31, 23, 59, 59)
            .single()
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
    }

    /// Park a cron whose schedule has no further occurrences on the terminal
    /// sentinel so the scheduler stops re-selecting it every minute.
    async fn retire_cron(&self, cron: &crons::Model) -> Result<(), CronServiceError> {
        info!(
            cron_id = cron.id,
            schedule = %cron.schedule,
            "Cron schedule has no further occurrences; retiring it (redeploy with a live schedule to resume)"
        );
        self.persist_next_run(cron.id, Self::retired_sentinel())
            .await
    }

    /// Run the scheduler until the returned future is dropped, which aborts
    /// the cron runs it started.
    pub async fn start_cron_scheduler(self: Arc<Self>) {
        debug!("Starting cron scheduler");
        let mut runs = CronRuns::new(MAX_CONCURRENT_CRON_RUNS);

        loop {
            time::sleep(Self::duration_until_next_minute(Utc::now())).await;
            self.run_due_crons(&mut runs, Utc::now()).await;
        }
    }

    /// Start every cron due at `now` in its own task and return without
    /// waiting for them, so the next sweep starts on time however long an
    /// endpoint takes to answer (#2450).
    ///
    /// A cron is never processed twice at once. An occurrence that comes due
    /// while the previous one is still running is skipped and recorded as
    /// such: the `forbid` concurrency policy every `http` cron is stored
    /// with. An occurrence still waiting for a slot is not skipped: it runs
    /// once a slot frees up. Each run records its own result, as before.
    async fn run_due_crons(self: &Arc<Self>, runs: &mut CronRuns, now: DateTime<Utc>) {
        runs.begin_sweep();
        // Before any claim, and whether or not the cron is due now: a row
        // left `running` skips the cron's next occurrence on every server.
        self.flush_pending_completions(None).await;

        let crons_list = match Self::due_crons_query(now).all(self.db.as_ref()).await {
            Ok(crons_list) => crons_list,
            Err(e) => {
                error!("Failed to fetch due crons: {}", e);
                return;
            }
        };
        // Reaped after the read, not before it: a run that ended while the
        // due crons were read is then not counted as still running.
        runs.reap();

        if crons_list.is_empty() {
            return;
        }

        debug!(
            due = crons_list.len(),
            in_flight = runs.in_flight.len(),
            "Processing due cron(s)"
        );

        for cron in crons_list {
            match runs.admit(cron.id, cron.next_run) {
                Admission::Start => {}
                Admission::AlreadyHeld => {
                    debug!(
                        cron_id = cron.id,
                        "Cron's due occurrence is already waiting for a slot or running"
                    );
                    continue;
                }
                Admission::Rescheduled => {
                    debug!(
                        cron_id = cron.id,
                        "Cron was rescheduled while its run waits for a slot; nothing is skipped"
                    );
                    continue;
                }
                Admission::JustRan => {
                    debug!(
                        cron_id = cron.id,
                        "Cron's due occurrence ran while the due crons were read"
                    );
                    continue;
                }
                Admission::Overlaps if !Self::overlap_is_skipped(&cron) => {
                    // Its policy allows runs to overlap, or replaces the
                    // running one: that is the dispatcher's decision, not
                    // this one. The occurrence stays due and is dispatched
                    // by the first sweep after this dispatch has finished.
                    debug!(
                        cron_id = cron.id,
                        concurrency_policy = %cron.concurrency_policy,
                        "Cron's next occurrence waits for its previous dispatch to finish"
                    );
                    continue;
                }
                Admission::Overlaps => {
                    if let Err(e) = self.skip_in_flight(&cron, now).await {
                        error!(
                            cron_id = cron.id,
                            project_id = cron.project_id,
                            "Failed to record the skipped occurrence of a cron whose previous \
                             run is still in progress: {e}"
                        );
                    }
                    continue;
                }
            }

            let cron_id = cron.id;
            let due_at = cron.next_run;
            let service: Arc<Self> = Arc::clone(self);
            let permits = Arc::clone(&runs.permits);
            let started = Arc::new(AtomicBool::new(false));
            let started_in_task = Arc::clone(&started);
            let handle = runs.tasks.spawn(service.run_when_a_slot_is_free(
                cron,
                now,
                permits,
                started_in_task,
            ));
            runs.hold(handle.id(), cron_id, due_at, started);
        }
    }

    /// The task of one cron run: wait for a slot, read the cron again, and
    /// run whatever of it is due then.
    ///
    /// `started` is set only once the run has claimed its occurrence (moved
    /// `next_run` past it), never while it waits or reads the cron. Until
    /// then a sweep treats a later due time as a reschedule, which skips
    /// nothing: were it set earlier, a sweep landing between the slot and
    /// the read would record the rescheduled occurrence as skipped and move
    /// `next_run` on, and the read would then find nothing due, losing that
    /// occurrence.
    ///
    /// The run's clock is the time it has its slot and has read the cron
    /// again (or the sweep's, if later), so a run that waited past its
    /// starting deadline is recorded as having missed it rather than
    /// started late.
    async fn run_when_a_slot_is_free(
        self: Arc<Self>,
        cron: crons::Model,
        swept_at: DateTime<Utc>,
        permits: Arc<Semaphore>,
        started: Arc<AtomicBool>,
    ) {
        // The semaphore is never closed, so this only waits.
        let Ok(_permit) = permits.acquire_owned().await else {
            return;
        };
        // The wait for a slot can be long: run what the cron is now, and
        // nothing if it was removed meanwhile.
        let cron = match crons::Entity::find_by_id(cron.id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(current)) if current.deleted_at.is_none() => current,
            Ok(_) => {
                debug!(
                    cron_id = cron.id,
                    "Cron was removed while its run waited for a slot; not running it"
                );
                return;
            }
            Err(e) => {
                error!(
                    cron_id = cron.id,
                    project_id = cron.project_id,
                    "Failed to read cron {} again once a slot was free; the next \
                     sweep retries it: {e}",
                    cron.id
                );
                return;
            }
        };
        // Read after the cron, not before: reading it can wait on the
        // database, and a run that could only start past its starting
        // deadline must be recorded as having missed it.
        let now = swept_at.max(Utc::now());
        if let Err(e) = self.run_cron(&cron, now, Some(&started)).await {
            error!(
                cron_id = cron.id,
                project_id = cron.project_id,
                environment_id = cron.environment_id,
                "Error processing cron: {e}"
            );
        }
    }

    /// Whether an occurrence of `cron` that comes due while its previous run
    /// is still going is skipped: always for an `http` cron (stored with the
    /// `forbid` policy), and for a `job` or `workflow` cron whose policy is
    /// `forbid`. Under `allow` or `replace` the dispatcher decides.
    fn overlap_is_skipped(cron: &crons::Model) -> bool {
        cron.mode == crons::MODE_HTTP
            || CronConcurrencyPolicy::from_stored(&cron.concurrency_policy)
                == CronConcurrencyPolicy::Forbid
    }

    /// `cron` came due while its previous run is still in progress: advance
    /// its due time past `now` and record this occurrence as skipped, with
    /// why, so the gap is visible in its history instead of silent.
    ///
    /// Both writes commit together, and the due time moves on only from the
    /// occurrence that was read: if recording the skip fails, the occurrence
    /// stays due and the next sweep tries again.
    async fn skip_in_flight(
        &self,
        cron: &crons::Model,
        now: DateTime<Utc>,
    ) -> Result<(), CronServiceError> {
        let Some(due_at) = cron.next_run else {
            // Never seeded: nothing is due. It is seeded once it is free.
            return Ok(());
        };
        let normalized = Self::normalize_schedule(&cron.schedule);
        let schedule =
            Schedule::from_str(&normalized).map_err(|e| CronServiceError::InvalidSchedule {
                schedule: cron.schedule.clone(),
                message: e.to_string(),
            })?;
        // The next occurrence after the skipped one, not after now: an
        // occurrence in between is still due, and the next sweep records it
        // too rather than losing it from the history.
        let upcoming = schedule.after(&due_at).next();
        let message = format!(
            "ConcurrencyForbidden: the run due at {} was skipped because the previous run \
             of cron {} has not finished (an HTTP cron waits up to {}s for its endpoint \
             to answer)",
            due_at.to_rfc3339(),
            cron.id,
            CRON_REQUEST_TIMEOUT.as_secs()
        );

        let txn = self.db.begin().await?;
        let advanced = crons::Entity::update_many()
            .col_expr(
                crons::Column::NextRun,
                Expr::value(upcoming.unwrap_or_else(Self::retired_sentinel)),
            )
            .filter(crons::Column::Id.eq(cron.id))
            .filter(crons::Column::NextRun.eq(due_at))
            // The policy that decided this skip is the one read: a redeploy
            // that changed or removed the cron since decides anew.
            .filter(crons::Column::UpdatedAt.eq(cron.updated_at))
            .filter(crons::Column::DeletedAt.is_null())
            .exec(&txn)
            .await?;
        if advanced.rows_affected == 0 {
            // The row changed since it was read (a redeploy rescheduled,
            // reconfigured or removed it): this skip no longer applies.
            return Ok(());
        }
        Self::job_outcome(cron, now, cron_executions::STATE_SKIPPED, message)
            .insert(&txn)
            .await?;
        txn.commit().await?;

        if upcoming.is_none() {
            info!(
                cron_id = cron.id,
                schedule = %cron.schedule,
                "Cron schedule has no further occurrences; retiring it (redeploy with a live schedule to resume)"
            );
        }
        warn!(
            cron_id = cron.id,
            project_id = cron.project_id,
            environment_id = cron.environment_id,
            due_at = %due_at.to_rfc3339(),
            "Cron occurrence skipped: its previous run is still in progress"
        );
        Ok(())
    }

    /// [`Self::run_cron`] outside the scheduler, with no run to mark.
    #[cfg(test)]
    async fn process_cron(
        &self,
        cron: &crons::Model,
        now: DateTime<Utc>,
    ) -> Result<(), CronServiceError> {
        self.run_cron(cron, now, None).await
    }

    /// Run `cron`'s due occurrence, if any, setting `claimed` once
    /// `next_run` has moved past it: the point from which it runs and a
    /// sweep may count it as running.
    async fn run_cron(
        &self,
        cron: &crons::Model,
        now: DateTime<Utc>,
        claimed: Option<&AtomicBool>,
    ) -> Result<(), CronServiceError> {
        let claim = || {
            if let Some(claimed) = claimed {
                claimed.store(true, Ordering::Release);
            }
        };
        // Skip if cron is deleted
        if cron.deleted_at.is_some() {
            return Ok(());
        }

        let normalized = Self::normalize_schedule(&cron.schedule);
        let schedule =
            Schedule::from_str(&normalized).map_err(|e| CronServiceError::InvalidSchedule {
                schedule: cron.schedule.clone(),
                message: e.to_string(),
            })?;

        // A cron whose `next_run` is already due but whose expression has no
        // further occurrence (a 7-field expression with a fixed year, say)
        // still owes exactly one final run, so having no occurrence left is
        // not an early return: returning here, as this once did, skipped
        // that run, persisted nothing and left the row due forever.
        let Some(due_at) = cron.next_run else {
            let upcoming = schedule.upcoming(Utc).next();
            // Never scheduled before (a new cron, or a row predating
            // `next_run` being maintained). Seed the due time so it stops
            // being re-selected on every sweep, and let it fire at its next
            // real occurrence rather than immediately — an unseeded cron
            // must not be treated as overdue.
            match upcoming {
                Some(upcoming) => self.persist_next_run(cron.id, upcoming).await?,
                // Never scheduled and nothing left to schedule: there is no
                // final run to owe, so retire it straight away.
                None => self.retire_cron(cron).await?,
            }
            return Ok(());
        };

        let should_run = due_at <= now;

        if should_run {
            // Advance the due time *before* executing, and only from the
            // occurrence that was read. A failed execution returns early
            // below, and leaving `next_run` in the past would then replay
            // the same minute on every sweep. Only the scheduler that moves
            // it runs the occurrence: another Temps server sharing this
            // database may have run it or recorded it as skipped, or a
            // redeploy may have changed the cron, since it was read.
            // A run that waited into its next occurrence must not discard
            // that one while it can still start in time: the claim takes it
            // too, and it is started below ([`after_due`]).
            if cron.mode == crons::MODE_HTTP {
                self.flush_pending_completions(Some(cron.id)).await;
            }
            let (claimed_at, http_call, catch_up) =
                match self.claim_occurrence(cron, due_at, &schedule, now).await? {
                    Claim::Claimed {
                        at,
                        http_call,
                        catch_up,
                    } => (at, http_call, catch_up),
                    Claim::StillCalling => {
                        claim();
                        return Ok(());
                    }
                    Claim::Elsewhere => {
                        debug!(
                            cron_id = cron.id,
                            "Cron occurrence was claimed, skipped or rescheduled elsewhere; not \
                             running it"
                        );
                        return Ok(());
                    }
                };
            claim();
            // The claim may have waited on the row's lock: the starting
            // deadline and the record count from when it was taken.
            let now = now.max(claimed_at);

            // A `workflow` or `job` cron is dispatched by its policy; after
            // its due occurrence, the one the claim caught up, if any.
            if cron.mode == crons::MODE_WORKFLOW || cron.mode == crons::MODE_JOB {
                let dispatched = self.dispatch_occurrence(cron, due_at, now).await;
                let Some(catch_up) = catch_up else {
                    return dispatched;
                };
                info!(
                    cron_id = cron.id,
                    project_id = cron.project_id,
                    due_at = %due_at.to_rfc3339(),
                    catch_up = %catch_up.to_rfc3339(),
                    "Cron's run started late; starting the occurrence that came meanwhile and \
                     can still start within its starting deadline"
                );
                let caught_up = self
                    .dispatch_occurrence(cron, catch_up, now.max(Utc::now()))
                    .await;
                return dispatched.and(caught_up);
            }

            // Everything below is the `http` path, which catches nothing up.
            // Execute the cron. The address is resolved once, so the URL that
            // is recorded is the URL that was called. A cron with no replica
            // to call is recorded and alarmed like any failed run, with why.
            let start_time = std::time::Instant::now();
            let (result, url) = match self.get_deployment_url(cron).await {
                Ok((deployment_id, base_url)) => match Self::cron_request_url(cron, &base_url) {
                    Ok(target) => {
                        let url = target.to_string();
                        (self.execute_cron(cron, deployment_id, &url).await, url)
                    }
                    Err(refusal) => {
                        // The path no longer passes. Nothing is sent; the row
                        // stays so the failure is visible next to the cron.
                        error!("{refusal}");
                        (Err(refusal), base_url)
                    }
                },
                Err(CronServiceError::DatabaseError(e)) => {
                    // Not left `running`, which would skip the cron's next
                    // occurrences until it went stale.
                    // Kept and written again by the next sweep if the
                    // database fails here too.
                    if let Some(call) = http_call {
                        let not_made = cron_executions::ActiveModel {
                            id: sea_orm::ActiveValue::Unchanged(call),
                            state: Set(Some(cron_executions::STATE_FAILED.to_string())),
                            finished_at: Set(Some(Utc::now())),
                            status_code: Set(500),
                            error_message: Set(Some(format!(
                                "DatabaseError: could not resolve the deployment to call: {e}"
                            ))),
                            ..Default::default()
                        };
                        // Logged, and kept, by `record_completion`.
                        let _ = self.record_completion(cron, call, not_made, now).await;
                    }
                    return Err(CronServiceError::DatabaseError(e));
                }
                Err(unresolved) => {
                    warn!(
                        cron_id = cron.id,
                        project_id = cron.project_id,
                        environment_id = cron.environment_id,
                        "Cron has no replica to call: {unresolved}"
                    );
                    (Err(unresolved), String::new())
                }
            };
            let execution_time = start_time.elapsed().as_millis() as i32;

            // Record the execution with appropriate status and error message
            let (status_code, error_message, headers) = match &result {
                Ok(response) => {
                    let header_map: std::collections::HashMap<String, String> = response
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string()))
                        .collect();
                    (
                        response.status().as_u16() as i32,
                        None,
                        serde_json::to_string(&header_map).unwrap_or_default(),
                    )
                }
                Err(e) => (
                    Self::recorded_status_code(e),
                    Some(e.to_string()),
                    serde_json::to_string(&std::collections::HashMap::<String, String>::new())
                        .unwrap_or_default(),
                ),
            };

            let new_execution = cron_executions::ActiveModel {
                cron_id: Set(cron.id),
                executed_at: Set(now),
                url: Set(url.clone()),
                status_code: Set(status_code),
                headers: Set(headers),
                response_time_ms: Set(execution_time),
                error_message: Set(error_message.clone()),
                ..Default::default()
            };

            // A failure to record it does not return early: a failed call
            // still raises its alarm below, and is reported after it.
            let recorded = match http_call {
                // The row the claim recorded as running, now answered.
                Some(call) => {
                    let mut answered = new_execution;
                    answered.id = sea_orm::ActiveValue::Unchanged(call);
                    answered.state = Set(None);
                    self.record_completion(cron, call, answered, now).await
                }
                None => new_execution
                    .insert(self.db.as_ref())
                    .await
                    .map(|_| ())
                    .map_err(CronServiceError::from),
            };

            // A failed invocation raises an alarm, which delivers through the
            // configured notification routes, and is also published on the
            // job queue for other subscribers.
            if let Err(e) = result {
                let last_successful_run = match self.last_successful_run(cron.id).await {
                    Ok(last) => last,
                    Err(lookup_err) => {
                        warn!(
                            "Failed to look up the last successful run of cron {}: {}",
                            cron.id, lookup_err
                        );
                        None
                    }
                };

                if let Some(alarm_service) = self.alarm_service.get() {
                    // Kept with the call, and raised again by the next
                    // sweep, if the database fails while it is stored.
                    pending_completions::spawn_alarm(
                        Arc::clone(alarm_service),
                        Arc::clone(&self.pending),
                        Self::failure_alarm(cron, &e, &url, last_successful_run),
                        cron.id,
                        http_call,
                        now,
                    );
                } else {
                    warn!(
                        "Cron {} in project {} failed but no alarm service is wired; \
                         the failure is only in the execution history",
                        cron.id, cron.project_id
                    );
                }

                let error_data = temps_core::CronInvocationErrorData {
                    project_id: cron.project_id,
                    environment_id: cron.environment_id,
                    cron_job_id: cron.id,
                    cron_job_name: cron.path.clone(),
                    error_message: e.to_string(),
                    schedule: cron.schedule.clone(),
                    timestamp: Utc::now(),
                    last_successful_run,
                };

                if let Err(queue_err) = self
                    .queue
                    .send(temps_core::Job::CronInvocationError(error_data))
                    .await
                {
                    warn!(
                        "Failed to send cron error notification for cron {}: {}",
                        cron.id, queue_err
                    );
                }
                if let Err(record_err) = recorded {
                    error!(
                        cron_id = cron.id,
                        "Cron {} failed and its result could not be recorded: {record_err}",
                        cron.id
                    );
                }
                return Err(e);
            }
            recorded?;
        }

        Ok(())
    }

    /// Dispatch the claimed occurrence of `workflow` or `job` cron `cron`
    /// due at `due_at`, at `now`.
    async fn dispatch_occurrence(
        &self,
        cron: &crons::Model,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), CronServiceError> {
        if cron.mode == crons::MODE_WORKFLOW {
            return super::cron_workflows::dispatch_workflow(
                self.db.as_ref(),
                self.workflows.get(),
                cron,
                due_at,
                now,
            )
            .await
            .map_err(CronServiceError::from);
        }
        self.dispatch_job(cron, due_at, now).await
    }

    /// Dispatch the run of `job` cron `cron` due at `due_at` to the
    /// workload plane, with Kubernetes CronJob semantics (ADR-055 §14).
    ///
    /// Every outcome is in `cron_executions`: a started run as `running`
    /// (its finalizer completes the row), a skipped one as `skipped`, and
    /// one that could not start as `failed` with why. Only a failure to
    /// reach the plane's own tables, or to have the cron's turn, is
    /// returned as an error.
    ///
    /// Whether the run starts depends on the cron's other runs, and several
    /// servers sharing the database can each have claimed an occurrence of
    /// it. So that decision and what follows from it (stopping the runs it
    /// replaces, storing the new one) are one server's at a time per cron
    /// ([`Self::lock_job_decision`]). The check on the run's image, which
    /// can take minutes, comes before and outside that turn: a slow check
    /// keeps nobody else from deciding.
    async fn dispatch_job(
        &self,
        cron: &crons::Model,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), CronServiceError> {
        let Some(plane) = self.plane.get() else {
            warn!(
                cron_id = cron.id,
                project_id = cron.project_id,
                "job cron is due but no workload plane is running on this server"
            );
            return self
                .record_job_outcome(
                    cron,
                    now,
                    cron_executions::STATE_FAILED,
                    "PlaneUnavailable: no workload plane is running on this server, so job \
                     crons cannot run (HTTP crons are unaffected); check the server log for \
                     why it did not start"
                        .to_string(),
                )
                .await;
        };

        let mut checked = None;
        if let Some(check) = self.image_check.get() {
            // Started before the first question, whose wait for the
            // database is time the run did not start in either.
            let checking = time::Instant::now();
            // A run that would not start anyway is not checked. Nothing is
            // stopped or created on this answer: once the image is checked
            // the question is asked again, in the cron's turn.
            let before = self.job_decision(plane, cron, due_at, now, None).await?;
            if let JobDispatch::Skip { reason, message } = before {
                return self.record_skipped_job(cron, now, reason, message).await;
            }
            let Some((target, image)) = self.checked_run(check.as_ref(), cron, due_at, now).await?
            else {
                return Ok(());
            };
            checked = Some((checking, target, image));
        }

        let turn = match self.lock_job_decision(cron.id, due_at).await {
            Ok(turn) => turn,
            Err(error) => {
                // The occurrence is claimed: without a record it would be
                // missing from the cron's history.
                warn!(
                    cron_id = cron.id,
                    project_id = cron.project_id,
                    due_at = %due_at.to_rfc3339(),
                    %error,
                    "job cron run not started: its cron's turn could not be had"
                );
                if let Err(unrecorded) = self
                    .record_job_outcome(
                        cron,
                        now,
                        cron_executions::STATE_FAILED,
                        format!("NotDecided: {error}"),
                    )
                    .await
                {
                    error!(
                        cron_id = cron.id,
                        due_at = %due_at.to_rfc3339(),
                        "the run that was not started could not be recorded: {unrecorded}"
                    );
                }
                return Err(error);
            }
        };
        let submitted = self
            .decide_and_submit(plane, cron, due_at, now, checked)
            .await;
        // Ended here, whatever happened: dropping a transaction only queues
        // its rollback, and the turn would be kept until that is sent.
        if let Err(error) = turn.commit().await {
            warn!(
                cron_id = cron.id,
                %error,
                "the turn of a job cron was not given back cleanly; the database ends it with \
                 the connection"
            );
        }
        submitted
    }

    /// Take the turn of cron `cron_id` to decide about its run due at
    /// `due_at`: until the returned transaction ends, no other scheduler,
    /// on this or any other server sharing the database, decides about a
    /// run of that cron. Crons do not wait for each other.
    ///
    /// The turn is a transaction-scoped advisory lock, so it ends with the
    /// transaction however that ends, the server stopping included. The
    /// wait for it is bounded by [`JOB_DECISION_LOCK_TIMEOUT`] and fails
    /// with [`CronServiceError::JobDecisionLockTimeout`].
    ///
    /// The transaction keeps one pooled connection while the statements of
    /// the turn use another: at most [`MAX_CONCURRENT_CRON_RUNS`] turns are
    /// held at once, each for a few statements.
    async fn lock_job_decision(
        &self,
        cron_id: i32,
        due_at: DateTime<Utc>,
    ) -> Result<DatabaseTransaction, CronServiceError> {
        use sea_orm::ConnectionTrait as _;
        let timeout = self.job_decision_lock_timeout;
        let txn = self.db.begin().await?;
        let locked = async {
            // `SET` binds no parameter: the value is a number formatted
            // here. `LOCAL` ends with the transaction, so the limit is not
            // left on the pooled connection.
            txn.execute_unprepared(&format!(
                "SET LOCAL lock_timeout = '{}ms'",
                timeout.as_millis().max(1)
            ))
            .await?;
            txn.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                JOB_DECISION_LOCK,
                [cron_id.into()],
            ))
            .await?;
            Ok::<(), sea_orm::DbErr>(())
        }
        .await;
        let Err(error) = locked else {
            return Ok(txn);
        };
        if let Err(rollback) = txn.rollback().await {
            debug!(cron_id, %rollback, "could not roll back the wait for a job cron's turn");
        }
        Err(if is_lock_timeout(&error) {
            CronServiceError::JobDecisionLockTimeout {
                cron_id,
                due_at,
                waited_ms: timeout.as_millis(),
            }
        } else {
            CronServiceError::DatabaseError(error)
        })
    }

    /// What the run of `cron` due at `due_at` does, given the runs of the
    /// cron that are active. `checking` is when the dispatch of a run whose
    /// image is checked began, once that check is over.
    async fn job_decision(
        &self,
        plane: &WorkloadPlane,
        cron: &crons::Model,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
        checking: Option<time::Instant>,
    ) -> Result<JobDispatch, CronServiceError> {
        let policy = CronConcurrencyPolicy::from_stored(&cron.concurrency_policy);
        let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
        let active =
            plane
                .list_active(&owner)
                .await
                .map_err(|e| CronServiceError::WorkloadPlane {
                    cron_id: cron.id,
                    operation: "listing active runs",
                    message: e.to_string(),
                })?;
        let mut now = now;
        if let Some(checking) = checking {
            // Another server may have started the next run meanwhile.
            // `replace` stops earlier runs, never a later one.
            let later = active.iter().find(|run| is_due_after(&run.name, due_at));
            if let (CronConcurrencyPolicy::Replace, Some(later)) = (policy, later) {
                return Ok(JobDispatch::Skip {
                    reason: "Superseded",
                    message: format!(
                        "the run due at {} was skipped: a later run started while its image \
                         was being checked (workload {})",
                        due_at.to_rfc3339(),
                        later.id
                    ),
                });
            }
            // Read last, so that the wait for the database counts.
            now += chrono::Duration::from_std(checking.elapsed()).unwrap_or_default();
        }
        let active: Vec<i64> = active.iter().map(|run| run.id).collect();
        Ok(job_dispatch_decision(
            policy,
            cron.starting_deadline_seconds,
            due_at,
            now,
            &active,
        ))
    }

    /// Record the run of `cron` that [`Self::job_decision`] skipped.
    async fn record_skipped_job(
        &self,
        cron: &crons::Model,
        now: DateTime<Utc>,
        reason: &'static str,
        message: String,
    ) -> Result<(), CronServiceError> {
        info!(cron_id = cron.id, reason, "job cron run skipped: {message}");
        self.record_job_outcome(
            cron,
            now,
            cron_executions::STATE_SKIPPED,
            format!("{reason}: {message}"),
        )
        .await
    }

    /// Decide about the run of `claimed` due at `due_at` and act on it:
    /// skip it, or stop the runs it replaces and store it. The caller has
    /// the cron's turn ([`Self::lock_job_decision`]), so the runs read here
    /// are every run there is until the new one is stored.
    ///
    /// `checked` is the run whose image was checked, with when its dispatch
    /// began. The check can take minutes: the cron is read again, another
    /// run may have started, and the time to start this one may have
    /// passed.
    async fn decide_and_submit(
        &self,
        plane: &WorkloadPlane,
        claimed: &crons::Model,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
        checked: Option<(time::Instant, JobTarget, String)>,
    ) -> Result<(), CronServiceError> {
        let cron_id = claimed.id;
        let plane_error = |operation: &'static str| {
            move |e: temps_workload_plane::PlaneError| CronServiceError::WorkloadPlane {
                cron_id,
                operation,
                message: e.to_string(),
            }
        };
        let current;
        let (cron, checking, checked) = match checked {
            Some((checking, target, image)) => {
                // In the turn, so that what is decided is about the cron
                // the run is made from.
                let Some(read_again) = self.cron_after_its_check(claimed, due_at, now).await?
                else {
                    return Ok(());
                };
                current = read_again;
                (&current, Some(checking), Some((target, image)))
            }
            None => (claimed, None, None),
        };

        match self
            .job_decision(plane, cron, due_at, now, checking)
            .await?
        {
            JobDispatch::Run => {}
            JobDispatch::Skip { reason, message } => {
                return self.record_skipped_job(cron, now, reason, message).await;
            }
            JobDispatch::Replace { active } => {
                for workload_id in active {
                    info!(
                        cron_id = cron.id,
                        workload_id, "replacing the active run of a job cron"
                    );
                    plane
                        .delete(
                            workload_id,
                            "Replaced",
                            &format!(
                                "concurrency_policy is replace: stopped for the run due at {}",
                                due_at.to_rfc3339()
                            ),
                        )
                        .await
                        .map_err(plane_error("replacing an active run"))?;
                }
            }
        }

        let (target, image) = match checked {
            Some(run) => run,
            None => {
                let Some(target) = self.target_or_failure(cron, now).await? else {
                    return Ok(());
                };
                let image = target.image.clone();
                (target, image)
            }
        };
        let import =
            deployment_container_import(cron.project_id, cron.environment_id, &target.container_id);
        let spec = match job_spec(cron, &image, import, target.container_node_id) {
            Ok(mut spec) => {
                spec.process.read_only_root = target.read_only_root;
                spec
            }
            Err(e) => {
                warn!(cron_id = cron.id, "job cron run could not start: {e}");
                return self
                    .record_job_outcome(
                        cron,
                        now,
                        cron_executions::STATE_FAILED,
                        format!("InvalidJob: {e}"),
                    )
                    .await;
            }
        };
        let request = ApplyRequest {
            owner: Owner::new(CRON_OWNER_KIND, i64::from(cron.id)),
            name: run_name(cron.id, due_at),
            spec,
            project_slug: Some(target.project_slug),
            finalizers: vec![RECORD_RUN_FINALIZER.to_string()],
        };
        match plane.apply(request).await {
            Ok(workload_id) => {
                insert_running(self.db.as_ref(), cron, workload_id, now).await?;
                info!(
                    cron_id = cron.id,
                    workload_id,
                    image = %target.image,
                    "job cron run dispatched"
                );
                Ok(())
            }
            // Refused at admission (already audit-logged by the plane) or
            // not stored: either way this occurrence did not run.
            Err(e) => {
                warn!(cron_id = cron.id, "job cron run was not admitted: {e}");
                self.record_job_outcome(
                    cron,
                    now,
                    cron_executions::STATE_FAILED,
                    format!("NotAdmitted: {e}"),
                )
                .await
            }
        }
    }

    /// [`Self::job_target`], or `None` once the run is recorded as failed.
    async fn target_or_failure(
        &self,
        cron: &crons::Model,
        now: DateTime<Utc>,
    ) -> Result<Option<JobTarget>, CronServiceError> {
        match self.job_target(cron).await {
            Ok(target) => Ok(Some(target)),
            Err(e) => {
                warn!(cron_id = cron.id, "job cron run could not start: {e}");
                self.record_job_outcome(
                    cron,
                    now,
                    cron_executions::STATE_FAILED,
                    format!("NoDeployment: {e}"),
                )
                .await?;
                Ok(None)
            }
        }
    }

    /// What the run of `cron` starts from, once its image was checked, or
    /// `None` if it must not start; a refusal is recorded. Nothing has been
    /// stopped or created yet.
    ///
    /// The run is a new container, made from a tag that may have moved since
    /// the deployment: what the check lets through is run by its image ID.
    ///
    /// The cron and its environment's deployment may change during the check,
    /// so both are read again after it. An answer is about one image in one
    /// deployment: if another one is current by then, that one is checked.
    ///
    /// The run is the one claimed, due at `due_at`. What it runs is the cron
    /// as it is after the check, so it starts only while that cron still has
    /// this occurrence ([`Self::occurrence_is_still_scheduled`]): rescheduled
    /// away from it, the occurrence is recorded as skipped and the cron's new
    /// command waits for its own time. The cron is read here so that a run
    /// which is no longer one of its runs waits for nothing more; the cron
    /// it is made from is read in the cron's turn
    /// ([`Self::decide_and_submit`]).
    async fn checked_run(
        &self,
        check: &dyn ImageCheck,
        cron: &crons::Model,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<(JobTarget, String)>, CronServiceError> {
        let deadline = tokio::time::Instant::now() + JOB_IMAGE_CHECK_TIMEOUT;
        let Some(mut target) = self.target_or_failure(cron, now).await? else {
            return Ok(None);
        };
        loop {
            let image_use = target.image_use(cron);
            let image = match check_job_image(check, &target.image, image_use, deadline).await {
                Ok(None) => target.image.clone(),
                Ok(Some(image_id)) => image_id,
                Err(error) => {
                    warn!(cron_id = cron.id, %error, "job cron run refused: its image may not run");
                    self.record_job_outcome(
                        cron,
                        now,
                        cron_executions::STATE_FAILED,
                        format!("ImageRefused: {error}"),
                    )
                    .await?;
                    return Ok(None);
                }
            };
            if self
                .cron_after_its_check(cron, due_at, now)
                .await?
                .is_none()
            {
                return Ok(None);
            }
            let Some(current) = self.target_or_failure(cron, now).await? else {
                return Ok(None);
            };
            if current.image == target.image && current.image_use(cron) == image_use {
                return Ok(Some((current, image)));
            }
            info!(
                cron_id = cron.id,
                deployment_id = current.deployment_id,
                "a deployment replaced the one whose image was checked for a job cron run; \
                 checking its image"
            );
            target = current;
        }
    }

    /// `claimed` as it is once the image of its run due at `due_at` was
    /// checked, or `None` if that run is no longer one of its runs: the cron
    /// was removed, or rescheduled away from the occurrence (recorded as
    /// skipped).
    ///
    /// A read that fails is tried again while the failure is one that
    /// clears by itself. If the cron still cannot be read, the run is
    /// recorded as failed before the error is returned.
    async fn cron_after_its_check(
        &self,
        claimed: &crons::Model,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<crons::Model>, CronServiceError> {
        let read = answer_write_retry()
            .retry_if(
                || {
                    crons::Entity::find_by_id(claimed.id)
                        .filter(crons::Column::DeletedAt.is_null())
                        .filter(crons::Column::Mode.eq(crons::MODE_JOB))
                        .one(self.db.as_ref())
                },
                is_transient_db_error,
            )
            .await;
        let current = match read {
            Ok(current) => current,
            Err(unread) => {
                // The occurrence is claimed and its image checked: without
                // a record it would be missing from the cron's history.
                error!(
                    cron_id = claimed.id,
                    project_id = claimed.project_id,
                    due_at = %due_at.to_rfc3339(),
                    "job cron run not started: its cron could not be read again after the \
                     check on its image: {unread}"
                );
                if let Err(unrecorded) = self
                    .record_job_outcome(
                        claimed,
                        now,
                        cron_executions::STATE_FAILED,
                        format!(
                            "DatabaseError: the cron could not be read again after the check \
                             on the run's image: {unread}"
                        ),
                    )
                    .await
                {
                    error!(
                        cron_id = claimed.id,
                        due_at = %due_at.to_rfc3339(),
                        "the run that was not started could not be recorded: {unrecorded}"
                    );
                }
                return Err(unread.into());
            }
        };
        let Some(current) = current else {
            info!(
                cron_id = claimed.id,
                "job cron was removed while its image was checked"
            );
            return Ok(None);
        };
        if !Self::occurrence_is_still_scheduled(&claimed.schedule, &current.schedule, due_at) {
            self.record_rescheduled(claimed, &current, due_at, now)
                .await?;
            return Ok(None);
        }
        Ok(Some(current))
    }

    /// Record that the occurrence of `claimed` due at `due_at` did not run:
    /// while its image was checked the cron became `current`, whose schedule
    /// has no occurrence then.
    async fn record_rescheduled(
        &self,
        claimed: &crons::Model,
        current: &crons::Model,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), CronServiceError> {
        let next_run = current.next_run.map(|at| at.to_rfc3339());
        info!(
            cron_id = current.id,
            project_id = current.project_id,
            environment_id = current.environment_id,
            job = %current.path,
            due_at = %due_at.to_rfc3339(),
            claimed_schedule = %claimed.schedule,
            schedule = %current.schedule,
            next_run = ?next_run,
            reason = "Rescheduled",
            "job cron run skipped: the cron was rescheduled while the run's image was checked, \
             and its schedule no longer has the claimed occurrence"
        );
        let resumes = match next_run {
            Some(next_run) => format!("its next run is due at {next_run}"),
            None => "it has no next run yet".to_string(),
        };
        self.record_job_outcome(
            current,
            now,
            cron_executions::STATE_SKIPPED,
            format!(
                "Rescheduled: the run due at {} was skipped: while its image was checked the \
                 cron's schedule changed from '{}' to '{}', which has no occurrence at that \
                 time; {resumes}",
                due_at.to_rfc3339(),
                claimed.schedule,
                current.schedule
            ),
        )
        .await
    }

    /// Whether the occurrence due at `due_at`, claimed when the cron was on
    /// `claimed_schedule`, is still one the cron has now that it is on
    /// `current_schedule`.
    ///
    /// A redeploy that keeps a cron's name updates its row in place
    /// ([`CronConfigService::configure_crons`]): with a new schedule the row
    /// also moves to that schedule's next occurrence, and an occurrence
    /// claimed before, which the new schedule does not have, is no longer a
    /// run of this cron. Schedules are in UTC, as `next_run` is.
    fn occurrence_is_still_scheduled(
        claimed_schedule: &str,
        current_schedule: &str,
        due_at: DateTime<Utc>,
    ) -> bool {
        if current_schedule == claimed_schedule {
            return true;
        }
        // A stored schedule always parses; one that does not has no
        // occurrence to speak of.
        Schedule::from_str(&Self::normalize_schedule(current_schedule))
            .is_ok_and(|schedule| schedule.includes(due_at))
    }

    /// The image, a running container (whose variables the run gets) and
    /// the project slug of `cron`'s environment's current deployment.
    async fn job_target(&self, cron: &crons::Model) -> Result<JobTarget, CronServiceError> {
        let no_deployment = || CronServiceError::NoActiveDeployment {
            env_id: cron.environment_id,
        };
        let environment = environments::Entity::find_by_id(cron.environment_id)
            .filter(environments::Column::ProjectId.eq(cron.project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(no_deployment)?;
        let deployment_id = environment
            .current_deployment_id
            .ok_or_else(no_deployment)?;
        let deployment = deployments::Entity::find_by_id(deployment_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(no_deployment)?;
        let image = deployment
            .image_name
            .filter(|image| !image.trim().is_empty())
            .ok_or(CronServiceError::NoJobImage {
                cron_id: cron.id,
                deployment_id,
                env_id: cron.environment_id,
            })?;
        let container = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .order_by_asc(deployment_containers::Column::Id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(no_deployment)?;
        let project = projects::Entity::find_by_id(cron.project_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(no_deployment)?;
        Ok(JobTarget {
            image,
            deployment_id,
            container_id: container.container_id,
            container_node_id: container.node_id,
            read_only_root: project.read_only_root(),
            project_slug: project.slug,
        })
    }

    /// Record a cron occurrence that did not become a run: a `job` cron's,
    /// or one of any mode skipped because its previous run had not finished.
    async fn record_job_outcome(
        &self,
        cron: &crons::Model,
        now: DateTime<Utc>,
        state: &'static str,
        message: String,
    ) -> Result<(), CronServiceError> {
        let mut outcome = Self::job_outcome(cron, now, state, message);
        // `now` is when the occurrence was claimed, and stays the start of
        // its record. What decided that it would not run (the check on its
        // image, above all) can end minutes later.
        outcome.finished_at = Set(Some(now.max(Utc::now())));
        outcome.insert(self.db.as_ref()).await?;
        Ok(())
    }

    /// The execution row recording a run that did not call anything: skipped,
    /// or failed before it could start.
    fn job_outcome(
        cron: &crons::Model,
        now: DateTime<Utc>,
        state: &'static str,
        message: String,
    ) -> cron_executions::ActiveModel {
        let status_code = if state == cron_executions::STATE_SKIPPED {
            0
        } else {
            500
        };
        cron_executions::ActiveModel {
            cron_id: Set(cron.id),
            executed_at: Set(now),
            url: Set(cron.path.clone()),
            status_code: Set(status_code),
            headers: Set("{}".to_string()),
            response_time_ms: Set(0),
            error_message: Set(Some(message)),
            state: Set(Some(state.to_string())),
            finished_at: Set(Some(now)),
            ..Default::default()
        }
    }

    /// Status code stored for a failed invocation: the endpoint's own status
    /// when it answered, 500 when it could not be reached at all.
    fn recorded_status_code(error: &CronServiceError) -> i32 {
        match error {
            CronServiceError::ExecutionFailed { status, .. } => i32::from(*status),
            _ => 500,
        }
    }

    /// Most recent execution of `cron_id` that answered 2xx.
    async fn last_successful_run(
        &self,
        cron_id: i32,
    ) -> Result<Option<UtcDateTime>, sea_orm::DbErr> {
        Ok(cron_executions::Entity::find()
            .filter(cron_executions::Column::CronId.eq(cron_id))
            .filter(cron_executions::Column::StatusCode.between(200, 299))
            .order_by_desc(cron_executions::Column::ExecutedAt)
            .one(self.db.as_ref())
            .await?
            .map(|execution| execution.executed_at))
    }

    /// Alarm for one failed invocation. The alarm service debounces repeats
    /// per project and alarm type (5-minute cooldown), so a cron failing
    /// every minute does not page every minute.
    fn failure_alarm(
        cron: &crons::Model,
        error: &CronServiceError,
        url: &str,
        last_successful_run: Option<UtcDateTime>,
    ) -> FireAlarmRequest {
        let status = match error {
            CronServiceError::ExecutionFailed { status, .. } => Some(*status),
            _ => None,
        };
        let outcome = match status {
            Some(status) => format!("answered HTTP {status}"),
            None => "could not be reached".to_string(),
        };
        let last_success = match last_successful_run {
            Some(at) => format!("Last successful run: {}.", at.to_rfc3339()),
            None => "It has no successful run on record.".to_string(),
        };
        FireAlarmRequest {
            project_id: Some(cron.project_id),
            environment_id: Some(cron.environment_id),
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::CronJobFailed,
            severity: AlarmSeverity::Warning,
            title: format!("Cron job {} failed", cron.path),
            message: format!(
                "Scheduled cron {} ({}, schedule '{}') {}: {}. {}",
                cron.id, cron.path, cron.schedule, outcome, error, last_success
            ),
            metadata: Some(serde_json::json!({
                "cron_id": cron.id,
                "path": cron.path,
                "schedule": cron.schedule,
                "url": url,
                "status_code": status,
                "error": error.to_string(),
                "last_successful_run": last_successful_run.map(|at| at.to_rfc3339()),
            })),
        }
    }

    /// The deployment an HTTP cron calls and its address: a replica of the
    /// environment's current deployment (its newest one when none is marked
    /// current), at the address the control plane reaches it on.
    ///
    /// A replica on a worker publishes its port on that node's routable
    /// address (`nodes::Model::data_address`, the mesh address for a node
    /// that joined with a public one), not on the control plane's loopback,
    /// so it is called there. Replicas on nodes that are not offline come
    /// first; among those the choice is stable per deployment.
    async fn get_deployment_url(
        &self,
        cron: &crons::Model,
    ) -> Result<(i32, String), CronServiceError> {
        let no_deployment = || CronServiceError::NoActiveDeployment {
            env_id: cron.environment_id,
        };
        let current = environments::Entity::find_by_id(cron.environment_id)
            .one(self.db.as_ref())
            .await?
            .and_then(|environment| environment.current_deployment_id);
        let deployment_id = match current {
            Some(deployment_id) => deployment_id,
            None => {
                deployments::Entity::find()
                    .filter(deployments::Column::EnvironmentId.eq(cron.environment_id))
                    .order_by_desc(deployments::Column::CreatedAt)
                    .one(self.db.as_ref())
                    .await?
                    .ok_or_else(no_deployment)?
                    .id
            }
        };
        let replicas: Vec<(deployment_containers::Model, Option<nodes::Model>)> =
            deployment_containers::Entity::find()
                .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
                .filter(deployment_containers::Column::DeletedAt.is_null())
                .find_also_related(nodes::Entity)
                .order_by_asc(deployment_containers::Column::Id)
                .all(self.db.as_ref())
                .await?;
        if replicas.is_empty() {
            return Err(no_deployment());
        }
        let candidates: Vec<CronReplica> = replicas
            .iter()
            .filter_map(|(container, node)| CronReplica::of(container, node.as_ref()))
            .collect();
        let replica = pick_cron_replica(&candidates, deployment_id).ok_or(
            CronServiceError::NoReachableReplica {
                cron_id: cron.id,
                deployment_id,
                env_id: cron.environment_id,
                replicas: replicas.len(),
            },
        )?;
        Ok((deployment_id, replica.url()))
    }

    /// The URL an HTTP cron calls: `cron.path` on the app's address `base`.
    ///
    /// Crons stored before paths were validated may carry one that would move
    /// the request to another host. Those are refused here, on every run, not
    /// only when `.temps.yaml` is read.
    fn cron_request_url(cron: &crons::Model, base: &str) -> Result<url::Url, CronServiceError> {
        temps_core::request_path::url_for_request_path(base, &cron.path).map_err(|error| {
            CronServiceError::InvalidCronPath {
                cron_id: cron.id,
                path: cron.path.escape_debug().to_string(),
                reason: error.to_string(),
            }
        })
    }

    /// The `CRON_SECRET` the containers of `deployment_id` were started with,
    /// from the sealed variables of the job that started them.
    ///
    /// Whether the project's deployment token was revoked or restricted since
    /// does not matter here: the app compares the header with its own copy,
    /// and the value is sent nowhere but to that app.
    async fn deployed_cron_secret(
        &self,
        cron: &crons::Model,
        deployment_id: i32,
    ) -> DeployedCronSecret {
        let stored = deployment_jobs::Entity::find()
            .select_only()
            .column(deployment_jobs::Column::JobConfig)
            .filter(deployment_jobs::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_jobs::Column::JobType.is_in(CONTAINER_JOB_TYPES))
            .filter(deployment_jobs::Column::JobConfig.is_not_null())
            .order_by_desc(deployment_jobs::Column::Id)
            .into_tuple::<serde_json::Value>()
            .one(self.db.as_ref())
            .await;
        let reason = match stored {
            Ok(Some(config)) => match self.read_cron_secret(&config) {
                Ok(RecordedCronSecret::Secret(secret)) => {
                    return DeployedCronSecret::Recorded(secret)
                }
                Ok(RecordedCronSecret::NoVariables) => {
                    return self.unrecorded(
                        cron,
                        deployment_id,
                        "its deploy job stores no variables",
                    )
                }
                Ok(RecordedCronSecret::NotAmongVariables) => {
                    "its stored variables have no CRON_SECRET".to_string()
                }
                Err(SensitiveEnvelopeError::Decrypt { reason, .. }) => {
                    format!("its stored variables cannot be decrypted: {reason}")
                }
                // A parse error can quote what it choked on, which here is
                // decrypted secret material.
                Err(SensitiveEnvelopeError::Serialize(_) | SensitiveEnvelopeError::Encrypt(_)) => {
                    "its stored variables are not a map of strings".to_string()
                }
            },
            Ok(None) => {
                return self.unrecorded(cron, deployment_id, "no variables are stored for it")
            }
            Err(error) => format!("its stored variables cannot be loaded: {error}"),
        };
        warn!(
            cron_id = cron.id,
            project_id = cron.project_id,
            environment_id = cron.environment_id,
            deployment_id,
            reason = %reason,
            "Cannot read the CRON_SECRET this deployment was started with; sending the cron \
             request without an Authorization header. Redeploy if the app refuses its crons"
        );
        DeployedCronSecret::Unreadable
    }

    /// A deployment made by a version that recorded no variables for its
    /// containers, which were started with the environment's injected token.
    fn unrecorded(
        &self,
        cron: &crons::Model,
        deployment_id: i32,
        reason: &str,
    ) -> DeployedCronSecret {
        warn!(
            cron_id = cron.id,
            project_id = cron.project_id,
            environment_id = cron.environment_id,
            deployment_id,
            reason,
            "This deployment's CRON_SECRET was not recorded; sending the environment's \
             injected deployment token, if it is usable. Redeploy if the app refuses its crons"
        );
        DeployedCronSecret::Unrecorded
    }

    fn read_cron_secret(
        &self,
        job_config: &serde_json::Value,
    ) -> Result<RecordedCronSecret, SensitiveEnvelopeError> {
        let mut recorded = RecordedCronSecret::NoVariables;
        for field in DEPLOYED_VARIABLE_FIELDS {
            let Some(mut variables) =
                read_sealed_optional(job_config, Some(&self.encryption_service), field)?
            else {
                continue;
            };
            if let Some(secret) = variables.remove(CRON_SECRET_VARIABLE) {
                return Ok(RecordedCronSecret::Secret(secret));
            }
            recorded = RecordedCronSecret::NotAmongVariables;
        }
        Ok(recorded)
    }

    async fn execute_cron(
        &self,
        cron: &crons::Model,
        deployment_id: i32,
        url: &str,
    ) -> Result<reqwest::Response, CronServiceError> {
        let url = url.to_string();
        debug!("Executing cron {} at {}", cron.id, url);

        let mut request = self.http_client.get(&url).header("X-Cron-Job", "true");

        // Attach Authorization: Bearer <CRON_SECRET> so the deployed app can
        // verify the request came from the Temps cron scheduler. It compares
        // with the value it was started with, so that one is sent. The token a
        // deployment would get now may be another one.
        match self.deployed_cron_secret(cron, deployment_id).await {
            DeployedCronSecret::Recorded(secret) => request = request.bearer_auth(secret),
            // Never a credential the app was not started with: a deployment
            // whose token was withheld got none, and the token may have been
            // reactivated or replaced since.
            DeployedCronSecret::Unreadable => {}
            // Only look the token up: a cron never mints one, or changes it.
            DeployedCronSecret::Unrecorded => match self
                .deployment_token_service
                .find_deployment_token(cron.project_id, Some(cron.environment_id))
                .await
            {
                Ok(Some(DeploymentTokenForDeploy::Issued(issued))) => {
                    request = request.bearer_auth(issued.token)
                }
                Ok(Some(DeploymentTokenForDeploy::Withheld { token_id, reason })) => {
                    info!(
                        cron_id = cron.id,
                        project_id = cron.project_id,
                        environment_id = cron.environment_id,
                        token_id,
                        %reason,
                        "The environment's injected deployment token is withheld because \
                         {reason}; sending the cron request without an Authorization header"
                    );
                }
                Ok(None) => {
                    info!(
                        cron_id = cron.id,
                        project_id = cron.project_id,
                        environment_id = cron.environment_id,
                        "The environment has no usable injected deployment token; sending the \
                         cron request without an Authorization header"
                    );
                }
                Err(e) => {
                    warn!(
                        "Failed to look up the deployment token for cron {} (project {}, env \
                         {}): {}. Sending request without Authorization header.",
                        cron.id, cron.project_id, cron.environment_id, e
                    );
                }
            },
        }

        let response = request
            .send()
            .await
            .map_err(|e| CronServiceError::ExecutionError {
                cron_id: cron.id,
                url: url.clone(),
                message: format!("request failed: {}", request_failure(&e)),
            })?;

        if !response.status().is_success() {
            return Err(CronServiceError::ExecutionFailed {
                cron_id: cron.id,
                url,
                status: response.status().as_u16(),
                message: format!("Failed with status: {}", response.status()),
            });
        }

        Ok(response)
    }
}

/// A replica an HTTP cron can call, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CronReplica {
    /// `host:port` (or the local container endpoint) to call.
    authority: String,
    /// Its node is marked offline: called only when no other replica is.
    node_offline: bool,
}

impl CronReplica {
    /// Where the control plane reaches `container`: on its node's routable
    /// address and published host port when it runs on a worker, otherwise
    /// the local endpoint for this runtime. `None` when it cannot be called
    /// (no routed port, a worker replica that publishes none, or a node row
    /// that is gone).
    fn of(container: &deployment_containers::Model, node: Option<&nodes::Model>) -> Option<Self> {
        let container_port = u16::try_from(container.container_port?).ok()?;
        match (container.node_id, node) {
            (None, _) => {
                let host_port = container
                    .host_port
                    .and_then(|port| u16::try_from(port).ok())
                    .unwrap_or(container_port);
                let (host, port) = temps_core::DeploymentMode::get_effective_host_port(
                    &container.container_name,
                    container_port,
                    host_port,
                );
                Some(Self {
                    authority: format!("{host}:{port}"),
                    node_offline: false,
                })
            }
            (Some(_), Some(node)) => {
                let host_port = u16::try_from(container.host_port?).ok()?;
                let authority = match node.data_address().parse::<std::net::IpAddr>() {
                    Ok(ip) => std::net::SocketAddr::new(ip, host_port).to_string(),
                    Err(_) => format!("{}:{host_port}", node.data_address()),
                };
                Some(Self {
                    authority,
                    node_offline: node.status == NODE_STATUS_OFFLINE,
                })
            }
            (Some(_), None) => None,
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.authority)
    }
}

/// A replica to call: one on a node that is not offline when there is one,
/// chosen stably per deployment so successive runs hit the same replica.
fn pick_cron_replica(candidates: &[CronReplica], deployment_id: i32) -> Option<&CronReplica> {
    let online: Vec<&CronReplica> = candidates.iter().filter(|r| !r.node_offline).collect();
    let pool: Vec<&CronReplica> = if online.is_empty() {
        candidates.iter().collect()
    } else {
        online
    };
    if pool.is_empty() {
        return None;
    }
    let index = usize::try_from(deployment_id.unsigned_abs()).unwrap_or(0) % pool.len();
    pool.get(index).copied()
}

/// A failed request with every cause in its chain ("error sending request
/// for url (...): client error (Connect): tcp connect error: No route to
/// host"), so the alarm names what actually happened.
fn request_failure(error: &reqwest::Error) -> String {
    let mut described = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !described.contains(&cause_text) {
            described.push_str(": ");
            described.push_str(&cause_text);
        }
        source = cause.source();
    }
    if error.is_timeout() {
        described.push_str(" (timed out)");
    }
    described
}

/// What claiming the occurrence due at `due_at`, at `clock`, also decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AfterDue {
    /// An occurrence after `due_at` that has already come by `clock` but
    /// can still start within its starting deadline. The claim takes it
    /// with the due one and the same run starts it straight after, since
    /// the next sweep would already find it past its deadline.
    pub(crate) catch_up: Option<UtcDateTime>,
    /// What `next_run` becomes: always after `clock`, so a claim never
    /// publishes an occurrence that is already due. `None`: the schedule
    /// has nothing left and the cron is retired.
    pub(crate) next_run: Option<UtcDateTime>,
}

/// The occurrences that follow the one due at `due_at` once it is claimed
/// at `clock`.
///
/// Without a starting deadline a late run starts anyway, and the schedule
/// resumes at the first occurrence after `clock`. With one, the next run is
/// the earliest occurrence after `due_at` whose deadline has not passed at
/// `clock`. When that occurrence has already come it is caught up
/// ([`AfterDue::catch_up`]) by the run that claims `due_at`, and `next_run`
/// moves to the first occurrence after `clock`: at most one occurrence is
/// caught up per claim, so a backlog converges instead of each occurrence
/// being published already late and missing its deadline at the next sweep.
/// A schedule whose final occurrence is still within its deadline is
/// retired only together with that occurrence's catch-up, never instead of
/// it.
pub(crate) fn after_due(
    schedule: &Schedule,
    due_at: DateTime<Utc>,
    clock: DateTime<Utc>,
    starting_deadline_seconds: Option<i32>,
) -> AfterDue {
    let following = schedule.after(&clock).next();
    let Some(deadline) = starting_deadline_seconds else {
        return AfterDue {
            catch_up: None,
            next_run: following,
        };
    };
    let deadline = chrono::Duration::seconds(i64::from(deadline.max(0)));
    // Occurrences before `clock - deadline` have missed their deadline;
    // start just before that, so a long-idle schedule is not walked from
    // `due_at` one occurrence at a time.
    let from = due_at.max(clock - deadline - chrono::Duration::seconds(1));
    let earliest = schedule
        .after(&from)
        .take_while(|at| *at <= clock)
        .find(|at| clock - *at <= deadline);
    AfterDue {
        catch_up: earliest,
        next_run: following,
    }
}

/// Ask about the image of one `job` run until `deadline`, which is
/// [`JOB_IMAGE_CHECK_TIMEOUT`] after the first question about that run.
async fn check_job_image(
    check: &dyn ImageCheck,
    image: &str,
    image_use: ImageUse,
    deadline: tokio::time::Instant,
) -> Result<Option<String>, ImageCheckError> {
    let explained = explained_when_slow(check.check(image, image_use), async {
        info!(
            environment_id = image_use.environment_id,
            deployment_id = image_use.deployment_id,
            image,
            "a job cron run is waiting for the check on its image"
        );
    });
    tokio::time::timeout_at(deadline, explained)
        .await
        .unwrap_or_else(|_| {
            Err(ImageCheckError::TooSlow {
                image: image.to_string(),
                minutes: JOB_IMAGE_CHECK_TIMEOUT.as_secs() / 60,
            })
        })
}

#[cfg(test)]
mod tests {
    mod image_check;

    use super::*;

    mod concurrency;
    mod deployed_secret;
    mod job_decision;

    /// A migrated test database, or `None` (with the reason printed) when no
    /// container runtime is available. Any other setup failure fails the test.
    async fn database_or_skip() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker unavailable; skipping: {error}");
                None
            }
            Err(error) => panic!("failed to prepare test database: {error}"),
        }
    }

    fn replica_row(
        node_id: Option<i32>,
        container_port: Option<i32>,
        host_port: Option<i32>,
    ) -> deployment_containers::Model {
        serde_json::from_value(serde_json::json!({
            "id": 1,
            "deployment_id": 12,
            "node_id": node_id,
            "container_id": "replica",
            "container_name": "shop-web-1",
            "container_port": container_port,
            "host_port": host_port,
            "health_state": "unknown",
            "deployed_at": "2026-01-01T00:00:00Z",
            "created_at": "2026-01-01T00:00:00Z",
        }))
        .expect("container fixture matches the entity")
    }

    fn worker(status: &str, private_address: &str) -> nodes::Model {
        serde_json::from_value(serde_json::json!({
            "id": 4,
            "name": "worker",
            "token_hash": "unused",
            "address": "https://192.0.2.40:3100",
            "private_address": private_address,
            "role": "worker",
            "status": status,
            "labels": {},
            "capacity": {},
            "dns_resolver_consecutive_failures": 0,
            "public_ingress_enabled": false,
            "public_ingress_unsupported_reasons": [],
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        }))
        .expect("node fixture matches the entity")
    }

    /// The reported failure: a cron's replica ran on a worker, and the
    /// control plane called `127.0.0.1:<its host port>` on itself. A worker
    /// replica is called on its node's address; a local one as before.
    #[test]
    fn a_worker_replica_is_called_on_its_nodes_address() {
        let on_worker = CronReplica::of(
            &replica_row(Some(4), Some(3000), Some(41001)),
            Some(&worker("active", "10.30.0.7")),
        )
        .expect("callable");
        assert_eq!(on_worker.url(), "http://10.30.0.7:41001");
        assert!(!on_worker.node_offline);

        // A worker replica that publishes no port, or whose node row is
        // gone, cannot be called from here.
        assert_eq!(
            CronReplica::of(
                &replica_row(Some(4), Some(3000), None),
                Some(&worker("active", "10.30.0.7"))
            ),
            None
        );
        assert_eq!(
            CronReplica::of(&replica_row(Some(4), Some(3000), Some(41001)), None),
            None
        );
        assert_eq!(
            CronReplica::of(&replica_row(None, None, Some(41001)), None),
            None
        );
        // A replica on the control plane keeps its local endpoint.
        let local =
            CronReplica::of(&replica_row(None, Some(3000), Some(41001)), None).expect("callable");
        assert!(!local.node_offline);
    }

    #[test]
    fn a_replica_on_an_offline_node_is_called_only_when_no_other_is() {
        let down = CronReplica {
            authority: "10.30.0.8:41002".into(),
            node_offline: true,
        };
        let up = CronReplica {
            authority: "10.30.0.7:41001".into(),
            node_offline: false,
        };
        for deployment_id in 0..4 {
            assert_eq!(
                pick_cron_replica(&[down.clone(), up.clone()], deployment_id),
                Some(&up)
            );
        }
        assert_eq!(
            pick_cron_replica(std::slice::from_ref(&down), 3),
            Some(&down)
        );
        assert_eq!(pick_cron_replica(&[], 3), None);
    }

    #[tokio::test]
    async fn a_failed_request_names_its_cause() {
        // A port nothing listens on: the connection is refused.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let error = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/api/cron"))
            .send()
            .await
            .expect_err("nothing listens there");
        let described = request_failure(&error);
        assert!(
            described.len() > error.to_string().len(),
            "the cause chain is appended: {described}"
        );
        assert!(described.to_lowercase().contains("connect"), "{described}");
    }

    /// End to end on a real database: the cron of an environment whose
    /// replicas run on workers resolves to the online worker's address, and
    /// one with no replica it can call is recorded as a failed run with the
    /// reason, not skipped.
    #[tokio::test]
    async fn a_cron_calls_a_replica_on_another_node_and_records_why_it_cannot() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) = create_test_project_and_environment(db.as_ref())
            .await
            .expect("fixtures");
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("cron-worker-deployment".to_string()),
            state: Set("deployed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("deployment insert");
        let node = |name: &'static str, status: &'static str, address: &'static str| {
            nodes::ActiveModel {
                name: Set(name.into()),
                token_hash: Set("unused".into()),
                token_encrypted: Set(None),
                address: Set(format!("https://{address}:3100")),
                private_address: Set(address.into()),
                role: Set("worker".into()),
                status: Set(status.into()),
                labels: Set(serde_json::json!({})),
                capacity: Set(serde_json::json!({})),
                dns_resolver_consecutive_failures: Set(0),
                ..Default::default()
            }
            .insert(db.as_ref())
        };
        let down = node("worker-down", "offline", "10.30.0.8")
            .await
            .expect("node insert");
        let up = node("worker-up", "active", "10.30.0.7")
            .await
            .expect("node insert");
        for (node_id, host_port) in [(down.id, 41002), (up.id, 41001)] {
            deployment_containers::ActiveModel {
                deployment_id: Set(deployment.id),
                node_id: Set(Some(node_id)),
                container_id: Set(format!("replica-{node_id}")),
                container_name: Set(format!("shop-web-{node_id}")),
                container_port: Set(Some(3000)),
                host_port: Set(Some(host_port)),
                deployed_at: Set(Utc::now()),
                created_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("container insert");
        }
        let cron = insert_cron(
            db.as_ref(),
            project.id,
            environment.id,
            "*/5 * * * *",
            Some(Utc::now() - chrono::Duration::minutes(1)),
        )
        .await;
        let service = cron_service(&db);
        assert_eq!(
            service.get_deployment_url(&cron).await.expect("resolves").1,
            "http://10.30.0.7:41001"
        );

        // A newer deployment is called while none is marked current, and
        // the environment's current one once it is, even when it is older.
        let newer = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("cron-worker-deployment-newer".to_string()),
            state: Set("deployed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now() + chrono::Duration::seconds(5)),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("newer deployment insert");
        deployment_containers::ActiveModel {
            deployment_id: Set(newer.id),
            node_id: Set(Some(up.id)),
            container_id: Set("replica-newer".to_string()),
            container_name: Set("shop-web-newer".to_string()),
            container_port: Set(Some(3000)),
            host_port: Set(Some(41003)),
            deployed_at: Set(Utc::now()),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("container insert");
        assert_eq!(
            service.get_deployment_url(&cron).await.expect("resolves").1,
            "http://10.30.0.7:41003",
            "the newest deployment while none is current"
        );
        environments::Entity::update_many()
            .col_expr(
                environments::Column::CurrentDeploymentId,
                Expr::value(Some(deployment.id)),
            )
            .filter(environments::Column::Id.eq(environment.id))
            .exec(db.as_ref())
            .await
            .expect("mark current");
        assert_eq!(
            service.get_deployment_url(&cron).await.expect("resolves").1,
            "http://10.30.0.7:41001",
            "the environment's current deployment"
        );

        // No replica publishes a port any more: the run is recorded as
        // failed, with the reason, instead of returning before it.
        deployment_containers::Entity::update_many()
            .col_expr(
                deployment_containers::Column::HostPort,
                Expr::value(Option::<i32>::None),
            )
            .filter(deployment_containers::Column::DeploymentId.eq(deployment.id))
            .exec(db.as_ref())
            .await
            .expect("clear ports");
        let _ = service.process_cron(&cron, Utc::now()).await;
        let executions = cron_executions::Entity::find()
            .filter(cron_executions::Column::CronId.eq(cron.id))
            .all(db.as_ref())
            .await
            .expect("executions");
        assert_eq!(executions.len(), 1, "{executions:?}");
        let error = executions[0].error_message.as_deref().unwrap_or_default();
        assert!(
            error.contains("none of the 2 replica(s)"),
            "the recorded failure names the cause: {error}"
        );
    }

    /// The scheduler must ask the database for the crons that are due, not
    /// for the whole table. A regression here is silent — crons still fire —
    /// so the predicate is asserted directly.
    #[test]
    fn due_crons_query_selects_only_live_crons_that_are_due() {
        use sea_orm::{DbBackend, QueryTrait};

        let sql = DatabaseCronConfigService::due_crons_query(Utc::now())
            .build(DbBackend::Postgres)
            .to_string();

        assert!(
            sql.contains("\"deleted_at\" IS NULL"),
            "soft-deleted crons must not even be fetched: {sql}"
        );
        assert!(
            sql.contains("\"next_run\" IS NULL"),
            "a cron that has never been scheduled must still be selected so it can be seeded: {sql}"
        );
        assert!(
            sql.contains("\"next_run\" <="),
            "due selection must happen in SQL, not in Rust: {sql}"
        );
    }

    #[test]
    fn duration_until_next_minute_is_the_remainder_of_the_minute() {
        let at_15s = Utc
            .with_ymd_and_hms(2026, 4, 2, 10, 30, 15)
            .single()
            .expect("valid timestamp");
        assert_eq!(
            DatabaseCronConfigService::duration_until_next_minute(at_15s),
            Duration::from_secs(45)
        );

        let on_the_minute = Utc
            .with_ymd_and_hms(2026, 4, 2, 10, 30, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(
            DatabaseCronConfigService::duration_until_next_minute(on_the_minute),
            Duration::from_secs(60),
            "waking exactly on the minute must wait a full minute, not fire twice"
        );
    }

    /// Leap seconds put `second()` at 60 and `nanosecond()` above 1e9. The
    /// previous implementation subtracted its way to a negative
    /// `chrono::Duration` and panicked in `to_std()`; the sleep must stay
    /// inside one minute instead.
    #[test]
    fn duration_until_next_minute_survives_a_leap_second() {
        let leap = Utc
            .with_ymd_and_hms(2026, 6, 30, 23, 59, 59)
            .single()
            .expect("valid timestamp")
            .with_nanosecond(1_500_000_000)
            .expect("leap-second nanosecond is representable");

        let wait = DatabaseCronConfigService::duration_until_next_minute(leap);
        assert!(
            wait > Duration::ZERO && wait <= Duration::from_secs(60),
            "leap-second wait must stay within one minute, got {wait:?}"
        );
    }
    use temps_entities::upstream_config::UpstreamList;
    use temps_test_utils::TestDatabase;

    // Mock queue for tests
    struct MockQueue;

    #[async_trait]
    impl temps_core::JobQueue for MockQueue {
        async fn send(&self, _job: temps_core::Job) -> Result<(), temps_core::QueueError> {
            Ok(())
        }

        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!("Not needed for tests")
        }
    }

    fn test_encryption_service() -> Arc<EncryptionService> {
        Arc::new(
            EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect("Failed to create test encryption service"),
        )
    }

    fn create_test_deployment_token_service(
        db: Arc<DatabaseConnection>,
    ) -> Arc<DeploymentTokenService> {
        Arc::new(DeploymentTokenService::new(db, test_encryption_service()))
    }

    // Helper function to create test project and environment
    async fn create_test_project_and_environment(
        db: &DatabaseConnection,
    ) -> Result<
        (
            temps_entities::projects::Model,
            temps_entities::environments::Model,
        ),
        Box<dyn std::error::Error>,
    > {
        use temps_entities::{environments, projects};

        // Create project
        let project = projects::ActiveModel {
            name: Set("test-project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("test-directory".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        };
        let project = project.insert(db).await?;

        // Create environment
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("test-env".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set("test-env".to_string()),
            host: Set("test-env.local".to_string()),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        };
        let environment = environment.insert(db).await?;

        Ok((project, environment))
    }

    /// A 7-field expression pinned to a past year parses fine but has no
    /// upcoming occurrence — the exact shape that used to wedge the scheduler.
    const EXHAUSTED_SCHEDULE: &str = "0 0 0 1 1 * 2020";

    async fn insert_cron(
        db: &DatabaseConnection,
        project_id: i32,
        environment_id: i32,
        schedule: &str,
        next_run: Option<UtcDateTime>,
    ) -> crons::Model {
        crons::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            path: Set("/api/cron/finalize".to_string()),
            schedule: Set(schedule.to_string()),
            next_run: Set(next_run),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("cron insert")
    }

    fn cron_service(db: &Arc<DatabaseConnection>) -> DatabaseCronConfigService {
        DatabaseCronConfigService::new(
            db.clone(),
            Arc::new(MockQueue),
            create_test_deployment_token_service(db.clone()),
            test_encryption_service(),
        )
        .expect("cron service")
    }

    #[tokio::test]
    async fn a_page_size_above_the_maximum_is_refused_before_any_query() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let error = cron_service(&db)
            .get_cron_executions(1, 2, 3, 1, MAX_CRON_EXECUTIONS_PER_PAGE + 1)
            .await
            .expect_err("refused");
        assert!(matches!(error, CronConfigError::ConfigError(_)), "{error}");
        assert!(error.to_string().contains("cron 3"), "{error}");
        let problem = temps_core::problemdetails::Problem::from(error);
        assert_eq!(problem.status_code, axum::http::StatusCode::BAD_REQUEST);
    }

    /// A row that has never been scheduled must be *seeded*, not fired. It is
    /// only in the due set because `next_run IS NULL` means "unknown", and
    /// treating unknown as overdue would fire every cron once on upgrade.
    #[tokio::test]
    async fn process_cron_seeds_a_null_next_run_without_firing() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) = create_test_project_and_environment(db.as_ref())
            .await
            .expect("fixtures");
        let cron = insert_cron(db.as_ref(), project.id, environment.id, "0 0 * * *", None).await;

        let service = cron_service(&db);
        let now = Utc::now();
        service
            .process_cron(&cron, now)
            .await
            .expect("seeding must not error");

        let reloaded = crons::Entity::find_by_id(cron.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("cron still exists");
        let next_run = reloaded.next_run.expect("a NULL next_run must be seeded");
        assert!(
            next_run > now,
            "an unseeded cron must be scheduled forward, not treated as overdue: {next_run}"
        );

        let executions = cron_executions::Entity::find()
            .filter(cron_executions::Column::CronId.eq(cron.id))
            .all(db.as_ref())
            .await
            .unwrap();
        assert!(
            executions.is_empty(),
            "seeding must not fire the cron: {executions:?}"
        );

        // And it is out of the due set now, instead of being re-selected every
        // minute forever.
        let due: Vec<i32> = DatabaseCronConfigService::due_crons_query(Utc::now())
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert!(!due.contains(&cron.id), "a seeded cron is no longer due");
    }

    /// The regression this PR reintroduced and then fixed: a cron whose
    /// `next_run` is due but whose expression has no *further* occurrence
    /// still owes one final run. Returning early skipped that run, persisted
    /// nothing, and left the row due every minute forever.
    #[tokio::test]
    async fn process_cron_runs_the_final_occurrence_then_retires_the_row() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) = create_test_project_and_environment(db.as_ref())
            .await
            .expect("fixtures");

        // A deployment + container so `get_deployment_url` resolves and the
        // run is genuinely *attempted* (the request then fails against a
        // hostname that does not resolve, which is recorded as a 500).
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("final-run-deployment".to_string()),
            state: Set("deployed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("deployment insert");
        deployment_containers::ActiveModel {
            deployment_id: Set(deployment.id),
            container_id: Set("final-run-container-id".to_string()),
            container_name: Set("final-run-container.invalid".to_string()),
            container_port: Set(Some(3000)),
            deployed_at: Set(Utc::now()),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("container insert");

        let due_at = Utc::now() - chrono::Duration::minutes(1);
        let cron = insert_cron(
            db.as_ref(),
            project.id,
            environment.id,
            EXHAUSTED_SCHEDULE,
            Some(due_at),
        )
        .await;

        let service = cron_service(&db);
        // The request itself fails (unresolvable host), which is reported as
        // an error — the point is that it was attempted at all.
        let _ = service.process_cron(&cron, Utc::now()).await;

        let executions = cron_executions::Entity::find()
            .filter(cron_executions::Column::CronId.eq(cron.id))
            .all(db.as_ref())
            .await
            .unwrap();
        assert_eq!(
            executions.len(),
            1,
            "the final due occurrence must actually run, not be skipped because \
             there is nothing after it"
        );

        let reloaded = crons::Entity::find_by_id(cron.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("cron still exists");
        assert_eq!(
            reloaded.next_run,
            Some(DatabaseCronConfigService::retired_sentinel()),
            "a cron with no further occurrence must be parked on the terminal \
             sentinel, not left due"
        );

        let due: Vec<i32> = DatabaseCronConfigService::due_crons_query(Utc::now())
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert!(
            !due.contains(&cron.id),
            "a retired cron must never be re-selected by the due query"
        );
    }

    /// Same terminal state, reached from the other direction: a row that was
    /// never scheduled *and* has nothing left to schedule owes no final run,
    /// so it is retired immediately rather than seeded.
    #[tokio::test]
    async fn process_cron_retires_an_unseeded_exhausted_schedule_without_running_it() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) = create_test_project_and_environment(db.as_ref())
            .await
            .expect("fixtures");
        let cron = insert_cron(
            db.as_ref(),
            project.id,
            environment.id,
            EXHAUSTED_SCHEDULE,
            None,
        )
        .await;

        let service = cron_service(&db);
        service
            .process_cron(&cron, Utc::now())
            .await
            .expect("retiring must not error");

        let reloaded = crons::Entity::find_by_id(cron.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("cron still exists");
        assert_eq!(
            reloaded.next_run,
            Some(DatabaseCronConfigService::retired_sentinel())
        );

        let executions = cron_executions::Entity::find()
            .filter(cron_executions::Column::CronId.eq(cron.id))
            .all(db.as_ref())
            .await
            .unwrap();
        assert!(
            executions.is_empty(),
            "a never-scheduled cron owes no run: {executions:?}"
        );
    }

    /// A due cron with occurrences left runs and is advanced to the next one —
    /// the ordinary case, asserted so the finite-schedule handling above
    /// cannot regress it.
    #[tokio::test]
    async fn process_cron_advances_a_recurring_schedule_past_now() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) = create_test_project_and_environment(db.as_ref())
            .await
            .expect("fixtures");
        let cron = insert_cron(
            db.as_ref(),
            project.id,
            environment.id,
            "* * * * *",
            Some(Utc::now() - chrono::Duration::minutes(1)),
        )
        .await;

        let service = cron_service(&db);
        let now = Utc::now();
        // No deployment exists, so the run itself errors — the scheduling
        // half is what this asserts.
        let _ = service.process_cron(&cron, now).await;

        let reloaded = crons::Entity::find_by_id(cron.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("cron still exists");
        let next_run = reloaded.next_run.expect("next_run must be advanced");
        assert!(
            next_run > now,
            "a due cron must be advanced past now even when the run fails, \
             or the same minute replays on every sweep: {next_run}"
        );
        assert_ne!(
            Some(next_run),
            Some(DatabaseCronConfigService::retired_sentinel()),
            "a live recurring schedule must never be retired"
        );
    }

    /// The scheduler sleep must never collapse to a hot spin.
    #[test]
    fn duration_until_next_minute_is_floored_at_one_second() {
        // A leap-second instant clamps to one nanosecond before the minute
        // boundary, which used to produce a 1ns sleep.
        let leap = Utc
            .with_ymd_and_hms(2026, 6, 30, 23, 59, 59)
            .single()
            .expect("valid timestamp")
            .with_nanosecond(1_999_999_999)
            .expect("leap-second nanosecond is representable");

        assert!(
            DatabaseCronConfigService::duration_until_next_minute(leap) >= Duration::from_secs(1),
            "the scheduler must never sleep for less than a second"
        );
    }

    #[test]
    fn test_normalize_schedule_5_field() {
        // 5-field standard cron should get "0 " prepended
        assert_eq!(
            DatabaseCronConfigService::normalize_schedule("0 0 * * *"),
            "0 0 0 * * *"
        );
        assert_eq!(
            DatabaseCronConfigService::normalize_schedule("*/5 * * * *"),
            "0 */5 * * * *"
        );
        assert_eq!(
            DatabaseCronConfigService::normalize_schedule("0 9 * * 1"),
            "0 0 9 * * 1"
        );
    }

    #[test]
    fn test_normalize_schedule_6_field_passthrough() {
        // 6-field expressions should pass through unchanged
        assert_eq!(
            DatabaseCronConfigService::normalize_schedule("0 */5 * * * *"),
            "0 */5 * * * *"
        );
        assert_eq!(
            DatabaseCronConfigService::normalize_schedule("0 0 0 * * *"),
            "0 0 0 * * *"
        );
    }

    #[test]
    fn test_validate_cron_schedule_valid_6_field() {
        // 6-field schedules (explicit seconds) still work
        assert!(DatabaseCronConfigService::validate_cron_schedule("0 */5 * * * *").is_ok());
        assert!(DatabaseCronConfigService::validate_cron_schedule("0 0 * * * *").is_ok());
        assert!(DatabaseCronConfigService::validate_cron_schedule("0 0 0 * * *").is_ok());
    }

    #[test]
    fn test_validate_cron_schedule_valid_5_field() {
        // 5-field standard cron expressions (the format users write in .temps.yaml)
        assert!(DatabaseCronConfigService::validate_cron_schedule("*/5 * * * *").is_ok());
        assert!(DatabaseCronConfigService::validate_cron_schedule("0 * * * *").is_ok());
        assert!(DatabaseCronConfigService::validate_cron_schedule("0 0 * * *").is_ok());
        assert!(DatabaseCronConfigService::validate_cron_schedule("0 9 * * 1").is_ok());
        assert!(DatabaseCronConfigService::validate_cron_schedule("0 0 1 * *").is_ok());
        assert!(DatabaseCronConfigService::validate_cron_schedule("*/15 9-17 * * 1-5").is_ok());
    }

    #[test]
    fn test_validate_cron_schedule_invalid() {
        // Invalid: less than 1 minute apart (6-field)
        assert!(DatabaseCronConfigService::validate_cron_schedule("* * * * * *").is_err());

        // Invalid: less than 1 minute apart (5-field with every-second after normalization
        // won't happen since 5-field doesn't have seconds, but "* * * * *" = every minute which is ok)
        // Actually "* * * * *" = every minute, which is exactly 1 minute apart, so it passes.

        // Invalid syntax
        assert!(DatabaseCronConfigService::validate_cron_schedule("invalid").is_err());
        assert!(DatabaseCronConfigService::validate_cron_schedule("").is_err());
    }

    #[test]
    fn test_calculate_next_run_5_field() {
        // 5-field schedule should work after normalization
        let next_run = DatabaseCronConfigService::calculate_next_run("0 * * * *");
        assert!(next_run.is_ok());

        let next_run_time = next_run.unwrap();
        let now = Utc::now();
        assert!(next_run_time > now);
    }

    #[test]
    fn test_calculate_next_run_6_field() {
        // 6-field schedule should still work
        let next_run = DatabaseCronConfigService::calculate_next_run("0 0 * * * *");
        assert!(next_run.is_ok());

        let next_run_time = next_run.unwrap();
        let now = Utc::now();
        assert!(next_run_time > now);
    }

    #[tokio::test]
    async fn test_configure_crons_create_new_6_field() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let queue = Arc::new(MockQueue);
        let token_service = create_test_deployment_token_service(db.clone());

        // Create test project and environment
        let (project, environment) = create_test_project_and_environment(db.as_ref()).await?;

        let service = DatabaseCronConfigService::new(
            db.clone(),
            queue,
            token_service,
            test_encryption_service(),
        )
        .expect("cron service");

        let configs = vec![CronConfig {
            workflow: None,
            path: "/api/cron/cleanup".to_string(),
            schedule: "0 0 * * * *".to_string(),
            job: None,
        }];

        service
            .configure_crons(project.id, environment.id, configs)
            .await?;

        // Verify cron was created
        let crons_list = crons::Entity::find()
            .filter(crons::Column::ProjectId.eq(project.id))
            .filter(crons::Column::EnvironmentId.eq(environment.id))
            .all(db.as_ref())
            .await?;

        assert_eq!(crons_list.len(), 1);
        assert_eq!(crons_list[0].path, "/api/cron/cleanup");
        assert_eq!(crons_list[0].schedule, "0 0 * * * *");
        assert!(crons_list[0].next_run.is_some());

        Ok(())
    }

    #[tokio::test]
    async fn test_configure_crons_create_new_5_field() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let queue = Arc::new(MockQueue);
        let token_service = create_test_deployment_token_service(db.clone());

        let (project, environment) = create_test_project_and_environment(db.as_ref()).await?;

        let service = DatabaseCronConfigService::new(
            db.clone(),
            queue,
            token_service,
            test_encryption_service(),
        )
        .expect("cron service");

        // Use standard 5-field cron (the format users actually write in .temps.yaml)
        let configs = vec![CronConfig {
            workflow: None,
            path: "/api/cron/daily".to_string(),
            schedule: "0 0 * * *".to_string(),
            job: None,
        }];

        service
            .configure_crons(project.id, environment.id, configs)
            .await?;

        let crons_list = crons::Entity::find()
            .filter(crons::Column::ProjectId.eq(project.id))
            .filter(crons::Column::EnvironmentId.eq(environment.id))
            .all(db.as_ref())
            .await?;

        assert_eq!(crons_list.len(), 1);
        assert_eq!(crons_list[0].path, "/api/cron/daily");
        // Schedule stored as-is (5-field), normalization happens at validation/runtime
        assert_eq!(crons_list[0].schedule, "0 0 * * *");
        assert!(crons_list[0].next_run.is_some());

        Ok(())
    }

    #[tokio::test]
    async fn test_configure_crons_update_existing() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let queue = Arc::new(MockQueue);
        let token_service = create_test_deployment_token_service(db.clone());

        // Create test project and environment
        let (project, environment) = create_test_project_and_environment(db.as_ref()).await?;

        let service = DatabaseCronConfigService::new(
            db.clone(),
            queue,
            token_service,
            test_encryption_service(),
        )
        .expect("cron service");

        // Create initial cron
        let configs = vec![CronConfig {
            workflow: None,
            path: "/api/cron/task".to_string(),
            schedule: "0 0 * * * *".to_string(),
            job: None,
        }];
        service
            .configure_crons(project.id, environment.id, configs)
            .await?;

        // Update with different schedule
        let updated_configs = vec![CronConfig {
            workflow: None,
            path: "/api/cron/task".to_string(),
            schedule: "0 */5 * * * *".to_string(),
            job: None,
        }];
        service
            .configure_crons(project.id, environment.id, updated_configs)
            .await?;

        // Verify cron was updated
        let crons_list = crons::Entity::find()
            .filter(crons::Column::ProjectId.eq(project.id))
            .filter(crons::Column::EnvironmentId.eq(environment.id))
            .filter(crons::Column::DeletedAt.is_null())
            .all(db.as_ref())
            .await?;

        assert_eq!(crons_list.len(), 1);
        assert_eq!(crons_list[0].schedule, "0 */5 * * * *");

        Ok(())
    }

    #[tokio::test]
    async fn test_configure_crons_delete_removed() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let queue = Arc::new(MockQueue);
        let token_service = create_test_deployment_token_service(db.clone());

        // Create test project and environment
        let (project, environment) = create_test_project_and_environment(db.as_ref()).await?;

        let service = DatabaseCronConfigService::new(
            db.clone(),
            queue,
            token_service,
            test_encryption_service(),
        )
        .expect("cron service");

        // Create two crons
        let configs = vec![
            CronConfig {
                workflow: None,
                path: "/api/cron/task1".to_string(),
                schedule: "0 0 * * * *".to_string(),
                job: None,
            },
            CronConfig {
                workflow: None,
                path: "/api/cron/task2".to_string(),
                schedule: "0 0 * * * *".to_string(),
                job: None,
            },
        ];
        service
            .configure_crons(project.id, environment.id, configs)
            .await?;

        // Update with only one cron (task2 removed)
        let updated_configs = vec![CronConfig {
            workflow: None,
            path: "/api/cron/task1".to_string(),
            schedule: "0 0 * * * *".to_string(),
            job: None,
        }];
        service
            .configure_crons(project.id, environment.id, updated_configs)
            .await?;

        // Verify only one active cron remains
        let active_crons = crons::Entity::find()
            .filter(crons::Column::ProjectId.eq(project.id))
            .filter(crons::Column::EnvironmentId.eq(environment.id))
            .filter(crons::Column::DeletedAt.is_null())
            .all(db.as_ref())
            .await?;

        assert_eq!(active_crons.len(), 1);
        assert_eq!(active_crons[0].path, "/api/cron/task1");

        // Verify task2 is marked as deleted
        let all_crons = crons::Entity::find()
            .filter(crons::Column::ProjectId.eq(project.id))
            .filter(crons::Column::EnvironmentId.eq(environment.id))
            .all(db.as_ref())
            .await?;

        assert_eq!(all_crons.len(), 2);
        let deleted_cron = all_crons
            .iter()
            .find(|c| c.path == "/api/cron/task2")
            .unwrap();
        assert!(deleted_cron.deleted_at.is_some());

        Ok(())
    }

    #[tokio::test]
    async fn test_cron_secret_token_retrieval() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let token_service = create_test_deployment_token_service(db.clone());

        // Create test project and environment
        let (project, environment) = create_test_project_and_environment(db.as_ref()).await?;

        // First call creates a new token
        let token = token_service
            .get_or_create_deployment_token(project.id, Some(environment.id), None)
            .await
            .expect("Should create deployment token")
            .into_token()
            .expect("a token is issued");

        assert!(!token.is_empty(), "Token should not be empty");

        // Second call should return the same token (stable across calls)
        let token_again = token_service
            .get_or_create_deployment_token(project.id, Some(environment.id), None)
            .await
            .expect("Should retrieve existing deployment token")
            .into_token()
            .expect("a token is issued");

        assert_eq!(
            token, token_again,
            "CRON_SECRET should be stable: same token returned on subsequent calls"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_cron_secret_differs_per_environment() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let token_service = create_test_deployment_token_service(db.clone());

        // Create test project
        let (project, env1) = create_test_project_and_environment(db.as_ref()).await?;

        // Create a second environment
        let env2 = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("staging".to_string()),
            slug: Set("staging".to_string()),
            subdomain: Set("staging".to_string()),
            host: Set("staging.local".to_string()),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        };
        let env2 = env2.insert(db.as_ref()).await?;

        let token_env1 = token_service
            .get_or_create_deployment_token(project.id, Some(env1.id), None)
            .await
            .expect("Should create token for env1")
            .into_token()
            .expect("a token is issued");

        let token_env2 = token_service
            .get_or_create_deployment_token(project.id, Some(env2.id), None)
            .await
            .expect("Should create token for env2")
            .into_token()
            .expect("a token is issued");

        assert_ne!(
            token_env1, token_env2,
            "Each environment should get a unique CRON_SECRET"
        );

        Ok(())
    }

    fn sample_cron() -> crons::Model {
        crons::Model {
            id: 41,
            project_id: 5,
            environment_id: 6,
            path: "/api/cron/report".to_string(),
            schedule: "*/5 * * * *".to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            next_run: None,
            deleted_at: None,
            mode: crons::MODE_HTTP.to_string(),
            command: None,
            concurrency_policy: "forbid".to_string(),
            starting_deadline_seconds: None,
            retry_limit: 0,
            timeout_seconds: None,
            ttl_seconds_after_finished: None,
            workflow_name: None,
            workflow_input: None,
        }
    }

    #[test]
    fn recorded_status_code_keeps_the_endpoint_status() {
        let failed = CronServiceError::ExecutionFailed {
            cron_id: 41,
            url: "http://app:3000/api/cron/report".to_string(),
            status: 404,
            message: "Failed with status: 404 Not Found".to_string(),
        };
        assert_eq!(
            DatabaseCronConfigService::recorded_status_code(&failed),
            404
        );

        let unreachable = CronServiceError::ExecutionError {
            cron_id: 41,
            url: "http://app:3000/api/cron/report".to_string(),
            message: "request failed: connection refused".to_string(),
        };
        assert_eq!(
            DatabaseCronConfigService::recorded_status_code(&unreachable),
            500
        );
    }

    #[test]
    fn failure_alarm_names_the_cron_status_and_last_success() {
        let cron = sample_cron();
        let error = CronServiceError::ExecutionFailed {
            cron_id: cron.id,
            url: "http://app:3000/api/cron/report".to_string(),
            status: 503,
            message: "Failed with status: 503 Service Unavailable".to_string(),
        };
        let last = Utc.with_ymd_and_hms(2026, 10, 1, 12, 0, 0).unwrap();
        let alarm = DatabaseCronConfigService::failure_alarm(
            &cron,
            &error,
            "http://app:3000/api/cron/report",
            Some(last),
        );
        assert_eq!(alarm.alarm_type, AlarmType::CronJobFailed);
        assert_eq!(alarm.project_id, Some(5));
        assert_eq!(alarm.environment_id, Some(6));
        assert_eq!(alarm.title, "Cron job /api/cron/report failed");
        assert!(
            alarm.message.contains("answered HTTP 503"),
            "{}",
            alarm.message
        );
        assert!(
            alarm.message.contains("2026-10-01T12:00:00"),
            "{}",
            alarm.message
        );
        let metadata = alarm.metadata.expect("metadata");
        assert_eq!(metadata["cron_id"], 41);
        assert_eq!(metadata["status_code"], 503);

        let unreachable = CronServiceError::ExecutionError {
            cron_id: cron.id,
            url: "http://app:3000/api/cron/report".to_string(),
            message: "request failed: connection refused".to_string(),
        };
        let alarm = DatabaseCronConfigService::failure_alarm(&cron, &unreachable, "u", None);
        assert!(
            alarm.message.contains("could not be reached"),
            "{}",
            alarm.message
        );
        assert!(
            alarm.message.contains("no successful run on record"),
            "{}",
            alarm.message
        );
        assert!(alarm.metadata.expect("metadata")["status_code"].is_null());
    }

    struct RecordingQueue(std::sync::Mutex<Vec<temps_core::Job>>);

    #[async_trait]
    impl temps_core::JobQueue for RecordingQueue {
        async fn send(&self, job: temps_core::Job) -> Result<(), temps_core::QueueError> {
            if let Ok(mut jobs) = self.0.lock() {
                jobs.push(job);
            }
            Ok(())
        }

        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!("Not needed for tests")
        }
    }

    struct NoopNotificationService;

    #[async_trait]
    impl temps_core::notifications::NotificationService for NoopNotificationService {
        async fn send_notification(
            &self,
            _notification: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn send_email(
            &self,
            _message: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(false)
        }
    }

    /// A notification provider that accepts the request and never answers.
    struct StalledNotificationService;

    #[async_trait]
    impl temps_core::notifications::NotificationService for StalledNotificationService {
        async fn send_notification(
            &self,
            _notification: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            std::future::pending().await
        }
        async fn send_email(
            &self,
            _message: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            std::future::pending().await
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(true)
        }
    }

    /// Wait (bounded) for the detached alarm task to record its alarm rows.
    async fn wait_for_cron_alarms(
        db: &sea_orm::DatabaseConnection,
        project_id: i32,
    ) -> Vec<temps_entities::alarms::Model> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let alarms = temps_entities::alarms::Entity::find()
                .filter(temps_entities::alarms::Column::ProjectId.eq(project_id))
                .filter(temps_entities::alarms::Column::AlarmType.eq("cron_job_failed"))
                .all(db)
                .await
                .expect("alarm query");
            if !alarms.is_empty() || tokio::time::Instant::now() >= deadline {
                return alarms;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Serve `HTTP 503` to every connection, as a broken cron endpoint would.
    async fn failing_endpoint() -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test endpoint");
        let port = listener.local_addr().expect("local addr").port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = [0u8; 1024];
                let _ = socket.read(&mut buffer).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        port
    }

    /// A project, environment and cron whose deployment resolves to an
    /// endpoint that always answers `503`.
    async fn failing_cron_fixture(
        db: &Arc<DatabaseConnection>,
    ) -> (
        temps_entities::projects::Model,
        temps_entities::environments::Model,
        crons::Model,
    ) {
        let port = failing_endpoint().await;
        cron_fixture_on_port(db, port).await
    }

    /// Like [`failing_cron_fixture`], with the deployment on `port`.
    async fn cron_fixture_on_port(
        db: &Arc<DatabaseConnection>,
        port: u16,
    ) -> (
        temps_entities::projects::Model,
        temps_entities::environments::Model,
        crons::Model,
    ) {
        let (project, environment) = create_test_project_and_environment(db.as_ref())
            .await
            .expect("fixtures");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("cron-alarm-deployment".to_string()),
            state: Set("deployed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("deployment insert");
        // Both deployment modes resolve this container to 127.0.0.1:<port>
        // (Docker mode via the name, baremetal via localhost + host port).
        deployment_containers::ActiveModel {
            deployment_id: Set(deployment.id),
            container_id: Set("cron-alarm-container-id".to_string()),
            container_name: Set("127.0.0.1".to_string()),
            container_port: Set(Some(i32::from(port))),
            host_port: Set(Some(i32::from(port))),
            deployed_at: Set(Utc::now()),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("container insert");

        let cron = insert_cron(
            db.as_ref(),
            project.id,
            environment.id,
            "*/5 * * * *",
            Some(Utc::now() - chrono::Duration::minutes(1)),
        )
        .await;
        (project, environment, cron)
    }

    /// #1289: a failed invocation records the endpoint's real status, raises
    /// a cron alarm, and publishes the queue event with the last success.
    #[tokio::test]
    async fn failed_invocation_records_status_and_raises_an_alarm() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment, cron) = failing_cron_fixture(&db).await;
        let last_success = Utc::now() - chrono::Duration::hours(2);
        cron_executions::ActiveModel {
            cron_id: Set(cron.id),
            executed_at: Set(last_success),
            url: Set("http://127.0.0.1/api/cron/finalize".to_string()),
            status_code: Set(200),
            headers: Set("{}".to_string()),
            response_time_ms: Set(5),
            error_message: Set(None),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("previous execution insert");

        let queue = Arc::new(RecordingQueue(std::sync::Mutex::new(Vec::new())));
        let service = DatabaseCronConfigService::new(
            db.clone(),
            queue.clone(),
            create_test_deployment_token_service(db.clone()),
            test_encryption_service(),
        )
        .expect("cron service");
        service.set_alarm_service(Arc::new(AlarmService::new(
            db.clone(),
            Arc::new(NoopNotificationService),
            queue.clone(),
        )));

        let result = service.process_cron(&cron, Utc::now()).await;
        assert!(
            matches!(
                result,
                Err(CronServiceError::ExecutionFailed { status: 503, .. })
            ),
            "{result:?}"
        );

        let latest = cron_executions::Entity::find()
            .filter(cron_executions::Column::CronId.eq(cron.id))
            .order_by_desc(cron_executions::Column::ExecutedAt)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("execution recorded");
        assert_eq!(latest.status_code, 503, "the real status, not a fixed 500");

        let alarms = wait_for_cron_alarms(db.as_ref(), project.id).await;
        assert_eq!(alarms.len(), 1, "one alarm for the failed invocation");
        assert_eq!(alarms[0].environment_id, Some(environment.id));

        let jobs = queue.0.lock().expect("queue lock");
        let event = jobs
            .iter()
            .find_map(|job| match job {
                temps_core::Job::CronInvocationError(data) => Some(data.clone()),
                _ => None,
            })
            .expect("cron failure event published");
        let recorded = event.last_successful_run.expect("last success is reported");
        assert!(
            (recorded - last_success).num_milliseconds().abs() < 1000,
            "{recorded} vs {last_success}"
        );
    }

    /// Answer every connection with `response` and count the connections.
    async fn counting_endpoint(response: String) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test endpoint");
        let port = listener.local_addr().expect("local addr").port();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buffer = [0u8; 2048];
                let _ = socket.read(&mut buffer).await;
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (port, hits)
    }

    /// The app answering with a redirect is recorded as the result. The
    /// request, and the deployment token it carries, is not sent on.
    #[tokio::test]
    async fn a_redirect_from_the_app_is_recorded_and_not_followed() {
        use std::sync::atomic::Ordering;
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (other_port, other_hits) = counting_endpoint(
            "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
        )
        .await;
        let (app_port, app_hits) = counting_endpoint(format!(
            "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{other_port}/elsewhere\r\n\
             content-length: 0\r\nconnection: close\r\n\r\n"
        ))
        .await;
        let (_project, _environment, cron) = cron_fixture_on_port(&db, app_port).await;
        let service = cron_service(&db);

        let result = service.process_cron(&cron, Utc::now()).await;
        assert!(
            matches!(
                result,
                Err(CronServiceError::ExecutionFailed { status: 302, .. })
            ),
            "{result:?}"
        );
        assert_eq!(app_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            other_hits.load(Ordering::SeqCst),
            0,
            "the redirect target must not be contacted"
        );

        let latest = cron_executions::Entity::find()
            .filter(cron_executions::Column::CronId.eq(cron.id))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("execution recorded");
        assert_eq!(latest.status_code, 302);
    }

    /// A cron stored with a path that would leave the app's address (rows
    /// from before paths were checked) is not run, and no request is made.
    #[tokio::test]
    async fn a_stored_cron_path_that_names_another_host_is_not_run() {
        use std::sync::atomic::Ordering;
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (other_port, other_hits) = counting_endpoint(
            "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
        )
        .await;
        let (app_port, app_hits) = counting_endpoint(
            "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
        )
        .await;
        let (_project, _environment, cron) = cron_fixture_on_port(&db, app_port).await;
        let bad_path = format!("@127.0.0.1:{other_port}/internal");
        let cron = crons::ActiveModel {
            path: Set(bad_path.clone()),
            ..cron.into()
        }
        .update(db.as_ref())
        .await
        .expect("cron path update");
        let service = cron_service(&db);

        let result = service.process_cron(&cron, Utc::now()).await;
        assert!(
            matches!(
                &result,
                Err(CronServiceError::InvalidCronPath { cron_id, .. }) if *cron_id == cron.id
            ),
            "{result:?}"
        );
        assert_eq!(
            app_hits.load(Ordering::SeqCst),
            0,
            "nothing sent to the app"
        );
        assert_eq!(
            other_hits.load(Ordering::SeqCst),
            0,
            "nothing sent elsewhere"
        );

        let latest = cron_executions::Entity::find()
            .filter(cron_executions::Column::CronId.eq(cron.id))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("the refusal is recorded next to the cron");
        assert!(
            !latest.url.contains("/internal"),
            "the recorded URL is the app's address, not the refused path: {}",
            latest.url
        );
    }

    /// A notification provider that never answers must not hold up the
    /// scheduler: the alarm is raised off the scheduler's awaited work.
    #[tokio::test]
    async fn stalled_alarm_delivery_does_not_block_the_scheduler() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, _environment, cron) = failing_cron_fixture(&db).await;
        let queue = Arc::new(RecordingQueue(std::sync::Mutex::new(Vec::new())));
        let service = DatabaseCronConfigService::new(
            db.clone(),
            queue.clone(),
            create_test_deployment_token_service(db.clone()),
            test_encryption_service(),
        )
        .expect("cron service");
        service.set_alarm_service(Arc::new(AlarmService::new(
            db.clone(),
            Arc::new(StalledNotificationService),
            queue.clone(),
        )));

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            service.process_cron(&cron, Utc::now()),
        )
        .await
        .expect("process_cron must not wait for notification delivery");
        assert!(
            matches!(
                result,
                Err(CronServiceError::ExecutionFailed { status: 503, .. })
            ),
            "{result:?}"
        );
        // The alarm row is still recorded even though delivery never finishes.
        assert_eq!(wait_for_cron_alarms(db.as_ref(), project.id).await.len(), 1);
    }

    /// Answer `200` at once, except to `/slow`, which is read and then never
    /// answered, as an endpoint stuck on a long job would. Counts the answered
    /// requests.
    async fn fast_and_hanging_endpoint() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test endpoint");
        let port = listener.local_addr().expect("local addr").port();
        let answered = Arc::new(AtomicUsize::new(0));
        let counter = answered.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let counter = counter.clone();
                tokio::spawn(async move {
                    let mut buffer = [0u8; 2048];
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    if buffer[..read].starts_with(b"GET /slow ") {
                        // Hold the connection open without answering.
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                        return;
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        (port, answered)
    }

    /// Wait (bounded) until `cron_id`'s run has ended and been reaped.
    async fn wait_until_reaped(runs: &mut CronRuns, cron_id: i32) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            runs.reap();
            if !runs.in_flight.contains_key(&cron_id) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "cron {cron_id} did not finish within 10s"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Wait (bounded) until the run holding `cron_id` has claimed its
    /// occurrence: from then on, a sweep counts it as running.
    async fn wait_until_claimed(runs: &CronRuns, cron_id: i32) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !runs
            .in_flight
            .get(&cron_id)
            .is_some_and(|held| held.started.load(std::sync::atomic::Ordering::Acquire))
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "cron {cron_id} did not claim its occurrence within 10s"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// #2450: one cron whose endpoint does not answer must not hold up the
    /// scheduler. The other due cron runs on time every minute, and the slow
    /// one's own next occurrence is skipped (forbid), and recorded as such,
    /// while its first call is still waiting.
    #[tokio::test]
    async fn a_slow_http_cron_does_not_delay_the_other_due_crons() {
        use std::sync::atomic::Ordering;
        let Some(test_db) = database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (port, answered) = fast_and_hanging_endpoint().await;
        let (project, environment, fast) = cron_fixture_on_port(&db, port).await;
        crons::Entity::update_many()
            .col_expr(crons::Column::Schedule, Expr::value("* * * * *"))
            .filter(crons::Column::Id.eq(fast.id))
            .exec(db.as_ref())
            .await
            .expect("every-minute schedule");
        let slow = crons::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            path: Set("/slow".to_string()),
            schedule: Set("* * * * *".to_string()),
            next_run: Set(Some(Utc::now() - chrono::Duration::minutes(1))),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("slow cron insert");

        let service = Arc::new(cron_service(&db));
        let mut runs = CronRuns::new(MAX_CONCURRENT_CRON_RUNS);

        // This minute: both are due. The sweep starts them and returns
        // without waiting for `/slow` to answer.
        tokio::time::timeout(
            Duration::from_secs(5),
            service.run_due_crons(&mut runs, Utc::now()),
        )
        .await
        .expect("the scheduler must not wait for a cron's endpoint to answer");
        wait_until_reaped(&mut runs, fast.id).await;
        let fast_runs = executions_of(db.as_ref(), fast.id).await;
        assert_eq!(fast_runs.len(), 1, "{fast_runs:?}");
        assert_eq!(fast_runs[0].status_code, 200);
        assert!(
            runs.in_flight.contains_key(&slow.id),
            "/slow is still waiting"
        );
        // Until `/slow` has claimed its occurrence, a sweep reads that same
        // occurrence and leaves it to the waiting run: the skip below needs
        // the call to be under way, not merely spawned.
        wait_until_claimed(&runs, slow.id).await;
        let calling = executions_of(db.as_ref(), slow.id).await;
        assert!(
            calling.len() == 1
                && calling[0].state.as_deref() == Some(cron_executions::STATE_RUNNING),
            "the call under way is recorded as running, nothing else: {calling:?}"
        );

        // The next minutes: the fast cron runs again on time; the slow one is
        // still in flight, so its occurrence is skipped and recorded, not
        // started a second time.
        let later = Utc::now() + chrono::Duration::minutes(2);
        tokio::time::timeout(
            Duration::from_secs(5),
            service.run_due_crons(&mut runs, later),
        )
        .await
        .expect("the scheduler must not wait for a cron's endpoint to answer");
        wait_until_reaped(&mut runs, fast.id).await;
        let fast_runs = executions_of(db.as_ref(), fast.id).await;
        assert_eq!(fast_runs.len(), 2, "{fast_runs:?}");
        assert_eq!(answered.load(Ordering::SeqCst), 2);

        let slow_runs: Vec<_> = executions_of(db.as_ref(), slow.id)
            .await
            .into_iter()
            .filter(|row| row.state.as_deref() != Some(cron_executions::STATE_RUNNING))
            .collect();
        assert_eq!(slow_runs.len(), 1, "{slow_runs:?}");
        assert_eq!(
            slow_runs[0].state.as_deref(),
            Some(cron_executions::STATE_SKIPPED)
        );
        assert!(
            slow_runs[0]
                .error_message
                .as_deref()
                .is_some_and(|m| m.starts_with("ConcurrencyForbidden")),
            "{slow_runs:?}"
        );
        let slow_row = crons::Entity::find_by_id(slow.id)
            .one(db.as_ref())
            .await
            .expect("slow cron lookup")
            .expect("slow cron row");
        assert!(
            slow_row.next_run.is_some_and(|next| next > Utc::now()),
            "a skipped occurrence advances the due time: {:?}",
            slow_row.next_run
        );
        assert!(runs.in_flight.contains_key(&slow.id), "only one /slow call");

        // Dropping the runs aborts the call that is still waiting.
        drop(runs);
    }

    #[tokio::test]
    async fn workflow_occurrence_is_claimed_once_across_schedulers() {
        if !temps_test_utils::docker_available().await
            && !temps_test_utils::external_database_configured()
        {
            eprintln!("skipping: Docker and external test database unavailable");
            return;
        }
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.connection_arc();
        let (project, environment) = create_test_project_and_environment(db.as_ref())
            .await
            .unwrap();
        let service = cron_service(&db);
        let fake = Arc::new(super::super::cron_workflows::fake::FakeWorkflowControl::default());
        service.set_workflow_control(fake.clone());
        let config = CronConfig::from_repo(&temps_core::CronJobConfig {
            workflow: Some("digest".into()),
            schedule: "* * * * *".into(),
            concurrency_policy: Some(CronConcurrencyPolicy::Replace),
            ..Default::default()
        })
        .unwrap();
        service
            .configure_crons(project.id, environment.id, vec![config])
            .await
            .unwrap();
        let row = service
            .get_environment_crons(project.id, environment.id)
            .await
            .unwrap()
            .remove(0);
        let now = Utc::now();
        let mut update: crons::ActiveModel = row.into();
        update.next_run = Set(Some(now - chrono::Duration::seconds(1)));
        let row = update.update(db.as_ref()).await.unwrap();
        let (first, second) = tokio::join!(
            service.process_cron(&row, now),
            service.process_cron(&row, now)
        );
        first.unwrap();
        second.unwrap();
        assert_eq!(fake.runs.lock().unwrap().len(), 1);
        assert!(fake.cancelled.lock().unwrap().is_empty());
        let executions = service
            .get_cron_executions(project.id, environment.id, row.id, 1, 20)
            .await
            .unwrap();
        assert_eq!(executions.len(), 1);
        assert_eq!(
            executions[0].state.as_deref(),
            Some(cron_executions::STATE_RUNNING)
        );
    }

    // ---- job crons (ADR-055 §14) ----

    fn job_config(retry_limit: u32, policy: CronConcurrencyPolicy) -> CronConfig {
        CronConfig {
            workflow: None,
            path: "job:nightly-report".to_string(),
            schedule: "0 3 * * *".to_string(),
            job: Some(crate::jobs::configure_crons::JobCronConfig {
                command: vec!["bin/report".to_string(), "--yesterday".to_string()],
                concurrency_policy: policy,
                starting_deadline_seconds: Some(300),
                retry_limit,
                timeout_seconds: Some(1800),
                ttl_seconds_after_finished: None,
            }),
        }
    }

    #[tokio::test]
    async fn configure_crons_stores_job_settings_and_updates_them_in_place() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) = create_test_project_and_environment(db.as_ref())
            .await
            .expect("fixtures");
        let service = cron_service(&db);
        let http = CronConfig {
            workflow: None,
            path: "/api/cron/cleanup".to_string(),
            schedule: "0 0 * * *".to_string(),
            job: None,
        };

        service
            .configure_crons(
                project.id,
                environment.id,
                vec![http.clone(), job_config(1, CronConcurrencyPolicy::Forbid)],
            )
            .await
            .expect("configured");
        let rows = service
            .get_environment_crons(project.id, environment.id)
            .await
            .expect("listed");
        let http_row = rows.iter().find(|c| c.path == "/api/cron/cleanup").unwrap();
        assert_eq!(http_row.mode, crons::MODE_HTTP);
        assert_eq!(http_row.command, None);
        let job_row = rows
            .iter()
            .find(|c| c.path == "job:nightly-report")
            .unwrap();
        assert_eq!(job_row.mode, crons::MODE_JOB);
        assert_eq!(
            job_row.command,
            Some(serde_json::json!(["bin/report", "--yesterday"]))
        );
        assert_eq!(job_row.concurrency_policy, "forbid");
        assert_eq!(job_row.retry_limit, 1);
        assert_eq!(job_row.starting_deadline_seconds, Some(300));
        assert_eq!(job_row.timeout_seconds, Some(1800));

        // Same schedule, new settings: updated without moving the next run,
        // and the HTTP cron is left alone.
        service
            .configure_crons(
                project.id,
                environment.id,
                vec![http, job_config(3, CronConcurrencyPolicy::Replace)],
            )
            .await
            .expect("reconfigured");
        let rows = service
            .get_environment_crons(project.id, environment.id)
            .await
            .expect("listed");
        let updated = rows
            .iter()
            .find(|c| c.path == "job:nightly-report")
            .unwrap();
        assert_eq!(updated.id, job_row.id);
        assert_eq!(updated.retry_limit, 3);
        assert_eq!(updated.concurrency_policy, "replace");
        assert_eq!(updated.next_run, job_row.next_run);
        let http_again = rows.iter().find(|c| c.path == "/api/cron/cleanup").unwrap();
        assert_eq!(http_again.updated_at, http_row.updated_at);
    }

    async fn job_cron_fixture(
        db: &Arc<DatabaseConnection>,
        policy: CronConcurrencyPolicy,
    ) -> crons::Model {
        let (project, environment) = create_test_project_and_environment(db.as_ref())
            .await
            .expect("fixtures");
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("job-cron-deployment".to_string()),
            state: Set("deployed".to_string()),
            image_name: Set(Some("registry.example.test/shop:41".to_string())),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("deployment insert");
        deployment_containers::ActiveModel {
            deployment_id: Set(deployment.id),
            container_id: Set("job-cron-container-id".to_string()),
            container_name: Set("job-cron-container".to_string()),
            container_port: Set(Some(3000)),
            deployed_at: Set(Utc::now()),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("container insert");
        environments::Entity::update_many()
            .col_expr(
                environments::Column::CurrentDeploymentId,
                Expr::value(deployment.id),
            )
            .filter(environments::Column::Id.eq(environment.id))
            .exec(db.as_ref())
            .await
            .expect("current deployment set");

        let service = cron_service(db);
        service
            .configure_crons(project.id, environment.id, vec![job_config(0, policy)])
            .await
            .expect("configured");
        service
            .get_environment_crons(project.id, environment.id)
            .await
            .expect("listed")
            .into_iter()
            .next()
            .expect("the job cron")
    }

    struct AcceptingAudit;

    #[async_trait]
    impl temps_core::AuditLogger for AcceptingAudit {
        async fn create_audit_log(
            &self,
            _operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }

    /// A plane with no node: runs are stored and admitted, never started,
    /// which is all the dispatcher's decisions need.
    fn nodeless_plane(db: &Arc<DatabaseConnection>) -> Arc<WorkloadPlane> {
        Arc::new(WorkloadPlane::new(
            db.clone(),
            temps_workload_plane::NodeDriver(None),
            Arc::new(temps_workload_plane::NoEnvSource),
            Arc::new(AcceptingAudit),
            temps_workload_plane::PlaneConfig::new("adr055-p2-cron-test"),
        ))
    }

    async fn executions_of(db: &DatabaseConnection, cron_id: i32) -> Vec<cron_executions::Model> {
        cron_executions::Entity::find()
            .filter(cron_executions::Column::CronId.eq(cron_id))
            .order_by_asc(cron_executions::Column::Id)
            .all(db)
            .await
            .expect("executions")
    }

    #[tokio::test]
    async fn a_due_job_cron_with_no_plane_is_recorded_failed_with_the_reason() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
        let service = cron_service(&db);
        let due_at = Utc::now() - chrono::Duration::seconds(5);
        service
            .dispatch_job(&cron, due_at, Utc::now())
            .await
            .expect("recorded");
        let executions = executions_of(db.as_ref(), cron.id).await;
        assert_eq!(executions.len(), 1);
        assert_eq!(
            executions[0].state.as_deref(),
            Some(cron_executions::STATE_FAILED)
        );
        assert!(executions[0]
            .error_message
            .as_deref()
            .is_some_and(|m| m.starts_with("PlaneUnavailable")));
    }

    #[tokio::test]
    async fn job_cron_runs_follow_forbid_the_starting_deadline_and_the_finalizer() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
        let service = cron_service(&db);
        let plane = nodeless_plane(&db);
        service.set_workload_plane(plane.clone());

        // 1. The first occurrence becomes a run of the deployment image.
        let first_due = Utc::now() - chrono::Duration::seconds(5);
        service
            .dispatch_job(&cron, first_due, Utc::now())
            .await
            .expect("dispatched");
        let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
        let active = plane.list_active(&owner).await.expect("active runs");
        assert_eq!(active.len(), 1);
        let run = &active[0];
        assert_eq!(run.name, run_name(cron.id, first_due));
        assert_eq!(
            run.spec.artifact,
            temps_workload::Artifact::oci("registry.example.test/shop:41")
        );
        assert_eq!(
            run.spec.env.imports,
            vec![deployment_container_import(
                cron.project_id,
                cron.environment_id,
                "job-cron-container-id"
            )]
        );
        assert_eq!(run.finalizers, vec![RECORD_RUN_FINALIZER.to_string()]);
        assert_eq!(
            run.spec.placement.pinned_nodes(),
            Some(&[temps_workload_plane::scheduler::CONTROL_PLANE_NODE_ID][..]),
            "the source container runs on the control plane, so the run does too"
        );
        let executions = executions_of(db.as_ref(), cron.id).await;
        assert_eq!(executions.len(), 1);
        assert_eq!(executions[0].workload_id, Some(run.id));
        assert_eq!(
            executions[0].state.as_deref(),
            Some(cron_executions::STATE_RUNNING)
        );

        // 2. The next occurrence, while the first is active: forbid skips it.
        let second_due = first_due + chrono::Duration::minutes(1);
        service
            .dispatch_job(&cron, second_due, second_due)
            .await
            .expect("skipped");
        assert_eq!(plane.list_active(&owner).await.expect("active").len(), 1);
        let executions = executions_of(db.as_ref(), cron.id).await;
        assert_eq!(executions.len(), 2);
        assert_eq!(
            executions[1].state.as_deref(),
            Some(cron_executions::STATE_SKIPPED)
        );
        assert!(executions[1]
            .error_message
            .as_deref()
            .is_some_and(|m| m.starts_with("ConcurrencyForbidden")));

        // 3. Ten minutes late with a 300s starting deadline: skipped.
        let third_due = second_due + chrono::Duration::minutes(1);
        service
            .dispatch_job(&cron, third_due, third_due + chrono::Duration::minutes(10))
            .await
            .expect("skipped");
        let executions = executions_of(db.as_ref(), cron.id).await;
        assert!(executions[2]
            .error_message
            .as_deref()
            .is_some_and(|m| m.starts_with("MissedStartingDeadline")));

        // 4. The run finishes: its finalizer completes the same row.
        let mut finished = plane.get(run.id).await.expect("the run");
        finished.status.phase = temps_workload::WorkloadPhase::Succeeded;
        finished.status.exit_code = Some(0);
        finished.attempt = 1;
        finished.finished_at = Some(Utc::now());
        finished.output_tail = Some("report written\n".to_string());
        temps_workload_plane::Finalizer::finalize(
            &crate::services::cron_jobs::CronRunFinalizer::new(db.clone()),
            &finished,
        )
        .await
        .expect("finalized");
        let executions = executions_of(db.as_ref(), cron.id).await;
        assert_eq!(
            executions.len(),
            3,
            "the run's row is completed, not duplicated"
        );
        assert_eq!(
            executions[0].state.as_deref(),
            Some(cron_executions::STATE_SUCCEEDED)
        );
        assert_eq!(executions[0].status_code, 200);
        assert_eq!(executions[0].exit_code, Some(0));
        assert_eq!(
            executions[0].output_tail.as_deref(),
            Some("report written\n")
        );
    }

    /// The variables of a run beside a worker's container are recomputed
    /// with the worker's `*.temps.local` rewrites, and those beside a
    /// control-plane container carry control-plane Docker hostnames: either
    /// way they are only right on the source's node, so the run is pinned
    /// there instead of being placed wherever the scheduler likes.
    #[tokio::test]
    async fn a_run_beside_a_worker_container_is_pinned_to_that_worker() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Allow).await;
        let worker = temps_entities::nodes::ActiveModel {
            name: Set("cron-source-worker".to_string()),
            token_hash: Set("unused".to_string()),
            token_encrypted: Set(None),
            address: Set("https://127.0.0.1:39998".to_string()),
            private_address: Set("127.0.0.1".to_string()),
            role: Set("worker".to_string()),
            status: Set("active".to_string()),
            labels: Set(serde_json::json!({})),
            capacity: Set(serde_json::json!({})),
            dns_resolver_consecutive_failures: Set(0),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("worker insert");
        deployment_containers::Entity::update_many()
            .col_expr(
                deployment_containers::Column::NodeId,
                Expr::value(Some(worker.id)),
            )
            .filter(deployment_containers::Column::ContainerId.eq("job-cron-container-id"))
            .exec(db.as_ref())
            .await
            .expect("source container moved to the worker");

        let service = cron_service(&db);
        let plane = nodeless_plane(&db);
        service.set_workload_plane(plane.clone());
        service
            .dispatch_job(&cron, Utc::now() - chrono::Duration::seconds(5), Utc::now())
            .await
            .expect("dispatched");
        let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
        let active = plane.list_active(&owner).await.expect("active runs");
        assert_eq!(active.len(), 1);
        assert_eq!(
            active[0].spec.placement.pinned_nodes(),
            Some(&[worker.id][..]),
            "the run lands on the worker its variables are resolved for"
        );
    }

    #[tokio::test]
    async fn replace_deletes_the_active_run_and_starts_the_new_one() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Replace).await;
        let service = cron_service(&db);
        let plane = nodeless_plane(&db);
        service.set_workload_plane(plane.clone());
        let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));

        let first_due = Utc::now() - chrono::Duration::seconds(5);
        service
            .dispatch_job(&cron, first_due, Utc::now())
            .await
            .expect("dispatched");
        let first = plane.list_active(&owner).await.expect("active")[0].id;

        let second_due = first_due + chrono::Duration::minutes(1);
        service
            .dispatch_job(&cron, second_due, second_due)
            .await
            .expect("replaced");
        let active = plane.list_active(&owner).await.expect("active");
        assert_eq!(active.len(), 1);
        assert_ne!(active[0].id, first);
        assert_eq!(active[0].name, run_name(cron.id, second_due));
        let replaced = plane.get(first).await.expect("the replaced run");
        assert!(replaced.deleted_at.is_some());
        assert_eq!(
            replaced
                .status
                .condition(temps_workload::ConditionKind::Completed)
                .map(|c| c.reason.as_str()),
            Some("Replaced")
        );
    }
}
