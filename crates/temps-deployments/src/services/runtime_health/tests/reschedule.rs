// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Monitoring that is wanted again while the reconciler still works on a copy
//! of the row read before. Each test forces the order of the two.

use super::*;
use sea_orm::{DbErr, MockDatabase};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Mutex,
};
use temps_runtime_health::{InspectFailure, ProbePermit, RuntimeInspector, RuntimeSnapshot};
use tokio::sync::oneshot;

/// One failed check is enough for an alarm.
async fn save_first_failure_alarms(
    service: &RuntimeHealthService,
) -> Result<(), RuntimeHealthError> {
    let configuration = EffectiveProbeRevision {
        failure_threshold: 1,
        ..config(1)
    };
    save_revision(service.db.as_ref(), 1, 2, 3, configuration).await
}

/// The service on a real database with one saved container, or `None` where no
/// container runtime can provide the database. Any other error fails the test.
async fn saved() -> Result<
    Option<(temps_test_utils::TestDatabase, RuntimeHealthService)>,
    Box<dyn std::error::Error>,
> {
    let (database, service) = match setup().await {
        Ok(ready) => ready,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable; skipping runtime health reschedule test: {error}");
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    save_first_failure_alarms(&service).await?;
    Ok(Some((database, service)))
}

/// `infinity` cannot be decoded as a date, so the database compares it.
/// `leased` is a lease whose observations count.
#[derive(Debug, PartialEq, FromQueryResult)]
struct Schedule {
    due: bool,
    parked: bool,
    leased: bool,
}

async fn schedule(service: &RuntimeHealthService) -> Schedule {
    Schedule::find_by_statement(sql("SELECT next_reconcile_at<=clock_timestamp() AS due,next_reconcile_at='infinity' AS parked,COALESCE(execution_owner IS NOT NULL AND lease_until>clock_timestamp(),FALSE) AS leased FROM runtime_health_assignments",vec![]))
        .one(service.db.as_ref())
        .await
        .unwrap()
        .unwrap()
}

const DUE_AGAIN: Schedule = Schedule {
    due: true,
    parked: false,
    leased: false,
};

async fn set_paused(service: &RuntimeHealthService, paused: bool) {
    let policy = RuntimeHealthPolicy {
        enabled: true,
        paused,
        required_healthy: None,
    };
    service.update_policy(1, 2, policy).await.unwrap();
}

async fn set_sleeping(service: &RuntimeHealthService, sleeping: bool) {
    service
        .db
        .execute(sql(
            "UPDATE environments SET sleeping=$1 WHERE id=2",
            vec![sleeping.into()],
        ))
        .await
        .unwrap();
}

async fn due(service: &RuntimeHealthService) -> (i64, Vec<Placement>) {
    let (term, rows) = service.take_due(Vec::new(), BATCH).await.unwrap().unwrap();
    assert_eq!(rows.len(), 1);
    (term, rows)
}

/// Held by the host for as long as it monitors the container. Giving it up
/// reports so and waits to be let go on, which stops a revocation between the
/// node's answer and the write that records it.
struct Held {
    given_up: Option<oneshot::Sender<()>>,
    go_on: mpsc::Receiver<()>,
}
impl Drop for Held {
    fn drop(&mut self) {
        if let Some(given_up) = self.given_up.take() {
            let _ = given_up.send(());
        }
        let _ = self.go_on.recv_timeout(Duration::from_secs(30));
    }
}

/// Holds only the first claim, so that monitoring can start again.
struct Node {
    held: Mutex<Option<Held>>,
    running: Arc<AtomicBool>,
    checks: Arc<Checks>,
}

/// A check reports that it started and ends once `may_end` is free.
#[derive(Default)]
struct Checks {
    started: tokio::sync::Notify,
    may_end: tokio::sync::Mutex<()>,
}
#[async_trait::async_trait]
impl RuntimeInspector for Node {
    fn claim(&self, _assignment: &Assignment) -> Result<Box<dyn ProbePermit>, InspectFailure> {
        Ok(match self.held.lock().unwrap().take() {
            Some(held) => Box::new(Mutex::new(held)),
            None => Box::new(()),
        })
    }
    async fn inspect(&self, assignment: &Assignment) -> Result<RuntimeSnapshot, InspectFailure> {
        self.checks.started.notify_one();
        let _may_end = self.checks.may_end.lock().await;
        Ok(RuntimeSnapshot {
            container_id: assignment.container_id.clone(),
            running: self.running.load(Ordering::Acquire),
            restart_count: 0,
            started_at: "started".into(),
            endpoint: None,
        })
    }
}

/// A container the node monitors under a current lease.
struct Monitored {
    // Dropped first: the host gives the container up when it is dropped, and
    // then has nothing to wait for.
    go_on: mpsc::Sender<()>,
    given_up: oneshot::Receiver<()>,
    host: Arc<ProbeHost>,
    running: Arc<AtomicBool>,
    checks: Arc<Checks>,
    service: RuntimeHealthService,
    _journal: tempfile::TempDir,
    _database: temps_test_utils::TestDatabase,
}

async fn monitored() -> Result<Option<Monitored>, Box<dyn std::error::Error>> {
    let Some((database, service)) = saved().await? else {
        return Ok(None);
    };
    let (gave_up, given_up) = oneshot::channel();
    let (go_on, wait) = mpsc::channel();
    let journal = tempfile::tempdir()?;
    let running = Arc::new(AtomicBool::new(true));
    let checks = Arc::new(Checks::default());
    let host = Arc::new(ProbeHost::open(
        ExecutionOwner::Embedded(Uuid::new_v4()),
        journal.path().join("journal"),
        Arc::new(Node {
            held: Mutex::new(Some(Held {
                given_up: Some(gave_up),
                go_on: wait,
            })),
            running: running.clone(),
            checks: checks.clone(),
        }),
    )?);
    assert!(service.embedded.set(host.clone()).is_ok());
    service.reconcile().await?;
    assert!(schedule(&service).await.leased);
    Ok(Some(Monitored {
        go_on,
        given_up,
        host,
        running,
        checks,
        service,
        _journal: journal,
        _database: database,
    }))
}

/// The next round takes the row and the node monitors the container again.
async fn assert_monitored_again(service: &RuntimeHealthService) {
    assert_eq!(schedule(service).await, DUE_AGAIN);
    service.reconcile().await.unwrap();
    let schedule = schedule(service).await;
    assert!(schedule.leased && !schedule.parked, "{schedule:?}");
}

#[tokio::test]
async fn a_pause_that_lasts_stops_the_schedule() -> Result<(), Box<dyn std::error::Error>> {
    let Some(monitored) = monitored().await? else {
        return Ok(());
    };
    let service = &monitored.service;
    monitored.go_on.send(())?;
    set_paused(service, true).await;
    service.reconcile().await?;
    let parked = Schedule {
        due: false,
        parked: true,
        leased: false,
    };
    assert_eq!(schedule(service).await, parked);
    set_paused(service, false).await;
    assert_monitored_again(service).await;
    Ok(())
}

#[tokio::test]
async fn a_resume_after_the_row_was_read_keeps_the_container_monitored(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(monitored) = monitored().await? else {
        return Ok(());
    };
    let service = &monitored.service;
    monitored.go_on.send(())?;
    set_paused(service, true).await;
    let (term, rows) = due(service).await;
    assert!(!rows[0].monitoring);
    set_paused(service, false).await;
    service
        .reconcile_node(None, rows, term, &mut Default::default())
        .await?;
    assert_monitored_again(service).await;
    Ok(())
}

async fn make_due(service: &RuntimeHealthService) {
    service
        .db
        .execute_unprepared(
            "UPDATE runtime_health_assignments SET next_reconcile_at=clock_timestamp()",
        )
        .await
        .unwrap();
}

/// The node checked the container while it was stopped for the sleep. That
/// result must not count once the environment is awake again.
#[tokio::test]
async fn a_wake_up_after_the_row_was_read_drops_what_was_observed_asleep(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(monitored) = monitored().await? else {
        return Ok(());
    };
    let (service, host) = (&monitored.service, &monitored.host);
    monitored.go_on.send(())?;
    set_sleeping(service, true).await;
    monitored.running.store(false, Ordering::Release);
    host.run_due().await;
    let (term, rows) = due(service).await;
    assert!(!rows[0].monitoring);

    monitored.running.store(true, Ordering::Release);
    set_sleeping(service, false).await;
    service
        .reconcile_node(None, rows, term, &mut Default::default())
        .await?;
    assert!(schedule(service).await.due);
    service.reconcile().await?;
    assert_eq!(count(service, "runtime_health_alarm_outbox").await, 0);
    assert_eq!(count(service, "runtime_health_samples").await, 0);
    assert_eq!(placement_state(service).await, "unknown");
    assert!(schedule(service).await.leased);

    // A check made after the wake-up counts.
    host.run_due().await;
    make_due(service).await;
    service.reconcile().await?;
    assert_eq!(count(service, "runtime_health_samples").await, 1);
    assert_ne!(placement_state(service).await, "unhealthy");
    assert_eq!(count(service, "runtime_health_alarm_outbox").await, 0);
    Ok(())
}

/// After the wake-up the node is busy with a check from before and refuses the
/// new grant. It still holds the old one, so a pause must reach it.
#[tokio::test]
async fn a_pause_after_a_refused_grant_still_stops_the_node(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut monitored) = monitored().await? else {
        return Ok(());
    };
    let (service, checks) = (&monitored.service, &monitored.checks);
    monitored.go_on.send(())?;
    set_sleeping(service, true).await;
    let (term, rows) = due(service).await;
    set_sleeping(service, false).await;
    service
        .reconcile_node(None, rows, term, &mut Default::default())
        .await?;

    let busy = checks.may_end.lock().await;
    let host = monitored.host.clone();
    let check = tokio::spawn(async move { host.run_due().await });
    tokio::time::timeout(Duration::from_secs(30), checks.started.notified()).await?;
    service.reconcile().await?;
    let refused = service
        .db
        .query_one(sql("SELECT reason FROM runtime_health_assignments", vec![]))
        .await?
        .unwrap();
    assert_eq!(
        refused.try_get::<String>("", "reason")?,
        "authorization_failed"
    );
    assert!(!schedule(service).await.leased);
    drop(busy);
    check.await?;

    set_paused(service, true).await;
    service.reconcile().await?;
    monitored
        .given_up
        .try_recv()
        .expect("the node gives the container up");
    assert!(schedule(service).await.parked);
    Ok(())
}

