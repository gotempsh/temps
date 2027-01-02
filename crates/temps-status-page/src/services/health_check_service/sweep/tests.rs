// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests of the uptime-monitor sweep: what a claim takes, that two claimants
//! never take the same monitor, how many statements and probes a sweep costs,
//! and what happens to monitors that change while they wait.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::SubsecRound;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, PaginatorTrait, Set};
use temps_entities::{environments, status_checks};

use super::super::tests::{seed_project_and_environment, test_config_service, NeverJobQueue};
use super::*;
use crate::services::checks::spec::{CheckRequest, CheckSpec, HttpCheck, StoredCheck, Target};
use crate::services::checks::{NoNodeLocations, ProbeOutcome, TargetChecks, TargetProber};
use crate::services::types::normalize_check_interval_seconds;

struct Fixture {
    test_db: temps_test_utils::TestDatabase,
    db: Arc<DatabaseConnection>,
    project_id: i32,
    environment_id: i32,
}

/// A migrated database with one project and one environment, or `None`
/// without a container runtime.
async fn fixture(slug: &str, on_demand: bool) -> Option<Fixture> {
    let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
        println!("Docker not available, skipping");
        return None;
    };
    let db = test_db.connection_arc();
    let (project, environment) = seed_project_and_environment(&db, slug, on_demand).await;
    Some(Fixture {
        test_db,
        db,
        project_id: project.id,
        environment_id: environment.id,
    })
}

/// A sweep instant the database stores exactly: `timestamptz` keeps
/// microseconds, and a stamp compared with a finer reading is off by one.
fn sweep_instant() -> temps_core::UtcDateTime {
    Utc::now().trunc_subsecs(3)
}

fn seconds(seconds: i64) -> chrono::Duration {
    chrono::Duration::seconds(seconds)
}

/// An environment monitor with the given schedule. The claim tests never
/// probe it: only its row matters.
async fn environment_monitor(
    fx: &Fixture,
    name: &str,
    check_interval_seconds: i32,
    next_check_at: Option<temps_core::UtcDateTime>,
) -> status_monitors::Model {
    status_monitors::ActiveModel {
        project_id: Set(fx.project_id),
        environment_id: Set(Some(fx.environment_id)),
        name: Set(name.to_string()),
        monitor_type: Set("web".to_string()),
        check_interval_seconds: Set(check_interval_seconds),
        is_active: Set(true),
        next_check_at: Set(next_check_at),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(fx.db.as_ref())
    .await
    .expect("environment monitor")
}

fn target_of(n: usize) -> String {
    format!("https://target-{n}.example.test/")
}

/// A monitor for a target outside Temps: the test's prober decides how its
/// probe goes, with no network involved.
async fn target_monitor(
    fx: &Fixture,
    n: usize,
    next_check_at: Option<temps_core::UtcDateTime>,
) -> status_monitors::Model {
    let spec = CheckSpec::Http(HttpCheck::default());
    let kind = spec.kind().as_str().to_string();
    let stored = StoredCheck {
        spec,
        header_names: Vec::new(),
        has_body: false,
    };
    status_monitors::ActiveModel {
        project_id: Set(fx.project_id),
        environment_id: Set(None),
        name: Set(format!("target {n}")),
        monitor_type: Set(kind.clone()),
        check_interval_seconds: Set(60),
        is_active: Set(true),
        next_check_at: Set(next_check_at),
        check_kind: Set(kind),
        target: Set(Some(target_of(n))),
        check_spec: Set(Some(serde_json::to_value(stored).expect("stored check"))),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(fx.db.as_ref())
    .await
    .expect("target monitor")
}

/// Answers "up" after `delay`, once `gate` (if any) lets it through, and
/// counts how many probes run at once.
struct TestProber {
    delay: Duration,
    gate: Option<Arc<Semaphore>>,
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    started: Mutex<Vec<String>>,
}

impl TestProber {
    fn answering_after(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            delay,
            gate: None,
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            started: Mutex::new(Vec::new()),
        })
    }

    /// Every probe waits until the test adds a permit to the returned gate.
    fn gated() -> (Arc<Self>, Arc<Semaphore>) {
        let gate = Arc::new(Semaphore::new(0));
        let prober = Arc::new(Self {
            delay: Duration::ZERO,
            gate: Some(gate.clone()),
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            started: Mutex::new(Vec::new()),
        });
        (prober, gate)
    }

    fn started(&self) -> Vec<String> {
        self.started.lock().expect("started lock").clone()
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl TargetProber for TestProber {
    async fn probe(
        &self,
        _spec: &CheckSpec,
        target: &Target,
        _request: &CheckRequest,
    ) -> ProbeOutcome {
        self.started
            .lock()
            .expect("started lock")
            .push(target.stored());
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            if let Ok(permit) = gate.acquire().await {
                permit.forget();
            }
        }
        tokio::time::sleep(self.delay).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        ProbeOutcome::up(self.delay)
    }
}

impl HealthCheckService {
    fn with_sweep_limits(mut self, limits: SweepLimits) -> Self {
        self.probe_slots = ProbeSlots::new(limits);
        self
    }
}

/// A service on `db` whose target monitors are probed by `prober`.
fn service(
    fx: &Fixture,
    db: Arc<DatabaseConnection>,
    prober: Arc<dyn TargetProber>,
    limits: SweepLimits,
) -> HealthCheckService {
    let checks = Arc::new(TargetChecks::new(
        Arc::new(temps_core::EncryptionService::new_from_password(
            "sweep-tests",
        )),
        prober,
        Arc::new(NoNodeLocations),
    ));
    HealthCheckService::new(
        db.clone(),
        test_config_service(&db, &fx.test_db.database_url),
        Arc::new(NeverJobQueue),
        checks,
    )
    .expect("test HTTP client should build")
    .with_sweep_limits(limits)
}

async fn reload(db: &DatabaseConnection, monitor_id: i32) -> Option<status_monitors::Model> {
    status_monitors::Entity::find_by_id(monitor_id)
        .one(db)
        .await
        .expect("reload monitor")
}

async fn stored_checks(db: &DatabaseConnection, monitor_id: i32) -> u64 {
    status_checks::Entity::find()
        .filter(status_checks::Column::MonitorId.eq(monitor_id))
        .count(db)
        .await
        .expect("count checks")
}

/// The ids a claim at `sweep_now` takes, up to 500.
async fn claim_ids(db: &DatabaseConnection, sweep_now: temps_core::UtcDateTime) -> Vec<i32> {
    HealthCheckService::claim_due_monitors(db, sweep_now, 500)
        .await
        .expect("claim")
        .into_iter()
        .map(|claimed| claimed.monitor.id)
        .collect()
}

/// Wait until `done` holds, for at most 30 seconds.
async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn a_sweep_that_runs_on_claims_as_of_the_latest_tick_that_has_passed() {
    let period = Duration::from_secs(15);
    let tick = Instant::now();
    let at = |secs: u64| tick + Duration::from_secs(secs);

    assert_eq!(latest_sweep_instant(tick, tick, period), tick);
    assert_eq!(latest_sweep_instant(tick, at(14), period), tick);
    assert_eq!(latest_sweep_instant(tick, at(15), period), at(15));
    assert_eq!(latest_sweep_instant(tick, at(44), period), at(30));
    assert_eq!(latest_sweep_instant(tick, at(3_600), period), at(3_600));
    // A clock reading from before the tick never moves the sweep back.
    assert_eq!(latest_sweep_instant(at(15), tick, period), at(15));
}

/// A sweep that starts late still measures from the time its tick was
/// scheduled, so the stamps it writes stay on the grid.
#[tokio::test]
async fn a_late_sweep_is_measured_from_its_scheduled_tick() {
    let tick = Instant::now() - Duration::from_secs(2);
    let before = Utc::now();
    let scheduled = HealthCheckService::scheduled_wall_time(tick);
    let after = Utc::now();

    assert!(
        scheduled <= before - seconds(2) + chrono::Duration::milliseconds(50),
        "a tick 2s late must be dated 2s back: {scheduled} vs {before}"
    );
    assert!(
        scheduled >= after - seconds(2) - chrono::Duration::milliseconds(50),
        "and not further: {scheduled} vs {after}"
    );

    // A tick not yet late is dated now.
    let on_time = HealthCheckService::scheduled_wall_time(Instant::now());
    assert!((Utc::now() - on_time).num_milliseconds().abs() < 50);
}

#[tokio::test]
async fn a_probe_that_answers_in_time_never_takes_a_slow_slot() {
    let running = Arc::new(Semaphore::new(1));
    let slow = Arc::new(Semaphore::new(1));
    let slot = running.clone().try_acquire_owned().expect("slot");

    let answer = in_a_probe_slot(
        async { 7 },
        slot,
        Some(slow.clone()),
        Duration::from_secs(30),
    )
    .await;

    assert_eq!(answer, 7);
    assert_eq!(running.available_permits(), 1, "the slot is given back");
    assert_eq!(slow.available_permits(), 1);
}

#[tokio::test]
async fn a_slow_probe_gives_its_slot_back_while_slow_slots_remain() {
    let running = Arc::new(Semaphore::new(1));
    let slow = Arc::new(Semaphore::new(1));
    let slot = running.clone().try_acquire_owned().expect("slot");
    let (answer, answered) = tokio::sync::oneshot::channel::<u8>();

    let probe = tokio::spawn(in_a_probe_slot(
        async move { answered.await.unwrap_or_default() },
        slot,
        Some(slow.clone()),
        Duration::from_millis(20),
    ));

    eventually("the slow probe frees its slot", || {
        running.available_permits() == 1
    })
    .await;
    assert_eq!(slow.available_permits(), 0, "it waits in a slow slot");

    answer.send(7).expect("probe is waiting");
    assert_eq!(probe.await.expect("probe"), 7);
    assert_eq!(slow.available_permits(), 1, "the slow slot is given back");
    assert_eq!(running.available_permits(), 1);
}

#[tokio::test]
async fn a_slow_probe_keeps_its_slot_when_every_slow_slot_is_taken() {
    let running = Arc::new(Semaphore::new(1));
    let slow = Arc::new(Semaphore::new(0));
    let slot = running.clone().try_acquire_owned().expect("slot");
    let (answer, answered) = tokio::sync::oneshot::channel::<u8>();

    let probe = tokio::spawn(in_a_probe_slot(
        async move { answered.await.unwrap_or_default() },
        slot,
        Some(slow.clone()),
        Duration::from_millis(20),
    ));

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        running.available_permits(),
        0,
        "with no slow slot left the probe must keep its own, or nothing bounds the probes in flight"
    );

    answer.send(7).expect("probe is waiting");
    assert_eq!(probe.await.expect("probe"), 7);
    assert_eq!(running.available_permits(), 1);
}

