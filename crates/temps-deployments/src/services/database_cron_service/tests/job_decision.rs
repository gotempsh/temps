// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a `job` run starts is decided, and the run submitted, by one
//! scheduler at a time per cron, among every server sharing the database.

use super::claimed_runs::a_server_with;
use super::*;

use sea_orm::ConnectionTrait;

/// Holds each check until both schedulers wait in theirs, then answers them
/// at the same instant: what two servers waiting for one scan see.
struct ReleasedTogether(tokio::sync::Barrier);

#[async_trait]
impl ImageCheck for ReleasedTogether {
    async fn check(&self, _: &str, _: ImageUse) -> Result<Option<String>, ImageCheckError> {
        self.0.wait().await;
        Ok(Some("sha256:checked".to_string()))
    }
}

/// A scheduler as another Temps server has it: a service and a plane on a
/// connection pool of their own, sharing only the database.
async fn a_server(
    test_db: &TestDatabase,
) -> (
    Arc<DatabaseConnection>,
    DatabaseCronConfigService,
    Arc<WorkloadPlane>,
) {
    let mut options = sea_orm::ConnectOptions::new(test_db.database_url.clone());
    options.max_connections(5).sqlx_logging(false);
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

/// How many times two schedulers are raced. Without the lock one round
/// already overlaps almost every time; several make a pass mean something.
const ROUNDS: usize = 5;

/// Two servers each claimed one of two successive occurrences of `cron` and
/// their image checks answer at the same instant, [`ROUNDS`] times over.
/// After each round `settled` is given the round's later due time and the
/// runs that are active.
async fn two_checks_answered_together(
    test_db: &TestDatabase,
    cron: &crons::Model,
    settled: impl Fn(DateTime<Utc>, &[temps_workload_plane::WorkloadView]),
) {
    let (_db_a, server_a, plane) = a_server(test_db).await;
    let (_db_b, server_b, _) = a_server(test_db).await;
    // A barrier is ready for the next pair as soon as it let one through.
    let check = Arc::new(ReleasedTogether(tokio::sync::Barrier::new(2)));
    server_a.set_image_check(check.clone());
    server_b.set_image_check(check);
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    let start = Utc::now();

    for round in 0..ROUNDS {
        // Each is decided at its due time, so neither is late.
        let earlier =
            start + chrono::Duration::minutes(2) * i32::try_from(round).expect("a few rounds");
        let later = earlier + chrono::Duration::minutes(1);

        let (first, second) = tokio::join!(
            server_a.dispatch_job(cron, earlier, earlier),
            server_b.dispatch_job(cron, later, later),
        );
        first.expect("the earlier occurrence was decided");
        second.expect("the later occurrence was decided");

        let active = plane.list_active(&owner).await.expect("active");
        settled(later, &active);
        for run in active {
            plane
                .delete(run.id, "Test", "the next round starts without a run")
                .await
                .expect("deleted");
        }
    }
}

/// `forbid`: of two occurrences decided at the same moment by two servers,
/// one starts and the other is skipped, with why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_servers_deciding_together_start_one_run_of_a_forbid_job() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;

    two_checks_answered_together(&test_db, &cron, |later, active| {
        assert_eq!(
            active.len(),
            1,
            "forbid: one run at a time, of the occurrences due up to {later}: {active:?}"
        );
    })
    .await;

    let history = executions_of(db.as_ref(), cron.id).await;
    let count = |state: &str| {
        history
            .iter()
            .filter(|run| run.state.as_deref() == Some(state))
            .count()
    };
    assert_eq!(count(cron_executions::STATE_RUNNING), ROUNDS, "{history:?}");
    assert_eq!(count(cron_executions::STATE_SKIPPED), ROUNDS, "{history:?}");
    assert!(
        history
            .iter()
            .filter(|run| run.state.as_deref() == Some(cron_executions::STATE_SKIPPED))
            .all(|run| run
                .error_message
                .as_deref()
                .is_some_and(|message| message.starts_with("ConcurrencyForbidden"))),
        "{history:?}"
    );
}

