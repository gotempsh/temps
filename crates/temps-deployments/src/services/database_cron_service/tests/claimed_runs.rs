// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Once an occurrence of a `job` cron is claimed, it either runs or leaves
//! a record saying why it did not, whatever fails afterwards: a pool with
//! no connection to spare, a database that stops answering, a server that
//! stops while the run's image is checked.

use super::*;

use chrono::{Datelike, Timelike};
use sea_orm::ConnectionTrait;

/// Lets every image run.
struct Passes;

#[async_trait]
impl ImageCheck for Passes {
    async fn check(&self, _: &str, _: ImageUse) -> Result<Option<String>, ImageCheckError> {
        Ok(Some("sha256:checked".to_string()))
    }
}

/// Says when it is asked, and answers only once it is let.
struct Held {
    asked: tokio::sync::Notify,
    answer: tokio::sync::Semaphore,
}

impl Held {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            asked: tokio::sync::Notify::new(),
            answer: tokio::sync::Semaphore::new(0),
        })
    }

    /// Wait until a run's image is being checked.
    async fn asked(&self) {
        tokio::time::timeout(Duration::from_secs(60), self.asked.notified())
            .await
            .expect("the image check was asked");
    }
}

#[async_trait]
impl ImageCheck for Held {
    async fn check(&self, _: &str, _: ImageUse) -> Result<Option<String>, ImageCheckError> {
        self.asked.notify_one();
        let _answer = self.answer.acquire().await;
        Ok(Some("sha256:checked".to_string()))
    }
}

/// A scheduler as a Temps server has it: a service and a plane sharing one
/// connection pool of `connections` connections, as they do in the server.
/// A wait for a connection fails after a few seconds, so that a turn which
/// needs more connections than there are fails instead of hanging.
pub(super) async fn a_server_with(
    test_db: &TestDatabase,
    connections: u32,
) -> (
    Arc<DatabaseConnection>,
    DatabaseCronConfigService,
    Arc<WorkloadPlane>,
) {
    let mut options = sea_orm::ConnectOptions::new(test_db.database_url.clone());
    options
        .max_connections(connections)
        .acquire_timeout(Duration::from_secs(5))
        .sqlx_logging(false);
    let db = Arc::new(
        sea_orm::Database::connect(options)
            .await
            .expect("a connection pool of its own"),
    );
    let service = cron_service(&db);
    let plane = nodeless_plane(&db);
    service.set_workload_plane(plane.clone());
    (db, service, plane)
}

/// `cron` on a schedule with one occurrence a year, the last of which came
/// `late_by` ago and is due: the returned cron and that occurrence. Nothing
/// else of it comes due for the length of a test, whatever time a sweep is
/// given. `starting_deadline_seconds` is how late that run may start.
async fn due_once(
    db: &DatabaseConnection,
    cron: &crons::Model,
    late_by: chrono::Duration,
    starting_deadline_seconds: Option<i32>,
) -> (crons::Model, DateTime<Utc>) {
    let at = Utc::now() - late_by;
    let due = at
        .with_second(0)
        .and_then(|at| at.with_nanosecond(0))
        .expect("a whole minute");
    let schedule = format!(
        "{} {} {} {} *",
        due.minute(),
        due.hour(),
        due.day(),
        due.month()
    );
    crons::Entity::update_many()
        .col_expr(crons::Column::Schedule, Expr::value(schedule))
        .col_expr(crons::Column::NextRun, Expr::value(due))
        .col_expr(
            crons::Column::StartingDeadlineSeconds,
            Expr::value(starting_deadline_seconds),
        )
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db)
        .await
        .expect("made due");
    let cron = crons::Entity::find_by_id(cron.id)
        .one(db)
        .await
        .expect("query")
        .expect("the cron");
    (cron, due)
}

/// A job cron that is due once, a minute or two ago, with no limit on how
/// late its run may start.
async fn a_due_job(
    db: &Arc<DatabaseConnection>,
    policy: CronConcurrencyPolicy,
) -> (crons::Model, DateTime<Utc>) {
    let cron = job_cron_fixture(db, policy).await;
    due_once(db.as_ref(), &cron, chrono::Duration::minutes(1), None).await
}

