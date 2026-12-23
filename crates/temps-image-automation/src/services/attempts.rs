// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a resolved digest means for an environment, and what became of the
//! deployments a source asked for (ADR-140 D10 to D13).
//!
//! [`ImageSourceService::decide`] runs in one transaction that holds the
//! environment row, the lock every path that creates a deployment takes. What
//! it reads about the environment's deployments is therefore still true when
//! the attempt is stored.
//!
//! How an attempt went is read from the deployments themselves, which carry
//! the source and the attempt in their trigger context. Nothing copies it to
//! the source, so it is never behind and there is nothing to repair after a
//! crash.

use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseBackend, EntityTrait,
    FromQueryResult, IntoActiveModel, QueryFilter, QueryOrder, QuerySelect, Statement,
    TransactionTrait,
};
use temps_entities::deployments::{
    CONTROL_PLANE_RESTART_FAILED_REASON, IN_FLIGHT_STATES, SERVER_RESTART_CANCELLED_REASON,
};
use temps_entities::environment_image_sources::{self as sources, pause_after_rollback};
use temps_entities::{deployments, environments};
use uuid::Uuid;

use super::source_service::{
    DeploymentTarget, ImageSourceService, STATUS_HELD, STATUS_NO_MATCH, STATUS_OK,
};
use crate::error::ImageAutomationError;
use crate::registry::ResolvedImage;

/// How long an attempt may go without a deployment before its job counts as
/// lost and is sent again. Longer than a job normally waits in the queue; an
/// early second send is harmless, since the consumer creates one deployment
/// per attempt.
const RESEND_AFTER_MINUTES: i64 = 10;

/// What a scan that resolved a digest must do.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Decision {
    /// Another scan or a configuration change got there first.
    Superseded,
    /// The environment was rolled back; the source is now paused.
    PausedAfterRollback { deployment_id: i32 },
    /// The digest was already attempted.
    Unchanged,
    /// The environment already runs exactly this reference.
    AlreadyRunning,
    /// There is a new image and it must not be deployed now.
    Held { reason: String },
    /// Queue this deployment.
    Deploy(Box<Attempt>),
}

/// A deployment to queue.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Attempt {
    pub attempt_id: Uuid,
    pub target: DeploymentTarget,
    /// The job of this attempt was already sent once and got lost.
    pub resend: bool,
    /// The source before the attempt was stored, to restore when the job
    /// cannot be queued.
    pub previous: sources::Model,
}

/// A deployment a source asked for.
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct SourceDeployment {
    pub deployment_id: i32,
    pub state: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
    outcome: String,
    attempt_id: Option<String>,
}

/// What became of the deployments a source asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceHistory {
    /// The deployment of the last attempt. `None` while its job is queued,
    /// or when the attempt needed no deployment.
    pub last_attempt: Option<SourceDeployment>,
    /// The newest one that went live.
    pub last_deployed: Option<SourceDeployment>,
    /// The newest one that failed on its own, not because the control plane
    /// restarted.
    pub last_failed: Option<SourceDeployment>,
}

const HISTORY_SQL: &str = r#"
WITH of_source AS (
    SELECT d.id AS deployment_id,
           d.state,
           d.context_vars->>'image_tag' AS tag,
           d.context_vars->>'image_digest' AS digest,
           d.context_vars->>'image_attempt_id' AS attempt_id,
           CASE
               WHEN d.state IN ('completed', 'deployed', 'paused', 'stopped') THEN 'deployed'
               WHEN d.state = 'failed'
                    AND COALESCE(d.cancelled_reason, '') NOT IN ($3, $4) THEN 'failed'
               ELSE 'other'
           END AS outcome
    FROM deployments d
    WHERE d.environment_id = $1
      AND d.context_vars->>'image_source_id' = $2
)
SELECT DISTINCT ON (outcome) deployment_id, state, tag, digest, attempt_id, outcome
FROM of_source
ORDER BY outcome, deployment_id DESC
"#;

