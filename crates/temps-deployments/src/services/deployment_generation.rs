// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What identifies a deployment request when it is delivered more than once,
//! and what creating a deployment for it can come to.

use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, Condition, DbErr, EntityTrait, QueryFilter, QueryOrder};
use temps_core::Job;
use temps_entities::deployments;

pub(super) enum DeploymentDuplicateKey {
    Manual,
    Commit(String),
    Image(String),
    /// Uploaded-source redeploy, keyed by the retained archive path.
    SourceBundle(String),
    DurableCommand(uuid::Uuid),
    /// Uploaded-source redeploy delivered as a durable queue job. Both keys
    /// apply: a replay of the same job is detected by its id, and a second job
    /// for the same archive (a concurrent drain, or a retried partial drain)
    /// by the in-flight rebuild of that archive. The durable id alone would
    /// let the second job cancel the first rebuild and start another.
    DurableSourceBundle {
        job_id: uuid::Uuid,
        bundle_path: String,
    },
    /// An attempt of an image source (ADR-140). The attempt is one deployment
    /// however often its job is delivered: a queue replay and the source's
    /// own second send carry the same id.
    ImageAutomation {
        source_id: i32,
        attempt_id: uuid::Uuid,
    },
}

impl DeploymentDuplicateKey {
    /// Whether every delivery is checked against earlier deployments. The
    /// other keys are checked only for a failover recovery.
    pub(super) fn applies_to_every_delivery(&self) -> bool {
        match self {
            Self::Commit(_)
            | Self::SourceBundle(_)
            | Self::DurableCommand(_)
            | Self::DurableSourceBundle { .. }
            | Self::ImageAutomation { .. } => true,
            Self::Manual | Self::Image(_) => false,
        }
    }

    /// Whether the key names one queued command, so that a delivery after an
    /// attempt a restart interrupted replays the command.
    pub(super) fn is_replayed(&self) -> bool {
        match self {
            Self::DurableCommand(_)
            | Self::DurableSourceBundle { .. }
            | Self::ImageAutomation { .. } => true,
            Self::Manual | Self::Commit(_) | Self::Image(_) | Self::SourceBundle(_) => false,
        }
    }
}

/// The key an image job is deduplicated by.
pub(super) fn image_deployment_duplicate_key(
    job: &temps_core::DeployImageRequestedJob,
    durable_job_id: Option<uuid::Uuid>,
) -> DeploymentDuplicateKey {
    if job.recovery_of_deployment_id.is_none() {
        if let Some((source_id, attempt_id)) = job
            .image_automation
            .as_ref()
            .and_then(|trigger| trigger.attempt_id.map(|id| (trigger.source_id, id)))
        {
            return DeploymentDuplicateKey::ImageAutomation {
                source_id,
                attempt_id,
            };
        }
    }
    durable_job_id.map_or_else(
        || DeploymentDuplicateKey::Image(job.image_ref.clone()),
        DeploymentDuplicateKey::DurableCommand,
    )
}

pub(super) enum DeploymentCreationOutcome {
    Created {
        deployment: Box<deployments::Model>,
        cancellation_events: Vec<Job>,
    },
    Duplicate {
        deployment_id: i32,
        state: String,
    },
    StaleRecovery {
        source_deployment_id: i32,
        current_deployment_id: Option<i32>,
        newer_deployment_id: Option<i32>,
    },
    /// The image source this deployment was queued for, or its environment,
    /// moved on while the job was waiting.
    StaleAutomation {
        reason: String,
    },
}

/// The newest deployment created after `interrupted` that settles what the
/// environment runs, so that the interrupted command must not be replayed
/// over it.
///
/// Active work, successful generations, and an operator-paused healthy
/// generation all supersede an older command. Failed, cancelled and stopped
/// attempts do not prove that the newer requested state was applied.
///
/// For an image source's attempt a failover recovery does not count either:
/// it replaced a lost copy of what ran before, and nobody asked for it
/// instead of the update. Counting it would leave the source sending the
/// attempt again and again for nothing.
pub(super) async fn newer_generation(
    transaction: &sea_orm::DatabaseTransaction,
    interrupted: &deployments::Model,
    key: &DeploymentDuplicateKey,
) -> Result<Option<deployments::Model>, DbErr> {
    let mut query = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(interrupted.project_id))
        .filter(deployments::Column::EnvironmentId.eq(interrupted.environment_id))
        .filter(deployments::Column::State.is_in([
            "pending",
            "running",
            "deploying",
            "built",
            "ready",
            "completed",
            "deployed",
            "paused",
        ]))
        .filter(
            Condition::any()
                .add(deployments::Column::CreatedAt.gt(interrupted.created_at))
                .add(
                    Condition::all()
                        .add(deployments::Column::CreatedAt.eq(interrupted.created_at))
                        .add(deployments::Column::Id.gt(interrupted.id)),
                ),
        );
    if matches!(key, DeploymentDuplicateKey::ImageAutomation { .. }) {
        query = query.filter(Expr::cust(
            "context_vars ->> 'trigger' IS DISTINCT FROM 'failover_recovery'",
        ));
    }
    query
        .order_by_desc(deployments::Column::CreatedAt)
        .order_by_desc(deployments::Column::Id)
        .one(transaction)
        .await
}