/// The node does not answer. The service of these tests has no Docker, so it
/// finds no host either once this one is gone.
fn disconnect(service: &mut RuntimeHealthService) {
    service.embedded = OnceCell::new();
}

/// As if everything the rows say had happened that much earlier.
async fn seconds_pass(service: &RuntimeHealthService, seconds: i32) {
    service.db.execute(sql("UPDATE runtime_health_assignments SET created_at=created_at-t.passed,activated_at=activated_at-t.passed,observed_at=observed_at-t.passed,unknown_since=unknown_since-t.passed,valid_until=valid_until-t.passed,lease_until=lease_until-t.passed FROM (SELECT make_interval(secs=>$1::int) AS passed) t",vec![seconds.into()])).await.unwrap();
}

async fn ten_minutes_pass(service: &RuntimeHealthService) {
    seconds_pass(service, 600).await;
}

/// A round that has the container in it.
async fn round(service: &RuntimeHealthService) {
    make_due(service).await;
    service.reconcile().await.unwrap();
}

/// The queued alarm events, and whether monitoring counts as lost.
async fn lost_monitoring(service: &RuntimeHealthService) -> (Vec<String>, bool) {
    let row = service.db.query_one(sql("SELECT (SELECT COALESCE(jsonb_agg(event_type ORDER BY created_at),'[]') FROM runtime_health_alarm_outbox) AS events,monitoring_lost FROM runtime_health_assignments",vec![])).await.unwrap().unwrap();
    let events: serde_json::Value = row.try_get("", "events").unwrap();
    (
        serde_json::from_value(events).unwrap(),
        row.try_get("", "monitoring_lost").unwrap(),
    )
}