impl ImageSourceService {
    /// Decide what `resolved` means for the environment of `source` and store
    /// it. `pinned` is the reference a deployment of it would run.
    ///
    /// `source` is the row the scan claimed: if anything about it changed
    /// since, nothing is stored.
    pub(crate) async fn decide(
        &self,
        source: &sources::Model,
        resolved: &ResolvedImage,
        pinned: &str,
    ) -> Result<Decision, ImageAutomationError> {
        let txn = self
            .db()
            .begin()
            .await
            .map_err(ImageAutomationError::database("begin the scan decision"))?;

        // The same row, locked in the same order, as every path that creates
        // a deployment.
        let environment = environments::Entity::find_by_id(source.environment_id)
            .filter(environments::Column::ProjectId.eq(source.project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(ImageAutomationError::database("lock the environment"))?
            .ok_or(ImageAutomationError::EnvironmentNotFound {
                project_id: source.project_id,
                environment_id: source.environment_id,
            })?;
        let current = sources::Entity::find_by_id(source.id)
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(ImageAutomationError::database("lock the image source"))?;
        let Some(current) = current.filter(|current| {
            current.generation == source.generation
                && current.last_attempted_digest == source.last_attempted_digest
                && current.attempt_id == source.attempt_id
        }) else {
            return Ok(Decision::Superseded);
        };

        let decision = match pause_after_rollback(&txn, environment.id).await.map_err(
            ImageAutomationError::database("check the environment for a rollback"),
        )? {
            Some(pause) => Decision::PausedAfterRollback {
                deployment_id: pause.deployment_id,
            },
            None => {
                self.decide_locked(&txn, &environment, current, resolved, pinned)
                    .await?
            }
        };
        txn.commit()
            .await
            .map_err(ImageAutomationError::database("commit the scan decision"))?;
        Ok(decision)
    }

    async fn decide_locked<C: ConnectionTrait>(
        &self,
        connection: &C,
        environment: &environments::Model,
        source: sources::Model,
        resolved: &ResolvedImage,
        pinned: &str,
    ) -> Result<Decision, ImageAutomationError> {
        if source.last_attempted_digest.as_deref() == Some(resolved.digest.as_str()) {
            return self
                .follow_up_attempt(connection, environment, source, resolved)
                .await;
        }

        if let Some(failed) = Self::failed_deployment(connection, &source, &resolved.digest).await?
        {
            let reason = format!(
                "Deployment {failed} of this image failed. Deploy it again to retry, or push a \
                 new image"
            );
            return Self::hold(connection, source, resolved, reason).await;
        }

        // Checked on every new image, not only when the source was saved: the
        // project may have been moved outside Temps or granted host Docker
        // access since.
        let target = Self::deployment_target(connection, source.project_id, environment).await?;
        if target.current_image.as_deref() == Some(pinned) {
            Self::store_attempt(connection, source, resolved, None).await?;
            return Ok(Decision::AlreadyRunning);
        }
        if let Some(reason) =
            Self::environment_busy(connection, &source, environment, &target).await?
        {
            return Self::hold(connection, source, resolved, reason).await;
        }

        let baseline = Self::newest_deployment(connection, environment.id).await?;
        let attempt_id = Uuid::new_v4();
        let previous = source.clone();
        Self::store_attempt(connection, source, resolved, Some((attempt_id, baseline))).await?;
        Ok(Decision::Deploy(Box::new(Attempt {
            attempt_id,
            target,
            resend: false,
            previous,
        })))
    }

    /// The registry still serves the digest that was attempted: nothing to
    /// do, unless the job of that attempt never became a deployment.
    async fn follow_up_attempt<C: ConnectionTrait>(
        &self,
        connection: &C,
        environment: &environments::Model,
        source: sources::Model,
        resolved: &ResolvedImage,
    ) -> Result<Decision, ImageAutomationError> {
        let unchanged = |source: &sources::Model| {
            let source = source.clone();
            async move {
                Self::record(connection, &source, STATUS_OK, None, Some(resolved)).await?;
                Ok(Decision::Unchanged)
            }
        };
        let Some(attempt_id) = source.attempt_id else {
            return unchanged(&source).await;
        };
        let deployment = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment.id))
            .filter(Expr::cust_with_values(
                "context_vars ->> 'image_attempt_id' = $1",
                [attempt_id.to_string()],
            ))
            .order_by_desc(deployments::Column::Id)
            .one(connection)
            .await
            .map_err(ImageAutomationError::database(
                "load the deployment of the last attempt",
            ))?;
        if deployment
            .as_ref()
            .is_some_and(|deployment| !deployment.interrupted_by_restart())
        {
            return unchanged(&source).await;
        }

        // Whoever deployed since decided what runs; sending the attempt now
        // would replace that. The consumer refuses it for the same reason.
        if let Some(newer) = Self::deployed_since(connection, &source, attempt_id).await? {
            if deployment.is_some() {
                return unchanged(&source).await;
            }
            let reason = format!(
                "Deployment {newer} was requested after this image was found, so it was not \
                 deployed. Deploy it again to replace that one"
            );
            return Self::hold(connection, source, resolved, reason).await;
        }

        let waited_long_enough = source.last_attempted_at.is_none_or(|attempted_at| {
            chrono::Utc::now() - attempted_at >= chrono::Duration::minutes(RESEND_AFTER_MINUTES)
        });
        if !waited_long_enough {
            return unchanged(&source).await;
        }
        // The same as for a new image: the environment may have been paused,
        // or a failover started, after the attempt was lost.
        let target = Self::deployment_target(connection, source.project_id, environment).await?;
        if let Some(reason) =
            Self::environment_busy(connection, &source, environment, &target).await?
        {
            return Self::hold(connection, source, resolved, reason).await;
        }
        let previous = source.clone();
        let baseline = source.attempt_baseline_deployment_id.unwrap_or_default();
        Self::store_attempt(connection, source, resolved, Some((attempt_id, baseline))).await?;
        Ok(Decision::Deploy(Box::new(Attempt {
            attempt_id,
            target,
            resend: true,
            previous,
        })))
    }

