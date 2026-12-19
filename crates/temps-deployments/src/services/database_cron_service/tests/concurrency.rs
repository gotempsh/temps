// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A sweep never skips the occurrence a cron is still waiting to run, and
//! never counts a run that has ended as still running (#2450).

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The flag of a run that has its slot.
fn running() -> Arc<std::sync::atomic::AtomicBool> {
    Arc::new(std::sync::atomic::AtomicBool::new(true))
}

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
    runs.hold(handle.id(), 7, held, running());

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
    runs.hold(handle.id(), 7, ran, running());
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
    runs.hold(handle.id(), 7, ran, running());
    ended(&handle).await;

    assert_eq!(runs.admit(7, ran), Admission::JustRan);
    runs.begin_sweep();
    assert_eq!(runs.admit(7, ran), Admission::Start);
}

/// An endpoint that answers `/slow` only once the test opens its gate, and
/// every other path at once, with `200` unless built with
/// [`GatedEndpoint::answering`].
struct GatedEndpoint {
    port: u16,
    gate: Arc<Semaphore>,
    slow_calls: Arc<AtomicUsize>,
    answered: Arc<AtomicUsize>,
}

const ANSWER_OK: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

impl GatedEndpoint {
    async fn start() -> Self {
        Self::answering(ANSWER_OK).await
    }

    /// Like [`Self::start`], answering every request with `response`.
    async fn answering(response: &'static [u8]) -> Self {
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
                    let _ = socket.write_all(response).await;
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

/// Sweep once at `now` with `cron` held by a run that is still going (its
/// dispatch of an earlier occurrence), the cron's own row being due.
async fn sweep_while_a_dispatch_is_going(
    db: &Arc<DatabaseConnection>,
    cron: &crons::Model,
) -> Option<UtcDateTime> {
    let earlier = Utc::now() - chrono::Duration::minutes(5);
    set_next_run(
        db.as_ref(),
        cron.id,
        Utc::now() - chrono::Duration::minutes(1),
    )
    .await;
    let due = next_run_of(db.as_ref(), cron.id).await;
    let mut runs = CronRuns::new(1);
    let dispatch = runs.tasks.spawn(std::future::pending::<()>());
    runs.hold(dispatch.id(), cron.id, Some(earlier), running());
    tokio::time::timeout(
        Duration::from_secs(5),
        Arc::new(cron_service(db)).run_due_crons(&mut runs, Utc::now()),
    )
    .await
    .expect("the scheduler must not wait for a dispatch");
    due
}

/// A `job` cron that allows runs to overlap (or replaces the running one)
/// is not skipped as `ConcurrencyForbidden` when its next occurrence comes
/// due during a dispatch: the occurrence stays due, for the dispatcher to
/// apply the policy once the dispatch has finished.
#[tokio::test]
async fn an_overlapping_occurrence_is_left_to_the_policy_unless_it_forbids_overlap() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Allow).await;
    let with_policy = |policy: &'static str| {
        let db = db.clone();
        async move {
            crons::Entity::update_many()
                .col_expr(crons::Column::ConcurrencyPolicy, Expr::value(policy))
                .filter(crons::Column::Id.eq(cron.id))
                .exec(db.as_ref())
                .await
                .expect("policy update");
            crons::Entity::find_by_id(cron.id)
                .one(db.as_ref())
                .await
                .expect("cron lookup")
                .expect("cron row")
        }
    };
    for policy in ["allow", "replace"] {
        let cron = with_policy(policy).await;
        let due = sweep_while_a_dispatch_is_going(&db, &cron).await;
        let history = executions_of(db.as_ref(), cron.id).await;
        assert!(history.is_empty(), "{policy}: nothing skipped: {history:?}");
        assert_eq!(
            next_run_of(db.as_ref(), cron.id).await,
            due,
            "{policy}: the occurrence stays due"
        );
    }

    let cron = with_policy("forbid").await;
    let due = sweep_while_a_dispatch_is_going(&db, &cron).await;
    let history = executions_of(db.as_ref(), cron.id).await;
    let [skipped] = history.as_slice() else {
        panic!("forbid: the occurrence is skipped and recorded: {history:?}");
    };
    assert_eq!(
        skipped.state.as_deref(),
        Some(cron_executions::STATE_SKIPPED)
    );
    assert!(
        next_run_of(db.as_ref(), cron.id).await > due,
        "forbid: the due time moves on"
    );
}

/// A cron removed while its run waits for a slot is not run once the slot
/// frees up: the run reads the cron again first.
#[tokio::test]
async fn a_cron_removed_while_waiting_for_a_slot_does_not_run() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let endpoint = GatedEndpoint::start().await;
    let (project, environment, queued) = cron_fixture_on_port(&db, endpoint.port).await;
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

    // Removed (a redeploy without it) while it waits.
    crons::Entity::update_many()
        .col_expr(crons::Column::DeletedAt, Expr::value(Utc::now()))
        .filter(crons::Column::Id.eq(queued.id))
        .exec(db.as_ref())
        .await
        .expect("cron removal");
    endpoint.gate.add_permits(1);
    wait_until_reaped(&mut runs, queued.id).await;

    let history = executions_of(db.as_ref(), queued.id).await;
    assert!(history.is_empty(), "nothing ran: {history:?}");
    assert_eq!(endpoint.answered.load(Ordering::SeqCst), 0);
    drop(runs);
}

/// Recording a skipped occurrence and moving the due time past it commit
/// together: when the record cannot be written, the due time is not moved
/// either, so the next sweep tries again instead of losing the occurrence
/// from the history.
#[tokio::test]
async fn a_skip_that_cannot_be_recorded_does_not_move_the_due_time() {
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase, MockExecResult};
    let due = Utc::now() - chrono::Duration::minutes(1);
    let cron = crons::Model {
        id: 9,
        project_id: 1,
        environment_id: 2,
        path: "/api/cron/finalize".to_string(),
        schedule: "* * * * *".to_string(),
        created_at: due,
        updated_at: due,
        next_run: Some(due),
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
    };
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_query_errors([DbErr::Custom("execution insert refused".to_string())])
            .into_connection(),
    );

    let result = cron_service(&db).skip_in_flight(&cron, Utc::now()).await;
    assert!(result.is_err(), "the failed record is reported");
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    // Both writes ran in one transaction, which was rolled back.
    let [transaction] = log.as_slice() else {
        panic!("one transaction holding every statement: {log:?}");
    };
    let statements: Vec<String> = transaction
        .statements()
        .iter()
        .map(|statement| statement.sql.clone())
        .collect();
    let kinds: Vec<&str> = statements
        .iter()
        .map(|sql| sql.split_whitespace().next().unwrap_or_default())
        .collect();
    assert_eq!(
        kinds,
        ["BEGIN", "UPDATE", "INSERT", "ROLLBACK"],
        "{statements:?}"
    );
}

