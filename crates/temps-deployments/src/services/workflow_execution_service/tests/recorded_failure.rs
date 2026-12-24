// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Recording a deployment as failed, and announcing it, while the database
//! fails around the write: the `DeploymentFailed` event must not be lost.
//!
//! The service is built on a real database and then reads and writes
//! through a scripted one, which answers each query in order and fails every
//! query it has no answer for.

use super::*;
use crate::workflow::{JobResult, WorkflowContext, WorkflowTask};
use sea_orm::DbErr;

const REASON: &str = "Failed to create jobs: no node can run this deployment";

/// A job that recorded its deployment as failed itself, as the completion
/// job does when it rejects one.
#[derive(Debug)]
struct RecordedTheFailure;

#[async_trait]
impl WorkflowTask for RecordedTheFailure {
    fn job_id(&self) -> &str {
        "mark_deployment_complete"
    }
    fn name(&self) -> &str {
        "Mark Deployment Complete"
    }
    fn description(&self) -> &str {
        "Rejects the deployment and records it as failed"
    }
    async fn execute(&self, _context: WorkflowContext) -> Result<JobResult, WorkflowError> {
        Err(WorkflowError::JobExecutionFailed(
            "not run by these tests".into(),
        ))
    }
    fn recorded_deployment_failure(&self) -> bool {
        true
    }
}

struct Scripted {
    service: WorkflowExecutionService,
    events: Box<dyn temps_core::JobReceiver>,
    /// The scripted database, to read back what was run against it.
    database: Arc<DbConnection>,
    // Dropping the test database removes its schema.
    _test_db: TestDatabase,
    environment: environments::Model,
    deployment: deployments::Model,
}

impl Scripted {
    /// What ran against the scripted database, in order.
    fn statements(self) -> String {
        drop(self.service);
        let log = Arc::try_unwrap(self.database)
            .unwrap_or_else(|_| panic!("the scripted database still has owners"))
            .into_transaction_log();
        format!("{log:?}")
    }
}

/// A service whose queries are answered by what `script` adds to an empty
/// scripted database, given the stored environment and its pending
/// deployment. `None` (the test skips) when no container runtime is there.
async fn scripted(
    script: impl FnOnce(MockDatabase, &environments::Model, &deployments::Model) -> MockDatabase,
) -> Result<Option<Scripted>, Box<dyn std::error::Error>> {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return Ok(None);
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, environment, deployment) = create_test_data(&db).await?;
    let database = Arc::new(
        script(
            MockDatabase::new(DatabaseBackend::Postgres),
            &environment,
            &deployment,
        )
        .into_connection(),
    );
    let (queue, _receiver) = temps_queue::BroadcastQueueService::create_broadcast_channel(100);
    let queue = Arc::new(queue) as Arc<dyn temps_core::JobQueue>;
    let events = queue.subscribe();
    let service = service_writing_to(db, database.clone(), queue).await?;
    Ok(Some(Scripted {
        service,
        events,
        database,
        _test_db: test_db,
        environment,
        deployment,
    }))
}

/// `deployment` as the guarded `UPDATE ... RETURNING` hands it back once
/// it recorded the failure.
fn failed(deployment: &deployments::Model) -> deployments::Model {
    let mut failed = deployment.clone();
    failed.state = "failed".to_string();
    failed.cancelled_reason = Some(REASON.to_string());
    failed.finished_at = Some(chrono::Utc::now());
    failed
}

/// Where `statement` first appears in what ran against the scripted
/// database.
fn position_of(statements: &str, statement: &str) -> usize {
    statements
        .find(statement)
        .unwrap_or_else(|| panic!("{statement} is run: {statements}"))
}

