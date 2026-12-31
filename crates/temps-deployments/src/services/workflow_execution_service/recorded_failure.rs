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
//!
//! A third: the failure is not recorded, or its announcement is lost. The
//! only statement that has to succeed is the `UPDATE` itself, which hands
//! back the row it wrote: no read before it can replace the reason being
//! recorded with its own error, and no read after it can lose the event (the
//! environment's name is looked up best effort, and the event is sent before
//! anything else is read). A failure a job already committed is announced
//! with what the workflow knows when the row cannot be read.

use super::*;
use crate::workflow::{WorkflowConfig, WorkflowTask};

/// States a deployment does not leave: a failure that arrives afterwards
/// must not replace them.
const ENDED_DEPLOYMENT_STATES: [&str; 5] =
    ["cancelled", "stopped", "completed", "deployed", "failed"];

/// Reads of a deployment whose failure a job already recorded, before the
/// announcement is given up.
const RECORDED_FAILURE_LOOKUP_ATTEMPTS: u32 = 3;

/// Recorded on the job rows planning left `Pending` for a deployment it
/// could not finish planning. Not the planner's error, which stays on the
/// deployment alone.
const UNPLANNED_JOB_REASON: &str = "The deployment could not be planned, so this job never ran";

/// What the `DeploymentFailed` event of a recorded failure says went wrong.
#[derive(Debug, Clone, Copy)]
enum Announced {
    /// The reason stored on the deployment, as a failed workflow's event
    /// has always carried it.
    Reason,
    /// The classified cause of the stored reason. For an error that never
    /// went through a job: a planner's or a resolver's message can name a
    /// host or carry a URL, and webhooks forward the event as it is.
    ClassifiedCause,
}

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
        self.record_failure(deployment_id, reason, Announced::Reason)
            .await
    }

    /// Record a deployment whose jobs could not be planned as failed with
    /// `reason`, the planner's error, and publish `DeploymentFailed` for it
    /// once, like every other failure: under the same guard as
    /// [`Self::mark_deployment_failed`], so one that already ended is left
    /// alone and announced by nobody.
    ///
    /// For a deployment an API request created and could not plan. `reason`
    /// is stored on the deployment, where the console shows it to whoever
    /// may read the deployment; the event carries only its classified cause.
    ///
    /// Planning writes its job rows one by one, so one that fails partway
    /// leaves the earlier ones `Pending` with nothing to run them: they are
    /// closed here, for a deployment this call failed and for one that had
    /// already ended (cancelled while it was being planned) alike.
    pub async fn mark_planning_failed(
        &self,
        deployment_id: i32,
        reason: String,
    ) -> Result<(), WorkflowExecutionError> {
        let recorded = self
            .record_failure(deployment_id, Some(reason), Announced::ClassifiedCause)
            .await;
        // After the announcement, which nothing else would send. The close
        // checks the deployment's state itself, so it is tried even when the
        // write above failed.
        if let Err(error) = crate::services::job_tracker::close_pending_jobs_of_ended_deployment(
            self.db.as_ref(),
            deployment_id,
            UNPLANNED_JOB_REASON,
        )
        .await
        {
            error!(
                deployment_id,
                %error,
                "Could not close the pending jobs of a deployment that could not be planned"
            );
        }
        recorded
    }

    /// Record the deployment of a workflow that ended with `error_message`
    /// as failed, unless it already ended another way.
    ///
    /// One of `jobs` may have recorded the failure itself. That is asked
    /// first, and no statement is run for it: the row is already `failed`,
    /// and a read or a write failing here (the database gone right after the
    /// job's commit) would return before
    /// [`Self::announce_job_recorded_failure`], the only announcement that
    /// failure gets.
    pub(super) async fn record_workflow_failure(
        &self,
        jobs: &[Arc<dyn WorkflowTask>],
        deployment_id: i32,
        error_message: String,
    ) -> Result<(), WorkflowExecutionError> {
        if jobs.iter().any(|job| job.recorded_deployment_failure()) {
            info!(
                deployment_id,
                "A job of the workflow recorded the deployment as failed itself; not recording it again"
            );
            return Ok(());
        }
        // Re-read the deployment state before writing "failed". A concurrent
        // rollback may have called stop_environment_containers which
        // atomically flips a mid-flight deployment from "running" to
        // "stopped" to signal supersession. Overwriting "stopped" with
        // "failed" here would prevent promote/rollback from reusing this
        // deployment's image later. Skip the write when already in a stable
        // terminal state set by the control plane.
        let current_state = self
            .get_deployment(deployment_id)
            .await
            .map(|d| d.state)
            .unwrap_or_default();
        if matches!(
            current_state.as_str(),
            "cancelled" | "stopped" | "completed" | "failed"
        ) {
            info!(
                deployment_id,
                state = %current_state,
                "Workflow ended with an error after the deployment reached a terminal state; preserving that state"
            );
            return Ok(());
        }
        self.update_deployment_status_with_reason(
            deployment_id,
            temps_entities::types::PipelineStatus::Failed,
            Some(error_message),
        )
        .await
    }

    async fn record_failure(
        &self,
        deployment_id: i32,
        reason: Option<String>,
        announced: Announced,
    ) -> Result<(), WorkflowExecutionError> {
        // The write comes first and is the only statement that has to
        // succeed: nothing read before it can fail and leave the deployment
        // unfailed, or have its own error recorded as the reason in place of
        // this one. It returns the row it wrote, so what the announcement
        // needs is not read again either.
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
        let recorded = update.exec_with_returning(self.db.as_ref()).await?;
        let Some(deployment) = recorded.into_iter().next() else {
            // Nothing was written: the deployment had ended, or it does not
            // exist, which this read reports. Its environment is not read:
            // nothing is announced for it.
            let ended = self.get_deployment(deployment_id).await?;
            info!(
                deployment_id,
                state = %ended.state,
                "Deployment had already ended; it was not recorded as failed and no failure is announced"
            );
            return Ok(());
        };

        // The failure is committed and nothing would announce it again, so
        // the name of its environment is best effort: unreadable, or deleted
        // under its deployment, the event goes out naming none.
        let environment_name = match environments::Entity::find_by_id(deployment.environment_id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(environment)) => environment.name,
            Ok(None) => {
                warn!(
                    deployment_id,
                    environment_id = deployment.environment_id,
                    "Environment of a failed deployment not found; DeploymentFailed published without its name"
                );
                String::new()
            }
            Err(error) => {
                warn!(
                    deployment_id,
                    environment_id = deployment.environment_id,
                    %error,
                    "Could not read the environment of a failed deployment; DeploymentFailed published without its name"
                );
                String::new()
            }
        };
        let event_message = match announced {
            Announced::Reason => reason.clone(),
            Announced::ClassifiedCause => crate::services::failure_classifier::describe_failure(
                reason.as_deref(),
                Some(deployment.project_id),
            )
            .map(|failure| failure.title),
        };
        self.publish_deployment_failure(&deployment, environment_name, reason, event_message)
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
    /// so a read that fails is retried. When it keeps failing, the failure
    /// is announced all the same, with what the workflow knows without the
    /// row: the deployment and the `environment` it ran in, and no cause.
    /// The listeners read the deployment themselves and leave one that is
    /// not failed alone; an event nobody sent is one they cannot make up
    /// for. A deployment read as no longer `failed` is left to whoever
    /// changed it.
    pub(super) async fn announce_job_recorded_failure(
        &self,
        jobs: &[Arc<dyn WorkflowTask>],
        deployment_id: i32,
        environment: &environments::Model,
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
                    environment.name.clone(),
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
                    "Could not load the deployment a job recorded as failed; DeploymentFailed published without its cause"
                );
                let event = Job::DeploymentFailed(temps_core::DeploymentFailedJob {
                    deployment_id,
                    project_id: environment.project_id,
                    environment_id: environment.id,
                    environment_name: environment.name.clone(),
                    error_message: None,
                });
                if let Err(error) = self.queue.send(event).await {
                    error!(deployment_id, %error, "Failed to send DeploymentFailed event");
                }
            }
        }
    }
}