/// `replace`: one run is left, the later occurrence's, whichever server
/// decided first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_servers_deciding_together_leave_one_run_of_a_replace_job() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Replace).await;

    two_checks_answered_together(&test_db, &cron, |later, active| {
        assert_eq!(
            active.len(),
            1,
            "replace: one run at a time, of the occurrences due up to {later}: {active:?}"
        );
        assert_eq!(
            active[0].name,
            run_name(cron.id, later),
            "the later occurrence is the one left running"
        );
    })
    .await;
}

/// A second job in the environment of `first`.
async fn another_job(db: &Arc<DatabaseConnection>, first: &crons::Model) -> crons::Model {
    let mut second = job_config(0, CronConcurrencyPolicy::Forbid);
    second.path = "job:hourly-sync".to_string();
    cron_service(db)
        .configure_crons(
            first.project_id,
            first.environment_id,
            vec![job_config(0, CronConcurrencyPolicy::Forbid), second],
        )
        .await
        .expect("configured");
    crons::Entity::find()
        .filter(crons::Column::Path.eq("job:hourly-sync"))
        .one(db.as_ref())
        .await
        .expect("query")
        .expect("the second job")
}

/// A turn is one cron's. While another server decides about a run of one
/// job, a run of another job is decided and started; a run of the first job
/// waits for that server, and is decided once it is done.
#[tokio::test]
async fn deciding_about_one_job_does_not_wait_for_the_turn_of_another() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let first = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
    let second = another_job(&db, &first).await;
    let (_other_db, other_server, _) = a_server(&test_db).await;
    let (_this_db, this_server, plane) = a_server(&test_db).await;
    let active = |cron: &crons::Model| {
        let (plane, owner) = (
            plane.clone(),
            Owner::new(CRON_OWNER_KIND, i64::from(cron.id)),
        );
        async move { plane.list_active(&owner).await.expect("active").len() }
    };
    let due = Utc::now();

    // The other server is in the middle of deciding about the first job.
    let turn = other_server
        .lock_job_decision(first.id, due)
        .await
        .expect("the first job's turn");

    tokio::time::timeout(
        Duration::from_secs(10),
        this_server.dispatch_job(&second, due, due),
    )
    .await
    .expect("the second job does not wait for the first job's turn")
    .expect("dispatched");
    assert_eq!(active(&second).await, 1);

    let waiting = this_server.dispatch_job(&first, due, due);
    tokio::pin!(waiting);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut waiting)
            .await
            .is_err(),
        "a run of the first job was decided beside the other server's decision"
    );
    assert_eq!(active(&first).await, 0);

    turn.commit().await.expect("the turn ended");
    waiting.await.expect("dispatched");
    assert_eq!(active(&first).await, 1);
}

/// A turn is on one connection, reads and writes included. Whatever the size
/// of the pool, runs that are due at the same moment all start: none keeps a
/// connection while it waits for another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runs_due_together_start_with_a_pool_of_any_size() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let first = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
    let second = another_job(&db, &first).await;
    let mut due = Utc::now();
    for connections in [1, 2, 3] {
        let (_db, server, plane) = a_server_with(&test_db, connections).await;
        for round in 0..ROUNDS {
            due += chrono::Duration::minutes(1);
            let (one, other) = tokio::join!(
                server.dispatch_job(&first, due, due),
                server.dispatch_job(&second, due, due),
            );
            one.unwrap_or_else(|e| panic!("{connections} connections, round {round}: {e}"));
            other.unwrap_or_else(|e| panic!("{connections} connections, round {round}: {e}"));
            for cron in [&first, &second] {
                let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
                let active = plane.list_active(&owner).await.expect("active");
                assert_eq!(active.len(), 1, "{connections} connections, round {round}");
                plane
                    .delete(active[0].id, "Test", "the next round starts without a run")
                    .await
                    .expect("deleted");
            }
        }
    }
}

/// With one connection the turn has it. The next turn on that server waits
/// for the connection, has the lock other servers wait for all the same, and
/// goes on once the first has ended.
#[tokio::test]
async fn a_pool_of_one_connection_gives_one_turn_at_a_time() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let (_db, server, _) = a_server_with(&test_db, 1).await;
    let (_other_db, other_server, _) = a_server(&test_db).await;
    let other_server = other_server.with_job_decision_lock_timeout(Duration::from_millis(100));
    let due = Utc::now();
    let turn = server.lock_job_decision(1, due).await.expect("a turn");
    assert!(
        matches!(
            other_server.lock_job_decision(1, due).await.map(|_| ()),
            Err(CronServiceError::JobDecisionLockTimeout { .. })
        ),
        "another server decided beside a server whose pool has one connection"
    );

    let next = server.lock_job_decision(1, due);
    tokio::pin!(next);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut next)
            .await
            .is_err(),
        "two turns at once on one connection"
    );
    turn.rollback().await.expect("the turn ended");
    let next = next.await.expect("the next turn");
    next.rollback().await.expect("ended");
}

