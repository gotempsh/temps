// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! From the claim of a `job` cron's occurrence to its run, or to the record
//! of why there is none (ADR-055 §14).
//!
//! One rule holds whatever fails on the way: **a claimed occurrence either
//! runs or leaves a record saying why it did not.**
//!
//! - The claim moves the cron's `next_run` past the occurrence and, in the
//!   same transaction, inserts the occurrence's row in `cron_executions`:
//!   `running`, with no workload yet and the time it was due in `headers`
//!   ([`pending_run_headers`]). From then on the occurrence is in the
//!   database, not only in this server's memory.
//! - Whatever is decided about it is written to that row, once: the
//!   workload it runs as, or `skipped` / `failed` with why. A failure that
//!   cannot be written because the database does not answer is kept and
//!   written by a later sweep ([`super::pending_completions`]).
//! - Whether the run starts depends on the cron's other runs, and several
//!   servers sharing the database can each hold an occurrence of it. That
//!   decision and what follows from it are one server's at a time per cron
//!   ([`DatabaseCronConfigService::lock_job_decision`]), and all of it is
//!   read and written on the transaction that holds the turn: a turn needs
//!   one connection, never a second one while it keeps the first.
//! - The check on the run's image, which can take minutes, comes before and
//!   outside the turn, with no connection held.
//! - A server that stops in between leaves the row as it was claimed. A
//!   later sweep, on any server, finds it once it is older than a live
//!   server ever leaves one ([`JOB_CLAIM_STALE_AFTER`]) and takes it over:
//!   the run is checked and started if it still can be, and recorded as
//!   failed with the reason if not
//!   ([`DatabaseCronConfigService::settle_interrupted_job_runs`]).
//!
//! A row is written only by the server that holds it ([`JobClaim`]), so an
//! occurrence taken over from a server that was merely slow is not started
//! by both.

use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use cron::Schedule;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseBackend,
    DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set, Statement,
    TransactionTrait,
};
use temps_core::CronConcurrencyPolicy;
use temps_entities::{
    cron_executions, crons, deployment_containers, deployments, environments, projects,
};
use temps_workload_plane::{ApplyRequest, Owner, PlaneError, WorkloadPlane, WorkloadView};
use tokio::time::{self, Duration};
use tracing::{debug, error, info, warn};

use super::pending_completions::PendingCompletion;
use super::{
    answer_write_retry, check_job_image, is_lock_timeout, is_transient_db_error, CronRuns,
    CronServiceError, DatabaseCronConfigService, HTTP_CALL_STALE_AFTER, JOB_DECISION_LOCK,
    JOB_IMAGE_CHECK_TIMEOUT,
};
use crate::services::cron_jobs::{
    deployment_container_import, is_due_after, job_dispatch_decision, job_spec, pending_run_due_at,
    pending_run_headers, run_name, JobDispatch, CRON_OWNER_KIND, PENDING_RUN_HEADERS_LIKE,
    RECORD_RUN_FINALIZER,
};
use crate::services::image_check::{ImageCheck, ImageCheckError, ImageUse};

/// How long a claimed occurrence may stay undecided before another sweep
/// takes it for interrupted. A live server decides well within it: the
/// check on the image is given up after [`JOB_IMAGE_CHECK_TIMEOUT`], and
/// the wait for the cron's turn after
/// [`super::JOB_DECISION_LOCK_TIMEOUT`]. The same margin as an `http`
/// call's.
pub(super) const JOB_CLAIM_STALE_AFTER: Duration = HTTP_CALL_STALE_AFTER;

/// Most interrupted occurrences one sweep takes over. The rest wait for the
/// next sweep, a minute later.
const INTERRUPTED_RUNS_PER_SWEEP: u64 = 100;

/// `at` as the database stores it, to the microsecond: what a row is
/// compared with must be what was written to it.
fn to_the_microsecond(at: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(at.timestamp_micros()).unwrap_or(at)
}

/// This server's hold on a claimed occurrence: its row in
/// `cron_executions`, and the `executed_at` this server wrote there.
///
/// The row is this server's to write only while it is undecided and still
/// carries that time. A server that takes an interrupted occurrence over
/// writes its own time, after which the first one's writes change nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct JobClaim {
    pub(super) execution_id: i32,
    pub(super) held_since: DateTime<Utc>,
    /// When this server began to take the hold, on its own clock: what
    /// has passed since is time the run did not start in, the write of
    /// the hold included.
    taken: time::Instant,
}

impl JobClaim {
    /// Record, in the transaction of the claim, that the occurrence of
    /// `cron` due at `due_at` is claimed at `at` and not decided yet.
    pub(super) async fn insert<C: ConnectionTrait>(
        db: &C,
        cron: &crons::Model,
        due_at: DateTime<Utc>,
        at: DateTime<Utc>,
    ) -> Result<Self, sea_orm::DbErr> {
        let taken = time::Instant::now();
        let row = cron_executions::ActiveModel {
            cron_id: Set(cron.id),
            executed_at: Set(to_the_microsecond(at)),
            url: Set(cron.path.clone()),
            status_code: Set(0),
            headers: Set(pending_run_headers(due_at)),
            response_time_ms: Set(0),
            state: Set(Some(cron_executions::STATE_RUNNING.to_string())),
            ..Default::default()
        }
        .insert(db)
        .await?;
        Ok(Self {
            execution_id: row.id,
            held_since: row.executed_at,
            taken,
        })
    }

    /// The hold the row of execution `execution_id` says it is under.
    pub(super) fn of_row(execution_id: i32, held_since: DateTime<Utc>) -> Self {
        Self {
            execution_id,
            held_since,
            taken: time::Instant::now(),
        }
    }