/// A run still waiting for a slot holds an occurrence that has not run.
/// When a redeploy reschedules the cron meanwhile, the occurrence the sweep
/// reads is not one that overlaps a running call: it is left alone.
#[tokio::test]
async fn a_rescheduled_cron_whose_run_waits_for_a_slot_is_not_overlapping() {
    let mut runs = CronRuns::new(1);
    let held = Some(Utc::now() - chrono::Duration::minutes(1));
    let rescheduled = Some(Utc::now());
    let waiting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handle = runs.tasks.spawn(std::future::pending::<()>());
    runs.hold(handle.id(), 7, held, waiting.clone());

    assert_eq!(runs.admit(7, rescheduled), Admission::Rescheduled);
    waiting.store(true, Ordering::SeqCst);
    assert_eq!(runs.admit(7, rescheduled), Admission::Overlaps);
}

/// Hold `cron` with a run of an earlier occurrence (`started`: it has a
/// slot), make its row due at `due`, and sweep once.
async fn sweep_with_a_held_run(
    db: &Arc<DatabaseConnection>,
    cron_id: i32,
    due: UtcDateTime,
    started: bool,
) -> Option<UtcDateTime> {
    set_next_run(db.as_ref(), cron_id, due).await;
    let due = next_run_of(db.as_ref(), cron_id).await;
    let mut runs = CronRuns::new(1);
    let run = runs.tasks.spawn(std::future::pending::<()>());
    runs.hold(
        run.id(),
        cron_id,
        Some(Utc::now() - chrono::Duration::hours(1)),
        Arc::new(std::sync::atomic::AtomicBool::new(started)),
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        Arc::new(cron_service(db)).run_due_crons(&mut runs, Utc::now()),
    )
    .await
    .expect("the scheduler must not wait for a run");
    due
}

/// Against the real schema: the rescheduled cron whose run waits for a slot
/// gets no `ConcurrencyForbidden` record, and its due time stays put.
#[tokio::test]
async fn a_cron_rescheduled_while_waiting_for_a_slot_records_no_skip() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (_, _, cron) = cron_fixture_on_port(&db, 1).await;
    let due = sweep_with_a_held_run(
        &db,
        cron.id,
        Utc::now() - chrono::Duration::minutes(1),
        false,
    )
    .await;
    let history = executions_of(db.as_ref(), cron.id).await;
    assert!(history.is_empty(), "nothing skipped: {history:?}");
    assert_eq!(next_run_of(db.as_ref(), cron.id).await, due);
}

/// A skipped occurrence moves the due time to its own successor, not past
/// now: the occurrences in between stay due and are recorded by the next
/// sweeps, instead of disappearing from the history.
#[tokio::test]
async fn a_skip_moves_the_due_time_to_the_next_occurrence_only() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (_, _, cron) = cron_fixture_on_port(&db, 1).await;
    let due = sweep_with_a_held_run(
        &db,
        cron.id,
        Utc::now() - chrono::Duration::minutes(3),
        true,
    )
    .await
    .expect("due");
    let history = executions_of(db.as_ref(), cron.id).await;
    assert_eq!(history.len(), 1, "{history:?}");
    let next = next_run_of(db.as_ref(), cron.id).await.expect("next run");
    assert!(next > due, "moved on from {due}: {next}");
    assert!(
        next <= due + chrono::Duration::minutes(1),
        "to the occurrence right after {due}, not past now: {next}"
    );
}

/// A skip decided on a row that a redeploy has since reconfigured or
/// removed is not committed: the newer configuration decides.
#[tokio::test]
async fn a_skip_is_not_committed_once_the_cron_changed_or_was_removed() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (_, _, cron) = cron_fixture_on_port(&db, 1).await;
    set_next_run(
        db.as_ref(),
        cron.id,
        Utc::now() - chrono::Duration::minutes(1),
    )
    .await;
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    let service = cron_service(&db);

    // Reconfigured (a redeploy changed its policy) after the sweep read it.
    crons::Entity::update_many()
        .col_expr(
            crons::Column::UpdatedAt,
            Expr::value(read.updated_at + chrono::Duration::seconds(1)),
        )
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db.as_ref())
        .await
        .expect("reconfigure");
    service
        .skip_in_flight(&read, Utc::now())
        .await
        .expect("skip");
    assert!(executions_of(db.as_ref(), cron.id).await.is_empty());
    assert_eq!(next_run_of(db.as_ref(), cron.id).await, read.next_run);

    // Removed after the sweep read it.
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    crons::Entity::update_many()
        .col_expr(crons::Column::DeletedAt, Expr::value(Utc::now()))
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db.as_ref())
        .await
        .expect("remove");
    service
        .skip_in_flight(&read, Utc::now())
        .await
        .expect("skip");
    assert!(executions_of(db.as_ref(), cron.id).await.is_empty());
    assert_eq!(next_run_of(db.as_ref(), cron.id).await, read.next_run);
}

/// Run the task of `cron`'s occurrence as read (`read`), with a free slot,
/// swept at `swept_at`; returns whether it counted itself as started.
async fn run_task(
    service: Arc<DatabaseCronConfigService>,
    read: crons::Model,
    swept_at: UtcDateTime,
) -> bool {
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    tokio::time::timeout(
        Duration::from_secs(10),
        service.run_when_a_slot_is_free(
            read,
            swept_at,
            Arc::new(Semaphore::new(1)),
            started.clone(),
        ),
    )
    .await
    .expect("the run ends");
    started.load(Ordering::SeqCst)
}

/// A run counts as started only once it has claimed an occurrence, never
/// on getting its slot. A sweep reading a rescheduled due time before the
/// claim then sees a reschedule, which skips nothing; counted as started on
/// the slot, the sweep recorded that occurrence as skipped and moved the
/// due time on, and the run then found nothing due: the occurrence was lost.
#[tokio::test]
async fn a_run_counts_as_started_only_once_it_has_claimed_its_occurrence() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let endpoint = GatedEndpoint::start().await;
    let (_, _, cron) = cron_fixture_on_port(&db, endpoint.port).await;
    let service = Arc::new(cron_service(&db));

    // Read as due; rescheduled to later before the run got its slot.
    set_next_run(
        db.as_ref(),
        cron.id,
        Utc::now() - chrono::Duration::minutes(1),
    )
    .await;
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    let rescheduled = Utc::now() + chrono::Duration::hours(1);
    set_next_run(db.as_ref(), cron.id, rescheduled).await;
    let rescheduled = next_run_of(db.as_ref(), cron.id).await;

    assert!(
        !run_task(service.clone(), read.clone(), Utc::now()).await,
        "nothing was due, so nothing was claimed"
    );
    assert!(executions_of(db.as_ref(), cron.id).await.is_empty());
    assert_eq!(next_run_of(db.as_ref(), cron.id).await, rescheduled);
    assert_eq!(endpoint.answered.load(Ordering::SeqCst), 0);

    // Rescheduled to an occurrence that is due: the run claims and runs it.
    let due = Utc::now() - chrono::Duration::seconds(30);
    set_next_run(db.as_ref(), cron.id, due).await;
    let due = next_run_of(db.as_ref(), cron.id).await;
    assert!(
        run_task(service, read, Utc::now()).await,
        "the claimed occurrence counts as started"
    );
    let history = executions_of(db.as_ref(), cron.id).await;
    let [run] = history.as_slice() else {
        panic!("one run of the rescheduled occurrence: {history:?}");
    };
    assert_eq!(run.status_code, 200, "{run:?}");
    assert!(
        next_run_of(db.as_ref(), cron.id)
            .await
            .is_some_and(|next| Some(next) > due),
        "the due time moved past the claimed occurrence"
    );
}

