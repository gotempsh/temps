// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Rejecting a deployment whose routes were never confirmed: the previous
//! route is restored, the deployment is marked failed, and the job remembers
//! that it did so for whoever has to announce the failure.

use super::*;
use std::sync::atomic::Ordering;

impl MarkDeploymentCompleteJob {
    /// Restore the last known-good route and persist a contextual failure in a
    /// single transaction. The compare-and-swap predicate prevents a stale
    /// failing job from overwriting a newer deployment selected by another
    /// control-plane process while this job was probing readiness.
    pub(crate) async fn reject_unusable_deployment(
        &self,
        environment_id: i32,
        last_successful_deployment_id: Option<i32>,
        reason: &str,
        restore_sleeping: bool,
    ) -> Result<(), WorkflowError> {
        let transaction = self.db.begin().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to begin readiness rollback transaction for deployment {} in environment {}: {}",
                self.deployment_id, environment_id, error
            ))
        })?;
        let _environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::DeletedAt.is_null())
            .lock(sea_orm::sea_query::LockType::Update)
            .one(&transaction)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to lock environment {environment_id} during readiness rollback for deployment {}: {error}",
                    self.deployment_id
                ))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Environment {environment_id} disappeared during readiness rollback for deployment {}",
                    self.deployment_id
                ))
            })?;
        let deployment = deployments::Entity::find_by_id(self.deployment_id)
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .lock(sea_orm::sea_query::LockType::Update)
            .one(&transaction)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to lock deployment {} during readiness rollback in environment {environment_id}: {error}",
                    self.deployment_id
                ))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Deployment {} disappeared during readiness rollback in environment {environment_id}",
                    self.deployment_id
                ))
            })?;
        let now = chrono::Utc::now();
        // Cancellation and supersession can win while readiness is waiting.
        // Preserve the terminal state and its original reason observed under
        // the row lock; only a still-running candidate belongs to this gate.
        let marks_failed = deployment.state == "running";
        if marks_failed {
            let failed_deployment = deployments::ActiveModel {
                id: sea_orm::ActiveValue::Unchanged(deployment.id),
                state: Set("failed".to_string()),
                finished_at: Set(Some(now)),
                updated_at: Set(now),
                cancelled_reason: Set(Some(reason.to_string())),
                ..Default::default()
            };
            failed_deployment
                .update(&transaction)
                .await
                .map_err(|error| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Failed to mark deployment {} unusable in environment {}: {}",
                        self.deployment_id, environment_id, error
                    ))
                })?;
        }

        let mut route_rollback = environments::Entity::update_many()
            .col_expr(
                environments::Column::CurrentDeploymentId,
                sea_orm::sea_query::Expr::value(last_successful_deployment_id),
            )
            .col_expr(
                environments::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(now),
            )
            .filter(environments::Column::Id.eq(environment_id))
            .filter(environments::Column::CurrentDeploymentId.eq(Some(self.deployment_id)));
        if restore_sleeping {
            route_rollback = route_rollback.col_expr(
                environments::Column::Sleeping,
                sea_orm::sea_query::Expr::value(true),
            );
        }
        let route_update = route_rollback.exec(&transaction).await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to restore the last usable route for deployment {} in environment {}: {}",
                self.deployment_id, environment_id, error
            ))
        })?;

        transaction.commit().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to commit readiness rollback for deployment {} in environment {}: {}",
                self.deployment_id, environment_id, error
            ))
        })?;
        if marks_failed {
            self.marked_failed.store(true, Ordering::SeqCst);
        }

        if route_update.rows_affected == 0 {
            warn!(
                environment_id,
                deployment_id = self.deployment_id,
                "Readiness rollback did not change the route because this deployment had already been superseded"
            );
        }

        Ok(())
    }

    /// Whether this job itself marked its deployment failed, rejecting it
    /// after a route confirmation or propagation that did not complete. The
    /// job publishes nothing about it: the build pipeline asks through
    /// `WorkflowTask::recorded_deployment_failure` and announces the failure
    /// of the workflow it ran, and a promotion or rollback, which runs the
    /// job on its own, asks here whether the failure is its to announce.
    /// `false` when the deployment had already ended another way
    /// (cancelled, superseded) and kept that state.
    pub(crate) fn marked_deployment_failed(&self) -> bool {
        self.marked_failed.load(Ordering::SeqCst)
    }
}