/// A pause the node confirmed ends the lease at that time. The time paused is
/// not lost monitoring, but an outage that goes on after the resume is.
#[tokio::test]
async fn a_long_pause_is_not_lost_monitoring_but_an_outage_after_it_is(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut monitored) = monitored().await? else {
        return Ok(());
    };
    monitored.go_on.send(())?;
    let service = &mut monitored.service;
    set_paused(service, true).await;
    service.reconcile().await?;
    assert!(schedule(service).await.parked);
    ten_minutes_pass(service).await;

    disconnect(service);
    set_paused(service, false).await;
    service.reconcile().await?;
    assert_eq!(lost_monitoring(service).await, (vec![], false));

    ten_minutes_pass(service).await;
    make_due(service).await;
    service.reconcile().await?;
    assert_eq!(
        lost_monitoring(service).await,
        (vec!["fire_lost".to_string()], true)
    );
    Ok(())
}

/// A container that never got a grant has no lease to keep.
#[tokio::test]
async fn a_long_pause_before_the_first_grant_is_not_lost_monitoring(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((_database, service)) = saved().await? else {
        return Ok(());
    };
    set_paused(&service, true).await;
    service.reconcile().await?;
    assert!(schedule(&service).await.parked);
    ten_minutes_pass(&service).await;
    set_paused(&service, false).await;
    service.reconcile().await?;
    assert_eq!(lost_monitoring(&service).await, (vec![], false));
    // Without a lease another pause parks the container right away.
    set_paused(&service, true).await;
    service.reconcile().await?;
    assert!(schedule(&service).await.parked);
    Ok(())
}

/// Puts the environment to sleep, until the reconciler has nothing left to do
/// for it, and for ten minutes more.
async fn sleep_long(service: &RuntimeHealthService) {
    set_sleeping(service, true).await;
    service.reconcile().await.unwrap();
    assert!(schedule(service).await.parked);
    ten_minutes_pass(service).await;
}

