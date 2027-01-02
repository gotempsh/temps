// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The uptime-monitor sweep: which monitors are due, who probes them, and how
//! much of that work one process holds at a time.
//!
//! One loop owns the sweep. On every tick it claims the monitors that are due
//! a batch at a time, one statement per batch, and starts a probe of each as
//! a probe slot frees up. The next batch is claimed only once the previous
//! one has been handed out, so:
//!
//! - two sweeps never run side by side: a tick that comes while the loop is
//!   still handing out work is skipped;
//! - a monitor is claimed once per due time, by this process or by another
//!   one on the same database (`FOR UPDATE SKIP LOCKED`);
//! - what this process holds is bounded by [`SweepLimits`] whatever the
//!   backlog. Monitors that do not fit stay due in the database, the most
//!   overdue first in line, and the loop reports how many are late.
//!
//! Before this, every tick spawned a sweep of its own that selected every due
//! monitor, claimed them one `UPDATE` at a time and queued them behind ten
//! probe slots of its own. With probes that take longer than the tick, the
//! sweeps piled up: each one re-claimed monitors an earlier one had not
//! probed yet, and held its queue and its ten probes until it was done.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait,
    FromQueryResult, QueryFilter, QuerySelect, Statement,
};
use temps_core::log_transitions::{FailureLatch, FailureLog, DEFAULT_REMINDER_INTERVAL};
use temps_entities::deployment_config::DeploymentConfig;
use temps_entities::status_monitors;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{debug, error, info, warn};

use super::{report_check_error, HealthCheckService, MONITOR_CHECK_ERRORS};
use crate::services::types::{
    StatusPageError, DEFAULT_CHECK_INTERVAL_SECS, MIN_CHECK_INTERVAL_SECS,
};

/// How often the scheduler looks for monitors that have come due.
///
/// This is the *sweep* cadence, not the per-monitor check cadence: each
/// monitor is probed on its own `check_interval_seconds`. The sweep only has
/// to be fine-grained enough that a monitor is not checked much later than it
/// asked for; at 15s a 30s monitor drifts by at most half an interval. A sweep
/// with nothing due is one indexed statement that returns no rows.
const SCHEDULER_SWEEP_INTERVAL: Duration = Duration::from_secs(15);

/// How far past a sweep's instant a monitor may still be due and be probed
/// by that sweep.
///
/// Monitors are only ever probed on a sweep tick. A sweep's instant is its
/// tick's *scheduled* time ([`HealthCheckService::scheduled_wall_time`]), and
/// a claim stamps `next_check_at = instant + interval`, so for an interval
/// that is a multiple of the sweep the stamp lands exactly on a later tick.
/// Reading the clock when the sweep happened to start instead put the stamp a
/// few milliseconds (or, on a busy host, seconds) past that tick, and a strict
/// `next_check_at <= now` then left the row a whole
/// [`SCHEDULER_SWEEP_INTERVAL`] longer: a 30s monitor probed every 45s and a
/// 60s one every 75s.
///
/// What is left to absorb is only the drift between the wall clock and the
/// monotonic clock the ticks run on (an NTP slew, at most milliseconds over a
/// few minutes). The tolerance stays below one second on purpose:
/// `check_interval_seconds` is whole seconds, so an interval that is not a
/// multiple of the sweep (31s, 46s) always falls at least a second away from
/// the tick before it and is never pulled onto it. Multiples of the sweep run
/// exactly on it; any other interval runs at the next tick after it, never an
/// earlier one.
const SCHEDULER_DUE_TOLERANCE_MS: i64 = 500;

// Above zero for clock drift, below the one-second granularity of
// `check_interval_seconds`: see the doc above.
const _: () = assert!(SCHEDULER_DUE_TOLERANCE_MS > 0 && SCHEDULER_DUE_TOLERANCE_MS < 1_000);

/// Due monitors one claim statement takes, and so the most that wait in this
/// process for a probe slot. Large enough that a sweep of thousands of due
/// monitors is a handful of statements, small enough that a claimed monitor
/// is probed soon after its row was read.
const SWEEP_CLAIM_BATCH: usize = 200;

/// Probes that run at once. Each sweep used to have ten slots of its own;
/// these ten are the only ones.
///
/// It is also how many monitors probed from worker nodes are checked at
/// once (see [`ProbeSlots`]): such a monitor asks every one of its nodes
/// while its check runs, and a node refuses checks beyond the sixteen it runs
/// at once.
const PROBE_CONCURRENCY: usize = 10;