/// A run that waited for a slot past its starting deadline is recorded as
/// having missed it: the deadline counts to when the run could start, not
/// to the sweep that found it due. Having waited into its cron's next
/// occurrence, it does not discard that one too: the next occurrence can
/// still start within its deadline, so the same run starts it, and the
/// cron moves on to the occurrence after.
#[tokio::test]
async fn a_run_that_waited_past_its_starting_deadline_misses_it() {
    use chrono::Timelike;
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
    assert_eq!(cron.starting_deadline_seconds, Some(300));
    // Every minute. The run due a minute ago ("12:00") waited until now,
    // into this minute's occurrence ("12:01"). The deadline is shorter than
    // the 12:00 run's wait and longer than the 12:01 run's.
    let mut into_minute = Utc::now().second();
    if into_minute > 40 {
        tokio::time::sleep(std::time::Duration::from_secs(u64::from(61 - into_minute))).await;
        into_minute = Utc::now().second();
    }
    let deadline = i32::try_from(into_minute + 15).expect("seconds fit");
    crons::Entity::update_many()
        .col_expr(crons::Column::Schedule, Expr::value("* * * * *"))
        .col_expr(
            crons::Column::StartingDeadlineSeconds,
            Expr::value(deadline),
        )
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db.as_ref())
        .await
        .expect("schedule update");
    let due = whole_minute_ago(1);
    let next = whole_minute_ago(0);
    set_next_run(db.as_ref(), cron.id, due).await;
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    let swept_at = read.next_run.expect("due");
    let service = Arc::new(cron_service(&db));
    let plane = nodeless_plane(&db);
    service.set_workload_plane(plane.clone());

    assert!(run_task(service, read, swept_at).await, "claimed");

    // The 12:00 occurrence missed its deadline; the 12:01 one started.
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    let active = plane.list_active(&owner).await.expect("active");
    assert_eq!(active.len(), 1, "the 12:01 run started: {active:?}");
    let history = executions_of(db.as_ref(), cron.id).await;
    let [missed, caught_up] = history.as_slice() else {
        panic!("the missed occurrence and the one caught up: {history:?}");
    };
    assert_eq!(
        missed.state.as_deref(),
        Some(cron_executions::STATE_SKIPPED),
        "{missed:?}"
    );
    assert!(
        missed
            .error_message
            .as_deref()
            .is_some_and(|m| m.starts_with("MissedStartingDeadline")),
        "{missed:?}"
    );
    assert_eq!(
        caught_up.state.as_deref(),
        Some(cron_executions::STATE_RUNNING),
        "{caught_up:?}"
    );

    // The cron moves on to 12:02: not retired, and not left on 12:01,
    // which would be started again or found past its deadline.
    let next_run = next_run_of(db.as_ref(), cron.id).await;
    assert_eq!(next_run, Some(next + chrono::Duration::minutes(1)));
}

/// A fixed instant on 18 December 2030, after any clock these tests run
/// at, so a run's lateness is the one the test says. The run's clock is the
/// later of the one passed and the real one.
fn in_2030(hour: u32, minute: u32, second: u32) -> UtcDateTime {
    Utc.with_ymd_and_hms(2030, 12, 18, hour, minute, second)
        .single()
        .expect("a valid time")
}

/// A `job` cron on `schedule` with a starting deadline of `deadline`
/// seconds, next due at `due_at`, read back, with a plane its runs start on.
async fn job_cron_due(
    db: &Arc<DatabaseConnection>,
    policy: CronConcurrencyPolicy,
    schedule: &str,
    deadline: i32,
    due_at: UtcDateTime,
) -> (crons::Model, Arc<WorkloadPlane>) {
    let cron = job_cron_fixture(db, policy).await;
    crons::Entity::update_many()
        .col_expr(crons::Column::Schedule, Expr::value(schedule))
        .col_expr(
            crons::Column::StartingDeadlineSeconds,
            Expr::value(deadline),
        )
        .col_expr(crons::Column::NextRun, Expr::value(due_at))
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db.as_ref())
        .await
        .expect("schedule update");
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    (read, nodeless_plane(db))
}

/// The state and message of each recorded run of `cron_id`, oldest first.
async fn outcomes(db: &DatabaseConnection, cron_id: i32) -> Vec<(String, String)> {
    executions_of(db, cron_id)
        .await
        .into_iter()
        .map(|run| {
            (
                run.state.unwrap_or_default(),
                run.error_message
                    .and_then(|m| m.split(':').next().map(str::to_string))
                    .unwrap_or_default(),
            )
        })
        .collect()
}

fn skipped(reason: &str) -> (String, String) {
    (
        cron_executions::STATE_SKIPPED.to_string(),
        reason.to_string(),
    )
}

fn started() -> (String, String) {
    (cron_executions::STATE_RUNNING.to_string(), String::new())
}

/// A run that started past its starting deadline is skipped. When the
/// cron's final occurrence came meanwhile and can still start, that run
/// starts it, and only then is the cron retired. The skip used to publish
/// the final occurrence as already due and leave it to the next sweep, a
/// minute later: past its deadline, it was skipped and the cron retired
/// without its last run.
#[tokio::test]
async fn a_late_run_starts_the_final_occurrence_before_the_cron_is_retired() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    // Its last two occurrences are 12:00 and 12:01.
    let (cron, plane) = job_cron_due(
        &db,
        CronConcurrencyPolicy::Forbid,
        "0 0,1 12 18 12 * 2030",
        30,
        in_2030(12, 0, 0),
    )
    .await;
    let service = cron_service(&db);
    service.set_workload_plane(plane.clone());

    // 70s late: 12:00 missed its deadline, 12:01 is 10s late and starts.
    service
        .process_cron(&cron, in_2030(12, 1, 10))
        .await
        .expect("run");

    assert_eq!(
        outcomes(db.as_ref(), cron.id).await,
        vec![skipped("MissedStartingDeadline"), started()]
    );
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    assert_eq!(plane.list_active(&owner).await.expect("active").len(), 1);
    assert_eq!(
        next_run_of(db.as_ref(), cron.id).await,
        Some(DatabaseCronConfigService::retired_sentinel()),
        "retired once its last occurrence started"
    );
}

