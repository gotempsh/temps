// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Settling a source upload whose deployment was committed but could not be
//! planned or queued: removed with its bundle and archive, or kept as failed
//! under its `upload_request_id` with every job row it planned closed.

use std::sync::Arc;

use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter};
use temps_deployment_logs::LogService;
use temps_entities::{deployments, source_bundles};
use tracing::error;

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
    /// already hold that ID, which must keep naming what happened.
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

/// Undo or settle a source upload whose deployment was committed but could
/// not be planned or queued (see [`AbandonedSourceUpload`]). A deployment
/// that cannot be settled as failed is removed instead (its job rows go with
/// it), so it is never left pending with nothing to run it.
pub(crate) async fn abandon_uploaded_source(
    db: &Arc<DatabaseConnection>,
    log_service: &Arc<LogService>,
    workflow_executor: &WorkflowExecutionService,
    deployment: &deployments::Model,
    bundle_id: i32,
    archive_path: &std::path::Path,
    reason: String,
) {
    if abandoned_source_upload(deployment) == AbandonedSourceUpload::KeptAsFailed {
        match fail_kept_source_upload(db, log_service, workflow_executor, deployment, reason).await
        {
            Ok(()) => return,
            Err(error) => error!(
                deployment_id = deployment.id,
                upload_request_id = ?deployment.upload_request_id,
                %error,
                "Could not settle the unplanned source deployment as failed; removing it instead"
            ),
        }
    }
    rollback_uploaded_source(db, Some(deployment.id), Some(bundle_id), archive_path).await;
}

#[cfg(test)]
/// A committed source upload kept under its `upload_request_id` after a
/// queue or planning failure, with the planned job rows it left.
mod tests {
    use super::*;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter, Set};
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
                queue,
            )
            .await
            .expect("workflow executor");
        Some(Fixture {
            _test_db: test_db,
            temp_dir,
            db,
            log_service,
            workflow_executor,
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
