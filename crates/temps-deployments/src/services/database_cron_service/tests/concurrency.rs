// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A sweep never skips the occurrence a cron is still waiting to run, and
//! never counts a run that has ended as still running (#2450).

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Wait (bounded) until `handle`'s task has ended, without reaping it.
async fn ended(handle: &tokio::task::AbortHandle) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !handle.is_finished() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "task did not end within 10s"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A task that is still waiting for a slot or running holds its occurrence:
/// a sweep that reads that same occurrence leaves it alone, and only a later
/// occurrence overlaps it.
#[tokio::test]
async fn the_occurrence_a_task_holds_is_neither_started_again_nor_skipped() {
    let mut runs = CronRuns::new(1);
    let held = Some(Utc::now() - chrono::Duration::minutes(1));
    let later = Some(Utc::now() + chrono::Duration::minutes(1));
    let handle = runs.tasks.spawn(std::future::pending::<()>());
    runs.hold(handle.id(), 7, held);

    assert_eq!(runs.admit(7, held), Admission::AlreadyHeld);
    assert_eq!(runs.admit(7, later), Admission::Overlaps);
    assert_eq!(runs.admit(8, held), Admission::Start);
}

/// A run that ended while the due crons were being read is reaped before
/// the decision: the next occurrence starts instead of being skipped as if
/// the run were still going.
#[tokio::test]
async fn a_run_that_ended_before_the_decision_does_not_skip_the_next_occurrence() {
    let mut runs = CronRuns::new(1);
    runs.begin_sweep();
    let ran = Some(Utc::now() - chrono::Duration::minutes(1));
    let next = Some(Utc::now());
    let handle = runs.tasks.spawn(async {});
    runs.hold(handle.id(), 7, ran);
    ended(&handle).await;

    assert_eq!(runs.admit(7, next), Admission::Start);
}

/// A row read before the run that just ended advanced its due time still
/// names the occurrence that ran: it is not run a second time in this sweep.
/// The next sweep reads the row afresh, so a run that ended without
/// advancing it (a database error) is tried again then.
#[tokio::test]
async fn a_stale_read_of_the_occurrence_that_just_ran_does_not_run_it_again() {
    let mut runs = CronRuns::new(1);
    runs.begin_sweep();
    let ran = Some(Utc::now() - chrono::Duration::minutes(1));
    let handle = runs.tasks.spawn(async {});
    runs.hold(handle.id(), 7, ran);
    ended(&handle).await;

    assert_eq!(runs.admit(7, ran), Admission::JustRan);
    runs.begin_sweep();
    assert_eq!(runs.admit(7, ran), Admission::Start);
}

/// An endpoint that answers `/slow` only once the test opens its gate, and
/// every other path at once.
struct GatedEndpoint {
    port: u16,
    gate: Arc<Semaphore>,
    slow_calls: Arc<AtomicUsize>,
    answered: Arc<AtomicUsize>,
}