/// Wait for every run a scheduler started.
async fn finished(runs: &mut CronRuns) {
    tokio::time::timeout(Duration::from_secs(120), async {
        while runs.tasks.join_next().await.is_some() {}
    })
    .await
    .expect("the scheduler's runs ended");
}

/// One sweep of `server` at `now`, as a scheduler that holds no run makes
/// it, and every run it started to its end.
async fn swept(server: &Arc<DatabaseCronConfigService>, now: DateTime<Utc>) {
    let mut runs = CronRuns::new(MAX_CONCURRENT_CRON_RUNS);
    server.run_due_crons(&mut runs, now).await;
    finished(&mut runs).await;
}

/// The runs of `cron` the plane has, finished or not.
async fn runs_of(plane: &WorkloadPlane, cron: &crons::Model) -> Vec<String> {
    plane
        .list_owned(&Owner::new(CRON_OWNER_KIND, i64::from(cron.id)))
        .await
        .expect("the cron's runs")
        .into_iter()
        .map(|run| run.name)
        .collect()
}

/// A job cron due every minute, whose occurrence of a minute ago is due:
/// the cron and that occurrence. Its runs may overlap, and start however
/// late.
async fn due_every_minute(db: &Arc<DatabaseConnection>) -> (crons::Model, DateTime<Utc>) {
    let cron = job_cron_fixture(db, CronConcurrencyPolicy::Allow).await;
    let due = (Utc::now() - chrono::Duration::minutes(1))
        .with_second(0)
        .and_then(|at| at.with_nanosecond(0))
        .expect("a whole minute");
    crons::Entity::update_many()
        .col_expr(crons::Column::Schedule, Expr::value("* * * * *"))
        .col_expr(crons::Column::NextRun, Expr::value(due))
        .col_expr(
            crons::Column::StartingDeadlineSeconds,
            Expr::value(Option::<i32>::None),
        )
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db.as_ref())
        .await
        .expect("made due");
    let cron = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("query")
        .expect("the cron");
    (cron, due)
}

/// Make the claim recorded in `execution` older than a server that is
/// still running leaves one undecided.
async fn claimed_long_ago(db: &DatabaseConnection, execution: &cron_executions::Model) {
    let long_ago = Utc::now()
        - chrono::Duration::from_std(HTTP_CALL_STALE_AFTER).expect("a few minutes")
        - chrono::Duration::minutes(1);
    cron_executions::Entity::update_many()
        .col_expr(cron_executions::Column::ExecutedAt, Expr::value(long_ago))
        .filter(cron_executions::Column::Id.eq(execution.id))
        .exec(db)
        .await
        .expect("aged");
}

/// The record of the first occurrence of `cron` that was claimed.
async fn the_first_claim(db: &DatabaseConnection, cron: &crons::Model) -> cron_executions::Model {
    executions_of(db, cron.id)
        .await
        .into_iter()
        .next()
        .expect("a claimed occurrence")
}

/// Whether `claim` is still as it was claimed: running, with no run yet.
fn is_undecided(claim: &cron_executions::Model) -> bool {
    claim.state.as_deref() == Some(cron_executions::STATE_RUNNING)
        && claim.workload_id.is_none()
        && claim.error_message.is_none()
}

/// Whether `claim` says that its server stopped before starting the run.
fn is_interrupted(claim: &cron_executions::Model) -> bool {
    claim.state.as_deref() == Some(cron_executions::STATE_FAILED)
        && claim.workload_id.is_none()
        && claim.finished_at.is_some()
        && claim.headers == "{}"
        && claim
            .error_message
            .as_deref()
            .is_some_and(|message| message.starts_with("Interrupted: the run was not started"))
}

/// The one record of `cron`, which says that its run started.
async fn the_started_run(db: &DatabaseConnection, cron: &crons::Model) -> cron_executions::Model {
    let history = executions_of(db, cron.id).await;
    let [started] = history.as_slice() else {
        panic!("the occurrence is recorded once: {history:?}");
    };
    assert_eq!(
        started.state.as_deref(),
        Some(cron_executions::STATE_RUNNING),
        "{started:?}"
    );
    assert!(started.workload_id.is_some(), "{started:?}");
    started.clone()
}