#[tokio::test]
async fn a_slow_probe_with_no_slow_slots_to_move_to_keeps_its_slot() {
    let running = Arc::new(Semaphore::new(1));
    let slot = running.clone().try_acquire_owned().expect("slot");
    let (answer, answered) = tokio::sync::oneshot::channel::<u8>();

    let probe = tokio::spawn(in_a_probe_slot(
        async move { answered.await.unwrap_or_default() },
        slot,
        None,
        Duration::from_millis(20),
    ));

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(running.available_permits(), 0, "the probe keeps its slot");

    answer.send(7).expect("probe is waiting");
    assert_eq!(probe.await.expect("probe"), 7);
    assert_eq!(running.available_permits(), 1);
}

/// Claiming a monitor pushes `next_check_at` out by the monitor's **own**
/// interval, as `normalize_check_interval_seconds` reads it, and leaves
/// `updated_at` alone.
#[tokio::test]
async fn a_claim_stamps_each_monitor_with_its_own_interval() {
    let Some(fx) = fixture("claim-stamp", false).await else {
        return;
    };
    // Below the floor, unset, on the floor, off the sweep grid, and long.
    let intervals = [-120, 0, 1, 29, 30, 31, 600];
    let mut monitors = Vec::new();
    for interval in intervals {
        monitors
            .push(environment_monitor(&fx, &format!("every {interval}s"), interval, None).await);
    }

    let sweep_now = sweep_instant();
    let claimed = HealthCheckService::claim_due_monitors(fx.db.as_ref(), sweep_now, 500)
        .await
        .expect("claim");
    assert_eq!(claimed.len(), intervals.len(), "a fresh monitor is due");

    for monitor in &monitors {
        let stored = reload(fx.db.as_ref(), monitor.id).await.expect("monitor");
        let returned = claimed
            .iter()
            .find(|claimed| claimed.monitor.id == monitor.id)
            .expect("claimed");
        let expected = i64::from(normalize_check_interval_seconds(
            monitor.check_interval_seconds,
        ));
        assert_eq!(
            stored.next_check_at,
            Some(sweep_now + seconds(expected)),
            "a monitor stored with {}s is next due {expected}s after the sweep",
            monitor.check_interval_seconds
        );
        assert_eq!(
            returned.monitor.next_check_at, stored.next_check_at,
            "the claim returns the row as it left it"
        );
        assert_eq!(
            stored.updated_at, monitor.updated_at,
            "claiming must not move updated_at: the result writers compare it with the claimed snapshot"
        );
        assert_eq!(returned.monitor.updated_at, monitor.updated_at);
        assert!(returned.probe);
    }

    assert!(
        claim_ids(fx.db.as_ref(), sweep_now + seconds(15))
            .await
            .is_empty(),
        "a claimed monitor is not due again on the next sweep"
    );
}

