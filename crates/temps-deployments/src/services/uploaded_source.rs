// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Settling a source upload whose deployment was committed but could not be
//! planned or queued: removed with its bundle and archive, or kept as failed
//! under its `upload_request_id` with every job row it planned closed and its
//! bundle and archive reclaimed.

use std::sync::Arc;

use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, TransactionTrait};
use temps_deployment_logs::LogService;
use temps_entities::types::JobStatus;
use temps_entities::{deployment_jobs, deployments, environments, source_bundles};
use tracing::{error, info, warn};

use super::workflow_execution_service::{WorkflowExecutionError, WorkflowExecutionService};
use super::DeploymentJobTracker;
use crate::workflow::WorkflowError;
use crate::workflow_executor::JobTracker;

/// `context_vars` key marking a deployment that never started: a source
/// upload kept as failed under its `upload_request_id` because it could not
/// be planned or queued. Its value is `true`.
pub(crate) const NEVER_STARTED_CONTEXT_KEY: &str = "never_started";

/// SQL condition that holds for every deployment except one marked
/// [`NEVER_STARTED_CONTEXT_KEY`]. NULL-safe like
/// [`super::job_processor::not_refused_for_instance_admin_sql`].
pub(crate) fn not_never_started_sql() -> String {
    format!("COALESCE(deployments.context_vars->>'{NEVER_STARTED_CONTEXT_KEY}', '') <> 'true'")
}

/// Remove what a source upload registered: the deployment (its job rows go
/// with it), the bundle row and the archive. Best-effort, each step logged.
pub(crate) async fn rollback_uploaded_source(
    db: &DatabaseConnection,
    deployment_id: Option<i32>,
    bundle_id: Option<i32>,
    archive_path: &std::path::Path,
) {
    if let Some(deployment_id) = deployment_id {
        if let Err(error) = deployments::Entity::delete_by_id(deployment_id)
            .exec(db)
            .await
        {
            error!(deployment_id, %error, "Failed to roll back uploaded-source deployment");
        }
    }
    if let Some(bundle_id) = bundle_id {
        if let Err(error) = source_bundles::Entity::delete_by_id(bundle_id)
            .exec(db)
            .await
        {
            error!(bundle_id, %error, "Failed to roll back source-bundle row");
        }
    }
    if let Err(error) = tokio::fs::remove_file(archive_path).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            error!(path = %archive_path.display(), %error, "Failed to roll back source archive");
        }
    }
}

/// What is left of a committed source upload that could not be planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AbandonedSourceUpload {
    /// Removed, with its bundle and archive: no caller can have seen it.
    Removed,
    /// Kept, failed, under its `upload_request_id`: a retry or a lookup may
    /// already hold that ID, which must keep naming what happened. Only the
    /// deployment row is kept: its bundle and archive are reclaimed, since
    /// nothing will build from them.
    KeptAsFailed,
}

pub(crate) fn abandoned_source_upload(deployment: &deployments::Model) -> AbandonedSourceUpload {
    if deployment.upload_request_id.is_some() {
        AbandonedSourceUpload::KeptAsFailed
    } else {
        AbandonedSourceUpload::Removed
    }
}

/// Why a kept source upload could not be settled as failed.
#[derive(Debug, thiserror::Error)]
enum KeptSourceUploadError {
    #[error("could not cancel the pending jobs of source deployment {deployment_id}: {source}")]
    CancelPendingJobs {
        deployment_id: i32,
        source: WorkflowError,
    },
    #[error("could not mark source deployment {deployment_id} as never started: {source}")]
    MarkNeverStarted { deployment_id: i32, source: DbErr },
    #[error("could not mark source deployment {deployment_id} failed: {source}")]
    MarkFailed {
        deployment_id: i32,
        source: WorkflowExecutionError,
    },
}

/// Settle a kept source upload as failed: close every job row planning left
/// `Pending` (nothing will ever run them, and the stages view polls until
/// they end), mark it as never started, then record it failed with `reason`
/// through the normal failure path, which publishes `DeploymentFailed`
/// (webhooks, notifications).
///
/// The marker keeps it from superseding an earlier deployment that is
/// still building: route promotion ignores a newer deployment that never
/// started, so that one still takes the route when it finishes.
async fn fail_kept_source_upload(
    db: &Arc<DatabaseConnection>,
    log_service: &Arc<LogService>,
    workflow_executor: &WorkflowExecutionService,
    deployment: &deployments::Model,
    reason: String,
) -> Result<(), KeptSourceUploadError> {
    let deployment_id = deployment.id;
    DeploymentJobTracker::new(db.clone(), deployment_id, log_service.clone())
        .cancel_pending_jobs(&format!("deployment-{deployment_id}"), reason.clone())
        .await
        .map_err(|source| KeptSourceUploadError::CancelPendingJobs {
            deployment_id,
            source,
        })?;
    deployments::Entity::update_many()
        .col_expr(
            deployments::Column::ContextVars,
            Expr::value(never_started_context(deployment.context_vars.clone())),
        )
        .filter(deployments::Column::Id.eq(deployment_id))
        .exec(db.as_ref())
        .await
        .map_err(|source| KeptSourceUploadError::MarkNeverStarted {
            deployment_id,
            source,
        })?;
    workflow_executor
        .mark_deployment_failed(deployment_id, reason)
        .await
        .map_err(|source| KeptSourceUploadError::MarkFailed {
            deployment_id,
            source,
        })
}