/// A server whose pool has one connection runs a job: deciding about the
/// run and storing it need no second connection.
#[tokio::test]
async fn a_job_runs_on_a_pool_of_one_connection() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (cron, due) = a_due_job(&db, CronConcurrencyPolicy::Forbid).await;
    let (_pool, server, plane) = a_server_with(&test_db, 1).await;

    server
        .process_cron(&cron, Utc::now())
        .await
        .expect("dispatched");

    assert_eq!(runs_of(&plane, &cron).await, [run_name(cron.id, due)]);
    the_started_run(db.as_ref(), &cron).await;
}

/// The same with a check on the run's image, which adds reads before the
/// decision.
#[tokio::test]
async fn a_job_whose_image_is_checked_runs_on_a_pool_of_one_connection() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (cron, due) = a_due_job(&db, CronConcurrencyPolicy::Forbid).await;
    let (_pool, server, plane) = a_server_with(&test_db, 1).await;
    server.set_image_check(Arc::new(Passes));

    server
        .process_cron(&cron, Utc::now())
        .await
        .expect("dispatched");

    assert_eq!(runs_of(&plane, &cron).await, [run_name(cron.id, due)]);
    the_started_run(db.as_ref(), &cron).await;
}

/// `replace` stops the active run and stores the new one, all of it on the
/// one connection.
#[tokio::test]
async fn a_replace_job_replaces_its_run_on_a_pool_of_one_connection() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Replace).await;
    let (_pool, server, plane) = a_server_with(&test_db, 1).await;
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));

    let (cron, first) = due_once(db.as_ref(), &cron, chrono::Duration::minutes(3), None).await;
    server
        .process_cron(&cron, Utc::now())
        .await
        .expect("the first run dispatched");
    let (cron, second) = due_once(db.as_ref(), &cron, chrono::Duration::minutes(1), None).await;
    server
        .process_cron(&cron, Utc::now())
        .await
        .expect("the second run dispatched");

    let active: Vec<String> = plane
        .list_active(&owner)
        .await
        .expect("active")
        .into_iter()
        .map(|run| run.name)
        .collect();
    assert_eq!(active, [run_name(cron.id, second)]);
    assert_eq!(
        runs_of(&plane, &cron).await,
        [run_name(cron.id, first), run_name(cron.id, second)]
    );
    assert_eq!(executions_of(db.as_ref(), cron.id).await.len(), 2);
}

/// More jobs come due in one sweep than the pool has connections: every one
/// of them runs. A turn that kept a connection while waiting for another
/// would leave them all waiting for each other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn more_jobs_due_at_once_than_the_pool_has_connections_all_run() {
    const JOBS: usize = 6;
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let first = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
    let jobs: Vec<CronConfig> = (0..JOBS)
        .map(|n| {
            let mut job = job_config(0, CronConcurrencyPolicy::Forbid);
            job.path = format!("job:report-{n}");
            job
        })
        .collect();
    cron_service(&db)
        .configure_crons(first.project_id, first.environment_id, jobs)
        .await
        .expect("configured");
    let configured = crons::Entity::find()
        .filter(crons::Column::EnvironmentId.eq(first.environment_id))
        .filter(crons::Column::DeletedAt.is_null())
        .all(db.as_ref())
        .await
        .expect("the jobs");
    assert_eq!(configured.len(), JOBS);
    let mut due = Vec::new();
    for cron in &configured {
        due.push(due_once(db.as_ref(), cron, chrono::Duration::minutes(1), None).await);
    }
    let (_pool, server, plane) = a_server_with(&test_db, 2).await;
    let server = Arc::new(server);
    let mut runs = CronRuns::new(MAX_CONCURRENT_CRON_RUNS);

    server.run_due_crons(&mut runs, Utc::now()).await;
    finished(&mut runs).await;

    for (cron, due_at) in &due {
        assert_eq!(
            runs_of(&plane, cron).await,
            [run_name(cron.id, *due_at)],
            "{}",
            cron.path
        );
        the_started_run(db.as_ref(), cron).await;
    }
}