/// The sweep asks the database for the monitors whose turn it is, not for
/// every active monitor.
#[tokio::test]
async fn a_claim_takes_only_active_monitors_that_are_due() {
    let Some(fx) = fixture("claim-due-only", false).await else {
        return;
    };
    let sweep_now = sweep_instant();
    let never_scheduled = environment_monitor(&fx, "never scheduled", 60, None).await;
    let overdue = environment_monitor(&fx, "overdue", 60, Some(sweep_now - seconds(90))).await;
    let later = environment_monitor(&fx, "due later", 60, Some(sweep_now + seconds(30))).await;
    let paused = environment_monitor(&fx, "paused", 60, Some(sweep_now - seconds(90))).await;
    status_monitors::Entity::update_many()
        .col_expr(status_monitors::Column::IsActive, Expr::value(false))
        .filter(status_monitors::Column::Id.eq(paused.id))
        .exec(fx.db.as_ref())
        .await
        .expect("pause");

    let claimed: BTreeSet<i32> = claim_ids(fx.db.as_ref(), sweep_now)
        .await
        .into_iter()
        .collect();

    assert_eq!(claimed, BTreeSet::from([never_scheduled.id, overdue.id]));
    let later_now = reload(fx.db.as_ref(), later.id).await.expect("monitor");
    assert_eq!(later_now.next_check_at, later.next_check_at, "left alone");
    let paused_now = reload(fx.db.as_ref(), paused.id).await.expect("monitor");
    assert_eq!(paused_now.next_check_at, paused.next_check_at, "left alone");
}

/// A capped claim takes the monitors that have waited longest and leaves the
/// rest due, so a backlog is worked off in order and nothing starves.
#[tokio::test]
async fn a_capped_claim_takes_the_most_overdue_monitors_first() {
    let Some(fx) = fixture("claim-order", false).await else {
        return;
    };
    let sweep_now = sweep_instant();
    let a_minute_late =
        environment_monitor(&fx, "1m late", 60, Some(sweep_now - seconds(60))).await;
    let an_hour_late =
        environment_monitor(&fx, "1h late", 60, Some(sweep_now - seconds(3_600))).await;
    let just_due = environment_monitor(&fx, "just due", 60, Some(sweep_now)).await;
    let never_scheduled = environment_monitor(&fx, "never scheduled", 60, None).await;

    let claim = |limit: usize| {
        let db = fx.db.clone();
        async move {
            HealthCheckService::claim_due_monitors(db.as_ref(), sweep_now, limit)
                .await
                .expect("claim")
                .into_iter()
                .map(|claimed| claimed.monitor.id)
                .collect::<BTreeSet<i32>>()
        }
    };

    assert_eq!(
        claim(2).await,
        BTreeSet::from([never_scheduled.id, an_hour_late.id]),
        "never scheduled, then the longest overdue"
    );
    assert_eq!(claim(1).await, BTreeSet::from([a_minute_late.id]));
    assert_eq!(claim(5).await, BTreeSet::from([just_due.id]), "the rest");
    assert!(claim(5).await.is_empty());
}

/// Reproduces #2458: a monitor configured for 30s was probed every 45s, one
/// sweep late, because its next due time was measured from a clock reading
/// taken after the sweep's instant. The sweep exactly one interval later must
/// take it again, and the one before that must not.
#[tokio::test]
async fn a_monitor_is_due_again_exactly_one_interval_after_the_sweep_that_claimed_it() {
    let Some(fx) = fixture("due-cadence", false).await else {
        return;
    };
    let interval = 30;
    let monitor = environment_monitor(&fx, "thirty second monitor", interval, None).await;

    // The sweep reads the clock once, and gets to its claim measurably later.
    let sweep_now = sweep_instant();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(claim_ids(fx.db.as_ref(), sweep_now).await, vec![monitor.id]);

    let next_sweep = sweep_now + seconds(i64::from(interval));
    let early_sweep = next_sweep
        - chrono::Duration::from_std(SCHEDULER_SWEEP_INTERVAL)
            .expect("the sweep interval fits in a chrono duration");
    assert!(
        claim_ids(fx.db.as_ref(), early_sweep).await.is_empty(),
        "a {interval}s monitor must not be probed a sweep early"
    );
    assert_eq!(
        claim_ids(fx.db.as_ref(), next_sweep).await,
        vec![monitor.id],
        "a {interval}s monitor must be due again {interval}s after the sweep that claimed it, not a sweep later"
    );
}

/// A monitor that comes due a few milliseconds after the sweep's own clock
/// reading is probed by that sweep rather than left for the next one. Timer
/// jitter puts rows exactly there, and so does every stamp written outside a
/// sweep (`schedule_next_check`, which reads the clock at an arbitrary
/// moment); without the tolerance each of those costs a full
/// [`SCHEDULER_SWEEP_INTERVAL`]. A row due past the tolerance waits for its
/// own tick, so nothing is probed meaningfully early.
#[tokio::test]
async fn a_monitor_due_just_after_the_sweep_clock_is_still_claimed_by_that_sweep() {
    let Some(fx) = fixture("due-tolerance", false).await else {
        return;
    };
    let sweep_now = sweep_instant();
    let jittered = environment_monitor(
        &fx,
        "due 5ms from now",
        60,
        Some(sweep_now + chrono::Duration::milliseconds(5)),
    )
    .await;
    let later = environment_monitor(
        &fx,
        "due just past the tolerance",
        60,
        Some(sweep_now + chrono::Duration::milliseconds(SCHEDULER_DUE_TOLERANCE_MS + 500)),
    )
    .await;

    let claimed = claim_ids(fx.db.as_ref(), sweep_now).await;

    assert!(
        claimed.contains(&jittered.id),
        "a monitor due inside the tolerance must be probed by this sweep, not a whole sweep later"
    );
    assert!(
        !claimed.contains(&later.id),
        "a monitor due past the tolerance must wait for its own tick, not be probed early"
    );
}

