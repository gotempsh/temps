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
use sea_orm::{DbErr, MockExecResult};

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

fn one_row_written() -> MockExecResult {
    MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }
}

/// The failure used to be written first and what its event needs read
/// afterwards. A read that failed then returned an error with `failed`
/// already committed, and recording the failure again was a no-op that
/// announced nothing: the event was lost for good. Here the environment
/// read fails once. Nothing is written by that call (the script holds one
/// write, and the second call still gets it), and the retry records the
/// failure and announces it, once.
#[tokio::test]
async fn a_read_that_fails_records_nothing_so_that_the_retry_still_announces(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, environment, deployment| {
        script
            .append_query_results([vec![deployment.clone()]])
            .append_query_errors([DbErr::Custom("connection reset".into())])
            .append_query_results([vec![deployment.clone()]])
            .append_query_results([vec![environment.clone()]])
            .append_exec_results([one_row_written()])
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
        "the read error is returned: {first:?}"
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

/// Nothing the announcement needs is read after the write: both reads come
/// before the `UPDATE`, and with every later query failing (the project the
/// telemetry labels come from) the event still goes out complete.
#[tokio::test]
async fn the_failure_is_written_after_everything_its_event_needs_was_read(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, environment, deployment| {
        script
            .append_query_results([vec![deployment.clone()]])
            .append_query_results([vec![environment.clone()]])
            .append_exec_results([one_row_written()])
    })
    .await?
    else {
        return Ok(());
    };
    let deployment = scripted.deployment.clone();
    let environment = scripted.environment.clone();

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
    assert_eq!(event.environment_id, environment.id);
    assert_eq!(event.environment_name, environment.name);
    assert_eq!(event.error_message.as_deref(), Some(REASON));

    let statements = scripted.statements();
    let written = statements
        .find(r#"UPDATE \"deployments\""#)
        .unwrap_or_else(|| panic!("the failure is written: {statements}"));
    for read in [r#"FROM \"deployments\""#, r#"FROM \"environments\""#] {
        let read_at = statements
            .find(read)
            .unwrap_or_else(|| panic!("{read} is read: {statements}"));
        assert!(
            read_at < written,
            "{read} is read before the failure is written: {statements}"
        );
    }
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
            .append_query_results([vec![deployment.clone()]])
            .append_query_results([Vec::<environments::Model>::new()])
            .append_exec_results([one_row_written()])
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
/// failed: the write decides, whatever the row read before it said.
#[tokio::test]
async fn a_deployment_that_ended_before_the_write_is_not_announced(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut scripted) = scripted(|script, environment, deployment| {
        script
            .append_query_results([vec![deployment.clone()]])
            .append_query_results([vec![environment.clone()]])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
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