/// Wakes the environment up. Its first round comes from the wake-up itself.
async fn wake(service: &RuntimeHealthService) {
    set_sleeping(service, false).await;
    assert!(schedule(service).await.due);
    service.reconcile().await.unwrap();
}

fn fired(events: &[&str]) -> (Vec<String>, bool) {
    let lost = events.last() == Some(&"fire_lost");
    (events.iter().map(|event| event.to_string()).collect(), lost)
}

#[tokio::test]
async fn a_long_sleep_is_not_lost_monitoring_when_the_node_answers(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(monitored) = monitored().await? else {
        return Ok(());
    };
    let (service, host) = (&monitored.service, &monitored.host);
    monitored.go_on.send(())?;
    for _ in 0..3 {
        sleep_long(service).await;
        wake(service).await;
        assert!(schedule(service).await.leased);
        assert_eq!(lost_monitoring(service).await, fired(&[]));
        // The whole usual time to report, from the wake-up on.
        seconds_pass(service, 110).await;
        round(service).await;
        assert_eq!(lost_monitoring(service).await, fired(&[]));
        let samples = count(service, "runtime_health_samples").await;
        host.run_due().await;
        round(service).await;
        assert_eq!(count(service, "runtime_health_samples").await, samples + 1);
        assert_eq!(lost_monitoring(service).await, fired(&[]));
    }
    Ok(())
}

#[tokio::test]
async fn a_node_silent_after_a_wake_up_is_lost_after_the_usual_time(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut monitored) = monitored().await? else {
        return Ok(());
    };
    monitored.go_on.send(())?;
    let service = &mut monitored.service;
    sleep_long(service).await;
    disconnect(service);
    wake(service).await;
    seconds_pass(service, 110).await;
    round(service).await;
    assert_eq!(lost_monitoring(service).await, fired(&[]));
    seconds_pass(service, 15).await;
    round(service).await;
    assert_eq!(lost_monitoring(service).await, fired(&["fire_lost"]));
    Ok(())
}

/// Each time awake is shorter than the time after which monitoring is lost.
#[tokio::test]
async fn short_times_awake_do_not_hide_a_silent_node() -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut monitored) = monitored().await? else {
        return Ok(());
    };
    monitored.go_on.send(())?;
    let service = &mut monitored.service;
    sleep_long(service).await;
    disconnect(service);
    wake(service).await;
    seconds_pass(service, 70).await;
    round(service).await;
    assert_eq!(lost_monitoring(service).await, fired(&[]));

    sleep_long(service).await;
    wake(service).await;
    seconds_pass(service, 50).await;
    round(service).await;
    assert_eq!(lost_monitoring(service).await, fired(&[]));
    seconds_pass(service, 20).await;
    round(service).await;
    assert_eq!(lost_monitoring(service).await, fired(&["fire_lost"]));
    Ok(())
}

/// The same without any lease: the node was silent since the deployment.
#[tokio::test]
async fn silence_since_the_deployment_counts_after_a_wake_up(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((_database, service)) = saved().await? else {
        return Ok(());
    };
    service.reconcile().await?;
    seconds_pass(&service, 90).await;
    round(&service).await;
    assert_eq!(lost_monitoring(&service).await, fired(&[]));

    sleep_long(&service).await;
    wake(&service).await;
    seconds_pass(&service, 50).await;
    round(&service).await;
    assert_eq!(lost_monitoring(&service).await, fired(&[]));
    seconds_pass(&service, 20).await;
    round(&service).await;
    assert_eq!(lost_monitoring(&service).await, fired(&["fire_lost"]));
    Ok(())
}

/// Monitoring had been lost for ten seconds when the environment went to sleep,
/// and the node is not reached until its lease has ended. That time asleep is
/// not lost monitoring. The node may have refused a grant before, which takes
/// its right to report and leaves the lease.
#[tokio::test]
async fn time_asleep_under_a_running_lease_does_not_count_after_a_wake_up(
) -> Result<(), Box<dyn std::error::Error>> {
    for loss in [
        "reason='runtime_unavailable'",
        "reason='authorization_failed',execution_owner=NULL",
    ] {
        let Some(mut monitored) = monitored().await? else {
            return Ok(());
        };
        monitored.go_on.send(())?;
        let service = &mut monitored.service;
        service.db.execute_unprepared(&format!("UPDATE runtime_health_assignments SET state='unknown',unknown_since=clock_timestamp()-interval '10 seconds',{loss}")).await?;
        disconnect(service);
        set_sleeping(service, true).await;
        service.reconcile().await?;
        assert!(!schedule(service).await.parked);
        for _ in 0..2 {
            seconds_pass(service, 70).await;
            round(service).await;
        }
        assert!(schedule(service).await.parked);

        wake(service).await;
        seconds_pass(service, 100).await;
        round(service).await;
        assert_eq!(lost_monitoring(service).await, fired(&[]), "{loss}");
        seconds_pass(service, 15).await;
        round(service).await;
        assert_eq!(lost_monitoring(service).await, fired(&["fire_lost"]));
    }
    Ok(())
}