/// The write is the first statement and the only one that has to succeed:
/// with every read after it failing (the environment's name, the project
/// the telemetry labels come from), the failure is recorded with the reason
/// it was given and announced once, naming no environment.
///
/// The environment used to be read before the write, and a read that failed
/// returned its own error instead: the deployment stayed as it was, and the
/// caller that retried recorded the database error as the reason, in place
/// of the build error that had failed it.
#[tokio::test]
async fn a_failed_environment_read_does_not_replace_the_failure_being_recorded(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, _environment, deployment| {
        script
            .append_query_results([vec![failed(deployment)]])
            .append_query_errors([DbErr::Custom("connection reset".into())])
    })
    .await?
    else {
        return Ok(());
    };
    let deployment = scripted.deployment.clone();

    scripted
        .service
        .mark_deployment_failed(deployment.id, REASON.to_string())
        .await?;

    let announced = failures_published(&mut scripted.events).await;
    let [event] = announced.as_slice() else {
        panic!("one DeploymentFailed: {announced:?}");
    };
    assert_eq!(event.deployment_id, deployment.id);
    assert_eq!(event.project_id, deployment.project_id);
    assert_eq!(event.environment_id, deployment.environment_id);
    assert_eq!(event.environment_name, "");
    assert_eq!(event.error_message.as_deref(), Some(REASON));

    let statements = scripted.statements();
    let written = position_of(&statements, r#"UPDATE \"deployments\""#);
    assert!(
        statements[written..].contains(REASON),
        "the reason given is the one written: {statements}"
    );
    assert!(
        !statements[..written].contains("SELECT"),
        "nothing is read before the failure is written: {statements}"
    );
    assert!(
        written < position_of(&statements, r#"FROM \"environments\""#),
        "the environment is read after the failure is written: {statements}"
    );
    Ok(())
}

/// The same for a deployment that could not be planned, which nothing
/// retries: a failed environment read used to leave it `pending` for good,
/// with no event. It is failed and announced with its classified cause.
#[tokio::test]
async fn an_unplanned_deployment_is_failed_and_announced_when_its_environment_cannot_be_read(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, _environment, deployment| {
        script
            .append_query_results([vec![failed(deployment)]])
            .append_query_errors([DbErr::Custom("connection reset".into())])
    })
    .await?
    else {
        return Ok(());
    };
    let deployment = scripted.deployment.clone();

    scripted
        .service
        .mark_planning_failed(deployment.id, REASON.to_string())
        .await?;

    let announced = failures_published(&mut scripted.events).await;
    let [event] = announced.as_slice() else {
        panic!("one DeploymentFailed: {announced:?}");
    };
    assert_eq!(event.deployment_id, deployment.id);
    assert_eq!(event.environment_id, deployment.environment_id);
    assert_eq!(event.environment_name, "");
    let cause = crate::services::failure_classifier::describe_failure(
        Some(REASON),
        Some(deployment.project_id),
    )
    .expect("a reason is always classified")
    .title;
    assert_eq!(event.error_message.as_deref(), Some(cause.as_str()));
    let statements = scripted.statements();
    assert!(
        statements[position_of(&statements, r#"UPDATE \"deployments\""#)..].contains(REASON),
        "the planner's error is the reason written: {statements}"
    );
    Ok(())
}

/// A write that fails records nothing and announces nothing, and the call
/// says so: the caller can try again, and that call records the failure and
/// announces it, once, with the environment's name.
#[tokio::test]
async fn a_write_that_fails_announces_nothing_and_the_retry_announces_once(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, environment, deployment| {
        script
            .append_query_errors([DbErr::Custom("connection reset".into())])
            .append_query_results([vec![failed(deployment)]])
            .append_query_results([vec![environment.clone()]])
    })
    .await?
    else {
        return Ok(());
    };
    let deployment_id = scripted.deployment.id;

    let first = scripted
        .service
        .mark_deployment_failed(deployment_id, REASON.to_string())
        .await;
    assert!(
        matches!(first, Err(WorkflowExecutionError::DatabaseError(_))),
        "the write error is returned: {first:?}"
    );
    let announced = failures_published(&mut scripted.events).await;
    assert!(announced.is_empty(), "nothing recorded yet: {announced:?}");

    scripted
        .service
        .mark_deployment_failed(deployment_id, REASON.to_string())
        .await?;
    let announced = failures_published(&mut scripted.events).await;
    let [event] = announced.as_slice() else {
        panic!("one DeploymentFailed: {announced:?}");
    };
    assert_eq!(event.deployment_id, deployment_id);
    assert_eq!(event.environment_id, scripted.environment.id);
    assert_eq!(event.environment_name, scripted.environment.name);
    assert_eq!(event.error_message.as_deref(), Some(REASON));
    Ok(())
}

/// An environment deleted under its deployment used to end the call with an
/// error after `failed` was committed, and the event with it. The failure
/// is announced without the environment's name instead.
#[tokio::test]
async fn a_failure_whose_environment_is_gone_is_still_announced(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, _environment, deployment| {
        script
            .append_query_results([vec![failed(deployment)]])
            .append_query_results([Vec::<environments::Model>::new()])
    })
    .await?
    else {
        return Ok(());
    };
    let deployment = scripted.deployment.clone();

    scripted
        .service
        .mark_deployment_failed(deployment.id, REASON.to_string())
        .await?;

    let announced = failures_published(&mut scripted.events).await;
    let [event] = announced.as_slice() else {
        panic!("one DeploymentFailed: {announced:?}");
    };
    assert_eq!(event.deployment_id, deployment.id);
    assert_eq!(event.environment_id, deployment.environment_id);
    assert_eq!(event.environment_name, "");
    assert_eq!(event.error_message.as_deref(), Some(REASON));
    Ok(())
}

