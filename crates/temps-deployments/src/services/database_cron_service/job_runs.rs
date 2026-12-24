// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The runs of `job` crons: whether one starts, the optional check on its
//! image, and handing it to the workload plane.

use super::*;
use tokio::sync::SemaphorePermit;

/// Upper bound on checking the image of one `job` run. The run waits for the
/// answer in one of the [`MAX_CONCURRENT_CRON_RUNS`] slots, so it may hold it
/// no longer than an HTTP call can.
pub(super) const JOB_IMAGE_CHECK_TIMEOUT: Duration = CRON_REQUEST_TIMEOUT;

/// Longest a `job` run waits for its cron's turn
/// ([`DatabaseCronConfigService::lock_job_decision`]). Whoever has the turn
/// reads the cron's active runs and stores one: a few statements. A wait
/// this long means it is stuck, and the run fails with
/// [`CronServiceError::JobDecisionLockTimeout`] instead of waiting on in one
/// of the [`MAX_CONCURRENT_CRON_RUNS`] slots.
pub(super) const JOB_DECISION_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Takes the turn of the cron `$1` until the transaction ends: an advisory
/// lock on that row of this database's `crons` table, which no statement
/// on the table itself waits for.
const JOB_DECISION_LOCK: &str = "SELECT pg_advisory_xact_lock('crons'::regclass::oid::integer, $1)";

/// How many turns ([`DatabaseCronConfigService::lock_job_decision`]) this
/// server has at once. Each keeps a connection of the pool while its
/// statements need another one, so with a turn on every connection none could
/// go on, and all would fail once the wait for a connection ends.
pub(super) struct JobTurns {
    slots: Semaphore,
    /// Whether the pool has a connection to spare for the lock that keeps
    /// other servers out.
    locks: bool,
}

impl JobTurns {
    pub(super) fn for_pool(db: &DatabaseConnection) -> Self {
        let connections = match db {
            DatabaseConnection::SqlxPostgresPoolConnection(_) => {
                db.get_postgres_connection_pool()
                    .options()
                    .get_max_connections() as usize
            }
            // A mock has no pool to run out of.
            _ => usize::MAX,
        };
        // One is left for the statements of the turns.
        let spare = connections.saturating_sub(1);
        if spare == 0 {
            warn!(
                "the database pool has a single connection (TEMPS_DB_MAX_CONNECTIONS): the runs \
                 of a job cron are decided one at a time on this server only, so do not let \
                 several servers share the database"
            );
        }
        Self {
            slots: Semaphore::new(spare.clamp(1, MAX_CONCURRENT_CRON_RUNS)),
            locks: spare > 0,
        }
    }
}

/// A cron's turn. Ends with [`Self::end`].
pub(super) struct JobTurn<'a> {
    /// `None` when the pool has no connection to spare for it.
    lock: Option<DatabaseTransaction>,
    _slot: SemaphorePermit<'a>,
}

impl JobTurn<'_> {
    /// Give the turn back: dropping the transaction only queues its rollback,
    /// and the turn would be kept until that is sent.
    pub(super) async fn end(self) -> Result<(), sea_orm::DbErr> {
        match self.lock {
            Some(lock) => lock.commit().await,
            None => Ok(()),
        }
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
    pub(super) async fn dispatch_job(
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
        // Whatever happened.
        if let Err(error) = turn.end().await {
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
    /// waits, for one of [`JobTurns`] and then for the lock, are bounded by
    /// [`JOB_DECISION_LOCK_TIMEOUT`] each and fail with
    /// [`CronServiceError::JobDecisionLockTimeout`].
    ///
    /// The transaction keeps one pooled connection while the statements of
    /// the turn use another, so [`JobTurns`] limits how many there are at
    /// once. Each lasts for a few statements.
    pub(super) async fn lock_job_decision(
        &self,
        cron_id: i32,
        due_at: DateTime<Utc>,
    ) -> Result<JobTurn<'_>, CronServiceError> {
        use sea_orm::ConnectionTrait as _;
        let timeout = self.job_decision_lock_timeout;
        let too_long = || CronServiceError::JobDecisionLockTimeout {
            cron_id,
            due_at,
            waited_ms: timeout.as_millis(),
        };
        // Never closed, so an error is the time running out.
        let Ok(Ok(slot)) = time::timeout(timeout, self.job_turns.slots.acquire()).await else {
            return Err(too_long());
        };
        if !self.job_turns.locks {
            return Ok(JobTurn {
                lock: None,
                _slot: slot,
            });
        }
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
            return Ok(JobTurn {
                lock: Some(txn),
                _slot: slot,
            });
        };
        if let Err(rollback) = txn.rollback().await {
            debug!(cron_id, %rollback, "could not roll back the wait for a job cron's turn");
        }
        Err(if is_lock_timeout(&error) {
            too_long()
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
}

/// Ask about the image of one `job` run until `deadline`, which is
/// [`JOB_IMAGE_CHECK_TIMEOUT`] after the first question about that run.
pub(super) async fn check_job_image(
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