/// The cadence over several sweeps, which is what the issue measured:
/// consecutive probes of a 30s monitor are 30s apart, not 45s. Walks a
/// logical sweep grid rather than waiting three real minutes. Each sweep's
/// instant is off the exact grid by a few milliseconds, as the wall clock
/// drifts from the monotonic one the ticks run on; a strict comparison
/// slipped a monitor a whole sweep on that alone.
///
/// An interval that is not a multiple of the sweep runs at the next tick
/// after it (31s and 35s every 45s, 46s and 50s every 60s, 61s every 75s),
/// never on the tick before it.
#[tokio::test]
async fn consecutive_sweeps_probe_a_monitor_at_its_configured_interval() {
    let Some(fx) = fixture("due-grid", false).await else {
        return;
    };
    let sweep_secs = i64::try_from(SCHEDULER_SWEEP_INTERVAL.as_secs())
        .expect("the sweep interval fits in an i64 of seconds");

    // Offset of each sweep's instant from the exact grid, cycling. A later
    // sweep landing earlier than the one that claimed the row is the case a
    // strict `next_check_at <= now` comparison missed.
    let jitter_ms = [40_i64, 2, 25, 0, 12];

    for interval in [30_i32, 45, 60, 31, 35, 46, 50, 61] {
        let monitor = environment_monitor(&fx, &format!("every {interval}s"), interval, None).await;

        // A fixed 15s grid, as `tokio::time::interval` drives it.
        let start = sweep_instant();
        let mut probe_ticks = Vec::new();
        for tick in 0..13_i64 {
            let jitter = jitter_ms[usize::try_from(tick).unwrap_or(0) % jitter_ms.len()];
            let sweep_now =
                start + seconds(tick * sweep_secs) + chrono::Duration::milliseconds(jitter);
            if claim_ids(fx.db.as_ref(), sweep_now)
                .await
                .contains(&monitor.id)
            {
                probe_ticks.push(tick);
            }
        }

        let gaps: Vec<i64> = probe_ticks
            .windows(2)
            .map(|pair| (pair[1] - pair[0]) * sweep_secs)
            .collect();
        assert!(
            gaps.len() >= 2,
            "a {interval}s monitor must be probed repeatedly over 180s, got ticks {probe_ticks:?}"
        );
        // The configured interval rounded up to the sweep grid: exact for
        // multiples of the sweep, the next tick after it otherwise.
        let expected = (i64::from(interval) + sweep_secs - 1) / sweep_secs * sweep_secs;
        assert!(
            gaps.iter().all(|gap| *gap == expected),
            "a {interval}s monitor must be probed every {expected}s, got gaps {gaps:?}"
        );

        // Leave the row out of the next interval's sweeps.
        status_monitors::Entity::delete_by_id(monitor.id)
            .exec(fx.db.as_ref())
            .await
            .expect("delete");
    }
}

/// The interval is read by the statement that stamps it. The sweep used to
/// read the row first and claim it with a compare-and-swap on what it had
/// read, which an edit in between had to defeat; now there is no in between.
#[tokio::test]
async fn a_claim_uses_the_interval_and_the_row_as_they_are_when_it_claims() {
    let Some(fx) = fixture("claim-interval", false).await else {
        return;
    };
    let created = environment_monitor(&fx, "rescheduled monitor", 3_600, None).await;
    // An edit, as `MonitorService::update_monitor` writes it.
    tokio::time::sleep(Duration::from_millis(5)).await;
    status_monitors::Entity::update_many()
        .col_expr(
            status_monitors::Column::CheckIntervalSeconds,
            Expr::value(30),
        )
        .col_expr(status_monitors::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(status_monitors::Column::Id.eq(created.id))
        .exec(fx.db.as_ref())
        .await
        .expect("edit");
    let edited = reload(fx.db.as_ref(), created.id).await.expect("monitor");
    assert_ne!(edited.updated_at, created.updated_at);

    let sweep_now = sweep_instant();
    let claimed = HealthCheckService::claim_due_monitors(fx.db.as_ref(), sweep_now, 500)
        .await
        .expect("claim");

    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].monitor.check_interval_seconds, 30);
    assert_eq!(
        claimed[0].monitor.next_check_at,
        Some(sweep_now + seconds(30)),
        "stamped from the interval the monitor has now"
    );
    assert_eq!(
        claimed[0].monitor.updated_at, edited.updated_at,
        "the probe runs from the row as it is, so its result is not discarded as stale"
    );
}

/// A monitor of an environment that scales to zero is claimed, so it drops
/// out of the next sweeps, and never probed: a health check through the
/// proxy resets the idle timer and the environment would never stop.
#[tokio::test]
async fn a_monitor_of_an_on_demand_environment_is_claimed_but_never_probed() {
    let Some(fx) = fixture("claim-ondemand", true).await else {
        return;
    };
    let monitor = environment_monitor(&fx, "on-demand monitor", 60, None).await;
    let prober = TestProber::answering_after(Duration::ZERO);
    let service = service(&fx, fx.db.clone(), prober, SweepLimits::default());

    service
        .run_all_checks()
        .await
        .expect("sweep with only an on-demand monitor should succeed");

    let stored = reload(fx.db.as_ref(), monitor.id).await.expect("monitor");
    assert!(
        stored.next_check_at.is_some(),
        "an on-demand monitor must be stamped even though it is not probed"
    );
    assert_eq!(
        stored_checks(fx.db.as_ref(), monitor.id).await,
        0,
        "on-demand environments must never be probed by the sweep"
    );
    assert!(
        claim_ids(fx.db.as_ref(), Utc::now()).await.is_empty(),
        "the on-demand monitor must drop out of the next sweep"
    );

    // What the sweep went by: the claim marks it as not to be probed.
    status_monitors::Entity::update_many()
        .col_expr(
            status_monitors::Column::NextCheckAt,
            Expr::value(Option::<temps_core::UtcDateTime>::None),
        )
        .filter(status_monitors::Column::Id.eq(monitor.id))
        .exec(fx.db.as_ref())
        .await
        .expect("make due");
    let target = target_monitor(&fx, 1, None).await;
    let claimed = HealthCheckService::claim_due_monitors(fx.db.as_ref(), Utc::now(), 500)
        .await
        .expect("claim");
    let probe_of = |id: i32| {
        claimed
            .iter()
            .find(|claimed| claimed.monitor.id == id)
            .map(|claimed| claimed.probe)
    };
    assert_eq!(probe_of(monitor.id), Some(false));
    assert_eq!(
        probe_of(target.id),
        Some(true),
        "a monitor with no environment is probed"
    );
}