/// A deployment that already ended is left as it is, and nobody is told it
/// failed: the write decides. Its environment is not read at all, so no
/// read can fail for a deployment there is nothing to announce about (the
/// one read left only tells an ended deployment from a missing one).
#[tokio::test]
async fn the_environment_of_a_deployment_that_already_ended_is_not_read(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, _environment, deployment| {
        let mut cancelled = deployment.clone();
        cancelled.state = "cancelled".to_string();
        script
            .append_query_results([Vec::<deployments::Model>::new()])
            .append_query_results([vec![cancelled]])
    })
    .await?
    else {
        return Ok(());
    };

    scripted
        .service
        .mark_deployment_failed(scripted.deployment.id, REASON.to_string())
        .await?;

    let announced = failures_published(&mut scripted.events).await;
    assert!(announced.is_empty(), "{announced:?}");
    let statements = scripted.statements();
    assert!(
        !statements.contains(r#"FROM \"environments\""#),
        "no environment is read for a deployment that already ended: {statements}"
    );
    Ok(())
}

/// A deployment that does not exist is reported with the ID asked for.
#[tokio::test]
async fn a_missing_deployment_is_reported_and_not_announced(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, _environment, _deployment| {
        script
            .append_query_results([Vec::<deployments::Model>::new()])
            .append_query_results([Vec::<deployments::Model>::new()])
    })
    .await?
    else {
        return Ok(());
    };
    let deployment_id = scripted.deployment.id;

    let missing = scripted
        .service
        .mark_deployment_failed(deployment_id, REASON.to_string())
        .await;

    assert!(
        matches!(
            missing,
            Err(WorkflowExecutionError::DeploymentNotFound(id)) if id == deployment_id
        ),
        "{missing:?}"
    );
    let announced = failures_published(&mut scripted.events).await;
    assert!(announced.is_empty(), "{announced:?}");
    Ok(())
}