/// Whatever fails once the occurrence is claimed, the cron's history says
/// that the run did not start and why. Here the plane's tables cannot be
/// read.
#[tokio::test]
async fn a_failure_after_the_claim_leaves_a_failed_record() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (cron, due) = a_due_job(&db, CronConcurrencyPolicy::Forbid).await;
    let (_pool, server, _plane) = a_server_with(&test_db, 2).await;

    db.execute_unprepared("ALTER TABLE workloads RENAME TO workloads_away")
        .await
        .expect("hidden");
    let dispatched = server.process_cron(&cron, Utc::now()).await;
    db.execute_unprepared("ALTER TABLE workloads_away RENAME TO workloads")
        .await
        .expect("restored");

    dispatched.expect_err("the cron's runs could not be read");
    let history = executions_of(db.as_ref(), cron.id).await;
    let [failed] = history.as_slice() else {
        panic!("the run that did not start is recorded once: {history:?}");
    };
    assert_eq!(
        failed.state.as_deref(),
        Some(cron_executions::STATE_FAILED),
        "{failed:?}"
    );
    assert!(failed.finished_at.is_some(), "{failed:?}");
    let message = failed.error_message.as_deref().unwrap_or_default();
    assert!(
        message.starts_with("NotStarted: ") && message.contains(&due.to_rfc3339()),
        "{message}"
    );
}

/// A failure that cannot be recorded either, because the database does not
/// take the write, is kept and written by a later sweep.
#[tokio::test]
async fn a_failure_the_database_cannot_record_is_written_by_a_later_sweep() {
    /// Lets the image run, in a database whose history cannot be written
    /// when the answer comes.
    struct LosesTheHistory(Arc<DatabaseConnection>);
    #[async_trait]
    impl ImageCheck for LosesTheHistory {
        async fn check(&self, _: &str, _: ImageUse) -> Result<Option<String>, ImageCheckError> {
            self.0
                .execute_unprepared("ALTER TABLE cron_executions RENAME TO cron_executions_away")
                .await
                .expect("hidden");
            Ok(None)
        }
    }
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (cron, _due) = a_due_job(&db, CronConcurrencyPolicy::Forbid).await;
    let (_pool, server, plane) = a_server_with(&test_db, 2).await;
    server.set_image_check(Arc::new(LosesTheHistory(db.clone())));

    let dispatched = server.process_cron(&cron, Utc::now()).await;
    db.execute_unprepared("ALTER TABLE cron_executions_away RENAME TO cron_executions")
        .await
        .expect("restored");
    dispatched.expect_err("the run could not be decided");
    assert!(runs_of(&plane, &cron).await.is_empty());

    server.flush_pending_completions(None).await;

    let history = executions_of(db.as_ref(), cron.id).await;
    let [failed] = history.as_slice() else {
        panic!("the run that did not start is recorded once: {history:?}");
    };
    assert_eq!(
        failed.state.as_deref(),
        Some(cron_executions::STATE_FAILED),
        "{failed:?}"
    );
    assert!(
        failed
            .error_message
            .as_deref()
            .is_some_and(|message| message.starts_with("NotStarted: ")),
        "{failed:?}"
    );
}

/// A server stops while the image of a claimed run is checked. The
/// occurrence is not run again: the cron's next claim, on any server,
/// records it as failed once it is older than a running server leaves one,
/// and not before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_occurrence_whose_server_stopped_is_recorded_as_interrupted_and_not_run_again() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (cron, due) = due_every_minute(&db).await;

    let (_stopped_pool, stopped, plane) = a_server_with(&test_db, 3).await;
    let check = Held::new();
    stopped.set_image_check(check.clone());
    let mut stopped_runs = CronRuns::new(MAX_CONCURRENT_CRON_RUNS);
    Arc::new(stopped)
        .run_due_crons(&mut stopped_runs, Utc::now())
        .await;
    check.asked().await;
    // The server stops: its runs end where they are.
    drop(stopped_runs);

    let (_pool, restarted, _) = a_server_with(&test_db, 3).await;
    restarted.set_image_check(Arc::new(Passes));
    let restarted = Arc::new(restarted);
    // The cron's next occurrence is claimed while the first server could
    // still be checking, for all another server knows.
    let a_minute_later = Utc::now() + chrono::Duration::minutes(1);
    swept(&restarted, a_minute_later).await;
    let claimed = the_first_claim(db.as_ref(), &cron).await;
    assert!(is_undecided(&claimed), "{claimed:?}");

    claimed_long_ago(db.as_ref(), &claimed).await;
    for sweep in 1..=2 {
        swept(
            &restarted,
            a_minute_later + chrono::Duration::minutes(sweep),
        )
        .await;
    }

    let interrupted = the_first_claim(db.as_ref(), &cron).await;
    assert!(is_interrupted(&interrupted), "{interrupted:?}");
    let started = runs_of(&plane, &cron).await;
    assert_eq!(started.len(), 3, "one run for each later occurrence");
    assert!(!started.contains(&run_name(cron.id, due)), "{started:?}");
}