/// A node that hangs: its round is cut off after the lease was recorded and
/// before the node accepted it.
#[tokio::test]
async fn a_lease_the_node_never_accepted_does_not_hide_its_silence(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut monitored) = monitored().await? else {
        return Ok(());
    };
    monitored.go_on.send(())?;
    let service = &mut monitored.service;
    disconnect(service);
    for (awake, events) in [(70, vec![]), (50, vec![]), (70, vec!["fire_lost"])] {
        set_sleeping(service, true).await;
        service.reconcile().await?;
        ten_minutes_pass(service).await;
        round(service).await;
        assert!(schedule(service).await.parked);
        wake(service).await;
        service.db.execute(sql("UPDATE runtime_health_assignments SET execution_owner='{}',session=$1,lease_until=clock_timestamp()+interval '2 minutes'",vec![Uuid::new_v4().into()])).await?;
        seconds_pass(service, awake).await;
        round(service).await;
        assert_eq!(lost_monitoring(service).await, fired(&events));
    }
    Ok(())
}

/// Accepts no container.
struct Refusing;

#[async_trait::async_trait]
impl RuntimeInspector for Refusing {
    fn claim(&self, _assignment: &Assignment) -> Result<Box<dyn ProbePermit>, InspectFailure> {
        Err(InspectFailure::Unauthorized)
    }
    async fn inspect(&self, _assignment: &Assignment) -> Result<RuntimeSnapshot, InspectFailure> {
        Err(InspectFailure::Unauthorized)
    }
}

/// The node answers, and refuses every grant. That was reported before the
/// sleep and is again, 60 seconds after the wake-up.
#[tokio::test]
async fn a_node_that_refuses_every_grant_is_reported_again_after_a_wake_up(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((_database, service)) = saved().await? else {
        return Ok(());
    };
    let directory = tempfile::tempdir()?;
    let host = Arc::new(ProbeHost::open(
        ExecutionOwner::Embedded(Uuid::new_v4()),
        directory.path().join("journal"),
        Arc::new(Refusing),
    )?);
    assert!(service.embedded.set(host).is_ok());
    round(&service).await;
    seconds_pass(&service, 125).await;
    round(&service).await;
    assert_eq!(lost_monitoring(&service).await, fired(&["fire_lost"]));

    sleep_long(&service).await;
    wake(&service).await;
    seconds_pass(&service, 50).await;
    round(&service).await;
    let resolved = fired(&["fire_lost", "resolve_lost"]);
    assert_eq!(lost_monitoring(&service).await, resolved);
    seconds_pass(&service, 15).await;
    round(&service).await;
    let again = fired(&["fire_lost", "resolve_lost", "fire_lost"]);
    assert_eq!(lost_monitoring(&service).await, again);
    Ok(())
}

/// The outage was reported before the sleep, which resolves the alarm. The
/// wake-up does not fire it again before the node had a chance to answer.
#[tokio::test]
async fn a_node_that_answers_again_after_the_sleep_is_not_reported_as_lost(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut monitored) = monitored().await? else {
        return Ok(());
    };
    monitored.go_on.send(())?;
    let service = &mut monitored.service;
    disconnect(service);
    ten_minutes_pass(service).await;
    round(service).await;
    assert_eq!(lost_monitoring(service).await, fired(&["fire_lost"]));
    sleep_long(service).await;
    let resolved = fired(&["fire_lost", "resolve_lost"]);
    assert_eq!(lost_monitoring(service).await, resolved);

    // It does not answer in the first rounds, and then it does.
    wake(service).await;
    seconds_pass(service, 30).await;
    round(service).await;
    assert_eq!(lost_monitoring(service).await, resolved);
    assert!(service.embedded.set(monitored.host.clone()).is_ok());
    round(service).await;
    monitored.host.run_due().await;
    round(service).await;
    assert!(schedule(service).await.leased);
    seconds_pass(service, 80).await;
    round(service).await;
    assert_eq!(lost_monitoring(service).await, resolved);
    Ok(())
}

/// The environment wakes up between the round that read it as asleep and the
/// alarms of that same round.
#[tokio::test]
async fn a_wake_up_during_a_round_is_not_lost_monitoring() -> Result<(), Box<dyn std::error::Error>>
{
    let Some(monitored) = monitored().await? else {
        return Ok(());
    };
    let service = &monitored.service;
    monitored.go_on.send(())?;
    sleep_long(service).await;
    make_due(service).await;
    let (term, rows) = due(service).await;
    assert!(!rows[0].monitoring);
    set_sleeping(service, false).await;
    service.process_node(None, rows, term).await?;
    assert_eq!(lost_monitoring(service).await, fired(&[]));
    assert_monitored_again(service).await;
    assert_eq!(lost_monitoring(service).await, fired(&[]));
    Ok(())
}

