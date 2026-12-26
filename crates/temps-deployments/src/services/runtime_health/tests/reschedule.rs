// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Monitoring that is wanted again while the reconciler still works on a copy
//! of the row read before. Each test forces the order of the two.

use super::*;
use std::sync::{mpsc, Mutex};
use temps_runtime_health::{InspectFailure, ProbePermit, RuntimeInspector, RuntimeSnapshot};
use tokio::sync::oneshot;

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
    save(&service).await;
    Ok(Some((database, service)))
}

/// `infinity` cannot be decoded as a date, so the database compares it.
#[derive(Debug, PartialEq, FromQueryResult)]
struct Schedule {
    due: bool,
    parked: bool,
    leased: bool,
}

async fn schedule(service: &RuntimeHealthService) -> Schedule {
    Schedule::find_by_statement(sql("SELECT next_reconcile_at<=clock_timestamp() AS due,next_reconcile_at='infinity' AS parked,COALESCE(lease_until>clock_timestamp(),FALSE) AS leased FROM runtime_health_assignments",vec![]))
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
struct Node(Mutex<Option<Held>>);
#[async_trait::async_trait]
impl RuntimeInspector for Node {
    fn claim(&self, _assignment: &Assignment) -> Result<Box<dyn ProbePermit>, InspectFailure> {
        Ok(match self.0.lock().unwrap().take() {
            Some(held) => Box::new(Mutex::new(held)),
            None => Box::new(()),
        })
    }
    async fn inspect(&self, _assignment: &Assignment) -> Result<RuntimeSnapshot, InspectFailure> {
        Err(InspectFailure::Unavailable)
    }
}

/// A container the node monitors under a current lease.
struct Monitored {
    // Dropped first: the host gives the container up when it is dropped, and
    // then has nothing to wait for.
    go_on: mpsc::Sender<()>,
    given_up: oneshot::Receiver<()>,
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
    let host = Arc::new(ProbeHost::open(
        ExecutionOwner::Embedded(Uuid::new_v4()),
        journal.path().join("journal"),
        Arc::new(Node(Mutex::new(Some(Held {
            given_up: Some(gave_up),
            go_on: wait,
        })))),
    )?);
    assert!(service.embedded.set(host).is_ok());
    service.reconcile().await?;
    assert!(schedule(&service).await.leased);
    Ok(Some(Monitored {
        go_on,
        given_up,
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