/// How long a probe runs before it counts as waiting on an endpoint that is
/// slow to answer. Half of one request's timeout: an application that answers
/// at all has answered long before.
const SLOW_PROBE_AFTER: Duration = Duration::from_secs(5);

/// Probes that may go on waiting on slow endpoints beside the
/// [`PROBE_CONCURRENCY`] that run. A probe of an endpoint that never answers
/// takes four timeouts (about 41s); without this allowance ten of them would
/// hold every slot and delay the checks of every healthy application. The two
/// limits together are the most probes in flight, whatever is due.
const SLOW_PROBE_LIMIT: usize = 100;

/// Whole-sweep failures (the claim statement itself failed).
static SWEEP_FAILURES: FailureLatch = FailureLatch::new(DEFAULT_REMINDER_INTERVAL);

/// How often the scheduler repeats that checks are late while they still are.
/// Each reminder carries the backlog as it is then, so an operator tailing the
/// log sees whether it grows or shrinks.
const SWEEP_LAG_REMINDER: Duration = Duration::from_secs(5 * 60);

/// Claims up to `$2` of the monitors due at `$1` and stamps each with its next
/// due time, measured from `$3` on the monitor's own interval.
///
/// - The `due` rows are locked as they are picked and rows another claimant
///   holds are skipped, so two sweeps never claim the same monitor. Once the
///   other claimant commits, the row is no longer due.
/// - `MATERIALIZED` keeps the limit a limit: the picked rows are computed
///   once, never re-evaluated per joined row.
/// - Never-scheduled monitors (`NULL`) and the most overdue go first, so a
///   backlog is worked off in the order it built up and nothing starves.
/// - The interval is read in the same statement that stamps it, so an edit
///   can never be stamped with the interval from before it. `CASE` and
///   `GREATEST` are `normalize_check_interval_seconds`.
/// - `updated_at` is not written: it is the token the result writers compare
///   with the claimed snapshot to tell that a monitor was edited meanwhile.
/// - The environment's deployment configuration comes back with the row,
///   because a monitor of an environment that scales to zero is claimed but
///   never probed.
const CLAIM_DUE_MONITORS_SQL: &str = r#"
WITH due AS MATERIALIZED (
    SELECT id
    FROM status_monitors
    WHERE is_active = TRUE
      AND (next_check_at IS NULL OR next_check_at <= $1)
    ORDER BY next_check_at ASC NULLS FIRST, id ASC
    LIMIT $2
    FOR UPDATE SKIP LOCKED
)
UPDATE status_monitors AS monitor
SET next_check_at = $3::timestamptz + make_interval(secs => CASE
        WHEN monitor.check_interval_seconds <= 0 THEN $4
        ELSE GREATEST(monitor.check_interval_seconds, $5)
    END)
FROM due
WHERE monitor.id = due.id
RETURNING monitor.*,
    (SELECT environment.deployment_config
       FROM environments AS environment
      WHERE environment.id = monitor.environment_id) AS environment_deployment_config
"#;

/// How much uptime-monitor work one process holds at a time.
#[derive(Debug, Clone, Copy)]
pub(super) struct SweepLimits {
    /// How often the scheduler looks for due monitors.
    pub(super) interval: Duration,
    /// Due monitors one claim statement takes, and so the most that wait in
    /// this process for a probe slot.
    pub(super) claim_batch: usize,
    /// Probes that run at once.
    pub(super) probes: usize,
    /// How long a probe runs before it counts as waiting on a slow endpoint.
    pub(super) slow_after: Duration,
    /// Probes that may go on waiting on slow endpoints beside the running ones.
    pub(super) slow_probes: usize,
}

impl Default for SweepLimits {
    fn default() -> Self {
        Self {
            interval: SCHEDULER_SWEEP_INTERVAL,
            claim_batch: SWEEP_CLAIM_BATCH,
            probes: PROBE_CONCURRENCY,
            slow_after: SLOW_PROBE_AFTER,
            slow_probes: SLOW_PROBE_LIMIT,
        }
    }
}