/// The event is the only trigger of alarms and webhooks, and it used to be
/// sent after the project was read for the telemetry labels: with that read
/// waiting (here on a lock held on `projects` until the event arrived), a
/// failure already committed stayed unannounced for as long. The event goes
/// out first now.
#[tokio::test]
async fn the_failure_event_is_sent_before_the_project_is_read_for_telemetry(
) -> Result<(), Box<dyn std::error::Error>> {
    use sea_orm::{ConnectionTrait, TransactionTrait};

    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, environment, deployment) = create_test_data(&db).await?;
    let (queue, _receiver) = temps_queue::BroadcastQueueService::create_broadcast_channel(100);
    let queue = Arc::new(queue) as Arc<dyn temps_core::JobQueue>;
    let mut events = queue.subscribe();
    let service = Arc::new(service_publishing_to(db.clone(), queue).await?);

    let projects_locked = db.begin().await?;
    projects_locked
        .execute_unprepared("LOCK TABLE projects IN ACCESS EXCLUSIVE MODE")
        .await?;
    let recording = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .mark_deployment_failed(deployment.id, REASON.to_string())
                .await
        }
    });

    let announced = async {
        loop {
            if let temps_core::Job::DeploymentFailed(event) = events.recv().await? {
                return Ok::<_, temps_core::QueueError>(event);
            }
        }
    };
    let event = tokio::time::timeout(std::time::Duration::from_secs(10), announced)
        .await
        .map_err(|_| "DeploymentFailed was not published while the project read was waiting")??;
    assert_eq!(event.deployment_id, deployment.id);
    assert_eq!(event.environment_name, environment.name);
    assert_eq!(event.error_message.as_deref(), Some(REASON));

    projects_locked.commit().await?;
    recording.await??;
    let announced = failures_published(&mut events).await;
    assert!(announced.is_empty(), "announced once: {announced:?}");
    Ok(())
}

/// A workflow one of whose jobs recorded the failure itself runs no
/// statement before announcing it. The state used to be read first, and
/// with the database gone right after the job's commit that read counted as
/// "not ended", the write that followed failed, and its error returned
/// before the announcement: the committed failure was never told. Here the
/// database refuses everything and the event still goes out, once.
#[tokio::test]
async fn a_failure_a_job_recorded_is_announced_when_no_statement_can_run(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, _environment, _deployment| script).await? else {
        return Ok(());
    };
    let jobs: Vec<Arc<dyn WorkflowTask>> = vec![Arc::new(RecordedTheFailure)];
    let deployment_id = scripted.deployment.id;

    // The two steps of the workflow's error handling, in its order.
    scripted
        .service
        .record_workflow_failure(&jobs, deployment_id, "Required job failed".to_string())
        .await?;
    scripted
        .service
        .announce_job_recorded_failure(&jobs, deployment_id, &scripted.environment)
        .await;

    let announced = failures_published(&mut scripted.events).await;
    let [event] = announced.as_slice() else {
        panic!("one DeploymentFailed: {announced:?}");
    };
    assert_eq!(event.deployment_id, deployment_id);
    assert_eq!(event.environment_id, scripted.environment.id);
    assert_eq!(event.environment_name, scripted.environment.name);
    let statements = scripted.statements();
    assert!(
        !statements.contains("UPDATE"),
        "the failure the job recorded is not written again: {statements}"
    );
    Ok(())
}