/// The wait for a turn is bounded. A run that could not have its turn is an
/// error that says so, and is in the cron's history: its occurrence is
/// claimed, so nothing else would show it.
#[tokio::test]
async fn a_run_that_cannot_have_its_turn_fails_with_the_reason_and_is_recorded() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    let (_other_db, other_server, _) = a_server(&test_db).await;
    let plane = nodeless_plane(&db);
    let service = cron_service(&db).with_job_decision_lock_timeout(Duration::from_millis(200));
    service.set_workload_plane(plane.clone());
    let due = Utc::now();
    let turn = other_server
        .lock_job_decision(cron.id, due)
        .await
        .expect("the turn");

    let error = service
        .dispatch_job(&cron, due, due)
        .await
        .expect_err("the turn is taken");

    assert!(
        matches!(
            error,
            CronServiceError::JobDecisionLockTimeout { cron_id, due_at, waited_ms: 200 }
                if cron_id == cron.id && due_at == due
        ),
        "{error:?}"
    );
    assert!(plane.list_active(&owner).await.expect("active").is_empty());
    let history = executions_of(db.as_ref(), cron.id).await;
    let [not_decided] = history.as_slice() else {
        panic!("the run that was not started is recorded once: {history:?}");
    };
    assert_eq!(
        not_decided.state.as_deref(),
        Some(cron_executions::STATE_FAILED),
        "{not_decided:?}"
    );
    assert!(
        not_decided
            .error_message
            .as_deref()
            .is_some_and(|message| message.starts_with("NotDecided: Job cron")),
        "{not_decided:?}"
    );

    // The limit on the wait went with the transaction that set it, and the
    // next occurrence has its turn once the other server is done.
    turn.commit().await.expect("the turn ended");
    let next = due + chrono::Duration::minutes(1);
    service
        .dispatch_job(&cron, next, next)
        .await
        .expect("dispatched");
    let active = plane.list_active(&owner).await.expect("active");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].name, run_name(cron.id, next));
}

/// The dispatch of `cron`'s run due at `due` on `server`, in a task of its
/// own: it may have to wait, for another server's turn or for the database.
fn dispatched_behind_a_turn(
    server: DatabaseCronConfigService,
    cron: &crons::Model,
    due: DateTime<Utc>,
) -> tokio::task::JoinHandle<Result<(), CronServiceError>> {
    let cron = cron.clone();
    tokio::spawn(async move { server.dispatch_job(&cron, due, due).await })
}

/// The wait for the cron's turn is time the run did not start in: a run
/// that has its turn only after its starting deadline is skipped, whether
/// or not its image is checked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wait_for_a_turn_counts_towards_the_starting_deadline() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
    crons::Entity::update_many()
        .col_expr(crons::Column::StartingDeadlineSeconds, Expr::value(1))
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db.as_ref())
        .await
        .expect("a deadline of one second");
    let cron = crons::Entity::find_by_id(cron.id)
        .one(db.as_ref())
        .await
        .expect("query")
        .expect("the cron");
    let (_other_db, other_server, _) = a_server(&test_db).await;
    let (_this_db, this_server, plane) = a_server(&test_db).await;
    let due = Utc::now();
    let turn = other_server
        .lock_job_decision(cron.id, due)
        .await
        .expect("the turn");

    let waiting = dispatched_behind_a_turn(this_server, &cron, due);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    turn.commit().await.expect("the turn ended");
    waiting.await.expect("joined").expect("decided");

    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    assert!(plane.list_active(&owner).await.expect("active").is_empty());
    let history = executions_of(db.as_ref(), cron.id).await;
    let [skipped] = history.as_slice() else {
        panic!("the occurrence is recorded once: {history:?}");
    };
    assert_eq!(
        skipped.state.as_deref(),
        Some(cron_executions::STATE_SKIPPED),
        "{skipped:?}"
    );
    assert!(
        skipped
            .error_message
            .as_deref()
            .is_some_and(|message| message.starts_with("MissedStartingDeadline")),
        "{skipped:?}"
    );
}