    /// The row, while it is this server's to write.
    fn held(&self) -> Condition {
        Condition::all()
            .add(cron_executions::Column::Id.eq(self.execution_id))
            .add(cron_executions::Column::ExecutedAt.eq(self.held_since))
            .add(undecided())
    }

    /// Hold the row from `at` on, if it is still held as `self` says: by
    /// the server that stopped, when an interrupted occurrence is taken
    /// over, or by this one, when an occurrence waited before its dispatch
    /// (the wait is not time a live server spent deciding). `None`: the row
    /// is another server's by now, or decided.
    async fn renewed<C: ConnectionTrait>(
        &self,
        db: &C,
        at: DateTime<Utc>,
    ) -> Result<Option<Self>, sea_orm::DbErr> {
        let renewed = Self::of_row(
            self.execution_id,
            // Later than the time it replaces, whatever the clocks say.
            to_the_microsecond(at).max(self.held_since + chrono::Duration::microseconds(1)),
        );
        let taken = cron_executions::ActiveModel {
            executed_at: Set(renewed.held_since),
            ..Default::default()
        };
        Ok(self.write(db, taken).await?.then_some(renewed))
    }

    /// Write `changes` to the row if it is still this server's. `false`:
    /// it is not, and nothing was written.
    pub(super) async fn write<C: ConnectionTrait>(
        &self,
        db: &C,
        changes: cron_executions::ActiveModel,
    ) -> Result<bool, sea_orm::DbErr> {
        let written = cron_executions::Entity::update_many()
            .set(changes)
            .filter(self.held())
            .exec(db)
            .await?;
        Ok(written.rows_affected > 0)
    }
}

/// Rows of occurrences that are claimed and not decided.
fn undecided() -> Condition {
    Condition::all()
        .add(cron_executions::Column::State.eq(cron_executions::STATE_RUNNING))
        .add(cron_executions::Column::WorkloadId.is_null())
        .add(cron_executions::Column::WorkflowRunId.is_null())
        .add(cron_executions::Column::Headers.like(PENDING_RUN_HEADERS_LIKE))
}

/// Why a claimed occurrence does not become a run: what its row says.
#[derive(Debug)]
struct NotRun {
    /// `skipped` or `failed`.
    state: &'static str,
    reason: &'static str,
    message: String,
}

impl NotRun {
    fn skipped(reason: &'static str, message: String) -> Self {
        Self {
            state: cron_executions::STATE_SKIPPED,
            reason,
            message,
        }
    }

    fn failed(reason: &'static str, message: String) -> Self {
        Self {
            state: cron_executions::STATE_FAILED,
            reason,
            message,
        }
    }

    /// The row of an occurrence that ends here. `executed_at` stays when
    /// the occurrence was claimed; what decided that it would not run (the
    /// check on its image, above all) can end minutes later.
    fn closing(&self, claim: JobClaim) -> cron_executions::ActiveModel {
        let status_code = if self.state == cron_executions::STATE_SKIPPED {
            0
        } else {
            500
        };
        cron_executions::ActiveModel {
            state: Set(Some(self.state.to_string())),
            status_code: Set(status_code),
            headers: Set("{}".to_string()),
            error_message: Set(Some(format!("{}: {}", self.reason, self.message))),
            finished_at: Set(Some(claim.held_since.max(Utc::now()))),
            ..Default::default()
        }
    }

    fn log(&self, cron: &crons::Model, due_at: DateTime<Utc>) {
        if self.state == cron_executions::STATE_SKIPPED {
            info!(
                cron_id = cron.id,
                project_id = cron.project_id,
                due_at = %due_at.to_rfc3339(),
                reason = self.reason,
                "job cron run skipped: {}",
                self.message
            );
        } else {
            warn!(
                cron_id = cron.id,
                project_id = cron.project_id,
                due_at = %due_at.to_rfc3339(),
                reason = self.reason,
                "job cron run not started: {}",
                self.message
            );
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

    /// The image, a running container (whose variables the run gets) and
    /// the project slug of `cron`'s environment's current deployment, read
    /// on `db`.
    async fn of<C: ConnectionTrait>(db: &C, cron: &crons::Model) -> Result<Self, CronServiceError> {
        let no_deployment = || CronServiceError::NoActiveDeployment {
            env_id: cron.environment_id,
        };
        let environment = environments::Entity::find_by_id(cron.environment_id)
            .filter(environments::Column::ProjectId.eq(cron.project_id))
            .one(db)
            .await?
            .ok_or_else(no_deployment)?;
        let deployment_id = environment
            .current_deployment_id
            .ok_or_else(no_deployment)?;
        let deployment = deployments::Entity::find_by_id(deployment_id)
            .one(db)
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
            .one(db)
            .await?
            .ok_or_else(no_deployment)?;
        let project = projects::Entity::find_by_id(cron.project_id)
            .one(db)
            .await?
            .ok_or_else(no_deployment)?;
        Ok(Self {
            image,
            deployment_id,
            container_id: container.container_id,
            container_node_id: container.node_id,
            read_only_root: project.read_only_root(),
            project_slug: project.slug,
        })
    }
}

/// One claimed occurrence on its way to a run.
struct ClaimedRun<'a> {
    /// The cron as it was claimed.
    cron: &'a crons::Model,
    due_at: DateTime<Utc>,
    /// When the occurrence was claimed (or taken over). What has passed
    /// since on this server's clock ([`JobClaim`]) counts towards the
    /// starting deadline, whether it went to the check on the image, to
    /// the wait for the cron's turn or to the database.
    now: DateTime<Utc>,
    claim: JobClaim,
}

impl ClaimedRun<'_> {
    /// The time the run would start at.
    fn clock(&self) -> DateTime<Utc> {
        self.now + chrono::Duration::from_std(self.claim.taken.elapsed()).unwrap_or_default()
    }