/// A sleep the node was not yet told about leaves its lease running.
#[tokio::test]
async fn a_short_sleep_keeps_the_lease_the_node_still_holds(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut monitored) = monitored().await? else {
        return Ok(());
    };
    monitored.go_on.send(())?;
    let service = &mut monitored.service;
    disconnect(service);
    set_sleeping(service, true).await;
    service.reconcile().await?;
    let before = only_row(service).await;
    wake(service).await;
    let after = only_row(service).await;
    assert_eq!(after["lease_until"], before["lease_until"]);
    assert_eq!(after["session"], before["session"]);
    assert_eq!(lost_monitoring(service).await, fired(&[]));
    Ok(())
}

async fn only_row(service: &RuntimeHealthService) -> serde_json::Value {
    stored(service, placement(service).await.id).await
}

#[tokio::test]
async fn an_outage_without_any_sleep_is_lost_monitoring() -> Result<(), Box<dyn std::error::Error>>
{
    let Some(mut monitored) = monitored().await? else {
        return Ok(());
    };
    monitored.go_on.send(())?;
    let service = &mut monitored.service;
    disconnect(service);
    ten_minutes_pass(service).await;
    round(service).await;
    assert_eq!(lost_monitoring(service).await, fired(&["fire_lost"]));
    Ok(())
}

/// The node could not be asked before it restarted. A restarted host holds no
/// grants, so there is nothing to stop.
#[tokio::test]
async fn a_restarted_node_is_not_asked_to_stop() -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut monitored) = monitored().await? else {
        return Ok(());
    };
    monitored.go_on.send(())?;
    let service = &mut monitored.service;
    set_paused(service, true).await;
    disconnect(service);
    service.reconcile().await?;
    assert!(!schedule(service).await.parked);

    let journal = tempfile::tempdir()?;
    let restarted = Arc::new(ProbeHost::open(
        ExecutionOwner::Embedded(Uuid::new_v4()),
        journal.path().join("journal"),
        Arc::new(Node {
            held: Mutex::new(None),
            running: monitored.running.clone(),
            checks: monitored.checks.clone(),
        }),
    )?);
    assert!(service.embedded.set(restarted).is_ok());
    make_due(service).await;
    service.reconcile().await?;
    assert!(schedule(service).await.parked);
    Ok(())
}

/// A paused and an active container of two environments on one node.
#[tokio::test]
async fn ending_the_reporting_of_a_paused_container_leaves_an_active_one_alone(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((_database, service)) = saved().await? else {
        return Ok(());
    };
    service.db.execute_unprepared("INSERT INTO environments(id,project_id,current_deployment_id) VALUES(7,1,9); INSERT INTO deployments VALUES(9,1,7,'completed')").await?;
    service.db.execute(sql("INSERT INTO deployment_containers(id,deployment_id,container_id,container_port) VALUES(8,9,$1,NULL)",vec!["b".repeat(64).into()])).await?;
    save_revision(service.db.as_ref(), 1, 7, 9, config(1)).await?;
    let host = Uuid::new_v4();
    service.db.execute(sql("UPDATE runtime_health_assignments SET execution_owner='{}',session=$1,lease_until=clock_timestamp()+interval '2 minutes',valid_until=clock_timestamp()+interval '1 minute',state='healthy',reason='passed'",vec![host.into()])).await?;
    set_paused(&service, true).await;
    make_due(&service).await;
    let (term, rows) = service.take_due(Vec::new(), BATCH).await?.unwrap();
    let (active, paused): (Vec<_>, Vec<_>) = rows.iter().partition(|row| row.monitoring);
    assert_eq!((active.len(), paused.len()), (1, 1));
    assert!(rows.iter().all(|row| row.session == Some(host)));
    let before = stored(&service, active[0].id).await;
    assert_eq!(before["state"], "healthy");

    service.end_reporting(&rows, term).await?;
    assert_eq!(stored(&service, active[0].id).await, before);
    let ended = stored(&service, paused[0].id).await;
    assert!(ended["execution_owner"].is_null());
    assert_eq!(ended["session"], serde_json::json!(host));
    Ok(())
}

async fn placement_state(service: &RuntimeHealthService) -> String {
    service
        .db
        .query_one(sql("SELECT state FROM runtime_health_assignments", vec![]))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "state")
        .unwrap()
}