/// A cron removed while its run waited for the turn does not start, image
/// check or not, and its claimed occurrence says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cron_removed_while_its_run_waited_for_the_turn_does_not_start() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
    let (_other_db, other_server, _) = a_server(&test_db).await;
    let (_this_db, this_server, plane) = a_server(&test_db).await;
    let due = Utc::now();
    let turn = other_server
        .lock_job_decision(cron.id, due)
        .await
        .expect("the turn");

    let waiting = dispatched_behind_a_turn(this_server, &cron, due);
    tokio::time::sleep(Duration::from_millis(500)).await;
    crons::Entity::update_many()
        .col_expr(crons::Column::DeletedAt, Expr::value(Utc::now()))
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db.as_ref())
        .await
        .expect("removed");
    turn.commit().await.expect("the turn ended");
    waiting.await.expect("joined").expect("decided");

    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    assert!(plane.list_active(&owner).await.expect("active").is_empty());
    let history = executions_of(db.as_ref(), cron.id).await;
    let [skipped] = history.as_slice() else {
        panic!("the occurrence is recorded once: {history:?}");
    };
    assert_eq!(
        skipped.state.as_deref(),
        Some(cron_executions::STATE_SKIPPED),
        "{skipped:?}"
    );
    assert!(
        skipped
            .error_message
            .as_deref()
            .is_some_and(|message| message.starts_with("CronRemoved")),
        "{skipped:?}"
    );
}

