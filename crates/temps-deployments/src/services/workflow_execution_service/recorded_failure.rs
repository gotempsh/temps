// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Recording a deployment as failed, and announcing a failure, exactly once.
//!
//! Two things can go wrong around the moment a deployment ends. A failure
//! decided from a row read earlier can be written over a state the
//! deployment reached in between (the operator cancelled it), and announced.
//! And a failure a job of the workflow recorded itself (the completion job
//! rejecting a deployment whose routes were never confirmed) can go
//! unannounced, because every handler of the job's error finds a row that
//! already ended and leaves it alone.
//!
//! [`WorkflowExecutionService::record_deployment_failure`] checks the state
//! in the `UPDATE` that changes it and announces only when that write won.
//! [`WorkflowExecutionService::announce_job_recorded_failure`] makes the
//! workflow that ran the job the one owner of that announcement.

use super::*;
use crate::workflow::{WorkflowConfig, WorkflowTask};

/// States a deployment does not leave: a failure that arrives afterwards
/// must not replace them.
const ENDED_DEPLOYMENT_STATES: [&str; 5] =
    ["cancelled", "stopped", "completed", "deployed", "failed"];

/// Reads of a deployment whose failure a job already recorded, before the
/// announcement is given up.
const RECORDED_FAILURE_LOOKUP_ATTEMPTS: u32 = 3;

/// The jobs of `workflow`, kept to ask them once it failed whether one
/// recorded the failure itself: the executor takes the workflow.
pub(super) fn tasks_of(workflow: &WorkflowConfig) -> Vec<Arc<dyn WorkflowTask>> {
    workflow
        .jobs
        .iter()
        .map(|job| Arc::clone(&job.job))
        .collect()
}

impl WorkflowExecutionService {
    /// Record `deployment_id` as failed with `reason` unless it already
    /// ended, and announce the failure only when this write is the one that
    /// ended it.
    ///
    /// The state is checked by the same `UPDATE` that changes it. A caller
    /// decides to fail a deployment from a row it read earlier; one the
    /// operator cancelled in between (or that was superseded, completed or
    /// failed by someone else) keeps its state and its reason, and no
    /// `DeploymentFailed` goes out for it.
    pub(super) async fn record_deployment_failure(
        &self,
        deployment_id: i32,
        reason: Option<String>,
    ) -> Result<(), WorkflowExecutionError> {
        let now = chrono::Utc::now();
        let mut update = deployments::Entity::update_many()
            .col_expr(deployments::Column::State, Expr::value("failed"))
            .col_expr(deployments::Column::FinishedAt, Expr::value(Some(now)))
            .col_expr(deployments::Column::UpdatedAt, Expr::value(now))
            .filter(deployments::Column::Id.eq(deployment_id))
            .filter(deployments::Column::State.is_not_in(ENDED_DEPLOYMENT_STATES));
        if let Some(reason) = &reason {
            update = update.col_expr(
                deployments::Column::CancelledReason,
                Expr::value(Some(reason.clone())),
            );
        }
        let recorded = update.exec(self.db.as_ref()).await?.rows_affected > 0;

        // Also what reports a deployment that does not exist.
        let deployment = self.get_deployment(deployment_id).await?;
        if !recorded {
            info!(
                deployment_id,
                state = %deployment.state,
                "Deployment had already ended; it was not recorded as failed and no failure is announced"
            );
            return Ok(());
        }

        let environment = environments::Entity::find_by_id(deployment.environment_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                WorkflowExecutionError::Validation(format!(
                    "Environment {} not found for deployment {}",
                    deployment.environment_id, deployment_id
                ))
            })?;
        self.announce_deployment_failed(&deployment, environment.name, reason)
            .await;
        Ok(())
    }

    /// Announce the failure one of `jobs`, the jobs of the workflow that
    /// just failed, recorded on the deployment itself; nothing happens when
    /// none did. Such a job publishes nothing, and the `failed` row it
    /// leaves is skipped as already ended by the workflow's own error
    /// handling and by the job processor's, so this is the one place that
    /// announces it. The event carries the classified cause, as a failed
    /// promotion or rollback's does for the same job: the reason the job
    /// stored can hold a probed URL, and webhooks forward the event as it is.
    ///
    /// The failed state is already committed and nothing announces it again,
    /// so a read that fails is retried; one that keeps failing is logged and
    /// the deployment still shows as failed. A deployment that is no longer
    /// `failed` is left to whoever changed it.
    pub(super) async fn announce_job_recorded_failure(
        &self,
        jobs: &[Arc<dyn WorkflowTask>],
        deployment_id: i32,
        environment_name: &str,
    ) {
        if !jobs.iter().any(|job| job.recorded_deployment_failure()) {
            return;
        }
        let retry = temps_core::retry::RetryConfig::new(RECORDED_FAILURE_LOOKUP_ATTEMPTS)
            .with_base_delay(std::time::Duration::from_millis(200))
            .with_max_delay(std::time::Duration::from_secs(2));
        let found = retry
            .retry(|| async {
                deployments::Entity::find_by_id(deployment_id)
                    .one(self.db.as_ref())
                    .await
            })
            .await;
        match found {
            Ok(Some(deployment)) if deployment.state == "failed" => {
                let reason = deployment.cancelled_reason.clone();
                let cause = crate::services::failure_classifier::describe_failure(
                    reason.as_deref(),
                    Some(deployment.project_id),
                )
                .map(|failure| failure.title);
                self.publish_deployment_failure(
                    &deployment,
                    environment_name.to_string(),
                    reason,
                    cause,
                )
                .await;
            }
            Ok(Some(deployment)) => {
                info!(
                    deployment_id,
                    state = %deployment.state,
                    "Deployment a job recorded as failed is no longer failed; DeploymentFailed not published"
                );
            }
            Ok(None) => {
                warn!(
                    deployment_id,
                    "Deployment a job recorded as failed disappeared; DeploymentFailed not published"
                );
            }
            Err(error) => {
                error!(
                    deployment_id,
                    %error,
                    attempts = RECORDED_FAILURE_LOOKUP_ATTEMPTS,
                    "Could not load the deployment a job recorded as failed; DeploymentFailed not published"
                );
            }
        }
    }
}