/// An every-minute cron whose run started late, with a starting deadline
/// shorter than the minute between sweeps. The next run is the earliest
/// occurrence that can still start: the one that came meanwhile, started by
/// the late run itself, and then the cron is back on time. It used to be
/// published as due and found by the next sweep, a minute later, already
/// past its deadline; that skip published the next one already late in
/// turn, and no occurrence ever ran again.
#[tokio::test]
async fn a_delayed_every_minute_cron_is_back_on_time_after_one_catch_up() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (cron, plane) = job_cron_due(
        &db,
        CronConcurrencyPolicy::Allow,
        "* * * * *",
        10,
        in_2030(12, 0, 0),
    )
    .await;
    let service = cron_service(&db);
    service.set_workload_plane(plane.clone());

    // A first sweep delayed past 12:01; then sweeps a second into each
    // following minute, as the scheduler makes them.
    for swept_at in [in_2030(12, 1, 5), in_2030(12, 2, 1), in_2030(12, 3, 1)] {
        let due = DatabaseCronConfigService::due_crons_query(swept_at)
            .all(db.as_ref())
            .await
            .expect("due crons");
        for cron in due.iter().filter(|due| due.id == cron.id) {
            service.process_cron(cron, swept_at).await.expect("run");
        }
    }

    // 12:00 missed; 12:01 (caught up), 12:02 and 12:03 started.
    assert_eq!(
        outcomes(db.as_ref(), cron.id).await,
        vec![
            skipped("MissedStartingDeadline"),
            started(),
            started(),
            started()
        ]
    );
    assert_eq!(
        next_run_of(db.as_ref(), cron.id).await,
        Some(in_2030(12, 4, 0))
    );
}

/// Two Temps servers sharing a database run the same late occurrence at
/// once, and then sweep again. Exactly one of them claims it and the
/// occurrence it catches up, and starts that one once: the claim never
/// publishes an occurrence that is already due, so the other server cannot
/// claim and start it too while the first is still dispatching.
#[tokio::test]
async fn a_caught_up_occurrence_is_started_once_across_schedulers() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    // `allow`, so a second start would not be hidden by a forbid skip.
    let (cron, plane) = job_cron_due(
        &db,
        CronConcurrencyPolicy::Allow,
        "* * * * *",
        30,
        in_2030(12, 0, 0),
    )
    .await;
    let (this_server, other_server) = (cron_service(&db), cron_service(&db));
    this_server.set_workload_plane(plane.clone());
    other_server.set_workload_plane(plane.clone());
    let now = in_2030(12, 1, 10);

    let (this_run, other_run) = tokio::join!(
        this_server.process_cron(&cron, now),
        other_server.process_cron(&cron, now)
    );
    this_run.expect("this server's run");
    other_run.expect("the other server's run");

    // Both sweep again within the same minute: nothing is due.
    let due = DatabaseCronConfigService::due_crons_query(now)
        .all(db.as_ref())
        .await
        .expect("due crons");
    assert!(
        due.iter().all(|due| due.id != cron.id),
        "no occurrence of the cron is left due: {:?}",
        next_run_of(db.as_ref(), cron.id).await
    );
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    let (this_run, other_run) = tokio::join!(
        this_server.process_cron(&read, now),
        other_server.process_cron(&read, now)
    );
    this_run.expect("this server's sweep");
    other_run.expect("the other server's sweep");

    assert_eq!(
        outcomes(db.as_ref(), cron.id).await,
        vec![skipped("MissedStartingDeadline"), started()],
        "12:00 missed once, 12:01 started once"
    );
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    assert_eq!(plane.list_active(&owner).await.expect("active").len(), 1);
    assert_eq!(
        next_run_of(db.as_ref(), cron.id).await,
        Some(in_2030(12, 2, 0))
    );
}

/// What follows a claimed occurrence: the earliest occurrence that can
/// still start. One that has already come is caught up by the claiming run,
/// and `next_run` is always after the clock, never an occurrence already due
/// (which the next sweep would find past its deadline).
#[test]
fn the_occurrence_after_a_late_run_is_the_earliest_that_can_still_start() {
    let at = |h: u32, m: u32, s: u32| {
        Utc.with_ymd_and_hms(2026, 12, 18, h, m, s)
            .single()
            .expect("a valid time")
    };
    let after = |catch_up: Option<UtcDateTime>, next_run: Option<UtcDateTime>| AfterDue {
        catch_up,
        next_run,
    };
    let every_minute = Schedule::from_str("0 * * * * *").expect("schedule");
    // Its last two occurrences are 12:00 and 12:01.
    let ending = Schedule::from_str("0 0,1 12 18 12 * 2026").expect("schedule");
    let due = at(12, 0, 0);

    // Waited into 12:01, which can still start within 30s: caught up, and
    // the cron moves on to 12:02.
    assert_eq!(
        after_due(&every_minute, due, at(12, 1, 10), Some(30)),
        after(Some(at(12, 1, 0)), Some(at(12, 2, 0)))
    );
    assert_eq!(
        after_due(&ending, due, at(12, 1, 10), Some(30)),
        after(Some(at(12, 1, 0)), None),
        "the final occurrence is caught up, not retired with the late run"
    );
    // A deadline shorter than the minute between sweeps: 12:01 still runs
    // now, rather than being published for a sweep it would miss.
    assert_eq!(
        after_due(&every_minute, due, at(12, 1, 5), Some(10)),
        after(Some(at(12, 1, 0)), Some(at(12, 2, 0)))
    );
    // 12:01 is itself past its deadline: missed too, on to 12:02.
    assert_eq!(
        after_due(&every_minute, due, at(12, 1, 40), Some(30)),
        after(None, Some(at(12, 2, 0)))
    );
    assert_eq!(
        after_due(&ending, due, at(12, 1, 40), Some(30)),
        after(None, None)
    );
    // A backlog: the earliest occurrence within the deadline is caught up,
    // only that one, and the cron resumes after the clock.
    assert_eq!(
        after_due(&every_minute, due, at(12, 5, 10), Some(300)),
        after(Some(at(12, 1, 0)), Some(at(12, 6, 0)))
    );
    assert_eq!(
        after_due(&every_minute, due, at(12, 10, 10), Some(300)),
        after(Some(at(12, 6, 0)), Some(at(12, 11, 0))),
        "occurrences past their deadline are not caught up"
    );
    // On time, or with no deadline: the first occurrence after the clock.
    assert_eq!(
        after_due(&every_minute, due, at(12, 0, 2), Some(30)),
        after(None, Some(at(12, 1, 0)))
    );
    assert_eq!(
        after_due(&every_minute, due, at(12, 1, 10), None),
        after(None, Some(at(12, 2, 0)))
    );
    // An occurrence exactly on the clock is due, so it is caught up rather
    // than published.
    assert_eq!(
        after_due(&every_minute, due, at(12, 1, 0), Some(30)),
        after(Some(at(12, 1, 0)), Some(at(12, 2, 0)))
    );
}