/// The answer of a check is about one image in one deployment. A deployment
/// that replaces it before the answer comes is not run on that answer:
/// nothing is stopped, its image is checked, and the run starts from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deployment_that_replaced_the_checked_one_before_its_answer_is_checked_too() {
    /// Lets every image run, by an ID made from its name, once it is let
    /// answer, and keeps what it was asked.
    struct Remembers {
        asked: std::sync::Mutex<Vec<String>>,
        first: tokio::sync::Notify,
        answer: tokio::sync::Semaphore,
    }
    #[async_trait]
    impl ImageCheck for Remembers {
        async fn check(&self, image: &str, _: ImageUse) -> Result<Option<String>, ImageCheckError> {
            self.asked
                .lock()
                .expect("not poisoned")
                .push(image.to_string());
            self.first.notify_one();
            let _answer = self.answer.acquire().await;
            Ok(Some(format!("sha256:id-of-{image}")))
        }
    }
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Replace).await;
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    let (_other_db, other_server, _) = a_server(&test_db).await;
    let (_this_db, this_server, plane) = a_server(&test_db).await;
    let check = Arc::new(Remembers {
        asked: std::sync::Mutex::new(Vec::new()),
        first: tokio::sync::Notify::new(),
        answer: tokio::sync::Semaphore::new(0),
    });
    this_server.set_image_check(check.clone());
    // An earlier run is active: `replace` would stop it.
    let earlier = Utc::now() - chrono::Duration::minutes(1);
    other_server
        .dispatch_job(&cron, earlier, earlier)
        .await
        .expect("the earlier run");
    let due = Utc::now();

    let waiting = dispatched_behind_a_turn(this_server, &cron, due);
    tokio::time::timeout(Duration::from_secs(60), check.first.notified())
        .await
        .expect("the first deployment's image was checked");
    // The check has not answered yet: a redeploy.
    let deployment = deployments::ActiveModel {
        project_id: Set(cron.project_id),
        environment_id: Set(cron.environment_id),
        slug: Set("job-cron-redeployment".to_string()),
        state: Set("deployed".to_string()),
        image_name: Set(Some("registry.example.test/shop:42".to_string())),
        metadata: Set(Some(deployments::DeploymentMetadata::default())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("deployment insert");
    deployment_containers::ActiveModel {
        deployment_id: Set(deployment.id),
        container_id: Set("job-cron-redeployed-container-id".to_string()),
        container_name: Set("job-cron-redeployed-container".to_string()),
        container_port: Set(Some(3000)),
        deployed_at: Set(Utc::now()),
        created_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("container insert");
    environments::Entity::update_many()
        .col_expr(
            environments::Column::CurrentDeploymentId,
            Expr::value(deployment.id),
        )
        .filter(environments::Column::Id.eq(cron.environment_id))
        .exec(db.as_ref())
        .await
        .expect("current deployment set");
    check.answer.add_permits(2);
    waiting.await.expect("joined").expect("decided");

    assert_eq!(
        *check.asked.lock().expect("not poisoned"),
        [
            "registry.example.test/shop:41",
            "registry.example.test/shop:42"
        ]
    );
    let active = plane.list_active(&owner).await.expect("active");
    let [run] = active.as_slice() else {
        panic!("the earlier run was replaced by one run: {active:?}");
    };
    assert_eq!(run.name, run_name(cron.id, due));
    assert_eq!(
        run.spec.artifact,
        temps_workload::Artifact::oci("sha256:id-of-registry.example.test/shop:42")
    );
}

/// Keep `table` from being read or written, as a database that is busy
/// there does, until the returned transaction ends.
async fn busy(db: &DatabaseConnection, table: &str) -> sea_orm::DatabaseTransaction {
    let busy = db.begin().await.expect("begun");
    busy.execute_unprepared(&format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"))
        .await
        .expect("locked");
    busy
}

/// Wait until a statement waits for `table`, and return the backend that
/// runs it.
async fn waiting_for(db: &DatabaseConnection, table: &str) -> i32 {
    let waiting = sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT l.pid FROM pg_locks l \
         JOIN pg_class c ON c.oid = l.relation \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_database d ON d.oid = l.database \
         WHERE NOT l.granted AND c.relname = $1 \
           AND n.nspname = current_schema() AND d.datname = current_database() \
         LIMIT 1",
        [table.into()],
    );
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(row) = db.query_one(waiting.clone()).await.expect("locks") {
                return row.try_get::<i32>("", "pid").expect("a backend");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a statement waits for the table")
}

/// `cron` as it is stored now.
async fn stored(db: &DatabaseConnection, cron: &crons::Model) -> crons::Model {
    crons::Entity::find_by_id(cron.id)
        .one(db)
        .await
        .expect("query")
        .expect("the cron")
}

/// The names of the runs of `cron` that are active.
async fn active_runs(plane: &WorkloadPlane, cron: &crons::Model) -> Vec<String> {
    plane
        .list_active(&Owner::new(CRON_OWNER_KIND, i64::from(cron.id)))
        .await
        .expect("active")
        .into_iter()
        .map(|run| run.name)
        .collect()
}

/// A redeploy reaches the cron while a run of it is in its turn, between
/// the read of the cron and the store of the run: here the turn waits to
/// read the deployment. The redeploy waits for the turn, so the run that is
/// stored is one the cron has as it is committed, and the redeploy applies
/// to what comes after.
async fn redeployed_during_the_turn(policy: CronConcurrencyPolicy, redeployed: Vec<CronConfig>) {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, policy).await;
    let (_other_db, other_server, _) = a_server(&test_db).await;
    let (_this_db, this_server, plane) = a_server(&test_db).await;
    // An earlier run is active: `replace` stops it for the next one.
    let earlier = Utc::now() - chrono::Duration::minutes(1);
    other_server
        .dispatch_job(&cron, earlier, earlier)
        .await
        .expect("the earlier run");
    let due = Utc::now();
    let removed = redeployed.is_empty();

    let held = busy(db.as_ref(), "deployment_containers").await;
    let deciding = dispatched_behind_a_turn(this_server, &cron, due);
    waiting_for(db.as_ref(), "deployment_containers").await;
    let mut redeploy = {
        let (db, cron) = (db.clone(), cron.clone());
        tokio::spawn(async move {
            cron_service(&db)
                .configure_crons(cron.project_id, cron.environment_id, redeployed)
                .await
        })
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(500), &mut redeploy)
            .await
            .is_err(),
        "the cron was changed between the turn's read of it and the store of its run"
    );
    assert_eq!(stored(db.as_ref(), &cron).await, cron);
    held.commit().await.expect("released");
    deciding.await.expect("joined").expect("decided");
    redeploy.await.expect("joined").expect("redeployed");

    let expected = match policy {
        CronConcurrencyPolicy::Replace => vec![run_name(cron.id, due)],
        _ => vec![run_name(cron.id, earlier), run_name(cron.id, due)],
    };
    assert_eq!(active_runs(&plane, &cron).await, expected);
    let after = stored(db.as_ref(), &cron).await;
    assert_eq!(after.deleted_at.is_some(), removed, "{after:?}");
    assert_eq!(after.schedule != cron.schedule, !removed, "{after:?}");
}

/// A `replace` job rescheduled while its run is in its turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reschedule_waits_for_the_turn_of_a_replace_job() {
    let mut rescheduled = job_config(0, CronConcurrencyPolicy::Replace);
    rescheduled.schedule = "0 18 * * *".to_string();
    redeployed_during_the_turn(CronConcurrencyPolicy::Replace, vec![rescheduled]).await;
}