/// The first pause was read but not carried out, because the resume came before
/// the claim. The second one must still reach the node.
#[tokio::test]
async fn a_second_pause_right_after_a_resume_still_stops_the_node(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut monitored) = monitored().await? else {
        return Ok(());
    };
    let service = &monitored.service;
    monitored.go_on.send(())?;
    set_paused(service, true).await;
    let (term, rows) = due(service).await;
    set_paused(service, false).await;
    service
        .reconcile_node(None, rows, term, &mut Default::default())
        .await?;
    assert_eq!(schedule(service).await, DUE_AGAIN);
    set_paused(service, true).await;
    service.reconcile().await?;
    monitored
        .given_up
        .try_recv()
        .expect("the node gives the container up");
    let parked = Schedule {
        due: false,
        parked: true,
        leased: false,
    };
    assert_eq!(schedule(service).await, parked);
    Ok(())
}

/// Runs `wanted_again` after the node gave the container up and before that is
/// written down.
async fn while_revoking(
    monitored: Monitored,
    wanted_again: impl AsyncFnOnce(&RuntimeHealthService),
) -> Result<(), Box<dyn std::error::Error>> {
    let Monitored {
        _database,
        _journal,
        service,
        given_up,
        go_on,
        ..
    } = monitored;
    let service = &service;
    let (term, rows) = due(service).await;
    assert!(!rows[0].monitoring);
    let mut changed = Default::default();
    let (reconciled, ()) = tokio::join!(
        service.reconcile_node(None, rows, term, &mut changed),
        async {
            tokio::time::timeout(Duration::from_secs(30), given_up)
                .await
                .expect("the node gives the container up")
                .unwrap();
            wanted_again(service).await;
            go_on.send(()).unwrap();
        }
    );
    reconciled?;
    assert_monitored_again(service).await;
    Ok(())
}

#[tokio::test]
async fn a_resume_while_the_node_stops_monitoring_keeps_the_container_monitored(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(monitored) = monitored().await? else {
        return Ok(());
    };
    set_paused(&monitored.service, true).await;
    while_revoking(monitored, async |service| set_paused(service, false).await).await
}

#[tokio::test]
async fn a_wake_up_while_the_node_stops_monitoring_keeps_the_container_monitored(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(monitored) = monitored().await? else {
        return Ok(());
    };
    set_sleeping(&monitored.service, true).await;
    while_revoking(monitored, async |service| {
        set_sleeping(service, false).await
    })
    .await
}

/// The write that parks a row without a lease waits for a resume that is not
/// committed yet, and still sees the old policy afterwards.
#[tokio::test]
async fn a_resume_the_parking_write_waits_for_keeps_the_container_monitored(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((_database, service)) = saved().await? else {
        return Ok(());
    };
    set_paused(&service, true).await;
    let (term, rows) = due(&service).await;
    let rows = service.claim_batch(rows, term).await?;
    assert_eq!(rows.len(), 1);

    let resume = service.db.begin().await?;
    resume
        .execute_unprepared("UPDATE runtime_health_environments SET paused=FALSE; UPDATE runtime_health_assignments SET next_reconcile_at=clock_timestamp()")
        .await?;
    let resumer: i32 = resume
        .query_one(sql("SELECT pg_backend_pid() AS pid", vec![]))
        .await?
        .unwrap()
        .try_get("", "pid")?;
    let (parked, committed) = tokio::join!(service.park_unleased(rows, term), async {
        let waiting = async {
            loop {
                let row = service.db.query_one(sql("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid))) AS waiting",vec![resumer.into()])).await.unwrap().unwrap();
                if row.try_get::<bool>("", "waiting").unwrap() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), waiting)
            .await
            .expect("the parking write waits for the resume");
        resume.commit().await
    });
    parked?;
    committed?;
    assert_eq!(schedule(&service).await, DUE_AGAIN);
    Ok(())
}

/// Two containers of one deployment, as one batch.
async fn two_due(
    service: &RuntimeHealthService,
) -> Result<(i64, Vec<Placement>), Box<dyn std::error::Error>> {
    service.db.execute(sql("INSERT INTO deployment_containers(id,deployment_id,container_id,container_port) VALUES(8,3,$1,NULL)",vec!["b".repeat(64).into()])).await?;
    save_first_failure_alarms(service).await?;
    let (term, rows) = service.take_due(Vec::new(), BATCH).await?.unwrap();
    assert_eq!(rows.len(), 2);
    Ok((term, rows))
}

/// Reschedules one container and returns its whole row.
async fn reschedule(service: &RuntimeHealthService, id: Uuid) -> serde_json::Value {
    service
        .db
        .execute(sql(
            "UPDATE runtime_health_assignments SET next_reconcile_at=clock_timestamp() WHERE id=$1",
            vec![id.into()],
        ))
        .await
        .unwrap();
    stored(service, id).await
}