/// `context_vars` with the [`NEVER_STARTED_CONTEXT_KEY`] marker added.
fn never_started_context(context_vars: Option<serde_json::Value>) -> serde_json::Value {
    let mut vars = match context_vars {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    vars.insert(
        NEVER_STARTED_CONTEXT_KEY.to_string(),
        serde_json::Value::Bool(true),
    );
    serde_json::Value::Object(vars)
}

/// The fallback when [`fail_kept_source_upload`] fails partway: in one
/// transaction, record the deployment failed and never started, with
/// `reason`, if it is still `pending`, and close the job rows still
/// `Pending`. Returns the deployment as recorded; [`kept_as_failed`]
/// announces the failure once it is committed.
///
/// The state is checked in the same UPDATE. The settlement this stands in
/// for can fail on a deployment that had already ended (an upload cancelled
/// while it was being planned, then a read that failed): that one keeps its
/// state and its reason, only the jobs planning left it are closed, and
/// `None` is returned, so nothing is announced for it.
async fn record_kept_source_upload_failed(
    db: &DatabaseConnection,
    deployment: &deployments::Model,
    reason: &str,
) -> Result<Option<deployments::Model>, DbErr> {
    let now = chrono::Utc::now();
    let context_vars = never_started_context(deployment.context_vars.clone());
    let transaction = db.begin().await?;
    let settled = deployments::Entity::update_many()
        .col_expr(deployments::Column::State, Expr::value("failed"))
        .col_expr(
            deployments::Column::CancelledReason,
            Expr::value(reason.to_string()),
        )
        .col_expr(
            deployments::Column::ContextVars,
            Expr::value(context_vars.clone()),
        )
        .col_expr(deployments::Column::FinishedAt, Expr::value(now))
        .col_expr(deployments::Column::UpdatedAt, Expr::value(now))
        .filter(deployments::Column::Id.eq(deployment.id))
        .filter(deployments::Column::State.eq("pending"))
        .exec(&transaction)
        .await?
        .rows_affected
        == 1;
    if !settled {
        // Nothing was written. From here on no error is returned: the
        // caller removes a deployment it could not record, and this one is
        // recorded, as what it ended as.
        if let Err(error) = transaction.rollback().await {
            warn!(
                deployment_id = deployment.id,
                %error,
                "Could not roll back the unwritten settlement of a source deployment that had already ended"
            );
        }
        if let Err(error) = super::job_tracker::close_pending_jobs_of_ended_deployment(
            db,
            deployment.id,
            "The deployment ended while it was being planned",
        )
        .await
        {
            error!(
                deployment_id = deployment.id,
                %error,
                "Could not close the planned jobs of a source deployment that ended while it was being planned"
            );
        }
        return Ok(None);
    }
    deployment_jobs::Entity::update_many()
        .col_expr(
            deployment_jobs::Column::Status,
            Expr::value(JobStatus::Cancelled),
        )
        .col_expr(
            deployment_jobs::Column::ErrorMessage,
            Expr::value(reason.to_string()),
        )
        .col_expr(deployment_jobs::Column::FinishedAt, Expr::value(now))
        .filter(deployment_jobs::Column::DeploymentId.eq(deployment.id))
        .filter(deployment_jobs::Column::Status.eq(JobStatus::Pending))
        .exec(&transaction)
        .await?;
    transaction.commit().await?;
    Ok(Some(deployments::Model {
        state: "failed".to_string(),
        cancelled_reason: Some(reason.to_string()),
        context_vars: Some(context_vars),
        finished_at: Some(now),
        updated_at: now,
        ..deployment.clone()
    }))
}

/// Settle a committed source upload that could not be admitted to run (its
/// gate or admission kept failing) as failed with `reason`, if it is still
/// `pending`: in one transaction, record it failed and never started and
/// close its `Pending` job rows, then publish `DeploymentFailed`. The state
/// is checked in the same UPDATE, so a deployment admitted meanwhile, or
/// already ended, is left as it is. Returns whether it was settled.
pub(crate) async fn fail_unadmitted_source_upload(
    db: &Arc<DatabaseConnection>,
    workflow_executor: &WorkflowExecutionService,
    deployment: &deployments::Model,
    reason: String,
) -> Result<bool, DbErr> {
    let now = chrono::Utc::now();
    let context_vars = never_started_context(deployment.context_vars.clone());
    let transaction = db.begin().await?;
    let settled = deployments::Entity::update_many()
        .col_expr(deployments::Column::State, Expr::value("failed"))
        .col_expr(
            deployments::Column::CancelledReason,
            Expr::value(reason.clone()),
        )
        .col_expr(
            deployments::Column::ContextVars,
            Expr::value(context_vars.clone()),
        )
        .col_expr(deployments::Column::FinishedAt, Expr::value(now))
        .col_expr(deployments::Column::UpdatedAt, Expr::value(now))
        .filter(deployments::Column::Id.eq(deployment.id))
        .filter(deployments::Column::State.eq("pending"))
        .exec(&transaction)
        .await?
        .rows_affected
        == 1;
    if !settled {
        transaction.rollback().await?;
        return Ok(false);
    }
    deployment_jobs::Entity::update_many()
        .col_expr(
            deployment_jobs::Column::Status,
            Expr::value(JobStatus::Cancelled),
        )
        .col_expr(
            deployment_jobs::Column::ErrorMessage,
            Expr::value(reason.clone()),
        )
        .col_expr(deployment_jobs::Column::FinishedAt, Expr::value(now))
        .filter(deployment_jobs::Column::DeploymentId.eq(deployment.id))
        .filter(deployment_jobs::Column::Status.eq(JobStatus::Pending))
        .exec(&transaction)
        .await?;
    transaction.commit().await?;
    let recorded = deployments::Model {
        state: "failed".to_string(),
        cancelled_reason: Some(reason.clone()),
        context_vars: Some(context_vars),
        finished_at: Some(now),
        updated_at: now,
        ..deployment.clone()
    };
    announce_recorded_failure(db, workflow_executor, &recorded, reason).await;
    Ok(true)
}

/// Publish `DeploymentFailed` for a kept upload the fallback recorded
/// failed, as the full settlement would have. Every way the full settlement
/// fails comes before it publishes, so this is the only announcement: when
/// the environment's name cannot be read, the failure is announced all the
/// same, naming none.
async fn announce_recorded_failure(
    db: &DatabaseConnection,
    workflow_executor: &WorkflowExecutionService,
    recorded: &deployments::Model,
    reason: String,
) {
    let environment_name = match environments::Entity::find_by_id(recorded.environment_id)
        .one(db)
        .await
    {
        Ok(Some(environment)) => environment.name,
        Ok(None) => {
            warn!(
                deployment_id = recorded.id,
                environment_id = recorded.environment_id,
                "Environment of the kept source deployment not found; DeploymentFailed published without its name"
            );
            String::new()
        }
        Err(error) => {
            warn!(
                deployment_id = recorded.id,
                environment_id = recorded.environment_id,
                %error,
                "Could not read the environment of the kept source deployment; DeploymentFailed published without its name"
            );
            String::new()
        }
    };
    workflow_executor
        .announce_deployment_failed(recorded, environment_name, Some(reason))
        .await;
}

/// Settle a kept upload as failed: the full settlement, else the direct
/// fallback, which then publishes `DeploymentFailed` itself. `false` when
/// neither could be written.
async fn kept_as_failed(
    db: &Arc<DatabaseConnection>,
    log_service: &Arc<LogService>,
    workflow_executor: &WorkflowExecutionService,
    deployment: &deployments::Model,
    reason: String,
) -> bool {
    match fail_kept_source_upload(
        db,
        log_service,
        workflow_executor,
        deployment,
        reason.clone(),
    )
    .await
    {
        Ok(()) => return true,
        Err(error) => error!(
            deployment_id = deployment.id,
            upload_request_id = ?deployment.upload_request_id,
            %error,
            "Could not settle the unplanned source deployment as failed; recording it failed directly"
        ),
    }
    match record_kept_source_upload_failed(db, deployment, &reason).await {
        Ok(Some(recorded)) => {
            announce_recorded_failure(db, workflow_executor, &recorded, reason).await;
            true
        }
        Ok(None) => {
            info!(
                deployment_id = deployment.id,
                upload_request_id = ?deployment.upload_request_id,
                "The unplanned source deployment had already ended; it keeps its state and no failure is announced"
            );
            true
        }
        Err(error) => {
            error!(
                deployment_id = deployment.id,
                upload_request_id = ?deployment.upload_request_id,
                %error,
                "Could not record the unplanned source deployment as failed; removing it instead"
            );
            false
        }
    }
}

/// Undo or settle a source upload whose deployment was committed but could
/// not be planned or queued (see [`AbandonedSourceUpload`]). A kept upload
/// whose settlement fails partway is recorded failed directly, so its
/// `upload_request_id` keeps naming it. Only when that write fails too is it
/// removed (its job rows go with it), so it is never left pending with
/// nothing to run it.
///
/// Either way the bundle row and the archive are removed. A kept deployment
/// needs neither to answer for its ID, and keeping them would let distinct
/// uploads that fail planning each keep up to an archive's worth of disk
/// with nothing to reclaim it. A redeploy of the kept deployment is then
/// refused as having no retained archive, as for any expired bundle.
pub(crate) async fn abandon_uploaded_source(
    db: &Arc<DatabaseConnection>,
    log_service: &Arc<LogService>,
    workflow_executor: &WorkflowExecutionService,
    deployment: &deployments::Model,
    bundle_id: i32,
    archive_path: &std::path::Path,
    reason: String,
) {
    // The deployment row goes too unless it is kept, failed, under its ID.
    let remove_deployment = abandoned_source_upload(deployment) == AbandonedSourceUpload::Removed
        || !kept_as_failed(db, log_service, workflow_executor, deployment, reason).await;
    rollback_uploaded_source(
        db,
        remove_deployment.then_some(deployment.id),
        Some(bundle_id),
        archive_path,
    )
    .await;
}

/// Where a committed source upload stands once it is planned.
pub(crate) enum PlannedSourceUpload {
    /// Still pending: announce and start it.
    StillPending,
    /// It ended while it was being planned (cancelled, say): it is not
    /// started, and the job rows planning wrote are closed.
    Ended(Box<deployments::Model>),
    /// Its row is gone (its project or environment was deleted).
    Removed,
}

/// Re-read a source upload's deployment after planning. Cancelling a
/// pending deployment is allowed while it is being planned, and planning
/// still writes its job rows: one that is no longer pending must not be
/// announced or started, and its planned jobs are closed, or its stages
/// would poll them forever. A failed read counts as still pending:
/// admission re-checks the state atomically and closes the jobs of a
/// deployment that ended, so only the early exit is lost.
pub(crate) async fn planned_source_upload(
    db: &DatabaseConnection,
    deployment_id: i32,
) -> PlannedSourceUpload {
    match deployments::Entity::find_by_id(deployment_id).one(db).await {
        Ok(Some(current)) if current.state != "pending" => {
            info!(
                deployment_id,
                state = %current.state,
                "Source upload's deployment ended while it was being planned; not starting it"
            );
            if let Err(error) = super::job_tracker::close_pending_jobs_of_ended_deployment(
                db,
                deployment_id,
                "The deployment ended while it was being planned",
            )
            .await
            {
                error!(
                    deployment_id,
                    %error,
                    "Could not close the planned jobs of a source deployment that ended while it was being planned"
                );
            }
            PlannedSourceUpload::Ended(Box::new(current))
        }
        Ok(Some(_)) => PlannedSourceUpload::StillPending,
        Ok(None) => PlannedSourceUpload::Removed,
        Err(error) => {
            warn!(
                deployment_id,
                %error,
                "Could not re-read a planned source deployment before starting it"
            );
            PlannedSourceUpload::StillPending
        }
    }
}
/// Attempts at the gate check and admission of a planned source upload
/// before it is settled as failed.
pub(crate) const ADMISSION_ATTEMPTS: u32 = 4;

/// Gate-check, admit and run a planned source upload. An intentional gate
/// block leaves it pending for the gate's recheck, as for every deployment.
/// An error (the gate failing, or the admission UPDATE failing, say on a
/// pool timeout) is retried with backoff: admission is an atomic
/// pending-to-running update, so a retry never runs it twice. If it still
/// fails, the deployment is settled as failed with the error, so it does
/// not stay pending with nothing to run it while retries of its
/// `upload_request_id` are told it started.
pub(crate) async fn run_or_fail_planned_source_upload(
    db: Arc<DatabaseConnection>,
    workflow_executor: Arc<WorkflowExecutionService>,
    deployment_gate: Option<Arc<dyn temps_core::DeploymentGate>>,
    deployment: deployments::Model,
    environment_name: String,
) {
    let deployment_id = deployment.id;
    let admission = temps_core::retry::RetryConfig::new(ADMISSION_ATTEMPTS)
        .with_base_delay(std::time::Duration::from_millis(500))
        .with_max_delay(std::time::Duration::from_secs(5))
        .retry(|| {
            super::job_processor::JobProcessorService::gate_check_then_run(
                &db,
                &workflow_executor,
                &deployment_gate,
                deployment.project_id,
                &environment_name,
                deployment_id,
            )
        })
        .await;
    let Err(error) = admission else {
        return;
    };
    let reason = format!(
        "The deployment could not be admitted to run after {ADMISSION_ATTEMPTS} attempts: {error}"
    );
    error!(deployment_id, %error, "Source deployment could not be admitted to run; settling it as failed");
    settle_unadmitted_source_upload(&settlement_retry(), deployment_id, || {
        fail_unadmitted_source_upload(&db, &workflow_executor, &deployment, reason.clone())
    })
    .await;
}

/// Attempts at settling an unadmitted source upload as failed.
const SETTLEMENT_ATTEMPTS: u32 = 8;

/// The settlement's own backoff, separate from admission's: 1s doubling to
/// a 15s cap over [`SETTLEMENT_ATTEMPTS`], about a minute in all, so a
/// short database outage does not leave the upload pending.
fn settlement_retry() -> temps_core::retry::RetryConfig {
    temps_core::retry::RetryConfig::new(SETTLEMENT_ATTEMPTS)
        .with_base_delay(std::time::Duration::from_secs(1))
        .with_max_delay(std::time::Duration::from_secs(15))
}

/// Run `settle` (the guarded failure settlement of an unadmitted upload)
/// under `retry`. Retrying is safe: the settlement applies only while the
/// deployment is still pending, in one transaction. If every attempt fails
/// the upload stays pending until the environment's next deployment
/// supersedes it, which is logged.
async fn settle_unadmitted_source_upload<F, Fut>(
    retry: &temps_core::retry::RetryConfig,
    deployment_id: i32,
    settle: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool, DbErr>>,
{
    match retry.retry(settle).await {
        Ok(true) => {}
        Ok(false) => info!(
            deployment_id,
            "Source deployment left pending meanwhile; not settling it as failed"
        ),
        Err(error) => error!(
            deployment_id,
            attempts = retry.max_attempts,
            %error,
            "Could not settle an unadmitted source deployment as failed; it stays pending until superseded"
        ),
    }
}

#[cfg(test)]
/// A committed source upload kept under its `upload_request_id` after a
/// queue or planning failure, with the planned job rows it left.
mod tests {
    use super::*;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, ColumnTrait, PaginatorTrait, QueryFilter, Set};
    use temps_entities::deployments::DeploymentMetadata;
    use temps_entities::preset::Preset;
    use temps_entities::source_type::SourceType;
    use temps_entities::types::JobStatus as EntityJobStatus;
    use temps_entities::upstream_config::UpstreamList;
    use temps_entities::{deployment_jobs, environments, projects};
    use temps_test_utils::TestDatabase;

    struct Fixture {
        _test_db: TestDatabase,
        temp_dir: std::path::PathBuf,
        db: Arc<DatabaseConnection>,
        log_service: Arc<LogService>,
        workflow_executor: WorkflowExecutionService,
        /// The queue the workflow executor publishes to.
        queue: Arc<dyn temps_core::JobQueue>,
        /// What the workflow executor publishes.
        events: Box<dyn temps_core::JobReceiver>,
        deployment: deployments::Model,
        /// Another deployment of the same environment with its own
        /// pending job, which settling this one must not touch.
        neighbour_job_id: i32,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.temp_dir).ok();
        }
    }

    async fn insert_job(
        db: &DatabaseConnection,
        deployment_id: i32,
        job_id: &str,
        order: i32,
    ) -> deployment_jobs::Model {
        deployment_jobs::ActiveModel {
            deployment_id: Set(deployment_id),
            job_id: Set(job_id.to_string()),
            job_type: Set("TestJob".to_string()),
            name: Set(format!("Test job {job_id}")),
            status: Set(EntityJobStatus::Pending),
            log_id: Set(format!("test-log-{deployment_id}-{job_id}")),
            execution_order: Set(Some(order)),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert a planned job")
    }

    /// A source upload with `upload_request_id`, committed as pending, plus
    /// a neighbour deployment with a pending job of its own. Returns
    /// `None` (the test skips) only when no container runtime is available;
    /// any other failure to prepare the database fails the test.
    async fn fixture() -> Option<Fixture> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping kept source upload test: {error}");
                return None;
            }
            Err(error) => panic!("failed to prepare test database: {error}"),
        };
        let temp_dir =
            std::env::temp_dir().join(format!("kept_source_upload_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");
        let db = test_db.connection_arc();
        let log_service = Arc::new(LogService::new(temp_dir.clone()));
        let now = Utc::now();
        let project = projects::ActiveModel {
            name: Set("Upload project".to_string()),
            slug: Set("upload-project".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            repo_name: Set("upload-repo".to_string()),
            repo_owner: Set("upload-owner".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("upload.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("upload.example.com".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert environment");
        let deployment_row =
            |slug: &str, upload_request_id: Option<&str>| deployments::ActiveModel {
                project_id: Set(project.id),
                environment_id: Set(environment.id),
                slug: Set(slug.to_string()),
                state: Set("pending".to_string()),
                metadata: Set(Some(DeploymentMetadata {
                    deployment_source_type: Some(SourceType::UploadedSource),
                    ..Default::default()
                })),
                upload_request_id: Set(upload_request_id.map(str::to_string)),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };
        let deployment = deployment_row("upload-attempt", Some("attempt-1"))
            .insert(db.as_ref())
            .await
            .expect("insert the source upload");
        let neighbour = deployment_row("neighbour", None)
            .insert(db.as_ref())
            .await
            .expect("insert the neighbour deployment");
        let neighbour_job = insert_job(&db, neighbour.id, "build", 0).await;
        let (queue, _receiver) = temps_queue::BroadcastQueueService::create_broadcast_channel(100);
        let queue = Arc::new(queue) as Arc<dyn temps_core::JobQueue>;
        let events = queue.subscribe();
        let workflow_executor =
            crate::services::workflow_execution_service::tests::service_publishing_to(
                db.clone(),
                queue.clone(),
            )
            .await
            .expect("workflow executor");
        Some(Fixture {
            _test_db: test_db,
            temp_dir,
            db,
            log_service,
            workflow_executor,
            queue,
            events,
            deployment,
            neighbour_job_id: neighbour_job.id,
        })
    }

    /// Abandon the fixture's upload with `reason` and check what is left:
    /// the deployment kept and failed, every job planning wrote cancelled
    /// with the reason, the neighbour's pending job untouched.
    async fn abandon_and_assert_settled(fixture: &mut Fixture, reason: &str) {
        let db = fixture.db.clone();
        let db = db.as_ref();
        let deployment_id = fixture.deployment.id;
        abandon_uploaded_source(
            &fixture.db,
            &fixture.log_service,
            &fixture.workflow_executor,
            &fixture.deployment,
            0,
            &fixture.temp_dir.join("never-written.tar.gz"),
            reason.to_string(),
        )
        .await;

        let kept = deployments::Entity::find_by_id(deployment_id)
            .one(db)
            .await
            .expect("read the deployment")
            .expect("the deployment is kept under its upload_request_id");
        assert_eq!(kept.state, "failed");
        assert_eq!(kept.cancelled_reason.as_deref(), Some(reason));
        assert_eq!(kept.upload_request_id.as_deref(), Some("attempt-1"));
        // It never started, and says so, so it supersedes nothing.
        let vars = kept.context_vars.as_ref().expect("context vars");
        assert_eq!(
            vars[NEVER_STARTED_CONTEXT_KEY],
            serde_json::Value::Bool(true)
        );
        // Failed like any other deployment: webhooks and notifications
        // hear of it through `DeploymentFailed`.
        let failed = loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), fixture.events.recv())
                .await
                .expect("an event within 5s")
                .expect("the queue is open")
            {
                temps_core::Job::DeploymentFailed(event) => break event,
                _ => continue,
            }
        };
        assert_eq!(failed.deployment_id, deployment_id);
        assert_eq!(failed.error_message.as_deref(), Some(reason));

        let jobs = deployment_jobs::Entity::find()
            .filter(deployment_jobs::Column::DeploymentId.eq(deployment_id))
            .all(db)
            .await
            .expect("read the planned jobs");
        assert!(!jobs.is_empty(), "the fixture planned jobs");
        for job in &jobs {
            assert_eq!(
                job.status,
                EntityJobStatus::Cancelled,
                "job {} of deployment {deployment_id} would stay pending forever",
                job.job_id
            );
            assert_eq!(job.error_message.as_deref(), Some(reason));
            assert!(job.finished_at.is_some(), "job {} has no end", job.job_id);
        }

        let neighbour = deployment_jobs::Entity::find_by_id(fixture.neighbour_job_id)
            .one(db)
            .await
            .expect("read the neighbour job")
            .expect("the neighbour job exists");
        assert_eq!(neighbour.status, EntityJobStatus::Pending);
    }

    /// CodeRabbit on #2572: planning wrote every job, then sending
    /// `DeploymentCreated` failed. Nothing will run those jobs, so the
    /// kept deployment's stages must end instead of polling forever.
    #[tokio::test]
    async fn a_queue_send_failure_cancels_every_planned_job() {
        let Some(mut fixture) = fixture().await else {
            return;
        };
        for (order, job_id) in ["download_repo", "build_image", "deploy_container"]
            .into_iter()
            .enumerate()
        {
            insert_job(&fixture.db, fixture.deployment.id, job_id, order as i32).await;
        }
        abandon_and_assert_settled(&mut fixture, "Queueing the deployment failed: queue closed")
            .await;
    }

    /// Astra on #2572: settling an upload that could not be admitted fails
    /// once on a transient database error. It is retried, separately from
    /// admission, and the upload ends failed instead of staying pending.
    #[tokio::test]
    async fn an_unadmitted_upload_whose_settlement_fails_once_still_ends_failed() {
        let Some(fixture) = fixture().await else {
            return;
        };
        insert_job(&fixture.db, fixture.deployment.id, "build_image", 0).await;
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let retry = temps_core::retry::RetryConfig::new(SETTLEMENT_ATTEMPTS)
            .with_base_delay(std::time::Duration::from_millis(10));

        settle_unadmitted_source_upload(&retry, fixture.deployment.id, || {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let fixture = &fixture;
            async move {
                if attempt == 0 {
                    return Err(DbErr::Custom("connection reset by peer".to_string()));
                }
                fail_unadmitted_source_upload(
                    &fixture.db,
                    &fixture.workflow_executor,
                    &fixture.deployment,
                    "admission kept failing".to_string(),
                )
                .await
            }
        })
        .await;

        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        let deployment = deployments::Entity::find_by_id(fixture.deployment.id)
            .one(fixture.db.as_ref())
            .await
            .expect("read the deployment")
            .expect("the deployment is kept");
        assert_eq!(deployment.state, "failed");
        assert_eq!(
            deployment.cancelled_reason.as_deref(),
            Some("admission kept failing")
        );
        let pending = deployment_jobs::Entity::find()
            .filter(deployment_jobs::Column::DeploymentId.eq(fixture.deployment.id))
            .filter(deployment_jobs::Column::Status.eq(EntityJobStatus::Pending))
            .count(fixture.db.as_ref())
            .await
            .expect("count pending jobs");
        assert_eq!(pending, 0, "a failed deployment keeps no pending job");
    }

    /// CodeRabbit on #2572: the full settlement fails partway (here the
    /// failed-status write, on a database that refuses every query), after a
    /// retry may already hold the upload's ID. The deployment is still kept
    /// under that ID, recorded failed with every planned job closed, instead
    /// of being deleted so the ID answers 404. Its failure is still
    /// announced, once.
    #[tokio::test]
    async fn a_failed_settlement_still_keeps_the_upload_under_its_id() {
        let Some(mut fixture) = fixture().await else {
            return;
        };
        insert_job(&fixture.db, fixture.deployment.id, "download_repo", 0).await;
        let refusing_db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let refusing_executor =
            crate::services::workflow_execution_service::tests::service_writing_to(
                fixture.db.clone(),
                refusing_db,
                fixture.queue.clone(),
            )
            .await
            .expect("workflow executor");
        let reason = "Queueing the deployment failed: queue closed";
        abandon_uploaded_source(
            &fixture.db,
            &fixture.log_service,
            &refusing_executor,
            &fixture.deployment,
            0,
            &fixture.temp_dir.join("never-written.tar.gz"),
            reason.to_string(),
        )
        .await;

        let db = fixture.db.as_ref();
        let kept = deployments::Entity::find_by_id(fixture.deployment.id)
            .one(db)
            .await
            .expect("read the deployment")
            .expect("the deployment is kept under its upload_request_id");
        assert_eq!(kept.state, "failed");
        assert_eq!(kept.cancelled_reason.as_deref(), Some(reason));
        assert!(kept.finished_at.is_some());
        assert_eq!(kept.upload_request_id.as_deref(), Some("attempt-1"));
        let vars = kept.context_vars.as_ref().expect("context vars");
        assert_eq!(
            vars[NEVER_STARTED_CONTEXT_KEY],
            serde_json::Value::Bool(true)
        );
        let jobs = deployment_jobs::Entity::find()
            .filter(deployment_jobs::Column::DeploymentId.eq(fixture.deployment.id))
            .all(db)
            .await
            .expect("read the planned jobs");
        assert!(!jobs.is_empty());
        assert!(jobs
            .iter()
            .all(|job| job.status == EntityJobStatus::Cancelled && job.finished_at.is_some()));
        let neighbour = deployment_jobs::Entity::find_by_id(fixture.neighbour_job_id)
            .one(db)
            .await
            .expect("read the neighbour job")
            .expect("the neighbour job exists");
        assert_eq!(neighbour.status, EntityJobStatus::Pending);

        // CodeRabbit on #2572: webhooks and notifications hear of a failure
        // the fallback recorded, as they would of the full settlement's.
        let failed = next_deployment_failed(&mut fixture, std::time::Duration::from_secs(5))
            .await
            .expect("DeploymentFailed within 5s");
        assert_eq!(failed.deployment_id, fixture.deployment.id);
        assert_eq!(failed.project_id, fixture.deployment.project_id);
        assert_eq!(failed.environment_id, fixture.deployment.environment_id);
        assert_eq!(failed.environment_name, "Production");
        assert_eq!(failed.error_message.as_deref(), Some(reason));
        assert!(
            next_deployment_failed(&mut fixture, std::time::Duration::from_millis(300))
                .await
                .is_none(),
            "the failure of deployment {} was announced twice",
            fixture.deployment.id
        );
    }

    /// An upload cancelled while it was being planned, whose planning then
    /// failed, and whose settlement could not tell that it had ended (the
    /// executor's database refuses everything). The fallback used to write
    /// `failed` over it by ID alone and announce a failure after the
    /// cancellation. It keeps its state and its reason, nothing is
    /// announced, and the jobs planning left it are still closed.
    #[tokio::test]
    async fn a_cancelled_upload_whose_settlement_fails_stays_cancelled() {
        let Some(mut fixture) = fixture().await else {
            return;
        };
        let db = fixture.db.clone();
        let db = db.as_ref();
        insert_job(db, fixture.deployment.id, "download_repo", 0).await;
        deployments::Entity::update_many()
            .col_expr(deployments::Column::State, Expr::value("cancelled"))
            .col_expr(
                deployments::Column::CancelledReason,
                Expr::value("Cancelled by user"),
            )
            .filter(deployments::Column::Id.eq(fixture.deployment.id))
            .exec(db)
            .await
            .expect("cancel the upload");
        let refusing_db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let refusing_executor =
            crate::services::workflow_execution_service::tests::service_writing_to(
                fixture.db.clone(),
                refusing_db,
                fixture.queue.clone(),
            )
            .await
            .expect("workflow executor");

        // Abandoned with the row read before the cancellation, as the
        // request that committed it holds it.
        abandon_uploaded_source(
            &fixture.db,
            &fixture.log_service,
            &refusing_executor,
            &fixture.deployment,
            0,
            &fixture.temp_dir.join("never-written.tar.gz"),
            "Planning the deployment failed: connection reset".to_string(),
        )
        .await;

        let kept = deployments::Entity::find_by_id(fixture.deployment.id)
            .one(db)
            .await
            .expect("read the deployment")
            .expect("the deployment is kept under its upload_request_id");
        assert_eq!(kept.state, "cancelled");
        assert_eq!(kept.cancelled_reason.as_deref(), Some("Cancelled by user"));
        assert_eq!(kept.upload_request_id.as_deref(), Some("attempt-1"));
        let pending = deployment_jobs::Entity::find()
            .filter(deployment_jobs::Column::DeploymentId.eq(fixture.deployment.id))
            .filter(deployment_jobs::Column::Status.eq(EntityJobStatus::Pending))
            .count(db)
            .await
            .expect("count pending jobs");
        assert_eq!(pending, 0, "a cancelled deployment keeps no pending job");
        let neighbour = deployment_jobs::Entity::find_by_id(fixture.neighbour_job_id)
            .one(db)
            .await
            .expect("read the neighbour job")
            .expect("the neighbour job exists");
        assert_eq!(neighbour.status, EntityJobStatus::Pending);
        assert!(
            next_deployment_failed(&mut fixture, std::time::Duration::from_millis(500))
                .await
                .is_none(),
            "a cancelled deployment was announced as failed"
        );
    }

    /// The fallback's failure is committed when its announcement reads the
    /// environment for its name, and nothing announces it again. A read that
    /// failed, or an environment deleted meanwhile, used to end there with
    /// the failure never published. It is published without the name.
    #[tokio::test]
    async fn a_recorded_failure_is_announced_when_its_environment_cannot_be_read() {
        let Some(mut fixture) = fixture().await else {
            return;
        };
        let recorded = deployments::Model {
            state: "failed".to_string(),
            ..fixture.deployment.clone()
        };
        let unreadable =
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let gone = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<environments::Model>::new()])
            .into_connection();

        for (database, reason) in [(unreadable, "first reason"), (gone, "second reason")] {
            announce_recorded_failure(
                &database,
                &fixture.workflow_executor,
                &recorded,
                reason.to_string(),
            )
            .await;

            let failed = next_deployment_failed(&mut fixture, std::time::Duration::from_secs(5))
                .await
                .expect("DeploymentFailed within 5s");
            assert_eq!(failed.deployment_id, recorded.id);
            assert_eq!(failed.project_id, recorded.project_id);
            assert_eq!(failed.environment_id, recorded.environment_id);
            assert_eq!(failed.environment_name, "");
            assert_eq!(failed.error_message.as_deref(), Some(reason));
        }
        assert!(
            next_deployment_failed(&mut fixture, std::time::Duration::from_millis(300))
                .await
                .is_none(),
            "each failure is announced once"
        );
    }

    /// The next `DeploymentFailed` published within `wait`, skipping other
    /// events.
    async fn next_deployment_failed(
        fixture: &mut Fixture,
        wait: std::time::Duration,
    ) -> Option<temps_core::DeploymentFailedJob> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match tokio::time::timeout_at(deadline, fixture.events.recv()).await {
                Err(_elapsed) => return None,
                Ok(Ok(temps_core::Job::DeploymentFailed(event))) => return Some(event),
                Ok(Ok(_)) => continue,
                Ok(Err(error)) => panic!("the event queue failed: {error}"),
            }
        }
    }

    /// A stored source bundle of the fixture's project: its row and an
    /// archive on disk.
    async fn stored_bundle(fixture: &Fixture) -> (i32, std::path::PathBuf) {
        let archive = fixture.temp_dir.join("upload.zip");
        std::fs::write(&archive, b"PK\x05\x06").expect("write the archive");
        let now = Utc::now();
        let bundle = source_bundles::ActiveModel {
            project_id: Set(fixture.deployment.project_id),
            archive_path: Set("source-bundles/upload.zip".to_string()),
            original_filename: Set(Some("source.zip".to_string())),
            content_type: Set("application/zip".to_string()),
            size_bytes: Set(4),
            checksum: Set("sha256:fixture".to_string()),
            directory: Set("/".to_string()),
            preset: Set("nextjs".to_string()),
            metadata: Set(None),
            uploaded_at: Set(now),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(fixture.db.as_ref())
        .await
        .expect("insert the source bundle");
        (bundle.id, archive)
    }

    /// Whether the bundle row `bundle_id` and `archive` are both gone.
    async fn reclaimed(fixture: &Fixture, bundle_id: i32, archive: &std::path::Path) -> bool {
        let row = source_bundles::Entity::find_by_id(bundle_id)
            .one(fixture.db.as_ref())
            .await
            .expect("read the source bundle");
        row.is_none() && !archive.exists()
    }

    /// CodeRabbit on #2572: a kept upload answers for its ID with its
    /// deployment row alone. Its bundle row and archive are reclaimed, so
    /// distinct uploads that fail planning cannot each keep an archive on
    /// disk with nothing to remove it.
    #[tokio::test]
    async fn a_kept_upload_reclaims_its_bundle_and_archive() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let (bundle_id, archive) = stored_bundle(&fixture).await;
        abandon_uploaded_source(
            &fixture.db,
            &fixture.log_service,
            &fixture.workflow_executor,
            &fixture.deployment,
            bundle_id,
            &archive,
            "Planning the deployment failed: invalid configuration".to_string(),
        )
        .await;
        let kept = deployments::Entity::find_by_id(fixture.deployment.id)
            .one(fixture.db.as_ref())
            .await
            .expect("read the deployment")
            .expect("the deployment is kept under its upload_request_id");
        assert_eq!(kept.state, "failed");
        assert!(
            reclaimed(&fixture, bundle_id, &archive).await,
            "bundle {bundle_id} or its archive is still kept"
        );
    }

    /// The same when the upload is kept through the direct fallback.
    #[tokio::test]
    async fn a_kept_upload_settled_by_the_fallback_reclaims_its_bundle_and_archive() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let (bundle_id, archive) = stored_bundle(&fixture).await;
        let refusing_executor =
            crate::services::workflow_execution_service::tests::service_writing_to(
                fixture.db.clone(),
                Arc::new(
                    sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                        .into_connection(),
                ),
                fixture.queue.clone(),
            )
            .await
            .expect("workflow executor");
        abandon_uploaded_source(
            &fixture.db,
            &fixture.log_service,
            &refusing_executor,
            &fixture.deployment,
            bundle_id,
            &archive,
            "Queueing the deployment failed: queue closed".to_string(),
        )
        .await;
        let kept = deployments::Entity::find_by_id(fixture.deployment.id)
            .one(fixture.db.as_ref())
            .await
            .expect("read the deployment")
            .expect("the deployment is kept under its upload_request_id");
        assert_eq!(kept.state, "failed");
        assert!(
            reclaimed(&fixture, bundle_id, &archive).await,
            "bundle {bundle_id} or its archive is still kept"
        );
    }

    /// Planning wrote its first job row and then failed: the row it left
    /// is cancelled with the planning error.
    #[tokio::test]
    async fn a_planning_failure_partway_cancels_the_jobs_it_wrote() {
        let Some(mut fixture) = fixture().await else {
            return;
        };
        insert_job(&fixture.db, fixture.deployment.id, "download_repo", 0).await;
        abandon_and_assert_settled(
            &mut fixture,
            "Planning the deployment failed: linked service lookup failed",
        )
        .await;
    }
}
