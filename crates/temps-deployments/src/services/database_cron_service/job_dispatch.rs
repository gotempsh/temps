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
//! - Its outcome is written to that row once, and only while the row is
//!   still undecided ([`write_undecided`]): the workload it runs as, or
//!   `skipped` / `failed` with why. An outcome that cannot be written
//!   because the database does not answer is kept and written by a later
//!   sweep, however late ([`super::pending_completions`]).
//! - Whether the run starts depends on the cron and on its other runs, and
//!   several servers sharing the database can each hold an occurrence of
//!   it. A run is decided and stored in one transaction, the cron's turn
//!   ([`DatabaseCronConfigService::take_turn`]), which holds the cron's
//!   row: neither another turn nor a redeploy changes what it read before
//!   the run is committed. Only a run that starts is committed. Any other
//!   turn is rolled back, and why the run did not start is written after.
//! - The check on the run's image, which can take minutes, comes between
//!   two turns, with no connection held.
//! - A server that stops in between leaves the row as it was claimed. The
//!   occurrence is not run again: the cron's next claim, on any server,
//!   records it as failed once it is older than a live server leaves one
//!   ([`close_interrupted`]), and until then the API reports it so.

use std::str::FromStr;

use chrono::{DateTime, Utc};
use cron::Schedule;
use sea_orm::sea_query::LockType;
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
    answer_write_retry, interrupted_run_message, is_lock_timeout, is_transient_db_error,
    CronServiceError, DatabaseCronConfigService, CRON_REQUEST_TIMEOUT, HTTP_CALL_STALE_AFTER,
};
use crate::services::cron_jobs::{
    deployment_container_import, is_due_after, job_dispatch_decision, job_spec,
    pending_run_headers, run_name, JobDispatch, CRON_OWNER_KIND, PENDING_RUN_HEADERS_LIKE,
    RECORD_RUN_FINALIZER,
};
use crate::services::image_check::{explained_when_slow, ImageCheck, ImageCheckError, ImageUse};

/// Upper bound on checking the image of one `job` run. The run waits for the
/// answer in one of the [`super::MAX_CONCURRENT_CRON_RUNS`] slots, so it may
/// hold it no longer than an HTTP call can.
pub(super) const JOB_IMAGE_CHECK_TIMEOUT: Duration = CRON_REQUEST_TIMEOUT;

/// Longest a `job` run waits for its cron's turn
/// ([`DatabaseCronConfigService::lock_job_decision`]). Whoever has the turn
/// reads the cron's active runs and stores one: a few statements. A wait
/// this long means it is stuck, and the run fails with
/// [`CronServiceError::JobDecisionLockTimeout`] instead of waiting on in one
/// of the [`super::MAX_CONCURRENT_CRON_RUNS`] slots.
pub(super) const JOB_DECISION_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Takes the turn of the cron `$1` until the transaction ends: an advisory
/// lock on that row of this database's `crons` table, which no statement
/// on the table itself waits for.
const JOB_DECISION_LOCK: &str = "SELECT pg_advisory_xact_lock('crons'::regclass::oid::integer, $1)";