async fn stored(service: &RuntimeHealthService, id: Uuid) -> serde_json::Value {
    service
        .db
        .query_one(sql(
            "SELECT to_jsonb(a) AS stored FROM runtime_health_assignments a WHERE id=$1",
            vec![id.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "stored")
        .unwrap()
}

#[tokio::test]
async fn a_claim_leaves_the_rescheduled_container_of_a_batch_untouched(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((_database, service)) = saved().await? else {
        return Ok(());
    };
    let (term, rows) = two_due(&service).await?;
    let (unchanged, rescheduled) = (rows[0].id, rows[1].id);
    let neighbour = reschedule(&service, rescheduled).await;

    let claimed = service.claim_batch(rows, term).await?;
    assert_eq!(
        claimed.iter().map(|row| row.id).collect::<Vec<_>>(),
        [unchanged]
    );
    assert_eq!(stored(&service, rescheduled).await, neighbour);
    let (_, still_due) = service.take_due(Vec::new(), BATCH).await?.unwrap();
    assert_eq!(
        still_due.iter().map(|row| row.id).collect::<Vec<_>>(),
        [rescheduled]
    );
    Ok(())
}

#[tokio::test]
async fn parking_leaves_the_rescheduled_container_of_a_batch_untouched(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((_database, service)) = saved().await? else {
        return Ok(());
    };
    set_paused(&service, true).await;
    let (term, rows) = two_due(&service).await?;
    let (unchanged, rescheduled) = (rows[0].id, rows[1].id);
    let rows = service.claim_batch(rows, term).await?;
    assert_eq!(rows.len(), 2);
    let neighbour = reschedule(&service, rescheduled).await;

    assert!(service.park_unleased(rows, term).await?.is_empty());
    assert_eq!(
        stored(&service, unchanged).await["next_reconcile_at"],
        "infinity"
    );
    assert_eq!(stored(&service, rescheduled).await, neighbour);
    let (_, still_due) = service.take_due(Vec::new(), BATCH).await?.unwrap();
    assert_eq!(
        still_due.iter().map(|row| row.id).collect::<Vec<_>>(),
        [rescheduled]
    );
    Ok(())
}

/// A service whose next statement fails, and an inactive container without a
/// lease that every batch write of the reconciler is about.
fn failing(database: MockDatabase) -> (RuntimeHealthService, Vec<Placement>) {
    let service = RuntimeHealthService::new(
        Arc::new(database.into_connection()),
        Arc::new(NoWorkers),
        Arc::new(DockerHandle::disabled(
            "control-plane",
            "test has no Docker",
        )),
    );
    let now = Utc::now();
    let row = Placement {
        id: Uuid::new_v4(),
        revision_id: Uuid::new_v4(),
        container_record_id: 4,
        node_id: None,
        project_id: 1,
        environment_id: 2,
        deployment_id: 3,
        container_id: "a".repeat(64),
        loaded_at: now,
        container_port: None,
        configuration: serde_json::Value::Null,
        execution_owner: Some(serde_json::json!({})),
        session: Some(Uuid::new_v4()),
        lease_until: None,
        current: true,
        monitoring: false,
        reason: INACTIVE.into(),
        epoch: 1,
        terminal: false,
        accounting_due: false,
        next_reconcile_at: now,
    };
    (service, vec![row])
}

fn lost_connection() -> [DbErr; 1] {
    [DbErr::Custom("connection lost".into())]
}

fn assert_failed<T: std::fmt::Debug>(result: Result<T, RuntimeHealthError>, expected: &str) {
    match result {
        Err(RuntimeHealthError::Database { operation, source }) => {
            assert_eq!(operation, expected);
            assert!(source.to_string().contains("connection lost"), "{source}");
        }
        other => panic!("expected a database error, got {other:?}"),
    }
}

#[tokio::test]
async fn a_failed_claim_reports_its_operation() {
    let (service, rows) = failing(
        MockDatabase::new(DatabaseBackend::Postgres).append_query_errors(lost_connection()),
    );
    assert_failed(
        service.claim_batch(rows, 1).await,
        "claim assignment reconciliation batch",
    );
}

#[tokio::test]
async fn a_failed_parking_reports_its_operation() {
    let (service, rows) =
        failing(MockDatabase::new(DatabaseBackend::Postgres).append_exec_errors(lost_connection()));
    assert_failed(
        service.park_unleased(rows, 1).await,
        "park revoked runtime assignments",
    );
}

#[tokio::test]
async fn a_failed_end_of_reporting_reports_its_operation() {
    let (service, rows) =
        failing(MockDatabase::new(DatabaseBackend::Postgres).append_exec_errors(lost_connection()));
    assert_failed(
        service.end_reporting(&rows, 1).await,
        "end reporting of inactive monitoring",
    );
}