/// A server that is still checking the image of its run keeps that run:
/// other servers claim the cron's later occurrences and leave this one
/// alone, and it starts once the check answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_still_checking_keeps_its_run() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (cron, due) = due_every_minute(&db).await;

    let (_checking_pool, checking, plane) = a_server_with(&test_db, 3).await;
    let check = Held::new();
    checking.set_image_check(check.clone());
    let mut checking_runs = CronRuns::new(MAX_CONCURRENT_CRON_RUNS);
    Arc::new(checking)
        .run_due_crons(&mut checking_runs, Utc::now())
        .await;
    check.asked().await;

    let (_pool, other, _) = a_server_with(&test_db, 3).await;
    other.set_image_check(Arc::new(Passes));
    let other = Arc::new(other);
    for sweep in 1..=3 {
        swept(&other, Utc::now() + chrono::Duration::minutes(sweep)).await;
    }
    let claimed = the_first_claim(db.as_ref(), &cron).await;
    assert!(is_undecided(&claimed), "{claimed:?}");
    let started = runs_of(&plane, &cron).await;
    assert_eq!(started.len(), 3, "one run for each later occurrence");
    assert!(
        !started.contains(&run_name(cron.id, due)),
        "the run is the checking server's to start: {started:?}"
    );

    check.answer.add_permits(1);
    finished(&mut checking_runs).await;

    assert!(runs_of(&plane, &cron)
        .await
        .contains(&run_name(cron.id, due)));
    let started = the_first_claim(db.as_ref(), &cron).await;
    assert_eq!(
        started.state.as_deref(),
        Some(cron_executions::STATE_RUNNING),
        "{started:?}"
    );
    assert!(started.workload_id.is_some(), "{started:?}");
}

/// A record says one thing. A server that was only slow finds, when its
/// check finally answers, that its occurrence was recorded as interrupted
/// meanwhile: it starts nothing, and the record stays as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_server_does_not_start_a_run_already_recorded_as_interrupted() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (cron, due) = due_every_minute(&db).await;

    let (_slow_pool, slow, plane) = a_server_with(&test_db, 3).await;
    let check = Held::new();
    slow.set_image_check(check.clone());
    let mut slow_runs = CronRuns::new(MAX_CONCURRENT_CRON_RUNS);
    Arc::new(slow)
        .run_due_crons(&mut slow_runs, Utc::now())
        .await;
    check.asked().await;
    claimed_long_ago(db.as_ref(), &the_first_claim(db.as_ref(), &cron).await).await;

    let (_pool, other, _) = a_server_with(&test_db, 3).await;
    other.set_image_check(Arc::new(Passes));
    swept(&Arc::new(other), Utc::now() + chrono::Duration::minutes(1)).await;
    let interrupted = the_first_claim(db.as_ref(), &cron).await;
    assert!(is_interrupted(&interrupted), "{interrupted:?}");

    check.answer.add_permits(1);
    finished(&mut slow_runs).await;

    let started = runs_of(&plane, &cron).await;
    assert_eq!(started.len(), 1, "the later occurrence's: {started:?}");
    assert!(!started.contains(&run_name(cron.id, due)), "{started:?}");
    assert_eq!(the_first_claim(db.as_ref(), &cron).await, interrupted);
}