impl GatedEndpoint {
    async fn start() -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test endpoint");
        let port = listener.local_addr().expect("local addr").port();
        let gate = Arc::new(Semaphore::new(0));
        let slow_calls = Arc::new(AtomicUsize::new(0));
        let answered = Arc::new(AtomicUsize::new(0));
        let (gate_in, slow_in, answered_in) = (gate.clone(), slow_calls.clone(), answered.clone());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (gate, slow_calls, answered) =
                    (gate_in.clone(), slow_in.clone(), answered_in.clone());
                tokio::spawn(async move {
                    let mut buffer = [0u8; 2048];
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    if buffer[..read].starts_with(b"GET /slow ") {
                        slow_calls.fetch_add(1, Ordering::SeqCst);
                        let Ok(_open) = gate.acquire().await else {
                            return;
                        };
                    } else {
                        answered.fetch_add(1, Ordering::SeqCst);
                    }
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        Self {
            port,
            gate,
            slow_calls,
            answered,
        }
    }

    /// Wait (bounded) until `/slow` has been called.
    async fn slow_called(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while self.slow_calls.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "/slow was not called within 10s"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn set_next_run(db: &DatabaseConnection, cron_id: i32, next_run: UtcDateTime) {
    crons::Entity::update_many()
        .col_expr(crons::Column::NextRun, Expr::value(next_run))
        .col_expr(crons::Column::Schedule, Expr::value("* * * * *"))
        .filter(crons::Column::Id.eq(cron_id))
        .exec(db)
        .await
        .expect("cron update");
}

async fn next_run_of(db: &DatabaseConnection, cron_id: i32) -> Option<UtcDateTime> {
    crons::Entity::find_by_id(cron_id)
        .one(db)
        .await
        .expect("cron lookup")
        .expect("cron row")
        .next_run
}

/// A cron waiting for a slot still holds its due time, so the next sweep
/// reads that same occurrence. It used to record it as skipped and move the
/// due time on, and the waiting task then ran it anyway: the history showed
/// a skip and a run of one occurrence. It is now left waiting, and runs
/// once, when a slot frees up.
#[tokio::test]
async fn an_occurrence_waiting_for_a_slot_is_not_skipped_and_runs_once() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let endpoint = GatedEndpoint::start().await;
    let (project, environment, queued) = cron_fixture_on_port(&db, endpoint.port).await;
    // Not due yet while `/slow` takes the only slot.
    set_next_run(
        db.as_ref(),
        queued.id,
        Utc::now() + chrono::Duration::hours(1),
    )
    .await;
    // Every minute, and due now: it takes the only slot and holds it.
    crons::ActiveModel {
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
    let mut runs = CronRuns::new(1);

    tokio::time::timeout(
        Duration::from_secs(5),
        service.run_due_crons(&mut runs, Utc::now()),
    )
    .await
    .expect("the scheduler must not wait for a cron's endpoint to answer");
    endpoint.slow_called().await;

    // `queued` comes due while the only slot is taken: it waits for it.
    set_next_run(
        db.as_ref(),
        queued.id,
        Utc::now() - chrono::Duration::minutes(1),
    )
    .await;
    tokio::time::timeout(
        Duration::from_secs(5),
        service.run_due_crons(&mut runs, Utc::now()),
    )
    .await
    .expect("the scheduler must not wait for a slot");
    assert!(runs.in_flight.contains_key(&queued.id), "queued is waiting");
    let waiting_for = next_run_of(db.as_ref(), queued.id).await;

    // A minute on, the next sweep reads the occurrence `queued` is waiting
    // to run: nothing is skipped, and its due time stays put.
    tokio::time::timeout(
        Duration::from_secs(5),
        service.run_due_crons(&mut runs, Utc::now() + chrono::Duration::minutes(2)),
    )
    .await
    .expect("the scheduler must not wait for a slot");
    let history = executions_of(db.as_ref(), queued.id).await;
    assert!(history.is_empty(), "nothing recorded yet: {history:?}");
    assert_eq!(next_run_of(db.as_ref(), queued.id).await, waiting_for);
    assert!(runs.in_flight.contains_key(&queued.id), "still waiting");

    // The slot frees up: the waiting occurrence runs, once.
    endpoint.gate.add_permits(1);
    wait_until_reaped(&mut runs, queued.id).await;
    let history = executions_of(db.as_ref(), queued.id).await;
    let [run] = history.as_slice() else {
        panic!("exactly one run of the waiting occurrence: {history:?}");
    };
    assert_eq!(run.status_code, 200, "{run:?}");
    assert_ne!(
        run.state.as_deref(),
        Some(cron_executions::STATE_SKIPPED),
        "{run:?}"
    );
    assert_eq!(endpoint.answered.load(Ordering::SeqCst), 1);
    assert!(
        next_run_of(db.as_ref(), queued.id)
            .await
            .is_some_and(|next| Some(next) > waiting_for),
        "running the occurrence advances the due time"
    );

    drop(runs);
}