/// A run that ended before claiming its occurrence (it could not read the
/// cron again, say) ran nothing. A sweep that still reads that occurrence
/// starts it again; taking it as just run left it to a later sweep, by
/// which time a short starting deadline had passed and it was recorded as
/// missed.
#[tokio::test]
async fn a_run_that_ended_before_claiming_its_occurrence_is_retried_at_once() {
    let mut runs = CronRuns::new(1);
    runs.begin_sweep();
    let due = Some(Utc::now() - chrono::Duration::minutes(1));
    let handle = runs.tasks.spawn(async {});
    runs.hold(
        handle.id(),
        7,
        due,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    ended(&handle).await;

    assert_eq!(runs.admit(7, due), Admission::Start);
}

/// The starting deadline counts to when the run has read its cron again,
/// not to when it got its slot: reading the cron can wait on the database
/// (here, a lock held past the deadline), and the run must not then start
/// late.
#[tokio::test]
async fn a_run_whose_cron_read_waited_past_its_starting_deadline_misses_it() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
    crons::Entity::update_many()
        .col_expr(crons::Column::StartingDeadlineSeconds, Expr::value(2))
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db.as_ref())
        .await
        .expect("deadline update");
    let due = Utc::now();
    set_next_run(db.as_ref(), cron.id, due).await;
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    let service = cron_service(&db);
    let plane = nodeless_plane(&db);
    service.set_workload_plane(plane.clone());

    // Another session locks the crons table, so reading the cron again
    // waits until the deadline has passed.
    let lock = db.begin().await.expect("lock transaction");
    lock.execute_unprepared("LOCK TABLE crons IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("lock crons");
    let run = tokio::spawn(run_task(Arc::new(service), read, Utc::now()));
    tokio::time::sleep(Duration::from_secs(3)).await;
    lock.commit().await.expect("release lock");
    run.await.expect("run task");

    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    assert!(
        plane.list_active(&owner).await.expect("active").is_empty(),
        "no run started after its deadline"
    );
    let history = executions_of(db.as_ref(), cron.id).await;
    let [missed] = history.as_slice() else {
        panic!("one record of the missed occurrence: {history:?}");
    };
    assert!(
        missed
            .error_message
            .as_deref()
            .is_some_and(|m| m.starts_with("MissedStartingDeadline")),
        "{missed:?}"
    );
}

/// Two Temps servers sharing a database read the same due occurrence. One
/// records it as skipped (its previous run is still going there) and moves
/// the due time on; the other must then not call the endpoint for it. The
/// HTTP claim used to move the due time whatever it was, so both acted on
/// one occurrence: a skip and a call.
#[tokio::test]
async fn an_http_occurrence_another_server_skipped_is_not_called() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let endpoint = GatedEndpoint::start().await;
    let (_, _, cron) = cron_fixture_on_port(&db, endpoint.port).await;
    // A whole minute well past, so the occurrences below do not depend on
    // the second this runs at.
    set_next_run(db.as_ref(), cron.id, whole_minute_ago(10)).await;
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    let (this_server, other_server) = (cron_service(&db), cron_service(&db));

    other_server
        .skip_in_flight(&read, Utc::now())
        .await
        .expect("skip");
    let skipped_to = next_run_of(db.as_ref(), cron.id).await;
    this_server
        .process_cron(&read, Utc::now())
        .await
        .expect("run");

    assert_eq!(endpoint.answered.load(Ordering::SeqCst), 0, "not called");
    let history = executions_of(db.as_ref(), cron.id).await;
    let [skipped] = history.as_slice() else {
        panic!("only the skip is recorded: {history:?}");
    };
    assert_eq!(
        skipped.state.as_deref(),
        Some(cron_executions::STATE_SKIPPED)
    );
    assert_eq!(next_run_of(db.as_ref(), cron.id).await, skipped_to);

    // The occurrence the skip moved on to is still run, once.
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    let now = read.next_run.expect("due") + chrono::Duration::seconds(1);
    this_server.process_cron(&read, now).await.expect("run");
    other_server.process_cron(&read, now).await.expect("run");
    assert_eq!(endpoint.answered.load(Ordering::SeqCst), 1, "called once");
}

/// The start of the minute `minutes` before this one.
fn whole_minute_ago(minutes: i64) -> UtcDateTime {
    use chrono::Timelike;
    (Utc::now() - chrono::Duration::minutes(minutes))
        .with_second(0)
        .and_then(|t| t.with_nanosecond(0))
        .expect("a whole minute")
}

/// The claim takes the cron's row lock, and another transaction can hold
/// it (a redeploy, another server's claim). The starting deadline counts to
/// when the lock was taken: the clock read before the claim made a run that
/// waited past its deadline start anyway.
#[tokio::test]
async fn a_claim_that_waited_on_the_row_lock_past_the_starting_deadline_misses_it() {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement, TransactionTrait};
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
    crons::Entity::update_many()
        .col_expr(crons::Column::StartingDeadlineSeconds, Expr::value(2))
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db.as_ref())
        .await
        .expect("deadline update");
    set_next_run(db.as_ref(), cron.id, Utc::now()).await;
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    let service = cron_service(&db);
    let plane = nodeless_plane(&db);
    service.set_workload_plane(plane.clone());

    // Another transaction holds the cron's row: reading it does not wait,
    // claiming it does, until past the deadline.
    let lock = db.begin().await.expect("lock transaction");
    lock.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT id FROM crons WHERE id = $1 FOR UPDATE",
        vec![cron.id.into()],
    ))
    .await
    .expect("lock the cron row");
    let run = tokio::spawn(run_task(Arc::new(service), read, Utc::now()));
    tokio::time::sleep(Duration::from_secs(3)).await;
    lock.commit().await.expect("release lock");
    assert!(run.await.expect("run task"), "the occurrence was claimed");

    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    assert!(
        plane.list_active(&owner).await.expect("active").is_empty(),
        "no run started after its deadline"
    );
    let history = executions_of(db.as_ref(), cron.id).await;
    let [missed] = history.as_slice() else {
        panic!("one record of the missed occurrence: {history:?}");
    };
    assert_eq!(
        missed.state.as_deref(),
        Some(cron_executions::STATE_SKIPPED),
        "{missed:?}"
    );
    assert!(
        missed
            .error_message
            .as_deref()
            .is_some_and(|m| m.starts_with("MissedStartingDeadline")),
        "{missed:?}"
    );
}