/// A job removed by a redeploy while its run is in its turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removal_waits_for_the_turn_of_the_job() {
    redeployed_during_the_turn(CronConcurrencyPolicy::Allow, Vec::new()).await;
}

/// The run of a `replace` job with one second to start in, whose turn
/// cannot reach `table` until that second has long passed: it does not
/// start, and the run it would have replaced is not stopped for it.
async fn kept_from_a_table_past_its_deadline(table: &str) {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Replace).await;
    let (_other_db, other_server, _) = a_server(&test_db).await;
    let (_this_db, this_server, plane) = a_server(&test_db).await;
    let earlier = Utc::now() - chrono::Duration::minutes(1);
    other_server
        .dispatch_job(&cron, earlier, earlier)
        .await
        .expect("the earlier run");
    crons::Entity::update_many()
        .col_expr(crons::Column::StartingDeadlineSeconds, Expr::value(1))
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db.as_ref())
        .await
        .expect("a deadline of one second");
    let cron = stored(db.as_ref(), &cron).await;

    let held = busy(db.as_ref(), table).await;
    let due = Utc::now();
    let deciding = dispatched_behind_a_turn(this_server, &cron, due);
    waiting_for(db.as_ref(), table).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    held.commit().await.expect("released");
    deciding.await.expect("joined").expect("decided");

    assert_eq!(
        active_runs(&plane, &cron).await,
        [run_name(cron.id, earlier)],
        "{table}"
    );
    let history = executions_of(db.as_ref(), cron.id).await;
    let [_, missed] = history.as_slice() else {
        panic!("each occurrence is recorded once: {history:?}");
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
            .is_some_and(|message| message.starts_with("MissedStartingDeadline")),
        "{missed:?}"
    );
}

/// Whether a run may still start is decided once everything it starts from
/// has been read, however long the reads waited.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_that_outlasts_the_starting_deadline_starts_nothing() {
    kept_from_a_table_past_its_deadline("deployment_containers").await;
}

/// And asked once more just before the run is committed: a write that
/// waited past the deadline is not committed, nor is what it replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_that_outlasts_the_starting_deadline_is_not_committed() {
    kept_from_a_table_past_its_deadline("workload_events").await;
}

/// The connection of a turn is lost while it reads the cron's runs from
/// the plane's tables, and the database answers again at once: the turn is
/// taken again and the run starts, with an image check (whose first
/// question is asked in a turn too) or without.
async fn a_turn_that_lost_its_connection_is_taken_again(checked: bool) {
    struct Passes;
    #[async_trait]
    impl ImageCheck for Passes {
        async fn check(&self, _: &str, _: ImageUse) -> Result<Option<String>, ImageCheckError> {
            Ok(None)
        }
    }
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
    let (this_db, this_server, plane) = a_server(&test_db).await;
    if checked {
        this_server.set_image_check(Arc::new(Passes));
    }
    let due = Utc::now();
    let claim = JobClaim::insert(this_db.as_ref(), &cron, due, due)
        .await
        .expect("claimed");

    let held = busy(db.as_ref(), "workloads").await;
    let deciding = {
        let cron = cron.clone();
        tokio::spawn(async move { this_server.dispatch_claimed_job(&cron, due, claim).await })
    };
    let backend = waiting_for(db.as_ref(), "workloads").await;
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT pg_terminate_backend($1)",
        [backend.into()],
    ))
    .await
    .expect("the connection is lost");
    held.commit().await.expect("released");
    deciding
        .await
        .expect("joined")
        .expect("decided on a second try");

    assert_eq!(active_runs(&plane, &cron).await, [run_name(cron.id, due)]);
    let history = executions_of(db.as_ref(), cron.id).await;
    let [started] = history.as_slice() else {
        panic!("the occurrence is recorded once: {history:?}");
    };
    assert_eq!(
        started.state.as_deref(),
        Some(cron_executions::STATE_RUNNING),
        "{started:?}"
    );
    assert!(started.workload_id.is_some(), "{started:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_connection_in_the_planes_tables_is_retried() {
    a_turn_that_lost_its_connection_is_taken_again(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_connection_before_the_image_check_is_retried() {
    a_turn_that_lost_its_connection_is_taken_again(true).await;
}

/// Keeps what is audit-logged.
#[derive(Default)]
struct RecordingAudit(std::sync::Mutex<Vec<String>>);

#[async_trait]
impl temps_core::AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.0
            .lock()
            .expect("not poisoned")
            .push(operation.operation_type());
        Ok(())
    }
}

