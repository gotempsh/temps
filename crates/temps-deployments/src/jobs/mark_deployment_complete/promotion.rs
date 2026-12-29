// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Running the promotion transaction again when PostgreSQL aborts it.
//!
//! Promoting updates the environment row, and a trigger on it updates that
//! environment's runtime health state and every health assignment of it. The
//! health writers lock the environment first too, so they queue behind a
//! promotion. The rows of the assignments have no common order, though: a
//! statement that updates a batch of them can still close a lock cycle with the
//! trigger, and PostgreSQL then aborts one of the two transactions.

use super::MarkDeploymentCompleteJob;
use crate::workflow::WorkflowError;
use sea_orm::{sqlx, DbErr, RuntimeErr};
use std::time::Duration;
use temps_core::retry::RetryConfig;
use thiserror::Error;

/// Attempts at one promotion, the first included. PostgreSQL waits for its
/// `deadlock_timeout` (a second by default) before it aborts an attempt, so
/// this also bounds how long a promotion can take.
const PROMOTION_MAX_ATTEMPTS: u32 = 4;
const PROMOTION_RETRY_BASE_DELAY: Duration = Duration::from_millis(50);
const PROMOTION_RETRY_MAX_DELAY: Duration = Duration::from_millis(500);

/// Why one attempt at promoting a deployment failed.
#[derive(Debug, Error)]
pub(super) enum PromotionError {
    /// `step` says what was being done, on which deployment and environment.
    #[error("{step}: {source}")]
    Database {
        step: String,
        #[source]
        source: DbErr,
    },
    #[error("Deployment {deployment_id} disappeared before promotion")]
    DeploymentGone { deployment_id: i32 },
    #[error(
        "Environment {environment_id} was deleted before deployment {deployment_id} promotion"
    )]
    EnvironmentDeleted {
        environment_id: i32,
        deployment_id: i32,
    },
}

impl PromotionError {
    pub(super) fn database(step: String, source: DbErr) -> Self {
        Self::Database { step, source }
    }

    /// Whether PostgreSQL rolled the whole transaction back because it lost a
    /// race: a deadlock (`40P01`) or a serialization failure (`40001`). Nothing
    /// of it was stored. A lost connection does not say that: its commit may
    /// have gone through.
    fn is_aborted_transaction(&self) -> bool {
        let Self::Database {
            source:
                DbErr::Exec(RuntimeErr::SqlxError(sqlx::Error::Database(error)))
                | DbErr::Query(RuntimeErr::SqlxError(sqlx::Error::Database(error))),
            ..
        } = self
        else {
            return false;
        };
        matches!(error.code().as_deref(), Some("40P01" | "40001"))
    }
}

impl From<PromotionError> for WorkflowError {
    fn from(error: PromotionError) -> Self {
        WorkflowError::JobExecutionFailed(error.to_string())
    }
}

impl MarkDeploymentCompleteJob {
    /// Select this deployment for routing if it is still the newest running
    /// generation, and say whether it was. See
    /// [`promote_once`](Self::promote_once) for the transaction; an aborted one
    /// is run again from its first read, so a deployment that was cancelled or
    /// superseded in the meantime is not promoted.
    pub(super) async fn promote_if_latest(
        &self,
        deployment_id: i32,
    ) -> Result<bool, WorkflowError> {
        RetryConfig::new(PROMOTION_MAX_ATTEMPTS)
            .with_base_delay(PROMOTION_RETRY_BASE_DELAY)
            .with_max_delay(PROMOTION_RETRY_MAX_DELAY)
            .retry_if(
                || self.promote_once(deployment_id),
                PromotionError::is_aborted_transaction,
            )
            .await
            .map_err(WorkflowError::from)
    }
}

#[cfg(test)]
mod tests;