/// Two Temps servers share a database. One calls an HTTP cron whose
/// endpoint takes longer than the cron's interval; when the next occurrence
/// comes due, the other server must not call it again, since `http` crons
/// forbid overlap. Each server only knew its own calls, so it did. A call
/// recorded as running for longer than any call can take (its server
/// stopped) no longer holds the cron back.
#[tokio::test]
async fn an_http_cron_is_not_called_again_while_another_server_calls_it() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let endpoint = GatedEndpoint::start().await;
    let (project, environment, _) = cron_fixture_on_port(&db, endpoint.port).await;
    let slow = crons::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        path: Set("/slow".to_string()),
        schedule: Set("* * * * *".to_string()),
        next_run: Set(Some(whole_minute_ago(2))),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("slow cron insert");
    let read = |db: Arc<DatabaseConnection>| async move {
        crons::Entity::find_by_id(slow.id)
            .one(db.as_ref())
            .await
            .expect("cron lookup")
            .expect("cron row")
    };
    let (this_server, other_server) = (Arc::new(cron_service(&db)), cron_service(&db));

    let first = read(db.clone()).await;
    let calling = this_server.clone();
    let call = tokio::spawn(async move { calling.process_cron(&first, Utc::now()).await });
    endpoint.slow_called().await;

    // The next occurrence comes due while the first call is still going.
    set_next_run(db.as_ref(), slow.id, whole_minute_ago(1)).await;
    let second = read(db.clone()).await;
    tokio::time::timeout(
        Duration::from_secs(10),
        other_server.process_cron(&second, Utc::now()),
    )
    .await
    .expect("the other server did not wait on a second call of /slow")
    .expect("run");
    assert_eq!(endpoint.slow_calls.load(Ordering::SeqCst), 1, "called once");
    let history = executions_of(db.as_ref(), slow.id).await;
    let states: Vec<_> = history.iter().map(|row| row.state.as_deref()).collect();
    assert!(
        states.contains(&Some(cron_executions::STATE_RUNNING))
            && states.contains(&Some(cron_executions::STATE_SKIPPED))
            && history.len() == 2,
        "the call running and the occurrence skipped: {history:?}"
    );

    endpoint.gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the call ends")
        .expect("call task")
        .expect("run");
    let history = executions_of(db.as_ref(), slow.id).await;
    let answered: Vec<_> = history.iter().filter(|row| row.state.is_none()).collect();
    let [answered] = answered.as_slice() else {
        panic!("the running call is recorded with its answer: {history:?}");
    };
    assert_eq!(answered.status_code, 200, "{answered:?}");

    // A call left running by a server that stopped, past any call's length,
    // does not stop the next occurrence.
    let stale = cron_executions::ActiveModel {
        cron_id: Set(slow.id),
        executed_at: Set(Utc::now()
            - chrono::Duration::from_std(HTTP_CALL_STALE_AFTER).expect("duration")
            - chrono::Duration::minutes(1)),
        url: Set("/slow".to_string()),
        status_code: Set(0),
        headers: Set("{}".to_string()),
        response_time_ms: Set(0),
        state: Set(Some(cron_executions::STATE_RUNNING.to_string())),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("stale call");
    let stale_id = stale.id;
    set_next_run(db.as_ref(), slow.id, whole_minute_ago(1)).await;
    let third = read(db.clone()).await;
    endpoint.gate.add_permits(1);
    other_server
        .process_cron(&third, Utc::now())
        .await
        .expect("run");
    assert_eq!(
        endpoint.slow_calls.load(Ordering::SeqCst),
        2,
        "called again"
    );
    // And it is no longer recorded as running: it failed, and says why.
    let interrupted = cron_executions::Entity::find_by_id(stale_id)
        .one(db.as_ref())
        .await
        .expect("execution lookup")
        .expect("execution row");
    assert_eq!(
        interrupted.state.as_deref(),
        Some(cron_executions::STATE_FAILED),
        "{interrupted:?}"
    );
    assert!(
        interrupted
            .error_message
            .as_deref()
            .is_some_and(|m| m.starts_with("Interrupted")),
        "{interrupted:?}"
    );
    assert!(interrupted.finished_at.is_some(), "{interrupted:?}");
}

/// A call whose deployment cannot be looked up (the database failed) is
/// not made, and its row is closed as failed in the history: left running,
/// it would skip the cron's next occurrences until it went stale.
#[tokio::test]
async fn an_http_call_whose_deployment_lookup_failed_does_not_hold_the_cron() {
    use sea_orm::ConnectionTrait;
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let endpoint = GatedEndpoint::start().await;
    let (_, _, cron) = cron_fixture_on_port(&db, endpoint.port).await;
    set_next_run(db.as_ref(), cron.id, whole_minute_ago(2)).await;
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    let service = cron_service(&db);

    // The claim reads only `crons` and `cron_executions`; the lookup that
    // follows fails.
    db.execute_unprepared("ALTER TABLE deployment_containers RENAME TO deployment_containers_away")
        .await
        .expect("hide the replicas");
    let failed = service.process_cron(&read, Utc::now()).await;
    db.execute_unprepared("ALTER TABLE deployment_containers_away RENAME TO deployment_containers")
        .await
        .expect("restore the replicas");
    assert!(
        matches!(failed, Err(CronServiceError::DatabaseError(_))),
        "{failed:?}"
    );
    assert_eq!(endpoint.answered.load(Ordering::SeqCst), 0, "not called");
    let history = executions_of(db.as_ref(), cron.id).await;
    let [call] = history.as_slice() else {
        panic!("one record of the call that was not made: {history:?}");
    };
    assert_eq!(
        call.state.as_deref(),
        Some(cron_executions::STATE_FAILED),
        "{call:?}"
    );
    assert!(
        call.error_message
            .as_deref()
            .is_some_and(|m| m.starts_with("DatabaseError")),
        "{call:?}"
    );

    // The next occurrence is called, not skipped behind that row.
    set_next_run(db.as_ref(), cron.id, whole_minute_ago(1)).await;
    let read = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("cron lookup")
        .expect("cron row");
    service.process_cron(&read, Utc::now()).await.expect("run");
    assert_eq!(endpoint.answered.load(Ordering::SeqCst), 1, "called");
}

/// The endpoint answered, but the database failed while the answer was
/// written, and while the call's alarm was stored. Both are kept and written
/// by the next sweep: the alarm is raised, and the row, left `running`, does
/// not skip the cron's next occurrences until it goes stale.
#[tokio::test]
async fn an_answer_that_could_not_be_recorded_neither_holds_the_cron_nor_loses_its_alarm() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let endpoint = GatedEndpoint::answering(
        b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    )
    .await;
    let (project, environment, fixture) = cron_fixture_on_port(&db, endpoint.port).await;
    // Only the cron under test is due when the sweep runs.
    set_next_run(
        db.as_ref(),
        fixture.id,
        Utc::now() + chrono::Duration::hours(1),
    )
    .await;
    let slow = crons::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        path: Set("/slow".to_string()),
        schedule: Set("* * * * *".to_string()),
        next_run: Set(Some(whole_minute_ago(2))),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("slow cron insert");
    let read = |db: Arc<DatabaseConnection>| async move {
        crons::Entity::find_by_id(slow.id)
            .one(db.as_ref())
            .await
            .expect("cron lookup")
            .expect("cron row")
    };
    let queue = Arc::new(RecordingQueue(std::sync::Mutex::new(Vec::new())));
    let service = Arc::new(
        DatabaseCronConfigService::new(
            db.clone(),
            queue.clone(),
            create_test_deployment_token_service(db.clone()),
            test_encryption_service(),
        )
        .expect("cron service"),
    );
    service.set_alarm_service(Arc::new(AlarmService::new(
        db.clone(),
        Arc::new(NoopNotificationService),
        queue.clone(),
    )));

    let first = read(db.clone()).await;
    let calling = service.clone();
    let call = tokio::spawn(async move { calling.process_cron(&first, Utc::now()).await });
    endpoint.slow_called().await;
    // The answer comes while neither its row nor its alarm can be stored.
    hide(db.as_ref(), &["cron_executions", "alarms"]).await;
    endpoint.gate.add_permits(1);
    let failed = tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the call ends")
        .expect("call task");
    assert!(
        matches!(
            failed,
            Err(CronServiceError::ExecutionFailed { status: 503, .. })
        ),
        "the call's failure is reported, not the write's: {failed:?}"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while service.pending.alarms() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the alarm that could not be stored is kept"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    restore(db.as_ref(), &["cron_executions", "alarms"]).await;
    let history = executions_of(db.as_ref(), slow.id).await;
    let [unanswered] = history.as_slice() else {
        panic!("the call's row only: {history:?}");
    };
    assert_eq!(
        unanswered.state.as_deref(),
        Some(cron_executions::STATE_RUNNING),
        "{unanswered:?}"
    );

    // The next sweep, with nothing due, writes both.
    service
        .run_due_crons(&mut CronRuns::new(1), Utc::now())
        .await;
    let alarms = wait_for_cron_alarms(db.as_ref(), project.id).await;
    assert_eq!(alarms.len(), 1, "the failed call raised its alarm");
    let history = executions_of(db.as_ref(), slow.id).await;
    assert!(
        history
            .iter()
            .all(|row| row.state.is_none() && row.status_code == 503),
        "answered: {history:?}"
    );

    // The next occurrence is called, not skipped behind that row, and the
    // first call's answer is in the history.
    set_next_run(db.as_ref(), slow.id, whole_minute_ago(1)).await;
    let second = read(db.clone()).await;
    endpoint.gate.add_permits(1);
    let next = tokio::time::timeout(
        Duration::from_secs(10),
        service.process_cron(&second, Utc::now()),
    )
    .await
    .expect("the next call ends");
    assert!(
        matches!(
            next,
            Err(CronServiceError::ExecutionFailed { status: 503, .. })
        ),
        "{next:?}"
    );
    assert_eq!(
        endpoint.slow_calls.load(Ordering::SeqCst),
        2,
        "called again"
    );
    let history = executions_of(db.as_ref(), slow.id).await;
    assert_eq!(history.len(), 2, "{history:?}");
    assert!(
        history
            .iter()
            .all(|row| row.state.is_none() && row.status_code == 503),
        "both calls answered, none skipped or left running: {history:?}"
    );
}