/// The probe slots of one service: every scheduled probe holds one from
/// before it starts until it has recorded its result.
pub(super) struct ProbeSlots {
    limits: SweepLimits,
    running: Arc<Semaphore>,
    slow: Arc<Semaphore>,
    /// One per check that asks the worker nodes, as many as there are running
    /// slots. A worker node refuses checks beyond the few it runs at once and
    /// a refused node drops out of the monitor's verdict, so these checks are
    /// counted on their own, wherever their probe slot is. One that waits for
    /// its turn here is a slow probe like any other and does not hold a
    /// running slot for long.
    node_checks: Arc<Semaphore>,
    /// Monitors have been due for a whole sweep period and are still
    /// unclaimed.
    lag: FailureLatch,
}

impl ProbeSlots {
    pub(super) fn new(limits: SweepLimits) -> Self {
        Self {
            limits,
            running: Arc::new(Semaphore::new(limits.probes)),
            slow: Arc::new(Semaphore::new(limits.slow_probes)),
            node_checks: Arc::new(Semaphore::new(limits.probes)),
            lag: FailureLatch::new(SWEEP_LAG_REMINDER),
        }
    }

    /// Scheduled probes that hold a slot right now.
    fn in_flight(&self) -> usize {
        let running = self
            .limits
            .probes
            .saturating_sub(self.running.available_permits());
        let slow = self
            .limits
            .slow_probes
            .saturating_sub(self.slow.available_permits());
        running + slow
    }
}

impl Default for ProbeSlots {
    fn default() -> Self {
        Self::new(SweepLimits::default())
    }
}

/// A monitor a sweep claimed, and whether that sweep probes it.
pub(super) struct ClaimedMonitor {
    pub(super) monitor: status_monitors::Model,
    /// `false` for an environment that scales to zero: a health check through
    /// the proxy resets its idle timer, so it would never stop. Its claim
    /// still counts, which keeps it out of the next sweeps.
    pub(super) probe: bool,
}

/// Active monitors that have been due for a whole sweep period and that no
/// sweep has claimed: the ones a sweep should have got to by now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Backlog {
    /// Monitors that are late.
    pub(super) monitors: i64,
    /// How long the most overdue of them has been due, in seconds.
    pub(super) most_overdue_secs: i64,
}

/// Run `check` in the probe slot `slot`.
///
/// A check that is still running after `slow_after` is waiting on an endpoint
/// that is slow to answer. It moves to a slot for slow probes and gives
/// `slot` back, so healthy monitors are not held up behind it. When every slow
/// slot is taken it keeps `slot`: that is what bounds the probes in flight.
async fn in_a_probe_slot<F: Future>(
    check: F,
    slot: OwnedSemaphorePermit,
    slow_slots: Arc<Semaphore>,
    slow_after: Duration,
) -> F::Output {
    tokio::pin!(check);
    match tokio::time::timeout(slow_after, &mut check).await {
        Ok(output) => output,
        Err(_) => {
            let _held = match slow_slots.try_acquire_owned() {
                Ok(slow_slot) => {
                    drop(slot);
                    slow_slot
                }
                Err(_) => slot,
            };
            check.await
        }
    }
}

/// The latest instant on the tick grid that is not after `now`.
///
/// `tick` is the scheduled time of the tick the sweep started on. A sweep
/// that is still working a period or more later claims as of the grid point
/// it has reached: everything that came due meanwhile is due for it, and the
/// stamps it writes stay on the grid (see [`SCHEDULER_DUE_TOLERANCE_MS`]).
fn latest_sweep_instant(tick: Instant, now: Instant, period: Duration) -> Instant {
    let behind = now.saturating_duration_since(tick);
    if period.is_zero() || behind < period {
        return tick;
    }
    let periods = u32::try_from(behind.as_nanos() / period.as_nanos()).unwrap_or(u32::MAX);
    period
        .checked_mul(periods)
        .and_then(|elapsed| tick.checked_add(elapsed))
        .unwrap_or(now)
}

impl HealthCheckService {
    /// The newest `next_check_at` a sweep at `now` still counts as due.
    ///
    /// See [`SCHEDULER_DUE_TOLERANCE_MS`]: it absorbs clock drift between a
    /// sweep's instant and the stamps earlier sweeps wrote, nothing more.
    fn due_cutoff(now: temps_core::UtcDateTime) -> temps_core::UtcDateTime {
        now + chrono::Duration::milliseconds(SCHEDULER_DUE_TOLERANCE_MS)
    }