/// A workflow none of whose jobs recorded the failure is recorded as failed
/// with the workflow's error and announced, as before; one whose deployment
/// ended another way meanwhile keeps that state and is not announced.
#[tokio::test]
async fn a_workflow_failure_no_job_recorded_is_recorded_unless_the_deployment_ended(
) -> Result<(), Box<dyn std::error::Error>> {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, environment, deployment) = create_test_data(&db).await?;
    let superseded = deployments::ActiveModel {
        project_id: Set(deployment.project_id),
        environment_id: Set(deployment.environment_id),
        slug: Set("superseded".to_string()),
        state: Set("stopped".to_string()),
        metadata: Set(deployment.metadata.clone()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let (queue, _receiver) = temps_queue::BroadcastQueueService::create_broadcast_channel(100);
    let queue = Arc::new(queue) as Arc<dyn temps_core::JobQueue>;
    let mut events = queue.subscribe();
    let service = service_publishing_to(db.clone(), queue).await?;

    for deployment_id in [deployment.id, superseded.id] {
        service
            .record_workflow_failure(&[], deployment_id, "Required job failed".to_string())
            .await?;
    }

    let announced = failures_published(&mut events).await;
    let [event] = announced.as_slice() else {
        panic!("one DeploymentFailed: {announced:?}");
    };
    assert_eq!(event.deployment_id, deployment.id);
    assert_eq!(event.environment_name, environment.name);
    assert_eq!(event.error_message.as_deref(), Some("Required job failed"));
    let recorded = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("the deployment is kept")?;
    assert_eq!(recorded.state, "failed");
    assert_eq!(
        recorded.cancelled_reason.as_deref(),
        Some("Required job failed")
    );
    let kept = deployments::Entity::find_by_id(superseded.id)
        .one(db.as_ref())
        .await?
        .ok_or("the superseded deployment is kept")?;
    assert_eq!(kept.state, "stopped");
    assert_eq!(kept.cancelled_reason, None);
    Ok(())
}

/// What the completion job stores when it rejects a deployment: the reason
/// names the address it probed.
const REJECTION: &str = "Route propagation did not complete: \
                         https://shop.example.test/health was not served by every proxy";

fn rejected(deployment: &deployments::Model) -> deployments::Model {
    let mut rejected = deployment.clone();
    rejected.state = "failed".to_string();
    rejected.cancelled_reason = Some(REJECTION.to_string());
    rejected
}

/// The failure a job recorded itself is committed before the workflow
/// announces it. A read that fails is tried again, and the event then
/// carries the classified cause, never the stored reason.
#[tokio::test]
async fn a_job_recorded_failure_is_announced_after_a_read_that_failed_once(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, _environment, deployment| {
        script
            .append_query_errors([DbErr::Custom("connection reset".into())])
            .append_query_results([vec![rejected(deployment)]])
    })
    .await?
    else {
        return Ok(());
    };
    let jobs: Vec<Arc<dyn WorkflowTask>> = vec![Arc::new(RecordedTheFailure)];

    scripted
        .service
        .announce_job_recorded_failure(&jobs, scripted.deployment.id, &scripted.environment)
        .await;

    let announced = failures_published(&mut scripted.events).await;
    let [event] = announced.as_slice() else {
        panic!("one DeploymentFailed: {announced:?}");
    };
    assert_eq!(event.deployment_id, scripted.deployment.id);
    assert_eq!(event.environment_name, scripted.environment.name);
    let cause = crate::services::failure_classifier::describe_failure(
        Some(REJECTION),
        Some(scripted.deployment.project_id),
    )
    .expect("a reason is always classified")
    .title;
    assert_eq!(event.error_message.as_deref(), Some(cause.as_str()));
    assert!(!format!("{event:?}").contains("shop.example.test"));
    Ok(())
}

/// When the read keeps failing, the failure the job committed used to go
/// unannounced, and nothing announces it later. It is announced with what
/// the workflow knows without the row: the deployment and its environment,
/// and no cause.
#[tokio::test]
async fn a_job_recorded_failure_is_announced_even_when_it_cannot_be_read(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, _environment, _deployment| script).await? else {
        return Ok(());
    };
    let jobs: Vec<Arc<dyn WorkflowTask>> = vec![Arc::new(RecordedTheFailure)];

    scripted
        .service
        .announce_job_recorded_failure(&jobs, scripted.deployment.id, &scripted.environment)
        .await;

    let announced = failures_published(&mut scripted.events).await;
    let [event] = announced.as_slice() else {
        panic!("one DeploymentFailed: {announced:?}");
    };
    assert_eq!(event.deployment_id, scripted.deployment.id);
    assert_eq!(event.project_id, scripted.environment.project_id);
    assert_eq!(event.environment_id, scripted.environment.id);
    assert_eq!(event.environment_name, scripted.environment.name);
    assert_eq!(event.error_message, None);
    Ok(())
}

/// A workflow none of whose jobs recorded a failure announces nothing here,
/// and reads nothing: its own error handling recorded and announced it.
#[tokio::test]
async fn a_workflow_whose_jobs_recorded_no_failure_announces_nothing_here(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, _environment, _deployment| script).await? else {
        return Ok(());
    };

    scripted
        .service
        .announce_job_recorded_failure(&[], scripted.deployment.id, &scripted.environment)
        .await;

    let announced = failures_published(&mut scripted.events).await;
    assert!(announced.is_empty(), "{announced:?}");
    assert!(!scripted.statements().contains("SELECT"));
    Ok(())
}