fn answered_call(id: i32) -> cron_executions::Model {
    let at = Utc::now();
    cron_executions::Model {
        id,
        cron_id: 9,
        executed_at: at,
        url: "http://127.0.0.1:3000/api/cron/finalize".to_string(),
        status_code: 503,
        headers: "{}".to_string(),
        response_time_ms: 5,
        error_message: Some("unavailable".to_string()),
        workload_id: None,
        state: None,
        exit_code: None,
        attempt: None,
        finished_at: None,
        output_tail: None,
        workflow_run_id: None,
    }
}

fn http_cron() -> crons::Model {
    let at = Utc::now();
    crons::Model {
        id: 9,
        project_id: 1,
        environment_id: 2,
        path: "/api/cron/finalize".to_string(),
        schedule: "* * * * *".to_string(),
        created_at: at,
        updated_at: at,
        next_run: Some(at),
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

fn answer_of(model: &cron_executions::Model) -> cron_executions::ActiveModel {
    let mut answered: cron_executions::ActiveModel = model.clone().into();
    answered.id = sea_orm::ActiveValue::Unchanged(model.id);
    answered.state = Set(None);
    answered
}

/// A dropped connection while the answer is written is retried, and the
/// answer is recorded; an error that retrying cannot fix is not retried,
/// and the answer is kept and written by the next sweep.
#[tokio::test]
async fn an_answer_write_is_retried_only_when_the_failure_is_transient() {
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase, RuntimeErr};
    let call = answered_call(41);
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Conn(RuntimeErr::Internal(
                "connection reset".to_string(),
            ))])
            .append_query_results([[call.clone()]])
            .into_connection(),
    );
    let service = cron_service(&db);
    service
        .record_completion(&http_cron(), call.id, answer_of(&call), Utc::now())
        .await
        .expect("recorded on the second attempt");
    assert_eq!(service.pending.len(), 0);
    drop(service);
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    assert_eq!(log.len(), 2, "written twice: {log:?}");

    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("statement refused".to_string())])
            .append_query_results([[call.clone()]])
            .into_connection(),
    );
    let service = cron_service(&db);
    let failed = service
        .record_completion(&http_cron(), call.id, answer_of(&call), Utc::now())
        .await;
    assert!(
        matches!(failed, Err(CronServiceError::DatabaseError(_))),
        "{failed:?}"
    );
    assert_eq!(service.pending.len(), 1, "kept");
    service.flush_pending_completions(Some(9)).await;
    assert_eq!(service.pending.len(), 0, "written");
    drop(service);
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    assert_eq!(log.len(), 2, "tried once, then written once: {log:?}");
}

#[test]
fn only_a_failure_that_clears_by_itself_is_transient() {
    use sea_orm::{sqlx, ConnAcquireErr, DbErr, RuntimeErr};
    for transient in [
        DbErr::Conn(RuntimeErr::Internal("reset".to_string())),
        DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        DbErr::Exec(RuntimeErr::SqlxError(sqlx::Error::PoolTimedOut)),
        DbErr::Exec(RuntimeErr::SqlxError(sqlx::Error::Io(
            std::io::Error::from(std::io::ErrorKind::ConnectionReset),
        ))),
        DbErr::Query(RuntimeErr::SqlxError(sqlx::Error::PoolClosed)),
    ] {
        assert!(is_transient_db_error(&transient), "{transient}");
    }
    for lasting in [
        DbErr::Custom("refused".to_string()),
        DbErr::RecordNotUpdated,
        DbErr::Exec(RuntimeErr::Internal("syntax".to_string())),
        DbErr::Query(RuntimeErr::SqlxError(sqlx::Error::RowNotFound)),
    ] {
        assert!(!is_transient_db_error(&lasting), "{lasting}");
    }
}

/// Rename each of `tables` away, so statements on it fail.
async fn hide(db: &DatabaseConnection, tables: &[&str]) {
    use sea_orm::ConnectionTrait;
    for table in tables {
        db.execute_unprepared(&format!("ALTER TABLE {table} RENAME TO {table}_away"))
            .await
            .unwrap_or_else(|e| panic!("hide {table}: {e}"));
    }
}

/// Undo [`hide`].
async fn restore(db: &DatabaseConnection, tables: &[&str]) {
    use sea_orm::ConnectionTrait;
    for table in tables {
        db.execute_unprepared(&format!("ALTER TABLE {table}_away RENAME TO {table}"))
            .await
            .unwrap_or_else(|e| panic!("restore {table}: {e}"));
    }
}

async fn http_cron_at(
    db: &DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    schedule: &str,
) -> crons::Model {
    crons::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        path: Set("/slow".to_string()),
        schedule: Set(schedule.to_string()),
        next_run: Set(Some(whole_minute_ago(2))),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("cron insert")
}

async fn cron_row(db: &DatabaseConnection, cron_id: i32) -> crons::Model {
    crons::Entity::find_by_id(cron_id)
        .one(db)
        .await
        .expect("cron lookup")
        .expect("cron row")
}