    /// Undo a stored attempt whose deployment could not be queued, so the
    /// next scan tries again. Only while the attempt is still the current
    /// one.
    pub(crate) async fn release_attempt(
        &self,
        attempt: &Attempt,
    ) -> Result<(), ImageAutomationError> {
        let previous = &attempt.previous;
        sources::Entity::update_many()
            .col_expr(
                sources::Column::LastAttemptedTag,
                Expr::value(previous.last_attempted_tag.clone()),
            )
            .col_expr(
                sources::Column::LastAttemptedDigest,
                Expr::value(previous.last_attempted_digest.clone()),
            )
            .col_expr(
                sources::Column::LastAttemptedAt,
                Expr::value(previous.last_attempted_at),
            )
            .col_expr(sources::Column::AttemptId, Expr::value(previous.attempt_id))
            .col_expr(
                sources::Column::AttemptBaselineDeploymentId,
                Expr::value(previous.attempt_baseline_deployment_id),
            )
            .filter(sources::Column::Id.eq(previous.id))
            .filter(sources::Column::Generation.eq(previous.generation))
            .filter(sources::Column::AttemptId.eq(attempt.attempt_id))
            .exec(self.db())
            .await
            .map_err(ImageAutomationError::database(
                "release the attempted digest",
            ))?;
        Ok(())
    }

    /// Store a scan that found no tag that qualifies.
    pub(crate) async fn record_no_match(
        &self,
        source: &sources::Model,
    ) -> Result<(), ImageAutomationError> {
        Self::record(self.db(), source, STATUS_NO_MATCH, None, None).await
    }