/// This server's claim of an occurrence: its row in `cron_executions`, and
/// when it was claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct JobClaim {
    pub(super) execution_id: i32,
    at: DateTime<Utc>,
    /// When this server began to write the claim, on its own clock.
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
            executed_at: Set(at),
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
            at,
            taken,
        })
    }

    /// The time the run would start at: when it was claimed, plus what has
    /// passed since on this server, whether that went to the write of the
    /// claim, to the check on the image, to the wait for the cron's turn
    /// or to the database. All of it counts towards the starting deadline.
    fn clock(&self) -> DateTime<Utc> {
        self.at + chrono::Duration::from_std(self.taken.elapsed()).unwrap_or_default()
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

/// Write `changes` to the row of execution `execution_id` if it is a
/// claimed occurrence nobody has decided. `false`: it is decided, or gone,
/// and nothing was written. Every outcome is written through here, so an
/// occurrence gets one.
pub(super) async fn write_undecided<C: ConnectionTrait>(
    db: &C,
    execution_id: i32,
    changes: cron_executions::ActiveModel,
) -> Result<bool, sea_orm::DbErr> {
    let written = cron_executions::Entity::update_many()
        .set(changes)
        .filter(cron_executions::Column::Id.eq(execution_id))
        .filter(undecided())
        .exec(db)
        .await?;
    Ok(written.rows_affected > 0)
}

/// Record as failed the occurrences of cron `cron_id` that were claimed
/// before `stale_before` and are still undecided: the server that claimed
/// them stopped before starting them. A live server decides well within
/// [`HTTP_CALL_STALE_AFTER`] of its claim: the check on the image is given
/// up [`JOB_IMAGE_CHECK_TIMEOUT`] after it, and each wait of a turn after
/// [`JOB_DECISION_LOCK_TIMEOUT`].
///
/// Called in the transaction of the cron's next claim, as an `http` call
/// left running is closed there: found by the cron's own index, with the
/// cron's row held, which a turn that could still start one of them holds
/// too.
pub(super) async fn close_interrupted<C: ConnectionTrait>(
    db: &C,
    cron_id: i32,
    stale_before: DateTime<Utc>,
    at: DateTime<Utc>,
) -> Result<(), sea_orm::DbErr> {
    cron_executions::Entity::update_many()
        .set(cron_executions::ActiveModel {
            state: Set(Some(cron_executions::STATE_FAILED.to_string())),
            status_code: Set(500),
            headers: Set("{}".to_string()),
            error_message: Set(Some(interrupted_run_message())),
            finished_at: Set(Some(at)),
            ..Default::default()
        })
        .filter(cron_executions::Column::CronId.eq(cron_id))
        .filter(undecided())
        .filter(cron_executions::Column::ExecutedAt.lte(stale_before))
        .exec(db)
        .await?;
    Ok(())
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

    /// The row of an occurrence that ends at `at`. `executed_at` stays when
    /// the occurrence was claimed; what decided that it would not run (the
    /// check on its image, above all) can end minutes later.
    fn closing(&self, at: DateTime<Utc>) -> cron_executions::ActiveModel {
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
            finished_at: Set(Some(at)),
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
        let container = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .order_by_asc(deployment_containers::Column::Id)
            .one(db)
            .await?
            .ok_or_else(no_deployment)?;
        // An image deployed from a registry is resolved to its digest, and the
        // tag it was asked for may name another image by now. The container
        // records what its own node holds.
        let resolved = deployment
            .resolved_image
            .and(container.image_name)
            .filter(|image| !image.trim().is_empty());
        let image = resolved
            .or(deployment.image_name)
            .filter(|image| !image.trim().is_empty())
            .ok_or(CronServiceError::NoJobImage {
                cron_id: cron.id,
                deployment_id,
                env_id: cron.environment_id,
            })?;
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
    claim: JobClaim,
}

impl ClaimedRun<'_> {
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
        move |source| CronServiceError::WorkloadPlane {
            cron_id,
            operation,
            source: Box::new(source),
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
        job_dispatch_decision(
            policy,
            cron.starting_deadline_seconds,
            self.due_at,
            self.claim.clock(),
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
    /// The run is stored as this workload and its row says so.
    Started { workload_id: i64 },
    /// The occurrence's row is no longer undecided: it was recorded as
    /// interrupted, which this server was too slow to prevent.
    Closed,
    /// The run may start once the image of this deployment is checked.
    Check(JobTarget),
    /// The run does not start, and its row is still to say why.
    NotRun(NotRun),
}

/// Whether deciding again can succeed where `error` failed.
fn is_transient_failure(error: &CronServiceError) -> bool {
    match error {
        CronServiceError::DatabaseError(source)
        | CronServiceError::JobRunDatabase { source, .. } => is_transient_db_error(source),
        CronServiceError::WorkloadPlane { source, .. } => match source.as_ref() {
            PlaneError::Database { source, .. } => is_transient_db_error(source),
            _ => false,
        },
        _ => false,
    }
}

/// Ask about the image of one `job` run until `deadline`, which is
/// [`JOB_IMAGE_CHECK_TIMEOUT`] after the run was claimed.
pub(super) async fn check_job_image(
    check: &dyn ImageCheck,
    image: &str,
    image_use: ImageUse,
    deadline: time::Instant,
) -> Result<Option<String>, ImageCheckError> {
    let explained = explained_when_slow(check.check(image, image_use), async {
        info!(
            environment_id = image_use.environment_id,
            deployment_id = image_use.deployment_id,
            image,
            "a job cron run is waiting for the check on its image"
        );
    });
    time::timeout_at(deadline, explained)
        .await
        .unwrap_or_else(|_| {
            Err(ImageCheckError::TooSlow {
                image: image.to_string(),
                minutes: JOB_IMAGE_CHECK_TIMEOUT.as_secs() / 60,
            })
        })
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

impl DatabaseCronConfigService {
    /// Whether the occurrence due at `due_at`, claimed when the cron was on
    /// `claimed_schedule`, is still one the cron has now that it is on
    /// `current_schedule`. Schedules are in UTC, as `next_run` is.
    pub(super) fn occurrence_is_still_scheduled(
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
        claim: JobClaim,
    ) -> Result<(), CronServiceError> {
        let run = ClaimedRun {
            cron,
            due_at,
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
        self.dispatch_claimed_job(cron, due_at, claim).await
    }

    /// Decide about `run` in its cron's turn, as often as it takes: a turn
    /// may ask for the image it would start from to be checked first, and
    /// it is asked again once that is done. `None`: the run is stored, or
    /// its row is no longer this server's to write. Otherwise why it does
    /// not start, which the caller writes.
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
        // One limit for every check of this run, however many deployments
        // replace each other meanwhile, counted from its claim: a server
        // that is running is never as long about an occurrence as it takes
        // for the occurrence to be recorded as interrupted.
        let deadline = run.claim.taken + JOB_IMAGE_CHECK_TIMEOUT;
        let mut checked = None;
        loop {
            // A turn that fails wrote nothing, so one that failed for a
            // reason that clears by itself is taken again.
            let turn = answer_write_retry()
                .retry_if(
                    || self.take_turn(plane, run, checked.as_ref()),
                    is_transient_failure,
                )
                .await?;
            let target = match turn {
                Turn::Started { .. } => return Ok(None),
                Turn::Closed => {
                    info!(
                        cron_id = cron.id,
                        due_at = %run.due_at.to_rfc3339(),
                        execution_id = run.claim.execution_id,
                        "job cron run not started: this server took longer than {}s to decide \
                         about it, and it was recorded as interrupted meanwhile",
                        HTTP_CALL_STALE_AFTER.as_secs()
                    );
                    return Ok(None);
                }
                Turn::NotRun(not_run) => return Ok(Some(not_run)),
                Turn::Check(target) => target,
            };
            checked = match self.checked_run(run, target, deadline).await {
                Ok(checked) => Some(checked),
                Err(not_run) => return Ok(Some(not_run)),
            };
        }
    }

    /// What `run` starts from once the check let the image of `target`
    /// through, or why it does not start. Nothing has been stopped or
    /// created yet, and no connection is held while the check is asked.
    ///
    /// The run is a new container, made from a tag that may have moved
    /// since the deployment: what the check lets through is run by its
    /// image ID. An answer is about one image in one deployment. Whether
    /// that deployment is still the current one is read in the cron's next
    /// turn ([`Self::decide_in_turn`]).
    async fn checked_run(
        &self,
        run: &ClaimedRun<'_>,
        target: JobTarget,
        deadline: time::Instant,
    ) -> Result<CheckedRun, NotRun> {
        let answer = match self.image_check.get() {
            // Asked only while there is time left, so that deployments
            // replacing each other cannot keep a run being checked for ever.
            Some(_) if time::Instant::now() >= deadline => Err(ImageCheckError::TooSlow {
                image: target.image.clone(),
                minutes: JOB_IMAGE_CHECK_TIMEOUT.as_secs() / 60,
            }),
            Some(check) => {
                let image_use = target.image_use(run.cron);
                check_job_image(check.as_ref(), &target.image, image_use, deadline).await
            }
            None => Ok(None),
        };
        match answer {
            Ok(image_id) => Ok(CheckedRun {
                image: image_id.unwrap_or_else(|| target.image.clone()),
                target,
            }),
            Err(refused) => Err(NotRun::failed("ImageRefused", refused.to_string())),
        }
    }

    /// Take the turn of cron `cron_id` to decide about its run due at
    /// `due_at`: until the returned transaction ends, no other scheduler,
    /// on this or any other server sharing the database, decides about a
    /// run of that cron. Crons do not wait for each other.
    ///
    /// The turn is a transaction-scoped advisory lock, so it ends with the
    /// transaction however that ends, the server stopping included. The
    /// wait for it is bounded by [`JOB_DECISION_LOCK_TIMEOUT`] and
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

    /// Decide about `run` in its cron's turn. Only a run that starts is
    /// committed, with all it took: the runs it replaces are stopped, it is
    /// stored and its row names it, together. Any other turn is rolled
    /// back and leaves nothing, a refusal at admission included: `replace`
    /// stops a run to make room for the next one, not for none.
    async fn take_turn(
        &self,
        plane: &WorkloadPlane,
        run: &ClaimedRun<'_>,
        checked: Option<&CheckedRun>,
    ) -> Result<Turn, CronServiceError> {
        let turn = self.lock_job_decision(run.cron.id, run.due_at).await?;
        let decided = self.decide_in_turn(&turn, plane, run, checked).await;
        let Ok(Turn::Started { workload_id }) = decided else {
            // Ended here: dropping a transaction only queues its rollback,
            // and the turn would be kept until that is sent.
            if let Err(rollback) = turn.rollback().await {
                debug!(
                    cron_id = run.cron.id,
                    %rollback,
                    "the turn of a job cron was not given back cleanly; the database ends it \
                     with the connection"
                );
            }
            return match decided {
                // Audit-logged here, whatever becomes of the run's record.
                Err(CronServiceError::WorkloadPlane {
                    source: refusal, ..
                }) if matches!(*refusal, PlaneError::Admission(_)) => {
                    plane.audit_refusal(&refusal).await;
                    let not_admitted = NotRun::failed("NotAdmitted", refusal.to_string());
                    Ok(Turn::NotRun(not_admitted))
                }
                decided => decided,
            };
        };
        turn.commit()
            .await
            .map_err(run.step("committing what was decided"))?;
        // Only now is the run there, for the reconciler and for the log.
        plane.committed();
        info!(
            cron_id = run.cron.id,
            workload_id,
            due_at = %run.due_at.to_rfc3339(),
            "job cron run dispatched"
        );
        Ok(Turn::Started { workload_id })
    }

    /// The turn itself, all of it on `turn`: read what `run` is now, decide
    /// whether it starts, stop the runs it replaces, store it and write its
    /// row. The caller holds the cron's turn, so the runs read here are
    /// every run there is until the new one is committed.
    ///
    /// Nothing slow happens here: the check on the image is not asked in a
    /// turn, and the plane only reads and writes its tables (its reconciler
    /// stops and starts containers later, once told). What can wait is the
    /// database, so everything is read before the decision, and the clock
    /// is read once more after the last write.
    async fn decide_in_turn(
        &self,
        turn: &DatabaseTransaction,
        plane: &WorkloadPlane,
        run: &ClaimedRun<'_>,
        checked: Option<&CheckedRun>,
    ) -> Result<Turn, CronServiceError> {
        // The cron first, and held until the turn ends: a redeploy that
        // reschedules, changes or removes it
        // ([`super::CronConfigService::configure_crons`]) waits for the
        // run to be committed or given up, and applies to what comes
        // after. The claim of an occurrence takes the cron's row before it
        // writes to `cron_executions`, and so does a turn; the rows that
        // reference the cron (a run's record, written by its finalizer)
        // are not kept waiting by this lock.
        let current = crons::Entity::find_by_id(run.cron.id)
            .lock(LockType::NoKeyUpdate)
            .one(turn)
            .await
            .map_err(run.step("reading the cron"))?;
        let cron = match run.still_a_run_of(current) {
            Ok(cron) => cron,
            Err(not_run) => return Ok(Turn::NotRun(not_run)),
        };
        let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
        let active = plane
            .list_active_in(turn, &owner)
            .await
            .map_err(run.plane("listing active runs"))?;
        let target = run.target(turn, &cron).await?;
        // Decided once all of it is read, however long the reads waited.
        let replaced = match run.decision(&cron, &active) {
            JobDispatch::Run => Vec::new(),
            JobDispatch::Skip { reason, message } => {
                return Ok(Turn::NotRun(NotRun::skipped(reason, message)));
            }
            JobDispatch::Replace { active } => active,
        };
        let target = match target {
            Ok(target) => target,
            Err(not_run) => return Ok(Turn::NotRun(not_run)),
        };
        let image = match checked {
            // An answer is about one image in one deployment.
            Some(checked)
                if checked.target.image == target.image
                    && checked.target.image_use(&cron) == target.image_use(&cron) =>
            {
                checked.image.clone()
            }
            _ if self.image_check.get().is_some() => return Ok(Turn::Check(target)),
            _ => target.image.clone(),
        };
        let import =
            deployment_container_import(cron.project_id, cron.environment_id, &target.container_id);
        let mut spec = match job_spec(&cron, &image, import, target.container_node_id) {
            Ok(spec) => spec,
            Err(e) => return Ok(Turn::NotRun(NotRun::failed("InvalidJob", e.to_string()))),
        };
        spec.process.read_only_root = target.read_only_root;

        // A run that ended since it was read is nothing to replace.
        for workload_id in replaced {
            let message = format!(
                "concurrency_policy is replace: stopped for the run due at {}",
                run.due_at.to_rfc3339()
            );
            plane
                .delete_in(turn, workload_id, "Replaced", &message)
                .await
                .map_err(run.plane("replacing an active run"))?;
        }
        let request = ApplyRequest {
            owner,
            name: run_name(cron.id, run.due_at),
            spec,
            project_slug: Some(target.project_slug),
            finalizers: vec![RECORD_RUN_FINALIZER.to_string()],
        };
        let workload_id = plane
            .apply_in(turn, request)
            .await
            .map_err(run.plane("storing the run"))?;
        let started = cron_executions::ActiveModel {
            workload_id: Set(Some(workload_id)),
            headers: Set("{}".to_string()),
            ..Default::default()
        };
        let recorded = write_undecided(turn, run.claim.execution_id, started)
            .await
            .map_err(run.step("recording the started run"))?;
        if !recorded {
            return Ok(Turn::Closed);
        }
        // Nothing follows but the commit, so this is the guarantee that a
        // run is not started past its starting deadline, whatever waited
        // on the way here.
        if let JobDispatch::Skip { reason, message } = run.decision(&cron, &[]) {
            return Ok(Turn::NotRun(NotRun::skipped(reason, message)));
        }
        Ok(Turn::Started { workload_id })
    }

    /// Write why `run` does not start, trying again while the database
    /// fails in a way that clears by itself. If it still cannot be written
    /// it is kept, and written by the next sweeps
    /// ([`super::pending_completions::flush`]).
    async fn close_claim(
        &self,
        run: &ClaimedRun<'_>,
        not_run: &NotRun,
    ) -> Result<(), CronServiceError> {
        not_run.log(run.cron, run.due_at);
        let execution_id = run.claim.execution_id;
        let closed = not_run.closing(run.claim.clock());
        let written = answer_write_retry()
            .retry_if(
                || write_undecided(self.db.as_ref(), execution_id, closed.clone()),
                is_transient_db_error,
            )
            .await;
        match written {
            Ok(true) => Ok(()),
            Ok(false) => {
                debug!(
                    cron_id = run.cron.id,
                    execution_id, "the record of a job cron run was written already, or is gone"
                );
                Ok(())
            }
            Err(unwritten) => {
                error!(
                    cron_id = run.cron.id,
                    project_id = run.cron.project_id,
                    execution_id,
                    due_at = %run.due_at.to_rfc3339(),
                    "Could not record why the run of cron {} (execution {execution_id}) did not \
                     start; it is written again on the next sweep: {unwritten}",
                    run.cron.id
                );
                self.pending.keep(
                    execution_id,
                    PendingCompletion {
                        cron_id: run.cron.id,
                        execution: Some(closed),
                        alarm: None,
                        at: run.claim.at,
                        job: true,
                    },
                );
                Err(run.step("recording why the run did not start")(unwritten))
            }
        }
    }
}