    /// The error of a database step of this run.
    fn step(&self, operation: &'static str) -> impl Fn(sea_orm::DbErr) -> CronServiceError {
        let (cron_id, due_at) = (self.cron.id, self.due_at);
        move |source| CronServiceError::JobRunDatabase {
            cron_id,
            due_at,
            operation,
            source,
        }
    }

    /// The error of a step in the plane's tables.
    fn plane(&self, operation: &'static str) -> impl Fn(PlaneError) -> CronServiceError {
        let cron_id = self.cron.id;
        move |e| CronServiceError::WorkloadPlane {
            cron_id,
            operation,
            message: e.to_string(),
        }
    }

    /// [`JobTarget::of`], or why the run cannot start. Only a failure of
    /// the database is an error.
    async fn target<C: ConnectionTrait>(
        &self,
        db: &C,
        cron: &crons::Model,
    ) -> Result<Result<JobTarget, NotRun>, CronServiceError> {
        match JobTarget::of(db, cron).await {
            Ok(target) => Ok(Ok(target)),
            Err(CronServiceError::DatabaseError(unread)) => {
                Err(self.step("reading the deployment to run from")(unread))
            }
            Err(e) => Ok(Err(NotRun::failed("NoDeployment", e.to_string()))),
        }
    }

    /// `current`, the cron as it is now, if this occurrence is still one of
    /// its runs; why it is not otherwise.
    ///
    /// A redeploy that keeps a cron's name updates its row in place
    /// ([`super::CronConfigService::configure_crons`]): with a new schedule
    /// the row also moves to that schedule's next occurrence, and an
    /// occurrence claimed before, which the new schedule does not have, is
    /// no longer a run of this cron. What runs is the cron as it is now, so
    /// its new command waits for its own time.
    fn still_a_run_of(&self, current: Option<crons::Model>) -> Result<crons::Model, NotRun> {
        let due_at = self.due_at.to_rfc3339();
        let Some(current) = current.filter(|cron| cron.deleted_at.is_none()) else {
            return Err(NotRun::skipped(
                "CronRemoved",
                format!(
                    "the run due at {due_at} was skipped: the cron was removed before it started"
                ),
            ));
        };
        if current.mode != crons::MODE_JOB {
            return Err(NotRun::skipped(
                "CronChanged",
                format!(
                    "the run due at {due_at} was skipped: before it started the cron became \
                     a `{}` cron, which runs no job",
                    current.mode
                ),
            ));
        }
        if !DatabaseCronConfigService::occurrence_is_still_scheduled(
            &self.cron.schedule,
            &current.schedule,
            self.due_at,
        ) {
            let resumes = match current.next_run {
                Some(next_run) => format!("its next run is due at {}", next_run.to_rfc3339()),
                None => "it has no next run yet".to_string(),
            };
            return Err(NotRun::skipped(
                "Rescheduled",
                format!(
                    "the run due at {due_at} was skipped: before it started (while its image \
                     was checked, or while it waited for its turn) the cron's schedule changed \
                     from '{}' to '{}', which has no occurrence at that time; {resumes}",
                    self.cron.schedule, current.schedule
                ),
            ));
        }
        Ok(current)
    }

    /// What the run does, given the cron's runs that are `active`.
    fn decision(&self, cron: &crons::Model, active: &[WorkloadView]) -> JobDispatch {
        let policy = CronConcurrencyPolicy::from_stored(&cron.concurrency_policy);
        // Another server may have started a later run before this one had
        // its turn. `replace` stops earlier runs, never a later one.
        let later = active
            .iter()
            .find(|run| is_due_after(&run.name, self.due_at));
        if let (CronConcurrencyPolicy::Replace, Some(later)) = (policy, later) {
            return JobDispatch::Skip {
                reason: "Superseded",
                message: format!(
                    "the run due at {} was skipped: a later run of the cron started before it \
                     could (workload {})",
                    self.due_at.to_rfc3339(),
                    later.id
                ),
            };
        }
        let active: Vec<i64> = active.iter().map(|run| run.id).collect();
        // The clock is read last, so that the wait for the database counts.
        job_dispatch_decision(
            policy,
            cron.starting_deadline_seconds,
            self.due_at,
            self.clock(),
            &active,
        )
    }
}

/// What the check on a run's image let through.
struct CheckedRun {
    target: JobTarget,
    /// What the run starts from: the image ID the check answered with, or
    /// the deployment's image.
    image: String,
}

/// How a turn ended.
enum Turn {
    /// The occurrence's row is written: the run is stored, or the row says
    /// why there is none.
    Settled,
    /// Another server holds the occurrence now. Nothing was written.
    Elsewhere,
    /// The deployment the image was checked for is no longer the current
    /// one. Nothing was written: the current one's image is checked first.
    CheckAgain,
}

/// What a turn did, to act on once its transaction has ended.
struct Decided {
    turn: Turn,
    /// It wrote to the plane's tables: the reconciler is told once that is
    /// committed.
    plane_changed: bool,
    /// The refusal of the run at admission, to audit-log.
    refusal: Option<PlaneError>,
}

impl Decided {
    fn nothing(turn: Turn) -> Self {
        Self {
            turn,
            plane_changed: false,
            refusal: None,
        }
    }
}