    /// The wall-clock time `tick` was scheduled for.
    ///
    /// `tokio::time::Interval::tick` returns the instant the tick was due,
    /// on a fixed grid, however late the task got to run. Measuring every
    /// sweep from that grid rather than from whenever it started keeps the
    /// stamps it writes aligned with later ticks, so start-up jitter (or a
    /// busy host) cannot push a monitor a whole sweep late. See
    /// [`SCHEDULER_DUE_TOLERANCE_MS`].
    fn scheduled_wall_time(tick: Instant) -> temps_core::UtcDateTime {
        let late_by = Instant::now().saturating_duration_since(tick);
        Utc::now() - chrono::Duration::from_std(late_by).unwrap_or_default()
    }

    /// Claim up to `limit` of the monitors due at `sweep_now`, in one
    /// statement (see [`CLAIM_DUE_MONITORS_SQL`]).
    ///
    /// `next_check_at IS NULL` means the monitor has never been scheduled
    /// (a fresh or just edited one), so it is due.
    ///
    /// `sweep_now` is the instant the sweep runs for, **not** a fresh clock
    /// reading: the next due time is measured from it, or the time the sweep
    /// took to get here is added to every interval and the monitor slips a
    /// whole sweep. See [`SCHEDULER_DUE_TOLERANCE_MS`].
    ///
    /// Every returned monitor is this caller's to probe for this due time.
    /// The claim is made before any probe starts, so a probe that panics,
    /// times out or returns early still yields the slot instead of being
    /// picked again by the very next sweep.
    pub(super) async fn claim_due_monitors(
        db: &DatabaseConnection,
        sweep_now: temps_core::UtcDateTime,
        limit: usize,
    ) -> Result<Vec<ClaimedMonitor>, sea_orm::DbErr> {
        let rows = db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                CLAIM_DUE_MONITORS_SQL,
                [
                    Self::due_cutoff(sweep_now).into(),
                    i64::try_from(limit).unwrap_or(i64::MAX).into(),
                    sweep_now.into(),
                    DEFAULT_CHECK_INTERVAL_SECS.into(),
                    MIN_CHECK_INTERVAL_SECS.into(),
                ],
            ))
            .await?;

        let mut claimed = Vec::with_capacity(rows.len());
        for row in rows {
            let monitor = status_monitors::Model::from_query_result(&row, "")?;
            let probe = match row
                .try_get::<Option<DeploymentConfig>>("", "environment_deployment_config")
            {
                Ok(config) => !config.is_some_and(|config| config.on_demand),
                Err(error) => {
                    // Without its configuration nobody can tell whether the
                    // environment scales to zero, so it is not probed. Only
                    // this monitor is affected, and it says so once.
                    report_check_error(
                        &MONITOR_CHECK_ERRORS,
                        monitor.id,
                        &StatusPageError::Database(error),
                    );
                    false
                }
            };
            claimed.push(ClaimedMonitor { monitor, probe });
        }
        Ok(claimed)
    }

    /// The monitors that, at `now`, have been due for `period` or longer and
    /// are still unclaimed. A sweep claims a monitor at the tick it comes due,
    /// so one that has waited a whole period is one the sweep is late for. A
    /// monitor that was never scheduled has no due time to be late by and is
    /// not counted. One aggregate over the due index.
    pub(super) async fn overdue_backlog(
        db: &DatabaseConnection,
        now: temps_core::UtcDateTime,
        period: Duration,
    ) -> Result<Backlog, sea_orm::DbErr> {
        let due_by = chrono::Duration::from_std(period)
            .ok()
            .and_then(|period| now.checked_sub_signed(period))
            .unwrap_or(now);
        let row = status_monitors::Entity::find()
            .select_only()
            .column_as(status_monitors::Column::Id.count(), "monitors")
            .column_as(status_monitors::Column::NextCheckAt.min(), "oldest")
            .filter(status_monitors::Column::IsActive.eq(true))
            .filter(status_monitors::Column::NextCheckAt.lte(due_by))
            .into_tuple::<(i64, Option<temps_core::UtcDateTime>)>()
            .one(db)
            .await?;
        let (monitors, oldest) = row.unwrap_or((0, None));
        Ok(Backlog {
            monitors,
            most_overdue_secs: oldest.map_or(0, |oldest| (now - oldest).num_seconds()),
        })
    }

    /// Run health checks for every monitor that is due now, and wait for them.
    ///
    /// The scheduler sweeps from its own loop ([`run_sweeps`](Self::run_sweeps));
    /// this is for one-off sweeps.
    pub async fn run_all_checks(&self) -> Result<(), StatusPageError> {
        self.run_checks_due_at(Utc::now()).await
    }

    /// Run health checks for every monitor due at `sweep_now`, and wait for
    /// them.
    ///
    /// `sweep_now` is the one instant the whole sweep uses: every claim it
    /// makes stamps from it, so a monitor's next due time does not depend on
    /// which batch it was claimed in (see [`SCHEDULER_DUE_TOLERANCE_MS`]).
    pub(crate) async fn run_checks_due_at(
        &self,
        sweep_now: temps_core::UtcDateTime,
    ) -> Result<(), StatusPageError> {
        let mut probes = JoinSet::new();
        let swept = loop {
            match self.dispatch_due_batch(sweep_now, &mut probes).await {
                Ok(true) => {}
                Ok(false) => break Ok(()),
                Err(error) => break Err(error),
            }
        };
        // Probes already started finish whatever the later batches did.
        while let Some(finished) = probes.join_next().await {
            Self::log_probe_task(finished);
        }
        swept
    }

    /// Claim one batch of the monitors due at `sweep_now` and start a probe
    /// of each, waiting for a probe slot before every start. Returns whether
    /// the batch was full, which is when more monitors may be due.
    ///
    /// Started probes are added to `probes` and not waited for.
    async fn dispatch_due_batch(
        &self,
        sweep_now: temps_core::UtcDateTime,
        probes: &mut JoinSet<()>,
    ) -> Result<bool, StatusPageError> {
        let batch = self.probe_slots.limits.claim_batch;
        let claimed = Self::claim_due_monitors(self.db.as_ref(), sweep_now, batch).await?;
        let batch_was_full = claimed.len() >= batch;
        debug!(
            claimed = claimed.len(),
            "Claimed the due monitors of a health check batch"
        );

        for ClaimedMonitor { monitor, probe } in claimed {
            if probe {
                self.start_probe(monitor, probes).await;
            } else {
                debug!(
                    monitor_id = monitor.id,
                    "Not probing a monitor whose environment scales to zero"
                );
            }
        }
        Ok(batch_was_full)
    }

    /// Start a probe of `monitor` as soon as a probe slot is free.
    ///
    /// Waiting here is what holds the sweep back when probes are slow: the
    /// caller claims nothing more until this returns.
    async fn start_probe(&self, monitor: status_monitors::Model, probes: &mut JoinSet<()>) {
        // Finished probes leave the set as new ones join, so it never holds
        // more than the probes in flight and the few that just ended.
        while let Some(finished) = probes.try_join_next() {
            Self::log_probe_task(finished);
        }

        let monitor_id = monitor.id;
        let node_checks = monitor
            .probe_from_nodes
            .then(|| self.probe_slots.node_checks.clone());
        let slot = match self.probe_slots.running.clone().acquire_owned().await {
            Ok(slot) => slot,
            Err(error) => {
                error!(
                    ?error,
                    monitor_id, "Health-check concurrency limiter closed unexpectedly"
                );
                return;
            }
        };

        let check = Self::check_any(
            self.db.clone(),
            self.config_service.clone(),
            monitor,
            self.job_queue.clone(),
            self.lookups(),
            self.target_checks.clone(),
        );
        let slow_slots = self.probe_slots.slow.clone();
        let slow_after = self.probe_slots.limits.slow_after;
        probes.spawn(async move {
            let check = async move {
                // Held until the check has its answer from every node. The
                // wait for it counts as part of the probe, so it is the slow
                // slots that fill up behind hung node checks, not the running
                // ones.
                let _node_check = match node_checks {
                    Some(node_checks) => node_checks.acquire_owned().await.ok(),
                    None => None,
                };
                check.await
            };
            match in_a_probe_slot(check, slot, slow_slots, slow_after).await {
                Ok(()) => {
                    if MONITOR_CHECK_ERRORS.record_success(&monitor_id).is_some() {
                        info!(monitor_id, "Monitor can be checked again");
                    }
                }
                Err(e) => {
                    report_check_error(&MONITOR_CHECK_ERRORS, monitor_id, &e);
                }
            }
        });
    }

    fn log_probe_task(finished: Result<(), tokio::task::JoinError>) {
        if let Err(e) = finished {
            error!("Task failed: {:?}", e);
        }
    }

    /// Sweep on every tick for as long as the process runs.
    ///
    /// The loop runs one sweep at a time. A tick that comes due while a sweep
    /// is still handing out work is skipped: that sweep claims what came due
    /// meanwhile itself.
    pub(super) async fn run_sweeps(self: Arc<Self>) {
        let mut interval = tokio::time::interval(self.probe_slots.limits.interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut probes = JoinSet::new();
        loop {
            let tick = interval.tick().await;
            self.sweep(tick, &mut probes).await;
        }
    }

    /// One tick's sweep: start a probe of every monitor that is due, a batch
    /// at a time, until a batch comes back short.
    ///
    /// Probes are started, not waited for: a probe that hangs until its
    /// timeouts run out holds its slot and nothing else. While more is due
    /// than the slots can take, this keeps going past later ticks; each batch
    /// is then claimed as of the latest tick that has passed.
    async fn sweep(&self, tick: Instant, probes: &mut JoinSet<()>) {
        let period = self.probe_slots.limits.interval;
        loop {
            // The tick's scheduled time, not when this task got to it.
            let instant = latest_sweep_instant(tick, Instant::now(), period);
            let sweep_now = Self::scheduled_wall_time(instant);
            match self.dispatch_due_batch(sweep_now, probes).await {
                Ok(more_may_be_due) => {
                    if let Some(failures) = SWEEP_FAILURES.record_success() {
                        info!(
                            previous_failures = failures,
                            "Health check cycles recovered"
                        );
                    }
                    // Still handing out work a whole period after the tick:
                    // whatever came due meanwhile has waited for this batch.
                    // That is a backlog only if some of it has now been due
                    // for a whole period, which the count as of the tick this
                    // sweep has reached tells, not the one the batch was
                    // claimed at.
                    let now = Instant::now();
                    let handing_out_for = now.saturating_duration_since(tick);
                    let late = handing_out_for >= period;
                    if late {
                        let reached =
                            Self::scheduled_wall_time(latest_sweep_instant(tick, now, period));
                        self.report_lag(reached, handing_out_for).await;
                    }
                    if !more_may_be_due {
                        if !late && self.probe_slots.lag.record_success().is_some() {
                            info!("Uptime checks are on time again");
                        }
                        break;
                    }
                }
                Err(e) => {
                    // A failing sweep (database unreachable) repeats every
                    // tick; log it once per outage. The batch that failed
                    // claimed nothing, so its monitors are still due at the
                    // next tick.
                    match SWEEP_FAILURES.record_failure() {
                        FailureLog::Started => error!("Health check cycle failed: {:?}", e),
                        FailureLog::Reminder { consecutive } => error!(
                            consecutive_failures = consecutive,
                            "Health check cycles are still failing: {:?}", e
                        ),
                        FailureLog::Suppressed { consecutive } => debug!(
                            consecutive_failures = consecutive,
                            "Health check cycle failed: {:?}", e
                        ),
                    }
                    break;
                }
            }
        }
        while let Some(finished) = probes.try_join_next() {
            Self::log_probe_task(finished);
        }
    }

    /// Say that checks are late when, at `now`, monitors have been due for a
    /// whole sweep period and are still unclaimed, with how many and for how
    /// long: once when it starts, then every [`SWEEP_LAG_REMINDER`] with the
    /// backlog as it is then, never on every batch. One indexed count per
    /// late batch decides it.
    async fn report_lag(&self, now: temps_core::UtcDateTime, handing_out_for: Duration) {
        let limits = self.probe_slots.limits;
        let backlog = match Self::overdue_backlog(self.db.as_ref(), now, limits.interval).await {
            Ok(backlog) => backlog,
            Err(error) => {
                // The next claim meets the same database and reports it.
                debug!(%error, "Could not count the monitors that are overdue");
                return;
            }
        };
        if backlog.monitors == 0 {
            // The batch took long to hand out, and nothing waited for it.
            return;
        }
        if !self.probe_slots.lag.record_failure().should_log() {
            return;
        }
        warn!(
            late_monitors = backlog.monitors,
            most_overdue_secs = backlog.most_overdue_secs,
            sweep_running_secs = handing_out_for.as_secs(),
            probes_in_flight = self.probe_slots.in_flight(),
            probe_limit = limits.probes + limits.slow_probes,
            "Uptime checks are running behind: monitors come due faster than their checks finish, so checks are late. A check holds a probe slot until it has an answer or its timeouts run out"
        );
    }
}

#[cfg(test)]
mod tests;