/// `replace` stops a run to make room for the next one, not for none: a
/// next run the plane refuses at admission leaves the active one running.
/// The refusal is in the cron's history and in the audit log.
#[tokio::test]
async fn a_replacement_refused_at_admission_leaves_the_active_run() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Replace).await;
    let audit = Arc::new(RecordingAudit::default());
    let plane = Arc::new(WorkloadPlane::new(
        db.clone(),
        temps_workload_plane::NodeDriver(None),
        Arc::new(temps_workload_plane::NoEnvSource),
        audit.clone(),
        temps_workload_plane::PlaneConfig::new("cron-admission-test"),
    ));
    let service = cron_service(&db);
    service.set_workload_plane(plane.clone());
    let earlier = Utc::now() - chrono::Duration::minutes(1);
    service
        .dispatch_job(&cron, earlier, earlier)
        .await
        .expect("the earlier run");
    // A redeploy gave the job more time than the plane admits.
    crons::Entity::update_many()
        .col_expr(crons::Column::TimeoutSeconds, Expr::value(90_000))
        .filter(crons::Column::Id.eq(cron.id))
        .exec(db.as_ref())
        .await
        .expect("a timeout over the plane's limit");
    let cron = stored(db.as_ref(), &cron).await;

    let due = Utc::now();
    service
        .dispatch_job(&cron, due, due)
        .await
        .expect("recorded");

    assert_eq!(
        active_runs(&plane, &cron).await,
        [run_name(cron.id, earlier)]
    );
    let history = executions_of(db.as_ref(), cron.id).await;
    let [_, refused] = history.as_slice() else {
        panic!("each occurrence is recorded once: {history:?}");
    };
    assert_eq!(
        refused.state.as_deref(),
        Some(cron_executions::STATE_FAILED),
        "{refused:?}"
    );
    assert!(
        refused
            .error_message
            .as_deref()
            .is_some_and(|message| message.starts_with("NotAdmitted")),
        "{refused:?}"
    );
    let audited = audit.0.lock().expect("not poisoned").clone();
    assert_eq!(audited, ["WORKLOAD_ADMISSION_REFUSED"]);
}

/// The run a `replace` job was to stop finished, and was removed, while the
/// next one was in its turn: there is nothing left to replace, and the next
/// run starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_that_ended_during_the_turn_is_nothing_to_replace() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Replace).await;
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    let (_other_db, other_server, _) = a_server(&test_db).await;
    let (_this_db, this_server, plane) = a_server(&test_db).await;
    let earlier = Utc::now() - chrono::Duration::minutes(1);
    other_server
        .dispatch_job(&cron, earlier, earlier)
        .await
        .expect("the earlier run");
    let ended = plane.list_active(&owner).await.expect("active")[0].id;
    let due = Utc::now();

    let held = busy(db.as_ref(), "deployment_containers").await;
    let deciding = dispatched_behind_a_turn(this_server, &cron, due);
    waiting_for(db.as_ref(), "deployment_containers").await;
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "DELETE FROM workloads WHERE id = $1",
        [ended.into()],
    ))
    .await
    .expect("the earlier run is removed");
    held.commit().await.expect("released");
    deciding.await.expect("joined").expect("decided");

    assert_eq!(active_runs(&plane, &cron).await, [run_name(cron.id, due)]);
}
