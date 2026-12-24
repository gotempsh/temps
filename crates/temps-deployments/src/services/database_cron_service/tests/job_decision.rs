// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a `job` run starts is decided, and the run submitted, by one
//! scheduler at a time per cron, among every server sharing the database.

use super::*;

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

/// A run that waits for another server's turn, on a server that checks no
/// image, and whose `tokio::spawn`ed dispatch is returned.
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
/// that replaces it while the run waits for the turn is not run on that
/// answer: nothing is stopped, its image is checked, and the run starts
/// from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deployment_that_replaced_the_checked_one_before_the_turn_is_checked_too() {
    /// Lets every image run, by an ID made from its name, and keeps what
    /// it was asked.
    #[derive(Default)]
    struct Remembers {
        asked: std::sync::Mutex<Vec<String>>,
        first: tokio::sync::Notify,
    }
    #[async_trait]
    impl ImageCheck for Remembers {
        async fn check(&self, image: &str, _: ImageUse) -> Result<Option<String>, ImageCheckError> {
            self.asked
                .lock()
                .expect("not poisoned")
                .push(image.to_string());
            self.first.notify_one();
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
    let check = Arc::new(Remembers::default());
    this_server.set_image_check(check.clone());
    // An earlier run is active: `replace` would stop it.
    let earlier = Utc::now() - chrono::Duration::minutes(1);
    other_server
        .dispatch_job(&cron, earlier, earlier)
        .await
        .expect("the earlier run");
    let due = Utc::now();
    let turn = other_server
        .lock_job_decision(cron.id, due)
        .await
        .expect("the turn");

    let waiting = dispatched_behind_a_turn(this_server, &cron, due);
    tokio::time::timeout(Duration::from_secs(60), check.first.notified())
        .await
        .expect("the first deployment's image was checked");
    // The check answered and the run waits for the turn: a redeploy.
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
    turn.commit().await.expect("the turn ended");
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