/// Whether deciding again can succeed where `error` failed.
fn is_transient_failure(error: &CronServiceError) -> bool {
    match error {
        CronServiceError::DatabaseError(source)
        | CronServiceError::JobRunDatabase { source, .. } => is_transient_db_error(source),
        _ => false,
    }
}

/// What the row of an occurrence that could not be decided says.
fn not_started(error: &CronServiceError, due_at: DateTime<Utc>) -> NotRun {
    match error {
        CronServiceError::JobDecisionLockTimeout { .. } => {
            NotRun::failed("NotDecided", error.to_string())
        }
        _ => NotRun::failed(
            "NotStarted",
            format!(
                "the run due at {} was not started: {error}",
                due_at.to_rfc3339()
            ),
        ),
    }
}

/// What becomes of an occurrence whose server stopped before deciding it.
#[derive(Debug)]
enum Settlement {
    /// It is still a run of `cron` and may still start: decide it again.
    DecideAgain {
        cron: Box<crons::Model>,
        due_at: DateTime<Utc>,
    },
    /// It can no longer start: its row says why.
    Record(NotRun),
}

/// Decide what becomes of the interrupted occurrence whose row holds
/// `headers`, of the cron that is now `cron`, at `now`.
fn settlement(headers: &str, cron: crons::Model, now: DateTime<Utc>) -> Settlement {
    let interrupted = |due: &str, why: String| {
        Settlement::Record(NotRun::failed(
            "Interrupted",
            format!(
                "the Temps server that claimed the run due at {due} stopped (a restart, say) \
                 before starting it, and {why}"
            ),
        ))
    };
    let Some(due_at) = pending_run_due_at(headers) else {
        return interrupted(
            "an unknown time",
            "when it was due can no longer be read from its record".to_string(),
        );
    };
    let due = due_at.to_rfc3339();
    if cron.deleted_at.is_some() {
        return interrupted(&due, "the cron has been removed since".to_string());
    }
    if cron.mode != crons::MODE_JOB {
        return interrupted(
            &due,
            format!(
                "the cron has become a `{}` cron since, which runs no job",
                cron.mode
            ),
        );
    }
    let scheduled = Schedule::from_str(&DatabaseCronConfigService::normalize_schedule(
        &cron.schedule,
    ))
    .is_ok_and(|schedule| schedule.includes(due_at));
    if !scheduled {
        return interrupted(
            &due,
            format!(
                "the cron's schedule is now '{}', which has no occurrence at that time",
                cron.schedule
            ),
        );
    }
    if let Some(deadline) = cron.starting_deadline_seconds {
        let late = now.signed_duration_since(due_at);
        if late > chrono::Duration::seconds(i64::from(deadline.max(0))) {
            return interrupted(
                &due,
                format!(
                    "by the time that was found it could no longer start within its starting \
                     deadline of {deadline}s (it was {}s late)",
                    late.num_seconds()
                ),
            );
        }
    }
    Settlement::DecideAgain {
        cron: Box::new(cron),
        due_at,
    }
}

impl DatabaseCronConfigService {
    /// Dispatch the occurrence of `job` cron `cron` due at `due_at`, which
    /// `claim` holds, to the workload plane, with Kubernetes CronJob
    /// semantics (ADR-055 §14).
    ///
    /// Every outcome is in the occurrence's row: a started run as `running`
    /// with its workload (whose finalizer completes the row), a skipped one
    /// as `skipped`, and one that could not start as `failed`, with why. An
    /// error is returned only for a failure of the database or of the wait
    /// for the cron's turn, and that too is in the row.
    pub(super) async fn dispatch_claimed_job(
        &self,
        cron: &crons::Model,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
        claim: JobClaim,
    ) -> Result<(), CronServiceError> {
        let run = ClaimedRun {
            cron,
            due_at,
            now,
            claim,
        };
        let (not_run, decided) = match self.run_claimed_job(&run).await {
            Ok(None) => return Ok(()),
            Ok(Some(not_run)) => (not_run, Ok(())),
            // The occurrence is claimed: without a record it would be a
            // run that never ends in the cron's history.
            Err(failed) => {
                error!(
                    cron_id = cron.id,
                    project_id = cron.project_id,
                    due_at = %due_at.to_rfc3339(),
                    "job cron run not started: {failed}"
                );
                (not_started(&failed, due_at), Err(failed))
            }
        };
        // Written once, here: a record that cannot be written is kept as
        // it is, with the reason the run did not start.
        let recorded = self.close_claim(&run, &not_run).await;
        decided.and(recorded)
    }

    /// [`Self::dispatch_claimed_job`] for an occurrence that waited since
    /// `claim` was taken: behind the occurrence it was claimed with, or for
    /// a slot. That wait is not time spent deciding, and a hold that looked
    /// its age would be taken for a stopped server's while this one is
    /// still checking the run's image: the hold is taken afresh first.
    /// Nothing is dispatched if the occurrence is another server's by then.
    pub(super) async fn dispatch_waiting_job(
        &self,
        cron: &crons::Model,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
        claim: JobClaim,
    ) -> Result<(), CronServiceError> {
        let now = now.max(Utc::now());
        let claim = match claim.renewed(self.db.as_ref(), now).await {
            Ok(Some(claim)) => claim,
            Ok(None) => {
                info!(
                    cron_id = cron.id,
                    due_at = %due_at.to_rfc3339(),
                    execution_id = claim.execution_id,
                    "job cron run left to the Temps server that took it over while it waited \
                     to be dispatched here"
                );
                return Ok(());
            }
            Err(e) => {
                warn!(
                    cron_id = cron.id,
                    execution_id = claim.execution_id,
                    "Could not renew the hold on a job cron run that waited to be dispatched; \
                     deciding about it on the hold it has: {e}"
                );
                claim
            }
        };
        self.dispatch_claimed_job(cron, due_at, now, claim).await
    }