/// Call `cron_id` on `service` while its answer cannot be written, and
/// return the call's row, left `running`.
async fn call_losing_its_answer(
    db: &Arc<DatabaseConnection>,
    endpoint: &GatedEndpoint,
    service: &Arc<DatabaseCronConfigService>,
    cron_id: i32,
) -> cron_executions::Model {
    let due = cron_row(db.as_ref(), cron_id).await;
    let calling = Arc::clone(service);
    let call = tokio::spawn(async move { calling.process_cron(&due, Utc::now()).await });
    endpoint.slow_called().await;
    hide(db.as_ref(), &["cron_executions"]).await;
    endpoint.gate.add_permits(1);
    let lost = tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the call ends")
        .expect("call task");
    restore(db.as_ref(), &["cron_executions"]).await;
    assert!(
        matches!(lost, Err(CronServiceError::DatabaseError(_))),
        "{lost:?}"
    );
    let history = executions_of(db.as_ref(), cron_id).await;
    let [running] = history.as_slice() else {
        panic!("the call's row only: {history:?}");
    };
    assert_eq!(
        running.state.as_deref(),
        Some(cron_executions::STATE_RUNNING),
        "{running:?}"
    );
    running.clone()
}

async fn execution(db: &DatabaseConnection, id: i32) -> cron_executions::Model {
    cron_executions::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("execution lookup")
        .expect("execution row")
}

/// An hourly cron's answer that could not be written is written by the
/// next sweep, not an hour later at the cron's next occurrence, by when it
/// would be past the stale cutoff and the call recorded as interrupted.
#[tokio::test]
async fn a_lost_answer_is_written_by_the_next_sweep_though_the_cron_is_not_due() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let endpoint = GatedEndpoint::start().await;
    let (project, environment, fixture) = cron_fixture_on_port(&db, endpoint.port).await;
    // Only the cron under test is due when the sweep runs.
    set_next_run(
        db.as_ref(),
        fixture.id,
        Utc::now() + chrono::Duration::hours(1),
    )
    .await;
    let hourly = http_cron_at(db.as_ref(), project.id, environment.id, "0 * * * *").await;
    let service = Arc::new(cron_service(&db));

    let call = call_losing_its_answer(&db, &endpoint, &service, hourly.id).await;
    assert!(
        cron_row(db.as_ref(), hourly.id)
            .await
            .next_run
            .is_some_and(|next| next > Utc::now()),
        "not due again before the next hour"
    );
    service
        .run_due_crons(&mut CronRuns::new(1), Utc::now())
        .await;
    let answered = execution(db.as_ref(), call.id).await;
    assert_eq!(answered.state, None, "{answered:?}");
    assert_eq!(answered.status_code, 200, "{answered:?}");
}

/// Two servers share the database. The one whose answer could not be
/// written writes it on its own sweep, though the other claimed the cron's
/// next occurrence first (and skipped it behind the `running` row), so the
/// cron is never due on the first server again before it does.
#[tokio::test]
async fn a_lost_answer_is_written_though_another_server_claims_the_cron_first() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let endpoint = GatedEndpoint::start().await;
    let (project, environment, fixture) = cron_fixture_on_port(&db, endpoint.port).await;
    // Only the cron under test is due when the sweep runs.
    set_next_run(
        db.as_ref(),
        fixture.id,
        Utc::now() + chrono::Duration::hours(1),
    )
    .await;
    let cron = http_cron_at(db.as_ref(), project.id, environment.id, "* * * * *").await;
    let (this_server, other_server) = (Arc::new(cron_service(&db)), cron_service(&db));

    let call = call_losing_its_answer(&db, &endpoint, &this_server, cron.id).await;
    set_next_run(db.as_ref(), cron.id, whole_minute_ago(1)).await;
    other_server
        .process_cron(&cron_row(db.as_ref(), cron.id).await, Utc::now())
        .await
        .expect("skip");
    let history = executions_of(db.as_ref(), cron.id).await;
    assert!(
        history
            .iter()
            .any(|row| row.state.as_deref() == Some(cron_executions::STATE_SKIPPED)),
        "the other server skipped behind the running row: {history:?}"
    );

    this_server
        .run_due_crons(&mut CronRuns::new(1), Utc::now())
        .await;
    let answered = execution(db.as_ref(), call.id).await;
    assert_eq!(answered.state, None, "{answered:?}");
    assert_eq!(answered.status_code, 200, "{answered:?}");

    // And the other server calls the next occurrence.
    set_next_run(db.as_ref(), cron.id, whole_minute_ago(1)).await;
    endpoint.gate.add_permits(1);
    tokio::time::timeout(
        Duration::from_secs(10),
        other_server.process_cron(&cron_row(db.as_ref(), cron.id).await, Utc::now()),
    )
    .await
    .expect("the next call ends")
    .expect("run");
    assert_eq!(endpoint.slow_calls.load(Ordering::SeqCst), 2, "called");
}

/// A call whose deployment could not be looked up, and whose row could not
/// then be closed as failed either, is closed by the next sweep: left
/// `running`, it would skip the cron's next occurrences until it went stale.
#[tokio::test]
async fn a_call_not_made_whose_row_could_not_be_closed_is_closed_by_the_next_sweep() {
    use sea_orm::ConnectionTrait;
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let endpoint = GatedEndpoint::start().await;
    let (_, _, cron) = cron_fixture_on_port(&db, endpoint.port).await;
    set_next_run(db.as_ref(), cron.id, whole_minute_ago(2)).await;
    let service = Arc::new(cron_service(&db));

    // The claim reads only `crons` and `cron_executions`; the lookup that
    // follows fails, and so does closing the call's row as failed.
    db.execute_unprepared(
        "CREATE FUNCTION refuse_failed_call() RETURNS trigger AS $$ BEGIN \
         IF NEW.state = 'failed' THEN RAISE EXCEPTION 'closing the call is refused'; END IF; \
         RETURN NEW; END $$ LANGUAGE plpgsql",
    )
    .await
    .expect("trigger function");
    db.execute_unprepared(
        "CREATE TRIGGER refuse_failed_call BEFORE UPDATE ON cron_executions \
         FOR EACH ROW EXECUTE FUNCTION refuse_failed_call()",
    )
    .await
    .expect("trigger");
    hide(db.as_ref(), &["deployment_containers"]).await;
    let failed = service
        .process_cron(&cron_row(db.as_ref(), cron.id).await, Utc::now())
        .await;
    restore(db.as_ref(), &["deployment_containers"]).await;
    db.execute_unprepared("DROP TRIGGER refuse_failed_call ON cron_executions")
        .await
        .expect("drop trigger");
    assert!(
        matches!(failed, Err(CronServiceError::DatabaseError(_))),
        "{failed:?}"
    );
    let history = executions_of(db.as_ref(), cron.id).await;
    let [call] = history.as_slice() else {
        panic!("one record of the call that was not made: {history:?}");
    };
    assert_eq!(
        call.state.as_deref(),
        Some(cron_executions::STATE_RUNNING),
        "{call:?}"
    );

    service
        .run_due_crons(&mut CronRuns::new(1), Utc::now())
        .await;
    let closed = execution(db.as_ref(), call.id).await;
    assert_eq!(
        closed.state.as_deref(),
        Some(cron_executions::STATE_FAILED),
        "{closed:?}"
    );
    assert!(
        closed
            .error_message
            .as_deref()
            .is_some_and(|m| m.starts_with("DatabaseError")),
        "{closed:?}"
    );
    assert_eq!(endpoint.answered.load(Ordering::SeqCst), 0, "not called");
}