/// An environment whose stored configuration cannot be read stops only its
/// own monitor from being probed, not the batch it was claimed in.
#[tokio::test]
async fn an_unreadable_environment_configuration_holds_back_only_its_own_monitor() {
    let Some(fx) = fixture("claim-unreadable", false).await else {
        return;
    };
    let broken = environment_monitor(&fx, "unreadable environment", 60, None).await;
    let neighbour = target_monitor(&fx, 1, None).await;
    environments::Entity::update_many()
        .col_expr(
            environments::Column::DeploymentConfig,
            Expr::cust("'\"not a configuration\"'::jsonb"),
        )
        .filter(environments::Column::Id.eq(fx.environment_id))
        .exec(fx.db.as_ref())
        .await
        .expect("corrupt the configuration");

    let claimed = HealthCheckService::claim_due_monitors(fx.db.as_ref(), Utc::now(), 500)
        .await
        .expect("the claim itself succeeds");

    let probe_of = |id: i32| {
        claimed
            .iter()
            .find(|claimed| claimed.monitor.id == id)
            .map(|claimed| claimed.probe)
    };
    assert_eq!(probe_of(broken.id), Some(false));
    assert_eq!(probe_of(neighbour.id), Some(true));
}

/// Two control planes on one database: every due monitor is claimed by
/// exactly one of them, however their statements interleave.
#[tokio::test]
async fn two_instances_sweeping_one_database_probe_each_monitor_once() {
    let Some(fx) = fixture("claim-two-instances", false).await else {
        return;
    };
    const MONITORS: usize = 60;
    let mut expected = BTreeSet::new();
    for n in 0..MONITORS {
        target_monitor(&fx, n, None).await;
        expected.insert(target_of(n));
    }
    let other_connection = Arc::new(
        sea_orm::Database::connect(&fx.test_db.database_url)
            .await
            .expect("a second connection pool"),
    );
    // Small batches, so each instance issues many claims while the other does.
    let limits = SweepLimits {
        claim_batch: 7,
        ..SweepLimits::default()
    };
    let prober = TestProber::answering_after(Duration::from_millis(2));
    let first = service(&fx, fx.db.clone(), prober.clone(), limits);
    let second = service(&fx, other_connection, prober.clone(), limits);

    let sweep_now = sweep_instant();
    let (first_swept, second_swept) = tokio::join!(
        first.run_checks_due_at(sweep_now),
        second.run_checks_due_at(sweep_now)
    );
    first_swept.expect("first instance");
    second_swept.expect("second instance");

    let started = prober.started();
    assert_eq!(
        started.len(),
        MONITORS,
        "every monitor is probed once, none twice: {started:?}"
    );
    assert_eq!(started.into_iter().collect::<BTreeSet<_>>(), expected);
    let stored = status_checks::Entity::find()
        .count(fx.db.as_ref())
        .await
        .expect("count checks");
    assert_eq!(stored, MONITORS as u64);
}