    /// [`Self::dispatch_claimed_job`] for an occurrence claimed here, at
    /// `now`, rather than by [`Self::claim_occurrence`].
    #[cfg(test)]
    pub(super) async fn dispatch_job(
        &self,
        cron: &crons::Model,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), CronServiceError> {
        let claim = JobClaim::insert(self.db.as_ref(), cron, due_at, now).await?;
        self.dispatch_claimed_job(cron, due_at, now, claim).await
    }

    /// Check, decide and store `run`. `None`: its row is written, in the
    /// cron's turn. Otherwise why it does not start, which the caller
    /// writes.
    async fn run_claimed_job(
        &self,
        run: &ClaimedRun<'_>,
    ) -> Result<Option<NotRun>, CronServiceError> {
        let cron = run.cron;
        let Some(plane) = self.plane.get() else {
            return Ok(Some(NotRun::failed(
                "PlaneUnavailable",
                "no workload plane is running on this server, so job crons cannot run (HTTP \
                 crons are unaffected); check the server log for why it did not start"
                    .to_string(),
            )));
        };
        let check = self.image_check.get();
        if check.is_some() {
            // A run that would not start anyway is not checked. Nothing is
            // stopped or created on this answer: once the image is checked
            // the question is asked again, in the cron's turn.
            let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
            let active = plane
                .list_active(&owner)
                .await
                .map_err(run.plane("listing active runs"))?;
            if let JobDispatch::Skip { reason, message } = run.decision(cron, &active) {
                return Ok(Some(NotRun::skipped(reason, message)));
            }
        }
        // One limit for every check of this run, however many deployments
        // replace each other meanwhile.
        let deadline = tokio::time::Instant::now() + JOB_IMAGE_CHECK_TIMEOUT;
        loop {
            let checked = match check {
                Some(check) => match self.checked_run(check.as_ref(), run, deadline).await? {
                    Ok(checked) => Some(checked),
                    Err(not_run) => return Ok(Some(not_run)),
                },
                None => None,
            };
            // A turn that fails wrote nothing, so one that failed for a
            // reason that clears by itself is taken again.
            let turn = answer_write_retry()
                .retry_if(
                    || self.take_turn(plane, run, checked.as_ref()),
                    is_transient_failure,
                )
                .await?;
            match turn {
                Turn::Settled => return Ok(None),
                Turn::Elsewhere => {
                    info!(
                        cron_id = cron.id,
                        due_at = %run.due_at.to_rfc3339(),
                        execution_id = run.claim.execution_id,
                        "job cron run left to the Temps server that took it over: this one \
                         took longer than {}s to decide about it",
                        JOB_CLAIM_STALE_AFTER.as_secs()
                    );
                    return Ok(None);
                }
                Turn::CheckAgain => info!(
                    cron_id = cron.id,
                    due_at = %run.due_at.to_rfc3339(),
                    "a deployment replaced the one whose image was checked for a job cron \
                     run; checking its image"
                ),
            }
        }
    }

    /// What `run` starts from once `check` let its image through, or why it
    /// does not start. Nothing has been stopped or created yet, and no
    /// connection is held while the check is asked.
    ///
    /// The run is a new container, made from a tag that may have moved
    /// since the deployment: what the check lets through is run by its
    /// image ID. An answer is about one image in one deployment. Whether
    /// that deployment is still the current one, and the cron still has
    /// this occurrence, is read in the cron's turn ([`Self::take_turn`]),
    /// where it can no longer change before the run is stored.
    async fn checked_run(
        &self,
        check: &dyn ImageCheck,
        run: &ClaimedRun<'_>,
        deadline: tokio::time::Instant,
    ) -> Result<Result<CheckedRun, NotRun>, CronServiceError> {
        let target = match run.target(self.db.as_ref(), run.cron).await? {
            Ok(target) => target,
            Err(not_run) => return Ok(Err(not_run)),
        };
        if tokio::time::Instant::now() >= deadline {
            let too_slow = ImageCheckError::TooSlow {
                image: target.image.clone(),
                minutes: JOB_IMAGE_CHECK_TIMEOUT.as_secs() / 60,
            };
            return Ok(Err(NotRun::failed("ImageRefused", too_slow.to_string())));
        }
        let image_use = target.image_use(run.cron);
        match check_job_image(check, &target.image, image_use, deadline).await {
            Ok(image_id) => Ok(Ok(CheckedRun {
                image: image_id.unwrap_or_else(|| target.image.clone()),
                target,
            })),
            Err(refused) => Ok(Err(NotRun::failed("ImageRefused", refused.to_string()))),
        }
    }

