// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Recording a deployment as failed without replacing the state it ended in.
//!
//! A failure is decided from a row read earlier. Written unconditionally,
//! it replaces a state the deployment reached in between (the operator
//! cancelled it) and announces a failure that never happened.
//! [`WorkflowExecutionService::record_deployment_failure`] checks the state
//! in the `UPDATE` that changes it and announces only when that write won.

use super::*;

/// States a deployment does not leave: a failure that arrives afterwards
/// must not replace them.
const ENDED_DEPLOYMENT_STATES: [&str; 5] =
    ["cancelled", "stopped", "completed", "deployed", "failed"];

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
}
