// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What identifies a deployment request when it is delivered more than once,
//! and what creating a deployment for it can come to.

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