    /// Take the turn of cron `cron_id` to decide about its run due at
    /// `due_at`: until the returned transaction ends, no other scheduler,
    /// on this or any other server sharing the database, decides about a
    /// run of that cron. Crons do not wait for each other.
    ///
    /// The turn is a transaction-scoped advisory lock, so it ends with the
    /// transaction however that ends, the server stopping included. The
    /// wait for it is bounded by [`super::JOB_DECISION_LOCK_TIMEOUT`] and
    /// fails with [`CronServiceError::JobDecisionLockTimeout`]. The limit
    /// stays on the transaction, so a wait for a row another transaction
    /// has locked is bounded by it too.
    ///
    /// Whoever has the turn reads and writes on that transaction and on
    /// nothing else: with a second connection, turns that each keep one
    /// while waiting for another would starve a small pool, and a pool of
    /// one could never decide at all.
    pub(super) async fn lock_job_decision(
        &self,
        cron_id: i32,
        due_at: DateTime<Utc>,
    ) -> Result<DatabaseTransaction, CronServiceError> {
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

    /// Decide about `run` in its cron's turn and act on it, then tell the
    /// plane. Everything the turn writes commits together; a turn that
    /// fails leaves nothing behind.
    async fn take_turn(
        &self,
        plane: &WorkloadPlane,
        run: &ClaimedRun<'_>,
        checked: Option<&CheckedRun>,
    ) -> Result<Turn, CronServiceError> {
        let turn = self.lock_job_decision(run.cron.id, run.due_at).await?;
        let decided = match self.decide_in_turn(&turn, plane, run, checked).await {
            Ok(decided) => decided,
            Err(failed) => {
                // Ended here: dropping a transaction only queues its
                // rollback, and the turn would be kept until that is sent.
                if let Err(rollback) = turn.rollback().await {
                    debug!(
                        cron_id = run.cron.id,
                        %rollback,
                        "the turn of a job cron was not given back cleanly; the database ends \
                         it with the connection"
                    );
                }
                return Err(failed);
            }
        };
        turn.commit()
            .await
            .map_err(run.step("committing what was decided"))?;
        // Outside the transaction: neither waits on anything in it.
        if decided.plane_changed {
            plane.committed();
        }
        if let Some(refusal) = &decided.refusal {
            plane.audit_refusal(refusal).await;
        }
        Ok(decided.turn)
    }

    /// The turn itself, all of it on `turn`: read what `run` is now, decide
    /// whether it starts, stop the runs it replaces, store it and write its
    /// row. The caller holds the cron's turn, so the runs read here are
    /// every run there is until the new one is committed.
    ///
    /// Nothing slow happens here: the check on the image is over, the
    /// plane only reads and writes its tables (its reconciler stops and
    /// starts containers later, once told), and a refusal is audit-logged
    /// after the turn.
    async fn decide_in_turn(
        &self,
        turn: &DatabaseTransaction,
        plane: &WorkloadPlane,
        run: &ClaimedRun<'_>,
        checked: Option<&CheckedRun>,
    ) -> Result<Decided, CronServiceError> {
        // The row first, and locked: from here on the occurrence is
        // decided once, by this server or not at all.
        let held = cron_executions::Entity::find()
            .filter(run.claim.held())
            .lock_exclusive()
            .one(turn)
            .await
            .map_err(run.step("reading the run's record"))?;
        if held.is_none() {
            return Ok(Decided::nothing(Turn::Elsewhere));
        }
        // What is decided is about the cron the run is made from.
        let current = crons::Entity::find_by_id(run.cron.id)
            .one(turn)
            .await
            .map_err(run.step("reading the cron again"))?;
        let cron = match run.still_a_run_of(current) {
            Ok(cron) => cron,
            Err(not_run) => return self.close_in_turn(turn, run, &not_run).await,
        };
        let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
        let active = plane
            .list_active_in(turn, &owner)
            .await
            .map_err(run.plane("listing active runs"))?;
        let replaced = match run.decision(&cron, &active) {
            JobDispatch::Run => Vec::new(),
            JobDispatch::Skip { reason, message } => {
                return self
                    .close_in_turn(turn, run, &NotRun::skipped(reason, message))
                    .await;
            }
            JobDispatch::Replace { active } => active,
        };

        // Before anything is stopped: a run that cannot be stored replaces
        // nothing.
        let target = match run.target(turn, &cron).await? {
            Ok(target) => target,
            Err(not_run) => return self.close_in_turn(turn, run, &not_run).await,
        };
        let image = match checked {
            // The answer was about another deployment, or another image.
            Some(checked)
                if checked.target.image != target.image
                    || checked.target.image_use(&cron) != target.image_use(&cron) =>
            {
                return Ok(Decided::nothing(Turn::CheckAgain));
            }
            Some(checked) => checked.image.clone(),
            None => target.image.clone(),
        };
        let import =
            deployment_container_import(cron.project_id, cron.environment_id, &target.container_id);
        let spec = match job_spec(&cron, &image, import, target.container_node_id) {
            Ok(mut spec) => {
                spec.process.read_only_root = target.read_only_root;
                spec
            }
            Err(e) => {
                return self
                    .close_in_turn(turn, run, &NotRun::failed("InvalidJob", e.to_string()))
                    .await;
            }
        };

        let mut plane_changed = false;
        for workload_id in replaced {
            info!(
                cron_id = cron.id,
                workload_id, "replacing the active run of a job cron"
            );
            plane
                .delete_in(
                    turn,
                    workload_id,
                    "Replaced",
                    &format!(
                        "concurrency_policy is replace: stopped for the run due at {}",
                        run.due_at.to_rfc3339()
                    ),
                )
                .await
                .map_err(run.plane("replacing an active run"))?;
            plane_changed = true;
        }
        let request = ApplyRequest {
            owner,
            name: run_name(cron.id, run.due_at),
            spec,
            project_slug: Some(target.project_slug),
            finalizers: vec![RECORD_RUN_FINALIZER.to_string()],
        };
        let workload_id = match plane.apply_in(turn, request).await {
            Ok(workload_id) => workload_id,
            // Refused at admission: this occurrence did not run. The runs
            // it replaced stay stopped, as the policy says.
            Err(refusal @ PlaneError::Admission(_)) => {
                let not_admitted = NotRun::failed("NotAdmitted", refusal.to_string());
                let mut decided = self.close_in_turn(turn, run, &not_admitted).await?;
                decided.plane_changed = plane_changed;
                decided.refusal = Some(refusal);
                return Ok(decided);
            }
            Err(e) => return Err(run.plane("storing the run")(e)),
        };
        let started = cron_executions::ActiveModel {
            workload_id: Set(Some(workload_id)),
            headers: Set("{}".to_string()),
            ..Default::default()
        };
        let recorded = run
            .claim
            .write(turn, started)
            .await
            .map_err(run.step("recording the started run"))?;
        if !recorded {
            // The row is locked by this turn, so it cannot have changed.
            // Were it to, the run must not be stored without its record.
            return Err(run.step("recording the started run")(
                sea_orm::DbErr::RecordNotUpdated,
            ));
        }
        info!(
            cron_id = cron.id,
            workload_id,
            image = %target.image,
            due_at = %run.due_at.to_rfc3339(),
            "job cron run dispatched"
        );
        Ok(Decided {
            turn: Turn::Settled,
            plane_changed: true,
            refusal: None,
        })
    }

    /// Write, in its cron's turn, why `run` does not start.
    async fn close_in_turn(
        &self,
        turn: &DatabaseTransaction,
        run: &ClaimedRun<'_>,
        not_run: &NotRun,
    ) -> Result<Decided, CronServiceError> {
        not_run.log(run.cron, run.due_at);
        run.claim
            .write(turn, not_run.closing(run.claim))
            .await
            .map_err(run.step("recording why the run did not start"))?;
        Ok(Decided::nothing(Turn::Settled))
    }

    /// Write, outside a turn, why `run` does not start, trying again while
    /// the database fails in a way that clears by itself. If it still
    /// cannot be written it is kept, and written by the next sweeps
    /// ([`super::pending_completions::flush`]) for as long as the
    /// occurrence is this server's.
    async fn close_claim(
        &self,
        run: &ClaimedRun<'_>,
        not_run: &NotRun,
    ) -> Result<(), CronServiceError> {
        not_run.log(run.cron, run.due_at);
        let closed = not_run.closing(run.claim);
        let written = answer_write_retry()
            .retry_if(
                || run.claim.write(self.db.as_ref(), closed.clone()),
                is_transient_db_error,
            )
            .await;
        match written {
            Ok(true) => Ok(()),
            Ok(false) => {
                debug!(
                    cron_id = run.cron.id,
                    execution_id = run.claim.execution_id,
                    "the record of a job cron run is no longer this server's to write"
                );
                Ok(())
            }
            Err(unwritten) => {
                error!(
                    cron_id = run.cron.id,
                    project_id = run.cron.project_id,
                    execution_id = run.claim.execution_id,
                    due_at = %run.due_at.to_rfc3339(),
                    "Could not record why the run of cron {} (execution {}) did not start; \
                     it is written again on the next sweep: {unwritten}",
                    run.cron.id,
                    run.claim.execution_id
                );
                self.pending.keep(
                    run.claim.execution_id,
                    PendingCompletion {
                        cron_id: run.cron.id,
                        execution: Some(closed),
                        alarm: None,
                        at: run.claim.held_since,
                        held_since: Some(run.claim.held_since),
                    },
                );
                Err(run.step("recording why the run did not start")(unwritten))
            }
        }
    }

    /// Take over the occurrences of `job` crons that were claimed and not
    /// decided within [`JOB_CLAIM_STALE_AFTER`]: the server that claimed
    /// them stopped. Each is decided again in a task of `runs` if it is
    /// still a run of its cron and may still start, and recorded as failed
    /// with the reason otherwise.
    ///
    /// Several servers may find the same occurrence: it goes to the one
    /// whose write to its row lands first, and the row is that server's
    /// from then on ([`JobClaim`]).
    ///
    /// The first sweep of a scheduler reads every undecided row older than
    /// the limit. Later ones read only those that came of age since the
    /// sweep before, by the index on a cron's executions and their time.
    pub(super) async fn settle_interrupted_job_runs(
        self: &Arc<Self>,
        runs: &mut CronRuns,
        now: DateTime<Utc>,
    ) {
        let stale_before = now
            - chrono::Duration::from_std(JOB_CLAIM_STALE_AFTER).unwrap_or(chrono::Duration::MAX);
        let mut interrupted = cron_executions::Entity::find()
            .inner_join(crons::Entity)
            .select_also(crons::Entity)
            .filter(undecided())
            .filter(cron_executions::Column::ExecutedAt.lte(stale_before));
        if let Some(settled_until) = runs.job_claims_settled_until {
            interrupted = interrupted.filter(cron_executions::Column::ExecutedAt.gt(settled_until));
        }
        let interrupted = match interrupted
            .order_by_asc(cron_executions::Column::ExecutedAt)
            .limit(INTERRUPTED_RUNS_PER_SWEEP)
            .all(self.db.as_ref())
            .await
        {
            Ok(interrupted) => interrupted,
            Err(e) => {
                error!("Failed to read the job cron runs a stopped server left undecided: {e}");
                return;
            }
        };
        let mut all_taken =
            u64::try_from(interrupted.len()).is_ok_and(|found| found < INTERRUPTED_RUNS_PER_SWEEP);

        for (execution, cron) in interrupted {
            let Some(cron) = cron else { continue };
            let left = JobClaim::of_row(execution.id, execution.executed_at);
            let claim = match left.renewed(self.db.as_ref(), now.max(Utc::now())).await {
                Ok(Some(claim)) => claim,
                // Another server took it first.
                Ok(None) => continue,
                Err(e) => {
                    warn!(
                        cron_id = cron.id,
                        execution_id = execution.id,
                        "Could not take over a job cron run a stopped server left undecided; \
                         the next sweep tries again: {e}"
                    );
                    all_taken = false;
                    continue;
                }
            };
            let (cron, due_at) = match settlement(&execution.headers, cron.clone(), now) {
                Settlement::DecideAgain { cron, due_at } => (cron, due_at),
                Settlement::Record(not_run) => {
                    let run = ClaimedRun {
                        cron: &cron,
                        due_at: pending_run_due_at(&execution.headers).unwrap_or(now),
                        now,
                        claim,
                    };
                    // Logged, and kept to be written again, by `close_claim`.
                    let _ = self.close_claim(&run, &not_run).await;
                    continue;
                }
            };
            info!(
                cron_id = cron.id,
                project_id = cron.project_id,
                execution_id = claim.execution_id,
                due_at = %due_at.to_rfc3339(),
                "the Temps server that claimed a job cron run stopped before starting it; \
                 deciding about it again"
            );
            let service = Arc::clone(self);
            let permits = Arc::clone(&runs.permits);
            runs.tasks.spawn(async move {
                // The semaphore is never closed, so this only waits.
                let Ok(_permit) = permits.acquire_owned().await else {
                    return;
                };
                let now = now.max(Utc::now());
                // Recorded in the run's row, and logged, by the dispatch.
                let _ = service
                    .dispatch_waiting_job(&cron, due_at, now, claim)
                    .await;
            });
        }
        if all_taken {
            runs.job_claims_settled_until = Some(stale_before);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;

    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2030, 3, 4, hour, minute, 0)
            .single()
            .expect("a time")
    }

    /// A job cron that runs every day at noon, however late.
    fn a_daily_job() -> crons::Model {
        crons::Model {
            id: 7,
            project_id: 1,
            environment_id: 2,
            path: "job:nightly-report".to_string(),
            schedule: "0 12 * * *".to_string(),
            created_at: at(0, 0),
            updated_at: at(0, 0),
            next_run: None,
            deleted_at: None,
            mode: crons::MODE_JOB.to_string(),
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

    /// Why an interrupted occurrence was recorded instead of decided again.
    fn recorded(settled: Settlement) -> String {
        match settled {
            Settlement::Record(not_run) => {
                assert_eq!(not_run.state, cron_executions::STATE_FAILED);
                assert_eq!(not_run.reason, "Interrupted");
                not_run.message
            }
            decided_again @ Settlement::DecideAgain { .. } => {
                panic!("expected a record, got {decided_again:?}")
            }
        }
    }

    /// Noon's run, found half an hour after its server stopped: the cron
    /// still has it and nothing limits how late it may start.
    #[test]
    fn an_interrupted_occurrence_its_cron_still_has_is_decided_again() {
        let noon = at(12, 0);
        let settled = settlement(&pending_run_headers(noon), a_daily_job(), at(12, 30));
        match settled {
            Settlement::DecideAgain { cron, due_at } => {
                assert_eq!(due_at, noon);
                assert_eq!(cron.id, 7);
            }
            recorded @ Settlement::Record(_) => panic!("expected a run, got {recorded:?}"),
        }
    }

    /// The starting deadline decides between running late and recording:
    /// inside it the occurrence is decided again, past it it is not.
    #[test]
    fn an_interrupted_occurrence_is_decided_again_only_within_its_starting_deadline() {
        let noon = at(12, 0);
        let mut cron = a_daily_job();
        cron.starting_deadline_seconds = Some(3600);

        let in_time = settlement(&pending_run_headers(noon), cron.clone(), at(12, 30));
        assert!(
            matches!(in_time, Settlement::DecideAgain { due_at, .. } if due_at == noon),
            "{in_time:?}"
        );

        let too_late = recorded(settlement(&pending_run_headers(noon), cron, at(13, 1)));
        assert!(
            too_late.contains(&noon.to_rfc3339())
                && too_late.contains("starting deadline of 3600s"),
            "{too_late}"
        );
    }

    /// An occurrence that is no longer a run of its cron is recorded, with
    /// what changed: the cron was removed, runs no job any more, or is on a
    /// schedule that does not have it.
    #[test]
    fn an_interrupted_occurrence_its_cron_no_longer_has_is_recorded_with_why() {
        let noon = at(12, 0);
        let headers = pending_run_headers(noon);

        let mut removed = a_daily_job();
        removed.deleted_at = Some(at(12, 5));
        let why = recorded(settlement(&headers, removed, at(12, 30)));
        assert!(why.contains("has been removed"), "{why}");

        let mut called = a_daily_job();
        called.mode = crons::MODE_HTTP.to_string();
        let why = recorded(settlement(&headers, called, at(12, 30)));
        assert!(why.contains("`http` cron"), "{why}");

        let mut rescheduled = a_daily_job();
        rescheduled.schedule = "0 18 * * *".to_string();
        let why = recorded(settlement(&headers, rescheduled, at(12, 30)));
        assert!(
            why.contains("'0 18 * * *'") && why.contains("no occurrence at that time"),
            "{why}"
        );
    }

    /// A row that does not say when its occurrence was due cannot be run:
    /// it is closed rather than left undecided for ever.
    #[test]
    fn an_interrupted_occurrence_with_no_due_time_is_recorded() {
        let why = recorded(settlement("{}", a_daily_job(), at(12, 30)));
        assert!(why.contains("can no longer be read"), "{why}");
    }

    /// What is compared with a stored time has the precision it is stored
    /// with.
    #[test]
    fn a_hold_is_kept_to_the_microsecond() {
        let written = at(12, 0) + chrono::Duration::nanoseconds(1_234_567);
        assert_eq!(
            to_the_microsecond(written),
            at(12, 0) + chrono::Duration::microseconds(1_234)
        );
    }
}