    /// What became of the deployments this source asked for.
    pub async fn history(
        &self,
        source: &sources::Model,
    ) -> Result<SourceHistory, ImageAutomationError> {
        let rows = SourceDeployment::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            HISTORY_SQL,
            [
                source.environment_id.into(),
                source.id.to_string().into(),
                SERVER_RESTART_CANCELLED_REASON.into(),
                CONTROL_PLANE_RESTART_FAILED_REASON.into(),
            ],
        ))
        .all(self.db())
        .await
        .map_err(ImageAutomationError::database(
            "load the deployments of the image source",
        ))?;

        let attempt_id = source.attempt_id.map(|id| id.to_string());
        let with_outcome = |outcome: &str| rows.iter().find(|row| row.outcome == outcome).cloned();
        Ok(SourceHistory {
            last_attempt: rows
                .iter()
                .filter(|row| row.attempt_id.is_some() && row.attempt_id == attempt_id)
                .max_by_key(|row| row.deployment_id)
                .cloned(),
            last_deployed: with_outcome("deployed"),
            last_failed: with_outcome("failed"),
        })
    }

    // ------------------------------------------------------------------
    // Statements
    // ------------------------------------------------------------------

    /// The environment's newest deployment, or 0.
    pub(super) async fn newest_deployment<C: ConnectionTrait>(
        connection: &C,
        environment_id: i32,
    ) -> Result<i32, ImageAutomationError> {
        Ok(deployments::Entity::find()
            .select_only()
            .column(deployments::Column::Id)
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .order_by_desc(deployments::Column::Id)
            .into_tuple::<i32>()
            .one(connection)
            .await
            .map_err(ImageAutomationError::database(
                "find the environment's newest deployment",
            ))?
            .unwrap_or_default())
    }

    /// A failed deployment of `digest` this source asked for, newer than what
    /// a person last confirmed. The tag can move away and back; the digest
    /// that failed is still the one that failed.
    async fn failed_deployment<C: ConnectionTrait>(
        connection: &C,
        source: &sources::Model,
        digest: &str,
    ) -> Result<Option<i32>, ImageAutomationError> {
        let failed = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(source.environment_id))
            .filter(
                deployments::Column::Id.gt(source.acknowledged_deployment_id.unwrap_or_default()),
            )
            .filter(Expr::cust_with_values(
                "context_vars ->> 'image_source_id' = $1 \
                 AND context_vars ->> 'image_digest' = $2",
                [source.id.to_string(), digest.to_string()],
            ))
            .order_by_desc(deployments::Column::Id)
            .one(connection)
            .await
            .map_err(ImageAutomationError::database(
                "look for a failed deployment of the digest",
            ))?;
        Ok(failed
            .filter(|deployment| {
                deployment.state == "failed" && !deployment.interrupted_by_restart()
            })
            .map(|deployment| deployment.id))
    }

    /// Why no image may be deployed to the environment right now, whether it
    /// is new or being sent again.
    async fn environment_busy<C: ConnectionTrait>(
        connection: &C,
        source: &sources::Model,
        environment: &environments::Model,
        target: &DeploymentTarget,
    ) -> Result<Option<String>, ImageAutomationError> {
        if let Some(paused) = target.paused_deployment_id {
            return Ok(Some(format!(
                "The environment's deployment {paused} is paused. The image is deployed after it \
                 is resumed"
            )));
        }
        let in_flight = Self::foreign_deployment_in_flight(connection, source, environment).await?;
        Ok(in_flight.map(|busy| {
            format!(
                "Deployment {busy} of the environment is still in progress. The image is \
                 deployed after it"
            )
        }))
    }

    /// A deployment somebody else asked for that is still being rolled out.
    /// Creating another one would cancel it. A deployment of an earlier image
    /// of this source is not somebody else's: the newer image replaces it.
    async fn foreign_deployment_in_flight<C: ConnectionTrait>(
        connection: &C,
        source: &sources::Model,
        environment: &environments::Model,
    ) -> Result<Option<i32>, ImageAutomationError> {
        let mut query = deployments::Entity::find()
            .select_only()
            .column(deployments::Column::Id)
            .filter(deployments::Column::EnvironmentId.eq(environment.id))
            .filter(deployments::Column::State.is_in(IN_FLIGHT_STATES))
            .filter(Expr::cust_with_values(
                "context_vars ->> 'image_source_id' IS DISTINCT FROM $1",
                [source.id.to_string()],
            ));
        if let Some(current) = environment.current_deployment_id {
            query = query.filter(deployments::Column::Id.ne(current));
        }
        query
            .order_by_desc(deployments::Column::Id)
            .into_tuple::<i32>()
            .one(connection)
            .await
            .map_err(ImageAutomationError::database(
                "look for a deployment in progress",
            ))
    }

    /// A deployment requested after the attempt was decided that is not its
    /// own. The consumer applies the same rule before it creates one.
    async fn deployed_since<C: ConnectionTrait>(
        connection: &C,
        source: &sources::Model,
        attempt_id: Uuid,
    ) -> Result<Option<i32>, ImageAutomationError> {
        deployments::Entity::find()
            .select_only()
            .column(deployments::Column::Id)
            .filter(deployments::Column::EnvironmentId.eq(source.environment_id))
            .filter(
                deployments::Column::Id
                    .gt(source.attempt_baseline_deployment_id.unwrap_or_default()),
            )
            .filter(Expr::cust_with_values(
                "context_vars ->> 'image_attempt_id' IS DISTINCT FROM $1 \
                 AND context_vars ->> 'trigger' IS DISTINCT FROM 'failover_recovery'",
                [attempt_id.to_string()],
            ))
            .order_by_desc(deployments::Column::Id)
            .into_tuple::<i32>()
            .one(connection)
            .await
            .map_err(ImageAutomationError::database(
                "look for a deployment requested since",
            ))
    }

    async fn hold<C: ConnectionTrait>(
        connection: &C,
        source: sources::Model,
        resolved: &ResolvedImage,
        reason: String,
    ) -> Result<Decision, ImageAutomationError> {
        Self::record(
            connection,
            &source,
            STATUS_HELD,
            Some(reason.clone()),
            Some(resolved),
        )
        .await?;
        Ok(Decision::Held { reason })
    }

    /// Store `resolved` as attempted. `attempt` is its id and the newest
    /// deployment it was decided over, or `None` when no deployment is needed.
    async fn store_attempt<C: ConnectionTrait>(
        connection: &C,
        source: sources::Model,
        resolved: &ResolvedImage,
        attempt: Option<(Uuid, i32)>,
    ) -> Result<(), ImageAutomationError> {
        Self::record(connection, &source, STATUS_OK, None, Some(resolved)).await?;
        let mut model = source.into_active_model();
        model.last_attempted_tag = Set(Some(resolved.tag.clone()));
        model.last_attempted_digest = Set(Some(resolved.digest.clone()));
        model.last_attempted_at = Set(Some(chrono::Utc::now()));
        model.attempt_id = Set(attempt.map(|(id, _)| id));
        model.attempt_baseline_deployment_id = Set(attempt.map(|(_, baseline)| baseline));
        model
            .update(connection)
            .await
            .map_err(ImageAutomationError::database(
                "mark the digest as attempted",
            ))?;
        Ok(())
    }

    /// Store a scan that read the registry: `resolved` is what the policy
    /// selected, or `None` when no tag qualifies.
    async fn record<C: ConnectionTrait>(
        connection: &C,
        source: &sources::Model,
        status: &str,
        message: Option<String>,
        resolved: Option<&ResolvedImage>,
    ) -> Result<(), ImageAutomationError> {
        sources::Entity::update_many()
            .col_expr(
                sources::Column::LastScanAt,
                Expr::value(Some(chrono::Utc::now())),
            )
            .col_expr(
                sources::Column::LastScanStatus,
                Expr::value(Some(status.to_string())),
            )
            .col_expr(sources::Column::LastScanError, Expr::value(message))
            .col_expr(sources::Column::ConsecutiveFailures, Expr::value(0))
            .col_expr(
                sources::Column::FailureNotifiedAt,
                Expr::value(None::<chrono::DateTime<chrono::Utc>>),
            )
            .col_expr(
                sources::Column::LastSeenTag,
                Expr::value(resolved.map(|image| image.tag.clone())),
            )
            .col_expr(
                sources::Column::LastSeenDigest,
                Expr::value(resolved.map(|image| image.digest.clone())),
            )
            .filter(sources::Column::Id.eq(source.id))
            .filter(sources::Column::Generation.eq(source.generation))
            .exec(connection)
            .await
            .map_err(ImageAutomationError::database("store the scan result"))?;
        Ok(())
    }
}