/// The claim is one statement whatever the number of due monitors, up to the
/// batch size. It used to be one `SELECT` plus one `UPDATE` per due monitor.
#[tokio::test]
async fn the_statements_of_a_sweep_do_not_grow_with_the_monitors_that_are_due() {
    let Some(fx) = fixture("claim-statements", false).await else {
        return;
    };
    let statements = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut counted = sea_orm::Database::connect(&fx.test_db.database_url)
        .await
        .expect("a connection that counts its statements");
    let sink = statements.clone();
    counted.set_metric_callback(move |info| {
        sink.lock()
            .expect("statement lock")
            .push(info.statement.sql.clone());
    });
    let counted = Arc::new(counted);
    let claims = || {
        let mut seen = statements.lock().expect("statement lock");
        let claims = seen
            .iter()
            .filter(|sql| sql.contains("FOR UPDATE SKIP LOCKED"))
            .count();
        let stamps_one_by_one = seen
            .iter()
            .filter(|sql| sql.contains(r#"UPDATE "status_monitors" SET "next_check_at""#))
            .count();
        seen.clear();
        (claims, stamps_one_by_one)
    };
    let sweep = |claim_batch: usize| {
        let service = service(
            &fx,
            counted.clone(),
            TestProber::answering_after(Duration::ZERO),
            SweepLimits {
                claim_batch,
                ..SweepLimits::default()
            },
        );
        async move { service.run_all_checks().await.expect("sweep") }
    };

    for n in 0..3 {
        target_monitor(&fx, n, None).await;
    }
    sweep(200).await;
    assert_eq!(claims(), (1, 0), "3 due monitors");

    for n in 3..153 {
        target_monitor(&fx, n, None).await;
    }
    sweep(200).await;
    assert_eq!(claims(), (1, 0), "150 due monitors, the same one statement");

    // Past the batch size it is one statement per batch: three full ones and
    // the short one that tells the sweep nothing else is due.
    status_monitors::Entity::update_many()
        .col_expr(
            status_monitors::Column::NextCheckAt,
            Expr::value(Option::<temps_core::UtcDateTime>::None),
        )
        .exec(fx.db.as_ref())
        .await
        .expect("make every monitor due again");
    sweep(50).await;
    assert_eq!(claims(), (4, 0), "153 due monitors in batches of 50");

    sweep(200).await;
    assert_eq!(claims(), (1, 0), "nothing due is still one statement");
}

/// Probes that take longer than the tick: the scheduler used to start a new
/// sweep on every tick, each with ten probe slots of its own, so monitors that
/// came due while a sweep was busy were probed beside it. Now they wait for
/// one of the same slots.
#[tokio::test]
async fn sweeps_do_not_overlap_when_probes_outlast_the_tick() {
    let Some(fx) = fixture("sweep-no-overlap", false).await else {
        return;
    };
    const WAVES: usize = 3;
    const PER_WAVE: usize = 12;
    let limits = SweepLimits {
        interval: Duration::from_millis(100),
        // No allowance for slow probes: ten slots, as one sweep used to have.
        slow_probes: 0,
        ..SweepLimits::default()
    };
    // Each wave comes due while the probes of the one before are in flight.
    let start = sweep_instant();
    for wave in 0..WAVES {
        for n in 0..PER_WAVE {
            let due = start + seconds(i64::try_from(wave).unwrap_or(0));
            target_monitor(&fx, wave * PER_WAVE + n, Some(due)).await;
        }
    }
    let prober = TestProber::answering_after(Duration::from_millis(1_200));
    let service = Arc::new(service(&fx, fx.db.clone(), prober.clone(), limits));

    let sweeps = tokio::spawn(service.clone().run_sweeps());
    let total = WAVES * PER_WAVE;
    eventually("every monitor was probed", || {
        prober.started().len() >= total
    })
    .await;
    let db = fx.db.clone();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let stored = status_checks::Entity::find()
            .count(db.as_ref())
            .await
            .expect("count checks");
        if stored >= total as u64 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "only {stored} checks were stored"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // A few more ticks: nothing is due, so nothing more may be probed.
    tokio::time::sleep(Duration::from_millis(400)).await;
    sweeps.abort();

    assert_eq!(
        prober.peak(),
        limits.probes,
        "the probes in flight reach the slots and never pass them"
    );
    let started = prober.started();
    assert_eq!(started.len(), total, "no monitor was probed twice");
    assert_eq!(started.into_iter().collect::<BTreeSet<_>>().len(), total);
}

/// A tick that comes while a sweep is still handing out its batch starts
/// nothing: what is not in that batch stays due in the database, unclaimed,
/// instead of queueing in this process behind the busy probe slots. Every tick
/// used to claim everything that was due, whether or not a probe could start.
#[tokio::test]
async fn a_tick_that_comes_while_a_sweep_is_handing_out_work_claims_nothing() {
    let Some(fx) = fixture("sweep-tick-skipped", false).await else {
        return;
    };
    const MONITORS: usize = 20;
    let limits = SweepLimits {
        interval: Duration::from_millis(50),
        claim_batch: 4,
        probes: 1,
        slow_probes: 0,
        ..SweepLimits::default()
    };
    for n in 0..MONITORS {
        target_monitor(&fx, n, None).await;
    }
    let (prober, gate) = TestProber::gated();
    let service = Arc::new(service(&fx, fx.db.clone(), prober.clone(), limits));
    let claimed = || async {
        status_monitors::Entity::find()
            .filter(status_monitors::Column::NextCheckAt.is_not_null())
            .count(fx.db.as_ref())
            .await
            .expect("count claimed monitors")
    };

    let sweeps = tokio::spawn(service.clone().run_sweeps());
    eventually("the first probe is in flight", || {
        prober.started().len() == 1
    })
    .await;
    // Ten more ticks pass while that probe holds the only slot.
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(prober.started().len(), 1, "one slot, one probe");
    assert_eq!(
        claimed().await,
        limits.claim_batch as u64,
        "only the batch being handed out is claimed; the rest is still due"
    );

    // Once probes answer, the same sweep works through everything.
    gate.add_permits(MONITORS);
    eventually("every monitor was probed", || {
        prober.started().len() >= MONITORS
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    sweeps.abort();

    let started = prober.started();
    assert_eq!(started.len(), MONITORS, "no monitor was probed twice");
    assert_eq!(claimed().await, MONITORS as u64);
}

/// Probes that hang move aside after a while so healthy monitors are not held
/// up, and the allowance for them is a hard limit: running and slow slots
/// together bound the probes in flight, whatever is due.
#[tokio::test]
async fn slow_probes_wait_beside_the_running_ones_up_to_their_own_limit() {
    let Some(fx) = fixture("sweep-slow-probes", false).await else {
        return;
    };
    let limits = SweepLimits {
        interval: Duration::from_millis(100),
        claim_batch: 4,
        probes: 2,
        slow_after: Duration::from_millis(100),
        slow_probes: 3,
    };
    const MONITORS: usize = 12;
    for n in 0..MONITORS {
        target_monitor(&fx, n, None).await;
    }
    let prober = TestProber::answering_after(Duration::from_millis(900));
    let service = service(&fx, fx.db.clone(), prober.clone(), limits);

    service
        .run_checks_due_at(sweep_instant())
        .await
        .expect("sweep");

    assert_eq!(
        prober.peak(),
        limits.probes + limits.slow_probes,
        "more than the running slots, never more than running and slow slots together"
    );
    assert_eq!(prober.started().len(), MONITORS);
    let stored = status_checks::Entity::find()
        .count(fx.db.as_ref())
        .await
        .expect("count checks");
    assert_eq!(stored, MONITORS as u64);
}

/// Make `monitor` one that is also checked from the worker nodes.
async fn probed_from_nodes(fx: &Fixture, monitor: status_monitors::Model) {
    let mut from_nodes: status_monitors::ActiveModel = monitor.into();
    from_nodes.probe_from_nodes = Set(true);
    from_nodes
        .update(fx.db.as_ref())
        .await
        .expect("probe from nodes");
}

/// A monitor probed from worker nodes asks every node while its check runs,
/// and a node refuses checks beyond its own limit. However slow they are and
/// however many slow slots are free, no more of them are checked at once than
/// there are running slots.
#[tokio::test]
async fn no_more_node_probed_monitors_are_checked_at_once_than_there_are_running_slots() {
    let Some(fx) = fixture("sweep-node-probes", false).await else {
        return;
    };
    let limits = SweepLimits {
        interval: Duration::from_millis(100),
        claim_batch: 4,
        probes: 2,
        slow_after: Duration::from_millis(100),
        slow_probes: 10,
    };
    const MONITORS: usize = 8;
    for n in 0..MONITORS {
        let monitor = target_monitor(&fx, n, None).await;
        probed_from_nodes(&fx, monitor).await;
    }
    let prober = TestProber::answering_after(Duration::from_millis(400));
    let service = service(&fx, fx.db.clone(), prober.clone(), limits);

    service
        .run_checks_due_at(sweep_instant())
        .await
        .expect("sweep");

    assert_eq!(
        prober.peak(),
        limits.probes,
        "slow node-probed monitors must not be checked beside each other past the running slots"
    );
    assert_eq!(prober.started().len(), MONITORS);
}

/// Slow node-probed monitors are not parked beside the running slots, where
/// they could still be waiting when they come due again. While they hold the
/// running slots the sweep claims nothing beyond the batch it has in hand:
/// the monitors after that stay due in the database, and every monitor is
/// probed once.
#[tokio::test]
async fn monitors_behind_slow_node_probed_ones_stay_unclaimed_until_a_slot_is_free() {
    let Some(fx) = fixture("sweep-node-probes-behind", false).await else {
        return;
    };
    let limits = SweepLimits {
        interval: Duration::from_millis(100),
        claim_batch: 2,
        probes: 2,
        slow_after: Duration::from_millis(50),
        slow_probes: 10,
    };
    // Claimed in this order: two checked from the nodes, then four that are not.
    for n in 0..2 {
        let monitor = target_monitor(&fx, n, None).await;
        probed_from_nodes(&fx, monitor).await;
    }
    let mut behind = Vec::new();
    for n in 2..6 {
        behind.push(target_monitor(&fx, n, None).await.id);
    }
    let (prober, gate) = TestProber::gated();
    let service = Arc::new(service(&fx, fx.db.clone(), prober.clone(), limits));

    let sweeping = {
        let service = service.clone();
        tokio::spawn(async move { service.run_checks_due_at(sweep_instant()).await })
    };
    eventually("both node-probed monitors are being checked", || {
        prober.started().len() == 2
    })
    .await;
    // Long past the point where a probe counts as slow.
    tokio::time::sleep(limits.slow_after * 10).await;

    assert_eq!(
        prober.started().len(),
        2,
        "no monitor is probed while the node-probed ones hold the running slots"
    );
    // The next batch of two is claimed and waits for a slot; the two after
    // it are not claimed.
    for id in &behind[2..] {
        let monitor = reload(fx.db.as_ref(), *id).await.expect("monitor");
        assert_eq!(
            monitor.next_check_at, None,
            "a monitor past the batch in hand must stay unclaimed"
        );
    }

    gate.add_permits(6);
    sweeping.await.expect("sweep task").expect("sweep");
    let mut started = prober.started();
    assert_eq!(started.len(), 6, "every monitor is probed once");
    started.sort();
    started.dedup();
    assert_eq!(started.len(), 6);
}

/// Handing out the last of what was due can take longer than a tick without
/// anything being late for the next one: that is not a backlog, and it is not
/// reported as one.
#[tokio::test]
async fn a_short_batch_that_outlasts_the_tick_is_not_reported_as_running_behind() {
    let Some(fx) = fixture("sweep-no-false-lag", false).await else {
        return;
    };
    let limits = SweepLimits {
        interval: Duration::from_millis(50),
        claim_batch: 50,
        probes: 1,
        slow_after: Duration::from_secs(30),
        slow_probes: 1,
    };
    let due = Utc::now() - seconds(1);
    for n in 0..4 {
        target_monitor(&fx, n, Some(due)).await;
    }
    let prober = TestProber::answering_after(Duration::from_millis(60));
    let service = service(&fx, fx.db.clone(), prober.clone(), limits);
    let mut probes = JoinSet::new();

    let tick = Instant::now();
    service.sweep(tick, &mut probes).await;

    assert!(
        Instant::now().saturating_duration_since(tick) >= limits.interval,
        "the hand-out must outlast the tick for this test to mean anything"
    );
    assert!(
        !service.probe_slots.lag.is_failing(),
        "every due monitor was handed out: nothing is running behind"
    );
    while probes.join_next().await.is_some() {}
    assert_eq!(prober.started().len(), 4);
}

/// Monitors still overdue after a batch that took longer than a tick are a
/// backlog: it is reported, stays reported while the sweep works it off, and
/// is cleared by the first sweep that finishes inside its tick.
#[tokio::test]
async fn a_backlog_is_reported_until_a_sweep_finishes_inside_its_tick() {
    let Some(fx) = fixture("sweep-lag", false).await else {
        return;
    };
    let limits = SweepLimits {
        interval: Duration::from_millis(500),
        claim_batch: 2,
        probes: 1,
        slow_after: Duration::from_secs(30),
        slow_probes: 1,
    };
    let due = Utc::now() - seconds(60);
    for n in 0..6 {
        target_monitor(&fx, n, Some(due)).await;
    }
    let (prober, gate) = TestProber::gated();
    let service = Arc::new(service(&fx, fx.db.clone(), prober.clone(), limits));

    let sweeping = {
        let service = service.clone();
        tokio::spawn(async move {
            let mut probes = JoinSet::new();
            service.sweep(Instant::now(), &mut probes).await;
            while probes.join_next().await.is_some() {}
        })
    };
    // The one slot is held, so the first batch of two cannot be handed out.
    eventually("the first probe starts", || prober.started().len() == 1).await;
    tokio::time::sleep(limits.interval * 2).await;
    assert!(
        !service.probe_slots.lag.is_failing(),
        "nothing is reported before a batch has been handed out"
    );

    // Let the first batch through: it is late, and four monitors wait.
    gate.add_permits(2);
    eventually("the backlog is reported", || {
        service.probe_slots.lag.is_failing()
    })
    .await;

    gate.add_permits(4);
    sweeping.await.expect("sweep");
    assert_eq!(prober.started().len(), 6);
    assert!(
        service.probe_slots.lag.is_failing(),
        "a sweep that ran past its tick does not say checks are on time"
    );

    // Nothing is due now: a sweep that finishes inside its tick clears it.
    // One claim statement does, unless the host stalls; then the next one.
    let mut probes = JoinSet::new();
    for _ in 0..20 {
        service.sweep(Instant::now(), &mut probes).await;
        if !service.probe_slots.lag.is_failing() {
            break;
        }
    }
    assert!(!service.probe_slots.lag.is_failing());
}

/// A backlog does not need a full batch, and it is counted as of the tick the
/// sweep has reached: monitors that came due while a short batch was being
/// handed out, and have waited a whole period since, are late.
#[tokio::test]
async fn monitors_that_came_due_while_a_short_batch_was_handed_out_are_reported_as_late() {
    let Some(fx) = fixture("sweep-lag-short-batch", false).await else {
        return;
    };
    let limits = SweepLimits {
        interval: Duration::from_millis(500),
        claim_batch: 50,
        probes: 1,
        slow_after: Duration::from_secs(30),
        slow_probes: 1,
    };
    let due = Utc::now() - seconds(1);
    for n in 0..2 {
        target_monitor(&fx, n, Some(due)).await;
    }
    let (prober, gate) = TestProber::gated();
    let service = Arc::new(service(&fx, fx.db.clone(), prober.clone(), limits));

    let sweeping = {
        let service = service.clone();
        tokio::spawn(async move {
            let mut probes = JoinSet::new();
            service.sweep(Instant::now(), &mut probes).await;
            probes
        })
    };
    // The batch of two is claimed and waits for the one slot.
    eventually("the first probe starts", || prober.started().len() == 1).await;
    // These come due now, after that claim. They are added here, not before
    // the sweep with a due time in the future, so a slow host cannot have
    // the first claim find them already due.
    for n in 2..4 {
        target_monitor(&fx, n, Some(Utc::now())).await;
    }
    // The tick the sweep has reached is less than a period behind the clock,
    // so after two periods they have been due for a whole one; wait four.
    tokio::time::sleep(limits.interval * 4).await;
    assert!(!service.probe_slots.lag.is_failing());

    gate.add_permits(2);
    eventually("the late monitors are reported", || {
        service.probe_slots.lag.is_failing()
    })
    .await;

    gate.add_permits(2);
    let mut probes = sweeping.await.expect("sweep");
    while probes.join_next().await.is_some() {}
}

/// A monitor that is paused or deleted after it was claimed, while it waits
/// for a slot or while its probe runs, leaves no check behind and does not
/// fail the sweep. The monitor beside it is recorded as usual.
#[tokio::test]
async fn a_monitor_paused_or_deleted_mid_sweep_is_not_recorded() {
    let Some(fx) = fixture("sweep-paused-deleted", false).await else {
        return;
    };
    let limits = SweepLimits {
        probes: 1,
        slow_probes: 0,
        ..SweepLimits::default()
    };
    let mut by_target = std::collections::HashMap::new();
    for n in 0..4 {
        let monitor = target_monitor(&fx, n, None).await;
        by_target.insert(target_of(n), monitor.id);
    }
    let (prober, gate) = TestProber::gated();
    let service = Arc::new(service(&fx, fx.db.clone(), prober.clone(), limits));

    let sweeping = service.clone();
    let sweep = tokio::spawn(async move { sweeping.run_checks_due_at(sweep_instant()).await });
    eventually("the first probe is in flight", || {
        prober.started().len() == 1
    })
    .await;

    // One probe is in flight and the other three monitors wait for its slot.
    let in_flight = by_target[&prober.started()[0]];
    let mut waiting: Vec<i32> = by_target
        .values()
        .copied()
        .filter(|id| *id != in_flight)
        .collect();
    waiting.sort_unstable();
    let (paused_waiting, deleted_waiting, untouched) = (waiting[0], waiting[1], waiting[2]);
    status_monitors::Entity::update_many()
        .col_expr(status_monitors::Column::IsActive, Expr::value(false))
        .col_expr(status_monitors::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(status_monitors::Column::Id.is_in([in_flight, paused_waiting]))
        .exec(fx.db.as_ref())
        .await
        .expect("pause");
    status_monitors::Entity::delete_by_id(deleted_waiting)
        .exec(fx.db.as_ref())
        .await
        .expect("delete");

    gate.add_permits(16);
    sweep
        .await
        .expect("sweep task")
        .expect("the sweep succeeds");

    assert_eq!(stored_checks(fx.db.as_ref(), in_flight).await, 0);
    assert_eq!(stored_checks(fx.db.as_ref(), paused_waiting).await, 0);
    assert_eq!(stored_checks(fx.db.as_ref(), deleted_waiting).await, 0);
    assert!(reload(fx.db.as_ref(), deleted_waiting).await.is_none());
    assert_eq!(
        stored_checks(fx.db.as_ref(), untouched).await,
        1,
        "the monitor nobody touched is checked as usual"
    );
    assert!(
        claim_ids(fx.db.as_ref(), Utc::now() + seconds(3_600))
            .await
            .iter()
            .all(|id| *id == untouched),
        "paused monitors are not claimed by later sweeps"
    );
}

/// The backlog is the monitors that have been due for a whole sweep period
/// and are still unclaimed, with how long the most overdue has waited. One
/// that came due less than a period ago is the next sweep's ordinary work.
#[tokio::test]
async fn the_backlog_counts_the_monitors_overdue_by_a_sweep_period_and_how_late_the_latest_is() {
    let Some(fx) = fixture("sweep-backlog", false).await else {
        return;
    };
    let sweep_now = sweep_instant();
    let period = Duration::from_secs(15);
    let backlog = |now| HealthCheckService::overdue_backlog(fx.db.as_ref(), now, period);

    assert_eq!(
        backlog(sweep_now).await.expect("count"),
        Backlog {
            monitors: 0,
            most_overdue_secs: 0
        },
        "nothing is due"
    );

    environment_monitor(&fx, "never scheduled", 60, None).await;
    environment_monitor(&fx, "5s ago", 60, Some(sweep_now - seconds(5))).await;
    environment_monitor(&fx, "later", 60, Some(sweep_now + seconds(30))).await;
    assert_eq!(
        backlog(sweep_now).await.expect("count"),
        Backlog {
            monitors: 0,
            most_overdue_secs: 0
        },
        "a monitor never scheduled, one due for less than a period and one not due yet are not late"
    );

    environment_monitor(&fx, "5m late", 60, Some(sweep_now - seconds(300))).await;
    environment_monitor(&fx, "a period late", 60, Some(sweep_now - seconds(15))).await;
    let paused = environment_monitor(&fx, "paused", 60, Some(sweep_now - seconds(900))).await;
    status_monitors::Entity::update_many()
        .col_expr(status_monitors::Column::IsActive, Expr::value(false))
        .filter(status_monitors::Column::Id.eq(paused.id))
        .exec(fx.db.as_ref())
        .await
        .expect("pause");

    assert_eq!(
        backlog(sweep_now).await.expect("count"),
        Backlog {
            monitors: 2,
            most_overdue_secs: 300
        },
        "a paused monitor is not in the backlog"
    );

    // A claim takes them, and the backlog is gone.
    claim_ids(fx.db.as_ref(), sweep_now).await;
    assert_eq!(backlog(sweep_now).await.expect("count").monitors, 0);
}
