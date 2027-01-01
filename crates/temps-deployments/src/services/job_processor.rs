// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::services::continued_deployment::continued_image;
use crate::services::image_trigger_context::{
    git_deployment_trigger_context, source_bundle_trigger_context,
};
use crate::services::workflow_execution_service::WorkflowExecutionService;
use crate::services::workflow_planner::WorkflowPlanner;
use sea_orm::{
    sea_query::{Expr, LockType},
    ActiveEnum, ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseBackend,
    DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set, Statement,
    TransactionTrait,
};
use serde_json;
use std::collections::HashMap;
use std::sync::Arc;
use temps_config::deployment_config::DeploymentConfigExt;
use temps_core::{Job, JobQueue, JobReceiver};
use temps_database::DbConnection;
use temps_entities::{
    deployments, environments,
    prelude::{DeploymentConfigSnapshot, DeploymentMetadata, GitPushEvent},
    types::{JobStatus, PipelineStatus},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, error, info, trace, warn};

mod admission;
mod git_refusal;
pub(crate) use git_refusal::not_refused_sql;
use git_refusal::{record_refused_git_deployment, GitRefusal};
#[cfg(test)]
pub(crate) use git_refusal::{REFUSED_DEPLOYMENT_CONTEXT_KEY, REFUSED_INSTANCE_ADMIN_REQUIRED};

mod push_targets;
pub(crate) mod supersede;
use push_targets::resolve_target_environments;

pub use super::job_processor_error::JobProcessorError;

/// Commit information fetched from Git provider
#[derive(Debug, Clone)]
struct CommitInfo {
    message: String,
    author: String,
    commit_json: serde_json::Value,
}

/// The uploaded-source lineage a redeploy copies from a deployment's
/// `metadata`, and the archive path it is keyed by. Only the bundle fields are
/// carried over, so nothing the earlier build produced (image, static bundle,
/// runtime) leaks into the new generation: it is rebuilt from the same source
/// the user uploaded. `None` when the deployment was not built from an uploaded bundle.
pub(crate) fn source_bundle_lineage(
    metadata: Option<&DeploymentMetadata>,
) -> Option<(DeploymentMetadata, String)> {
    let metadata = metadata?;
    let bundle_path = metadata
        .source_bundle_path
        .clone()
        .filter(|path| !path.trim().is_empty())?;
    Some((
        DeploymentMetadata {
            source_bundle_id: metadata.source_bundle_id,
            source_bundle_path: Some(bundle_path.clone()),
            source_bundle_content_type: metadata.source_bundle_content_type.clone(),
            deployment_source_type: Some(temps_entities::source_type::SourceType::UploadedSource),
            ..Default::default()
        },
        bundle_path,
    ))
}

pub(super) enum DeploymentDuplicateKey {
    Manual,
    Commit(String),
    Image(String),
    /// A deployment an image-source scan asked for (ADR-140), keyed by the
    /// attempt it belongs to: created at most once per attempt, and only
    /// while that is still the source's latest (`image_attempt`).
    ImageAttempt(temps_core::ImageAutomationTrigger),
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
}

/// States in which a deployment is still being built or rolled out.
const IN_FLIGHT_DEPLOYMENT_STATES: [&str; 5] =
    ["pending", "running", "deploying", "built", "ready"];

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
    /// It was only to repeat the version that served when it was asked for.
    Yielded {
        repeated_deployment_id: i32,
        current_deployment_id: Option<i32>,
        newer_deployment_id: Option<i32>,
    },
}

/// What a new deployment stands in for, when it is not just the next one.
#[derive(Debug, Default, Clone, Copy)]
struct Replaces {
    /// The deployment it recovers after its node was lost.
    recovery_of: Option<i32>,
    /// The deployment it repeats and that has to be the current and latest
    /// one still (`yields_to_newer` of its job).
    only_while_current: Option<i32>,
}

pub(crate) const SERVER_RESTART_CANCELLED_REASON: &str = "Server restarted";
const CONTROL_PLANE_RESTART_JOB_REASON: &str = "Control plane restarted while this job was running";
pub(crate) const CONTROL_PLANE_RESTART_FAILED_REASON: &str =
    "Control plane restarted during deployment";

pub(super) fn is_restart_interrupted_durable_deployment(deployment: &deployments::Model) -> bool {
    matches!(deployment.state.as_str(), "cancelled" | "failed")
        && matches!(
            deployment.cancelled_reason.as_deref(),
            Some(SERVER_RESTART_CANCELLED_REASON | CONTROL_PLANE_RESTART_FAILED_REASON)
        )
}

/// Shared slot for the optional [`temps_core::DeploymentGate`] — see the
/// `deployment_gate` field doc on [`JobProcessorService`] for why this is
/// a lock instead of a plain `Option`.
pub type DeploymentGateSlot = Arc<tokio::sync::RwLock<Option<Arc<dyn temps_core::DeploymentGate>>>>;

pub struct JobProcessorService {
    db: Arc<DbConnection>,
    job_receiver: Box<dyn JobReceiver>,
    queue: Arc<dyn JobQueue>,
    workflow_planner: Arc<WorkflowPlanner>,
    workflow_executor: Arc<WorkflowExecutionService>,
    git_provider_manager: Arc<temps_git::GitProviderManager>,
    /// Optional gate checked before a deployment transitions to `Running`
    /// (e.g. a plugin implementing manual approvals). Defaults to
    /// `None` — a no-op — so deploys never depend on it. See
    /// [`temps_core::DeploymentGate`].
    ///
    /// Held behind a shared lock rather than a plain `Option` because it
    /// must be settable *after* this service is constructed (and even
    /// after `run()` has been spawned): `DeploymentsPlugin::register_services`
    /// runs, and starts this processor, before later-registered plugins get
    /// a chance to register a gate. `DeploymentsPlugin::initialize_plugin_services`
    /// — which runs only after every plugin has registered — writes into
    /// the same slot via a clone taken before `run()` was spawned. `run()`'s
    /// dispatch loop re-reads it per job, so a gate registered after
    /// startup still protects every job dispatched from that point on.
    deployment_gate: DeploymentGateSlot,
    /// Failover recovery can fan out across many environments after a node
    /// outage. Keep those workflows strictly serial without throttling normal
    /// webhook, manual, or drain-triggered deployments.
    failover_recovery_semaphore: Arc<Semaphore>,
}

impl JobProcessorService {
    async fn settle_delivery(
        queue: &Arc<dyn JobQueue>,
        receipt: Option<temps_core::JobReceipt>,
        result: Result<(), JobProcessorError>,
        job_type: &'static str,
    ) {
        let Some(receipt) = receipt else {
            if let Err(error) = result {
                error!(job_type, error = %error, "Ephemeral deployment job failed");
            }
            return;
        };
        let settlement = match result {
            Ok(()) => queue.acknowledge(receipt).await,
            Err(error) => {
                error!(job_type, error = %error, "Durable deployment job failed; recording retry or terminal failure");
                queue.fail(receipt, error.to_string()).await
            }
        };
        if let Err(error) = settlement {
            error!(job_type, error = %error, "Failed to settle durable deployment job");
        }
    }

    /// Acquire the dedicated failover slot when this job is an automatic node
    /// recovery. Ordinary jobs return immediately without touching the
    /// semaphore, so webhook, manual, and drain-triggered deploys retain their
    /// existing concurrency.
    async fn acquire_failover_recovery_permit(
        semaphore: Arc<Semaphore>,
        recovery_of_deployment_id: Option<i32>,
        project_id: i32,
        environment_id: Option<i32>,
        recovery_kind: &'static str,
    ) -> Result<Option<OwnedSemaphorePermit>, JobProcessorError> {
        if recovery_of_deployment_id.is_none() {
            return Ok(None);
        }

        info!(
            project_id,
            environment_id = ?environment_id,
            recovery_of_deployment_id = ?recovery_of_deployment_id,
            recovery_kind,
            "Failover recovery queued; waiting for the dedicated deployment slot"
        );

        let permit = semaphore.acquire_owned().await.map_err(|error| {
            JobProcessorError::FailoverRecoverySemaphoreClosed {
                project_id,
                environment_id,
                recovery_kind,
                reason: error.to_string(),
            }
        })?;

        info!(
            project_id,
            environment_id = ?environment_id,
            recovery_of_deployment_id = ?recovery_of_deployment_id,
            recovery_kind,
            "Failover recovery acquired the dedicated deployment slot"
        );

        Ok(Some(permit))
    }

    /// Whether a recovery of `source_deployment_id` is stale, read in
    /// `transaction` with `environment`'s row locked: `Some` (with the newer
    /// in-flight generation, if that is why) when the environment no longer
    /// serves the source, the source is gone or paused, or a newer
    /// generation is already on its way; `None` when the recovery may create
    /// its generation. A paused source is resumed by its operator, never
    /// recovered.
    async fn stale_recovery(
        transaction: &sea_orm::DatabaseTransaction,
        project_id: i32,
        environment_id: i32,
        environment: &environments::Model,
        source_deployment_id: i32,
    ) -> Result<Option<Option<i32>>, (&'static str, sea_orm::DbErr)> {
        if environment.current_deployment_id != Some(source_deployment_id) {
            return Ok(Some(None));
        }
        let Some(source) = deployments::Entity::find_by_id(source_deployment_id)
            .filter(deployments::Column::ProjectId.eq(project_id))
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .one(transaction)
            .await
            .map_err(|error| ("load recovery source for", error))?
        else {
            return Ok(Some(Some(source_deployment_id)));
        };
        let newer_deployment_id = deployments::Entity::find()
            .filter(deployments::Column::ProjectId.eq(project_id))
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .filter(deployments::Column::State.is_in(vec![
                "pending",
                "running",
                "deploying",
                "built",
                "ready",
            ]))
            .filter(
                Condition::any()
                    .add(deployments::Column::CreatedAt.gt(source.created_at))
                    .add(
                        Condition::all()
                            .add(deployments::Column::CreatedAt.eq(source.created_at))
                            .add(deployments::Column::Id.gt(source.id)),
                    ),
            )
            .order_by_desc(deployments::Column::CreatedAt)
            .order_by_desc(deployments::Column::Id)
            .one(transaction)
            .await
            .map_err(|error| ("check newer in-flight generations before recovering", error))?
            .map(|deployment| deployment.id);
        Ok((newer_deployment_id.is_some() || source.state == "paused")
            .then_some(newer_deployment_id))
    }

    /// Why a deployment that replaces another must not be created, read in
    /// `transaction` with `environment`'s row locked: a recovery whose source
    /// is stale, or a repeated deployment that something newer overtook.
    async fn overtaken(
        transaction: &sea_orm::DatabaseTransaction,
        project_id: i32,
        environment: &environments::Model,
        replaces: &Replaces,
    ) -> Result<Option<DeploymentCreationOutcome>, (&'static str, sea_orm::DbErr)> {
        let current_deployment_id = environment.current_deployment_id;
        if let Some(source_deployment_id) = replaces.recovery_of {
            if let Some(newer_deployment_id) = Self::stale_recovery(
                transaction,
                project_id,
                environment.id,
                environment,
                source_deployment_id,
            )
            .await?
            {
                return Ok(Some(DeploymentCreationOutcome::StaleRecovery {
                    source_deployment_id,
                    current_deployment_id,
                    newer_deployment_id,
                }));
            }
        }
        if let Some(repeated_deployment_id) = replaces.only_while_current {
            let newer_deployment_id =
                supersede::newer_under_way(transaction, environment.id, repeated_deployment_id)
                    .await
                    .map_err(|error| ("check for a newer deployment before repeating", error))?;
            if newer_deployment_id.is_some()
                || current_deployment_id != Some(repeated_deployment_id)
            {
                return Ok(Some(DeploymentCreationOutcome::Yielded {
                    repeated_deployment_id,
                    current_deployment_id,
                    newer_deployment_id,
                }));
            }
        }
        Ok(None)
    }

    /// Serialize deployment generation changes on the environment row. Every
    /// caller, including ordinary webhooks and manual deploys, takes the same
    /// lock so the order in which jobs supersede each other is deterministic.
    #[cfg(test)]
    pub(super) async fn create_deployment_with_generation_fence(
        db: &DbConnection,
        project_id: i32,
        environment_id: i32,
        recovery_of_deployment_id: Option<i32>,
        duplicate_key: DeploymentDuplicateKey,
        new_deployment: deployments::ActiveModel,
    ) -> Result<DeploymentCreationOutcome, JobProcessorError> {
        Self::create_cleared_deployment(
            db,
            project_id,
            environment_id,
            Replaces {
                recovery_of: recovery_of_deployment_id,
                only_while_current: None,
            },
            duplicate_key,
            new_deployment,
            &temps_core::QueuedClearance::Settled,
        )
        .await
    }

    /// The environment's lifecycle lock, held while the deployment is created
    /// when it must not start over one that is being paused.
    ///
    /// A recovery replaces the deployment it recovers: it must not start over
    /// one a pause stopped after the recovery was queued, and neither must an
    /// image that a scan found by itself. Pause and resume hold the lock while
    /// they change the deployment's state, so the state read under it is still
    /// true when the new generation is created.
    async fn wait_for_a_pause(
        environment_id: i32,
        recovery_of_deployment_id: Option<i32>,
        duplicate_key: &DeploymentDuplicateKey,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        if recovery_of_deployment_id.is_none()
            && !matches!(duplicate_key, DeploymentDuplicateKey::ImageAttempt(_))
        {
            return None;
        }
        let lock =
            crate::jobs::mark_deployment_complete::environment_lifecycle_lock(environment_id);
        Some(lock.lock_owned().await)
    }

    /// [`Self::create_deployment_with_generation_fence`] for a deployment
    /// asked for by hand, with what its approval gate answered. One nobody
    /// was asked about is refused, before it cancels what is under way, when
    /// its environment is protected and approvals are on by now: a save of
    /// the environment's settings takes the same lock (ADR-136).
    async fn create_cleared_deployment(
        db: &DbConnection,
        project_id: i32,
        environment_id: i32,
        replaces: Replaces,
        duplicate_key: DeploymentDuplicateKey,
        mut new_deployment: deployments::ActiveModel,
        clearance: &temps_core::QueuedClearance,
    ) -> Result<DeploymentCreationOutcome, JobProcessorError> {
        let creation_error = |operation: &'static str, error: sea_orm::DbErr| {
            JobProcessorError::DeploymentCreationFailed {
                project_id,
                environment_id,
                operation,
                reason: error.to_string(),
            }
        };

        let recovery_of_deployment_id = replaces.recovery_of;

        // Taken before the transaction, so nothing waits for it while holding
        // a row lock.
        let _lifecycle =
            Self::wait_for_a_pause(environment_id, recovery_of_deployment_id, &duplicate_key).await;

        let transaction = db
            .begin()
            .await
            .map_err(|error| creation_error("begin transaction for", error))?;

        let environment = super::services::lock_environment_for_deployment_generation(
            &transaction,
            project_id,
            environment_id,
        )
        .await
        .map_err(|error| creation_error("lock environment before creating", error))?;

        // Under the same lock as every other deployment that could overtake
        // it, and before it cancels any of them.
        if let Some(outcome) = Self::overtaken(&transaction, project_id, &environment, &replaces)
            .await
            .map_err(|(operation, error)| creation_error(operation, error))?
        {
            transaction
                .commit()
                .await
                .map_err(|error| creation_error("finish overtaken validation for", error))?;
            return Ok(outcome);
        }

        let transaction =
            super::image_attempt::refuse(transaction, &environment, &duplicate_key).await?;

        let should_check_duplicate = recovery_of_deployment_id.is_some()
            || matches!(
                &duplicate_key,
                DeploymentDuplicateKey::Commit(_)
                    | DeploymentDuplicateKey::SourceBundle(_)
                    | DeploymentDuplicateKey::DurableCommand(_)
                    | DeploymentDuplicateKey::DurableSourceBundle { .. }
            );
        if let DeploymentDuplicateKey::DurableSourceBundle { bundle_path, .. } = &duplicate_key {
            // Checked before the durable-id replay logic below, which may
            // deliberately create a fresh generation: that must never happen
            // while another rebuild of the same archive is still in flight.
            let in_flight_query = deployments::Entity::find()
                .filter(deployments::Column::ProjectId.eq(project_id))
                .filter(deployments::Column::EnvironmentId.eq(environment_id))
                .filter(deployments::Column::State.is_in(IN_FLIGHT_DEPLOYMENT_STATES))
                .filter(Expr::cust_with_values(
                    "metadata ->> 'sourceBundlePath' = $1",
                    [bundle_path.clone()],
                ));
            let in_flight_query = if let Some(source_deployment_id) = recovery_of_deployment_id {
                in_flight_query.filter(deployments::Column::Id.ne(source_deployment_id))
            } else {
                in_flight_query
            };
            if let Some(existing) = in_flight_query
                .order_by_desc(deployments::Column::CreatedAt)
                .order_by_desc(deployments::Column::Id)
                .one(&transaction)
                .await
                .map_err(|error| {
                    creation_error(
                        "check in-flight rebuilds of the same source before creating",
                        error,
                    )
                })?
            {
                let outcome = DeploymentCreationOutcome::Duplicate {
                    deployment_id: existing.id,
                    state: existing.state,
                };
                transaction.commit().await.map_err(|error| {
                    creation_error("finish duplicate source validation for", error)
                })?;
                return Ok(outcome);
            }
        }
        if should_check_duplicate {
            let duplicate_query = deployments::Entity::find()
                .filter(deployments::Column::ProjectId.eq(project_id))
                .filter(deployments::Column::EnvironmentId.eq(environment_id));
            let duplicate_query = if let Some(source_deployment_id) = recovery_of_deployment_id {
                duplicate_query.filter(deployments::Column::Id.ne(source_deployment_id))
            } else {
                duplicate_query
            };
            let duplicate_query = match &duplicate_key {
                DeploymentDuplicateKey::Manual => {
                    unreachable!("manual requests bypass deduplication")
                }
                DeploymentDuplicateKey::Commit(commit) => duplicate_query
                    .filter(deployments::Column::State.is_in(vec![
                        "pending",
                        "running",
                        "deploying",
                        "built",
                        "ready",
                    ]))
                    .filter(deployments::Column::CommitSha.eq(commit.clone())),
                DeploymentDuplicateKey::Image(image) => duplicate_query
                    .filter(deployments::Column::State.is_in(vec![
                        "pending",
                        "running",
                        "deploying",
                        "built",
                        "ready",
                    ]))
                    .filter(deployments::Column::ImageName.eq(image.clone())),
                // Only reached for a recovery, which never carries this key;
                // an attempt's own duplicate was refused above.
                DeploymentDuplicateKey::ImageAttempt(trigger) => duplicate_query
                    .filter(deployments::Column::State.is_in(IN_FLIGHT_DEPLOYMENT_STATES))
                    .filter(Expr::cust_with_values(
                        "context_vars ->> 'image_source_id' = $1 AND context_vars ->> 'image_attempt' = $2",
                        [trigger.source_id.to_string(), trigger.attempt.to_string()],
                    )),
                DeploymentDuplicateKey::SourceBundle(bundle_path) => duplicate_query
                    .filter(deployments::Column::State.is_in(vec![
                        "pending",
                        "running",
                        "deploying",
                        "built",
                        "ready",
                    ]))
                    .filter(Expr::cust_with_values(
                        "metadata ->> 'sourceBundlePath' = $1",
                        [bundle_path.clone()],
                    )),
                DeploymentDuplicateKey::DurableCommand(job_id)
                | DeploymentDuplicateKey::DurableSourceBundle { job_id, .. } => duplicate_query
                    .filter(Expr::cust_with_values(
                        "context_vars ->> 'durable_job_id' = $1",
                        [job_id.to_string()],
                    )),
            };
            if let Some(existing) = duplicate_query
                .order_by_desc(deployments::Column::CreatedAt)
                .order_by_desc(deployments::Column::Id)
                .one(&transaction)
                .await
                .map_err(|error| {
                    creation_error("check duplicate generations before creating", error)
                })?
            {
                // Reconciliation makes interrupted work terminal before queue
                // replay. That row records an incomplete attempt, so retain it
                // as history and create a fresh generation with fresh jobs. If
                // a retry is already active or completed, it sorts first and
                // remains an ordinary duplicate, preventing two workflows.
                if matches!(
                    duplicate_key,
                    DeploymentDuplicateKey::DurableCommand(_)
                        | DeploymentDuplicateKey::DurableSourceBundle { .. }
                ) && is_restart_interrupted_durable_deployment(&existing)
                {
                    let newer_generation = deployments::Entity::find()
                        .filter(deployments::Column::ProjectId.eq(project_id))
                        .filter(deployments::Column::EnvironmentId.eq(environment_id))
                        // Active work, successful generations, and an
                        // operator-paused healthy generation all supersede an
                        // older command. Failed/cancelled/stopped attempts do
                        // not prove that the newer requested state was applied.
                        .filter(deployments::Column::State.is_in(vec![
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
                                .add(deployments::Column::CreatedAt.gt(existing.created_at))
                                .add(
                                    Condition::all()
                                        .add(deployments::Column::CreatedAt.eq(existing.created_at))
                                        .add(deployments::Column::Id.gt(existing.id)),
                                ),
                        )
                        .order_by_desc(deployments::Column::CreatedAt)
                        .order_by_desc(deployments::Column::Id)
                        .one(&transaction)
                        .await
                        .map_err(|error| {
                            creation_error(
                                "check newer generations before replaying interrupted command",
                                error,
                            )
                        })?;
                    if let Some(newer) = newer_generation {
                        let outcome = DeploymentCreationOutcome::Duplicate {
                            deployment_id: newer.id,
                            state: newer.state,
                        };
                        transaction.commit().await.map_err(|error| {
                            creation_error("finish stale replay validation for", error)
                        })?;
                        return Ok(outcome);
                    }
                    info!(
                        project_id,
                        environment_id,
                        interrupted_deployment_id = existing.id,
                        interrupted_state = %existing.state,
                        "Replaying durable deployment command after an interrupted attempt"
                    );
                } else {
                    let outcome = DeploymentCreationOutcome::Duplicate {
                        deployment_id: existing.id,
                        state: existing.state,
                    };
                    transaction.commit().await.map_err(|error| {
                        creation_error("finish duplicate validation for", error)
                    })?;
                    return Ok(outcome);
                }
            }
        }

        if *clearance == temps_core::QueuedClearance::NotAsked {
            super::services::refuse_unasked(&transaction, &environment)
                .await
                .map_err(|error| match error {
                    super::services::DeploymentInsertError::Database { source, .. } => {
                        creation_error("read the approval settings before creating", source)
                    }
                    refused @ super::services::DeploymentInsertError::NeedsSecondPerson {
                        ..
                    } => JobProcessorError::NeedsSecondPerson(refused),
                })?;
        }

        let cancellation_events = cancel_in_flight_deployments(
            &transaction,
            project_id,
            environment_id,
            environment.current_deployment_id,
        )
        .await?;
        let generation_time = chrono::Utc::now();
        new_deployment.created_at = Set(generation_time);
        new_deployment.updated_at = Set(generation_time);
        let deployment = new_deployment
            .insert(&transaction)
            .await
            .map_err(|error| creation_error("insert", error))?;
        transaction
            .commit()
            .await
            .map_err(|error| creation_error("commit", error))?;

        Ok(DeploymentCreationOutcome::Created {
            deployment: Box::new(deployment),
            cancellation_events,
        })
    }

    async fn send_post_commit_events(queue: &Arc<dyn JobQueue>, events: Vec<Job>) {
        for event in events {
            if let Err(error) = queue.send(event).await {
                warn!(error = %error, "Failed to publish post-commit deployment event");
            }
        }
    }

    fn recovery_source(deployment: &deployments::Model) -> Option<i32> {
        deployment
            .context_vars
            .as_ref()
            .and_then(|context| context.get("recovery_of_deployment_id"))
            .and_then(serde_json::Value::as_i64)
            .and_then(|id| i32::try_from(id).ok())
    }

    /// Revalidate a gate-blocked recovery under the same environment lock used
    /// by deployment creation. A manual/webhook generation committed while the
    /// gate was blocked makes this recovery stale and cancels it before it can
    /// enter the workflow.
    async fn validate_gate_rechecked_recovery(
        db: &DbConnection,
        deployment: &deployments::Model,
        source_deployment_id: i32,
    ) -> Result<bool, JobProcessorError> {
        let project_id = deployment.project_id;
        let environment_id = deployment.environment_id;
        let creation_error = |operation: &'static str, error: sea_orm::DbErr| {
            JobProcessorError::DeploymentCreationFailed {
                project_id,
                environment_id,
                operation,
                reason: error.to_string(),
            }
        };
        let transaction = db
            .begin()
            .await
            .map_err(|error| creation_error("begin gate recheck transaction for", error))?;
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .lock(LockType::Update)
            .one(&transaction)
            .await
            .map_err(|error| creation_error("lock environment during gate recheck for", error))?;

        let newer_deployment_id = deployments::Entity::find()
            .filter(deployments::Column::ProjectId.eq(project_id))
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .filter(deployments::Column::Id.ne(deployment.id))
            .filter(deployments::Column::State.is_in(vec![
                "pending",
                "running",
                "deploying",
                "built",
                "ready",
            ]))
            .filter(
                Condition::any()
                    .add(deployments::Column::CreatedAt.gt(deployment.created_at))
                    .add(
                        Condition::all()
                            .add(deployments::Column::CreatedAt.eq(deployment.created_at))
                            .add(deployments::Column::Id.gt(deployment.id)),
                    ),
            )
            .order_by_desc(deployments::Column::CreatedAt)
            .order_by_desc(deployments::Column::Id)
            .one(&transaction)
            .await
            .map_err(|error| {
                creation_error("check newer generations during gate recheck for", error)
            })?
            .map(|newer| newer.id);
        let current_deployment_id = environment.and_then(|env| env.current_deployment_id);
        let valid =
            current_deployment_id == Some(source_deployment_id) && newer_deployment_id.is_none();

        if !valid {
            deployments::Entity::update_many()
                .col_expr(deployments::Column::State, Expr::value("cancelled"))
                .col_expr(
                    deployments::Column::CancelledReason,
                    Expr::value("Failover recovery was superseded while awaiting deployment gate"),
                )
                .col_expr(
                    deployments::Column::FinishedAt,
                    Expr::value(chrono::Utc::now()),
                )
                .col_expr(
                    deployments::Column::UpdatedAt,
                    Expr::value(chrono::Utc::now()),
                )
                .filter(deployments::Column::Id.eq(deployment.id))
                .filter(deployments::Column::State.eq("pending"))
                .exec(&transaction)
                .await
                .map_err(|error| creation_error("cancel stale gate-blocked recovery for", error))?;
        }

        transaction
            .commit()
            .await
            .map_err(|error| creation_error("commit gate recheck validation for", error))?;

        if !valid {
            info!(
                project_id,
                environment_id,
                deployment_id = deployment.id,
                source_deployment_id,
                current_deployment_id = ?current_deployment_id,
                newer_deployment_id = ?newer_deployment_id,
                "Skipping stale gate-blocked failover recovery"
            );
        }
        Ok(valid)
    }

    async fn resolve_image_target_environments(
        db: &DbConnection,
        project_id: i32,
        target_environment_id: Option<i32>,
    ) -> Result<Vec<temps_entities::environments::Model>, sea_orm::DbErr> {
        let mut query = temps_entities::environments::Entity::find()
            .filter(temps_entities::environments::Column::ProjectId.eq(project_id))
            .filter(temps_entities::environments::Column::DeletedAt.is_null());
        query = if let Some(environment_id) = target_environment_id {
            query.filter(temps_entities::environments::Column::Id.eq(environment_id))
        } else {
            query.filter(temps_entities::environments::Column::IsPreview.eq(false))
        };
        query.all(db).await
    }

    pub fn new(
        db: Arc<DbConnection>,
        job_receiver: Box<dyn JobReceiver>,
        queue: Arc<dyn JobQueue>,
        workflow_executor: Arc<WorkflowExecutionService>,
        workflow_planner: Arc<WorkflowPlanner>,
        git_provider_manager: Arc<temps_git::GitProviderManager>,
    ) -> Self {
        Self {
            db,
            job_receiver,
            queue,
            workflow_planner,
            workflow_executor,
            git_provider_manager,
            deployment_gate: Arc::new(tokio::sync::RwLock::new(None)),
            failover_recovery_semaphore: Arc::new(Semaphore::new(1)),
        }
    }

    pub fn with_external_service_manager(
        db: Arc<DbConnection>,
        job_receiver: Box<dyn JobReceiver>,
        queue: Arc<dyn JobQueue>,
        workflow_executor: Arc<WorkflowExecutionService>,
        workflow_planner: Arc<WorkflowPlanner>,
        git_provider_manager: Arc<temps_git::GitProviderManager>,
    ) -> Self {
        Self {
            db,
            job_receiver,
            queue,
            workflow_planner,
            workflow_executor,
            git_provider_manager,
            deployment_gate: Arc::new(tokio::sync::RwLock::new(None)),
            failover_recovery_semaphore: Arc::new(Semaphore::new(1)),
        }
    }

    /// Returns a clone of the shared gate slot. Call this *before* moving
    /// `self` into the spawned `run()` task, so the caller retains a handle
    /// it can write into later (from `DeploymentsPlugin::initialize_plugin_services`,
    /// which runs after every plugin has registered its services). See the
    /// field doc on `deployment_gate` for why a direct
    /// `set_deployment_gate(&mut self, ...)` setter doesn't work here.
    pub fn deployment_gate_handle(&self) -> DeploymentGateSlot {
        self.deployment_gate.clone()
    }

    pub async fn run(&mut self) -> Result<(), JobProcessorError> {
        debug!("Starting job processor service for deployments");
        Self::reconcile_interrupted_workflows(self.db.as_ref()).await?;
        // Aside, so a worker that does not answer does not hold up new jobs.
        let executor = self.workflow_executor.clone();
        tokio::spawn(async move { executor.recover_public_ports(chrono::Utc::now()).await });
        debug!("Job processor initialized and ready to receive jobs");

        loop {
            debug!("🎧 Waiting for next job...");
            match self.job_receiver.recv_delivery().await {
                Ok(delivery) => {
                    let receipt = delivery.receipt;
                    let job = delivery.job;
                    info!("Processing job: {}", job);
                    debug!(
                        "Job details received at: {}",
                        chrono::Utc::now().to_rfc3339()
                    );

                    match job {
                        Job::GitPushEvent(git_push_job) => {
                            debug!("🔥 Handling GitPushEvent job - owner: {}, repo: {}, branch: {:?}, tag: {:?}, commit: {}",
                                git_push_job.owner, git_push_job.repo, git_push_job.branch, git_push_job.tag, git_push_job.commit);
                            let workflow_planner = Arc::clone(&self.workflow_planner);
                            let workflow_executor = Arc::clone(&self.workflow_executor);
                            let db = Arc::clone(&self.db);
                            let git_provider_manager = Arc::clone(&self.git_provider_manager);
                            let queue = Arc::clone(&self.queue);
                            let acknowledgement_queue = Arc::clone(&self.queue);
                            let deployment_gate = self.deployment_gate.read().await.clone();
                            let failover_recovery_semaphore =
                                Arc::clone(&self.failover_recovery_semaphore);
                            let recovery_of_deployment_id = git_push_job.recovery_of_deployment_id;
                            let recovery_project_id = git_push_job.project_id;
                            let recovery_environment_id = git_push_job.target_environment_id;

                            // Spawn a task to handle the job asynchronously
                            tokio::spawn(async move {
                                let recovery_permit = match Self::acquire_failover_recovery_permit(
                                    failover_recovery_semaphore,
                                    recovery_of_deployment_id,
                                    recovery_project_id,
                                    recovery_environment_id,
                                    "git",
                                )
                                .await
                                {
                                    Ok(permit) => permit,
                                    Err(error) => {
                                        error!(
                                            project_id = recovery_project_id,
                                            environment_id = ?recovery_environment_id,
                                            recovery_kind = "git",
                                            error = %error,
                                            "Failover recovery could not acquire the dedicated deployment slot"
                                        );
                                        Self::settle_delivery(
                                            &acknowledgement_queue,
                                            receipt,
                                            Err(error),
                                            "GitPushEvent",
                                        )
                                        .await;
                                        return;
                                    }
                                };

                                debug!("Starting async processing for GitPushEvent job");
                                let result = Self::process_git_push_event_job(
                                    workflow_planner,
                                    workflow_executor,
                                    db,
                                    git_provider_manager,
                                    queue,
                                    deployment_gate,
                                    git_push_job,
                                    receipt.as_ref().map(|receipt| receipt.job_id),
                                )
                                .await;
                                Self::settle_delivery(
                                    &acknowledgement_queue,
                                    receipt,
                                    result,
                                    "GitPushEvent",
                                )
                                .await;
                                debug!("Completed async processing for GitPushEvent job");

                                if recovery_of_deployment_id.is_some() {
                                    info!(
                                        project_id = recovery_project_id,
                                        environment_id = ?recovery_environment_id,
                                        recovery_kind = "git",
                                        "Failover recovery finished; releasing the dedicated deployment slot"
                                    );
                                }
                                drop(recovery_permit);
                            });
                        }
                        Job::DeployImageRequested(image_job) => {
                            debug!(
                                "🔥 Handling DeployImageRequested job - project: {}, image: {}",
                                image_job.project_id, image_job.image_ref
                            );
                            let workflow_planner = Arc::clone(&self.workflow_planner);
                            let workflow_executor = Arc::clone(&self.workflow_executor);
                            let db = Arc::clone(&self.db);
                            let queue = Arc::clone(&self.queue);
                            let acknowledgement_queue = Arc::clone(&self.queue);
                            let deployment_gate = self.deployment_gate.read().await.clone();
                            let failover_recovery_semaphore =
                                Arc::clone(&self.failover_recovery_semaphore);
                            let recovery_of_deployment_id = image_job.recovery_of_deployment_id;
                            let recovery_project_id = image_job.project_id;
                            let recovery_environment_id = image_job.target_environment_id;
                            let durable_job_id = receipt.as_ref().map(|receipt| receipt.job_id);

                            tokio::spawn(async move {
                                let recovery_permit = match Self::acquire_failover_recovery_permit(
                                    failover_recovery_semaphore,
                                    recovery_of_deployment_id,
                                    recovery_project_id,
                                    recovery_environment_id,
                                    "image",
                                )
                                .await
                                {
                                    Ok(permit) => permit,
                                    Err(error) => {
                                        error!(
                                            project_id = recovery_project_id,
                                            environment_id = ?recovery_environment_id,
                                            recovery_kind = "image",
                                            error = %error,
                                            "Failover recovery could not acquire the dedicated deployment slot"
                                        );
                                        Self::settle_delivery(
                                            &acknowledgement_queue,
                                            receipt,
                                            Err(error),
                                            "DeployImageRequested",
                                        )
                                        .await;
                                        return;
                                    }
                                };

                                let result = Self::process_deploy_image_requested_job(
                                    workflow_planner,
                                    workflow_executor,
                                    db,
                                    queue,
                                    deployment_gate,
                                    image_job,
                                    durable_job_id,
                                )
                                .await;
                                Self::settle_delivery(
                                    &acknowledgement_queue,
                                    receipt,
                                    result,
                                    "DeployImageRequested",
                                )
                                .await;

                                if recovery_of_deployment_id.is_some() {
                                    info!(
                                        project_id = recovery_project_id,
                                        environment_id = ?recovery_environment_id,
                                        recovery_kind = "image",
                                        "Failover recovery finished; releasing the dedicated deployment slot"
                                    );
                                }
                                drop(recovery_permit);
                            });
                        }
                        Job::RedeploySourceBundleRequested(bundle_job) => {
                            debug!(
                                "🔥 Handling RedeploySourceBundleRequested job - project: {}, environment: {}, source deployment: {}",
                                bundle_job.project_id,
                                bundle_job.environment_id,
                                bundle_job.source_deployment_id
                            );
                            let workflow_planner = Arc::clone(&self.workflow_planner);
                            let workflow_executor = Arc::clone(&self.workflow_executor);
                            let db = Arc::clone(&self.db);
                            let queue = Arc::clone(&self.queue);
                            let acknowledgement_queue = Arc::clone(&self.queue);
                            let deployment_gate = self.deployment_gate.read().await.clone();
                            let failover_recovery_semaphore =
                                Arc::clone(&self.failover_recovery_semaphore);
                            let recovery_of_deployment_id = bundle_job.recovery_of_deployment_id;
                            let recovery_project_id = bundle_job.project_id;
                            let recovery_environment_id = Some(bundle_job.environment_id);
                            let durable_job_id = receipt.as_ref().map(|receipt| receipt.job_id);

                            tokio::spawn(async move {
                                let recovery_permit = match Self::acquire_failover_recovery_permit(
                                    failover_recovery_semaphore,
                                    recovery_of_deployment_id,
                                    recovery_project_id,
                                    recovery_environment_id,
                                    "source_bundle",
                                )
                                .await
                                {
                                    Ok(permit) => permit,
                                    Err(error) => {
                                        error!(
                                            project_id = recovery_project_id,
                                            environment_id = ?recovery_environment_id,
                                            recovery_kind = "source_bundle",
                                            error = %error,
                                            "Failover recovery could not acquire the dedicated deployment slot"
                                        );
                                        Self::settle_delivery(
                                            &acknowledgement_queue,
                                            receipt,
                                            Err(error),
                                            "RedeploySourceBundleRequested",
                                        )
                                        .await;
                                        return;
                                    }
                                };

                                let result = Self::process_redeploy_source_bundle_job(
                                    workflow_planner,
                                    workflow_executor,
                                    db,
                                    queue,
                                    deployment_gate,
                                    bundle_job,
                                    durable_job_id,
                                )
                                .await;
                                Self::settle_delivery(
                                    &acknowledgement_queue,
                                    receipt,
                                    result,
                                    "RedeploySourceBundleRequested",
                                )
                                .await;

                                if recovery_of_deployment_id.is_some() {
                                    info!(
                                        project_id = recovery_project_id,
                                        environment_id = ?recovery_environment_id,
                                        recovery_kind = "source_bundle",
                                        "Failover recovery finished; releasing the dedicated deployment slot"
                                    );
                                }
                                drop(recovery_permit);
                            });
                        }
                        Job::DeploymentGateRecheck(recheck_job) => {
                            debug!(
                                "🔥 Handling DeploymentGateRecheck job - deployment: {}",
                                recheck_job.deployment_id
                            );
                            let workflow_executor = Arc::clone(&self.workflow_executor);
                            let db = Arc::clone(&self.db);
                            let deployment_gate = self.deployment_gate.read().await.clone();
                            let failover_recovery_semaphore =
                                Arc::clone(&self.failover_recovery_semaphore);
                            let acknowledgement_queue = Arc::clone(&self.queue);

                            tokio::spawn(async move {
                                let result = Self::process_deployment_gate_recheck_job(
                                    db,
                                    workflow_executor,
                                    deployment_gate,
                                    failover_recovery_semaphore,
                                    recheck_job,
                                )
                                .await;
                                Self::settle_delivery(
                                    &acknowledgement_queue,
                                    receipt,
                                    result,
                                    "DeploymentGateRecheck",
                                )
                                .await;
                            });
                        }
                        _ => {
                            // The queue is broadcast to several specialized
                            // processors. Seeing another processor's event is
                            // expected, not an unhandled system error.
                            trace!(
                                "Deployment processor skipped event owned by another subscriber: {}",
                                job
                            );
                            if let Some(receipt) = receipt {
                                if let Err(error) = self.queue.acknowledge(receipt).await {
                                    error!(error = %error, "Failed to acknowledge skipped durable job");
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    error!("Failed to receive job: {}", e);
                    debug!("Queue error details: {:?}", e);
                    debug!("Stopping job processor due to queue error");
                    return Err(JobProcessorError::QueueError(e.to_string()));
                }
            }
        }
    }

    /// Make work interrupted by a control-plane replacement explicitly
    /// terminal. Durable request replay then resolves through the existing
    /// deployment deduplication fence instead of re-running partially applied
    /// workflow side effects. A deployment already selected as the current
    /// environment generation remains serving; only its stale running job rows
    /// are closed.
    ///
    /// A job the restart killed did not finish its work, so it closes as
    /// `Failure`: nothing reading job status may take it for a completed step.
    pub(crate) async fn reconcile_interrupted_workflows(
        db: &DbConnection,
    ) -> Result<(), JobProcessorError> {
        let result = db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"
WITH interrupted AS (
    UPDATE deployment_jobs
    SET status = $3,
        finished_at = now(),
        updated_at = now(),
        error_message = COALESCE(error_message, $1)
    WHERE status = $4
    RETURNING deployment_id
), affected AS (
    SELECT DISTINCT deployment_id FROM interrupted
)
UPDATE deployments d
SET state = 'failed',
    finished_at = now(),
    updated_at = now(),
    cancelled_reason = COALESCE(cancelled_reason, $2)
FROM affected a, environments e
WHERE d.id = a.deployment_id
  AND e.id = d.environment_id
  AND d.state IN ('pending', 'running')
  AND e.current_deployment_id IS DISTINCT FROM d.id
"#,
                [
                    CONTROL_PLANE_RESTART_JOB_REASON.into(),
                    CONTROL_PLANE_RESTART_FAILED_REASON.into(),
                    JobStatus::Failure.to_value().into(),
                    JobStatus::Running.to_value().into(),
                ],
            ))
            .await
            .map_err(|error| {
                JobProcessorError::DatabaseError(format!(
                    "reconcile interrupted deployment workflows at startup: {error}"
                ))
            })?;
        if result.rows_affected() > 0 {
            warn!(
                deployments_failed = result.rows_affected(),
                "Marked interrupted deployments failed during startup reconciliation"
            );
        }
        Ok(())
    }

    /// Process a `DeployImageRequested` job: deploy a prebuilt Docker image to
    /// the project's production environment(s) with **no build step**. Mirrors
    /// the `deploy_from_image` HTTP handler but is project-scoped and
    /// queue-driven — fired by the template one-click flow when a template
    /// carries a prebuilt image. The workflow planner sees `external_image_ref`
    /// in the deployment metadata and plans a pull+run pipeline (no
    /// download_repo / build_image).
    async fn process_deploy_image_requested_job(
        workflow_planner: Arc<WorkflowPlanner>,
        workflow_executor: Arc<WorkflowExecutionService>,
        db: Arc<DbConnection>,
        queue: Arc<dyn JobQueue>,
        deployment_gate: Option<Arc<dyn temps_core::DeploymentGate>>,
        job: temps_core::DeployImageRequestedJob,
        durable_job_id: Option<uuid::Uuid>,
    ) -> Result<(), JobProcessorError> {
        use chrono::Utc;

        // Resolve the project.
        let project = match temps_entities::projects::Entity::find_by_id(job.project_id)
            .filter(temps_entities::projects::Column::IsDeleted.eq(false))
            .one(db.as_ref())
            .await
        {
            Ok(Some(p)) => p,
            Ok(None) => {
                // Deleted between the request and its processing.
                warn!("DeployImageRequested: project {} not found", job.project_id);
                return Ok(());
            }
            Err(e) => {
                error!(
                    "DeployImageRequested: db error loading project {}: {}",
                    job.project_id, e
                );
                return Err(JobProcessorError::DatabaseError(format!(
                    "load project {} for image deployment: {e}",
                    job.project_id
                )));
            }
        };

        // A drain/failover job names the exact affected environment. Legacy
        // project-wide template/import jobs continue targeting non-preview
        // environments.
        let environments = match Self::resolve_image_target_environments(
            db.as_ref(),
            job.project_id,
            job.target_environment_id,
        )
        .await
        {
            Ok(envs) => envs,
            Err(e) => {
                error!(
                    "DeployImageRequested: db error loading environments for project {}: {}",
                    job.project_id, e
                );
                return Err(JobProcessorError::DatabaseError(format!(
                    "load target environments for project {}: {e}",
                    job.project_id
                )));
            }
        };

        if environments.is_empty() {
            // A request for an environment that does not exist (or is not
            // deployable) is a caller/configuration problem, not a fault.
            warn!(
                "DeployImageRequested: project {} has no matching deployable environment (target_environment_id={:?})",
                job.project_id,
                job.target_environment_id
            );
            return Ok(());
        }

        for environment in environments {
            let deployment_slug =
                temps_entities::project_deployment_counters::allocate_deployment_slug(
                    db.as_ref(),
                    project.id,
                    &project.slug,
                )
                .await
                .map_err(|error| {
                    JobProcessorError::DatabaseError(format!(
                        "allocate the next deployment number for project {}: {error}",
                        project.id
                    ))
                })?;

            let continued = continued_image(db.as_ref(), environment.id, &job).await?;
            let metadata = DeploymentMetadata {
                external_image_ref: Some(job.image_ref.clone()),
                deployment_source_type: Some(temps_entities::source_type::SourceType::DockerImage),
                health_check_path: job.health_check_path.clone(),
                command: job.command.clone(),
                image_uploaded_locally: continued.uploaded_locally,
                uploaded_image_id: continued.uploaded_image_id,
                ..Default::default()
            };

            // Snapshot the merged project+env deployment config (port, resources)
            // so the planner/deployer resolve the routed container port.
            let merged_config = match (&project.deployment_config, &environment.deployment_config) {
                (Some(project_config), Some(env_config)) => Some(project_config.merge(env_config)),
                (project_config, env_config) => project_config.clone().or(env_config.clone()),
            };
            let deployment_config_snapshot = merged_config
                .map(|config| DeploymentConfigSnapshot::from_config(&config, HashMap::new()));

            let trigger_context = super::image_trigger_context::image_deployment_trigger_context(
                &job,
                durable_job_id,
            );
            let new_deployment = deployments::ActiveModel {
                project_id: Set(project.id),
                environment_id: Set(environment.id),
                slug: Set(deployment_slug),
                state: Set("pending".to_string()),
                metadata: Set(Some(metadata)),
                context_vars: Set(Some(trigger_context)),
                image_name: Set(Some(job.image_ref.clone())),
                resolved_image: Set(continued.resolved),
                deployment_config: Set(deployment_config_snapshot),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            };

            let (deployment, mut post_commit_events) = match Self::create_cleared_deployment(
                db.as_ref(),
                project.id,
                environment.id,
                Replaces {
                    recovery_of: job.recovery_of_deployment_id,
                    only_while_current: job.continues_deployment_id.filter(|_| job.yields_to_newer),
                },
                super::image_attempt::duplicate_key(&job, durable_job_id),
                new_deployment,
                &temps_core::QueuedClearance::Settled,
            )
            .await
            {
                Err(JobProcessorError::ImageAttemptSuperseded {
                    source_id,
                    attempt,
                    reason,
                    ..
                }) => {
                    info!(
                        project_id = project.id,
                        environment_id = environment.id,
                        source_id,
                        attempt,
                        image_ref = %job.image_ref,
                        reason = %reason,
                        "Image deployment asked for by a scan was superseded; nothing created"
                    );
                    continue;
                }
                Ok(DeploymentCreationOutcome::Created {
                    deployment,
                    cancellation_events,
                }) => (*deployment, cancellation_events),
                Ok(DeploymentCreationOutcome::Duplicate {
                    deployment_id,
                    state,
                }) => {
                    info!(
                        project_id = project.id,
                        environment_id = environment.id,
                        deployment_id,
                        state,
                        image_ref = %job.image_ref,
                        "Image deployment already exists; skipping duplicate"
                    );
                    continue;
                }
                Ok(DeploymentCreationOutcome::Yielded {
                    repeated_deployment_id,
                    current_deployment_id,
                    newer_deployment_id,
                }) => {
                    log_yielded(
                        project.id,
                        environment.id,
                        repeated_deployment_id,
                        current_deployment_id,
                        newer_deployment_id,
                    );
                    continue;
                }
                Ok(DeploymentCreationOutcome::StaleRecovery {
                    source_deployment_id,
                    current_deployment_id,
                    newer_deployment_id,
                }) => {
                    info!(
                        project_id = project.id,
                        environment_id = environment.id,
                        source_deployment_id,
                        current_deployment_id = ?current_deployment_id,
                        newer_deployment_id = ?newer_deployment_id,
                        recovery_kind = "image",
                        "Skipping stale failover recovery generation"
                    );
                    continue;
                }
                Err(e) => {
                    error!(
                        "DeployImageRequested: failed to create deployment for project {} env {}: {}",
                        project.id, environment.id, e
                    );
                    return Err(e);
                }
            };

            info!(
                "Created deployment {} for project {} env {} from DeployImageRequested (image {})",
                deployment.id, project.id, environment.id, job.image_ref
            );

            post_commit_events.push(Job::DeploymentCreated(temps_core::DeploymentCreatedJob {
                deployment_id: deployment.id,
                project_id: project.id,
                environment_id: environment.id,
                environment_name: environment.name.clone(),
                branch: None,
                commit_sha: None,
            }));
            Self::send_post_commit_events(&queue, post_commit_events).await;

            // ADR 045: the authority that was checked when this job was
            // queued (`trigger_image_deployment_as`), carried on the job
            // itself. Absent on a job queued by an older build, which plans as
            // an ordinary writer and is refused for a declared project.
            let deploy_caller = if job.docker_socket_authorized {
                temps_core::docker_socket_grant::DeployCaller::InstanceAdmin
            } else {
                temps_core::docker_socket_grant::DeployCaller::ProjectWriter
            };
            let attempt_key = super::image_attempt::duplicate_key(&job, durable_job_id);
            match workflow_planner
                .create_deployment_jobs(deployment.id, deploy_caller)
                .await
            {
                Ok(created_jobs) => {
                    super::image_attempt::settle(db.as_ref(), &attempt_key, deployment.id).await;
                    info!(
                        "Created {} jobs for deployment {} from DeployImageRequested",
                        created_jobs.len(),
                        deployment.id
                    );

                    // Gate check (optional — no-op when no gate is registered),
                    // then transition to Running and execute the workflow.
                    Self::gate_check_then_run(
                        &db,
                        &workflow_executor,
                        &deployment_gate,
                        project.id,
                        &environment.name,
                        deployment.id,
                    )
                    .await?;
                }
                Err(e) => {
                    error!(
                        "Failed to plan jobs for image deployment {}: {}",
                        deployment.id, e
                    );
                    if let Err(e2) = Self::mark_failed(
                        &workflow_executor,
                        deployment.id,
                        format!("Failed to plan image deployment: {}", e),
                    )
                    .await
                    {
                        error!(
                            "Failed to mark image deployment {} failed: {}",
                            deployment.id, e2
                        );
                        return Err(e2);
                    }
                    super::image_attempt::settle(db.as_ref(), &attempt_key, deployment.id).await;
                }
            }
        }
        Ok(())
    }

    /// Process a `RedeploySourceBundleRequested` job: rebuild an
    /// uploaded-source deployment from the bundle it was built from, so node
    /// drain and failover can move it. Such a project has no repository, so
    /// the Git redeploy path cannot serve it; the new deployment carries the
    /// source deployment's bundle metadata and the planner prepares it with
    /// `PrepareSourceBundleJob`, exactly like the original upload.
    async fn process_redeploy_source_bundle_job(
        workflow_planner: Arc<WorkflowPlanner>,
        workflow_executor: Arc<WorkflowExecutionService>,
        db: Arc<DbConnection>,
        queue: Arc<dyn JobQueue>,
        deployment_gate: Option<Arc<dyn temps_core::DeploymentGate>>,
        job: temps_core::RedeploySourceBundleRequestedJob,
        durable_job_id: Option<uuid::Uuid>,
    ) -> Result<(), JobProcessorError> {
        use chrono::Utc;

        let project = match temps_entities::projects::Entity::find_by_id(job.project_id)
            .filter(temps_entities::projects::Column::IsDeleted.eq(false))
            .one(db.as_ref())
            .await
        {
            Ok(Some(project)) => project,
            Ok(None) => {
                // Deleted between the request and its processing.
                warn!(
                    project_id = job.project_id,
                    source_deployment_id = job.source_deployment_id,
                    "RedeploySourceBundleRequested: project not found; nothing to redeploy"
                );
                return Ok(());
            }
            Err(error) => {
                return Err(JobProcessorError::DatabaseError(format!(
                    "load project {} to redeploy source deployment {}: {error}",
                    job.project_id, job.source_deployment_id
                )));
            }
        };

        let environment = match Self::resolve_image_target_environments(
            db.as_ref(),
            job.project_id,
            Some(job.environment_id),
        )
        .await
        {
            Ok(mut environments) => match environments.pop() {
                Some(environment) => environment,
                None => {
                    warn!(
                        project_id = job.project_id,
                        environment_id = job.environment_id,
                        source_deployment_id = job.source_deployment_id,
                        "RedeploySourceBundleRequested: environment not found; nothing to redeploy"
                    );
                    return Ok(());
                }
            },
            Err(error) => {
                return Err(JobProcessorError::DatabaseError(format!(
                    "load environment {} of project {} to redeploy source deployment {}: {error}",
                    job.environment_id, job.project_id, job.source_deployment_id
                )));
            }
        };

        let source = deployments::Entity::find_by_id(job.source_deployment_id)
            .filter(deployments::Column::ProjectId.eq(project.id))
            .filter(deployments::Column::EnvironmentId.eq(environment.id))
            .one(db.as_ref())
            .await
            .map_err(|error| {
                JobProcessorError::DatabaseError(format!(
                    "load source deployment {} of project {}, environment {}: {error}",
                    job.source_deployment_id, project.id, environment.id
                ))
            })?;
        let Some((metadata, bundle_path)) = source
            .as_ref()
            .and_then(|source| source_bundle_lineage(source.metadata.as_ref()))
        else {
            // The request was validated when it was queued; reaching this
            // means the row changed since. Retrying cannot help.
            error!(
                project_id = project.id,
                environment_id = environment.id,
                source_deployment_id = job.source_deployment_id,
                "RedeploySourceBundleRequested: source deployment no longer exists or records no uploaded source bundle; nothing was redeployed"
            );
            return Ok(());
        };

        let merged_config = match (&project.deployment_config, &environment.deployment_config) {
            (Some(project_config), Some(env_config)) => Some(project_config.merge(env_config)),
            (Some(project_config), None) => Some(project_config.clone()),
            (None, env_config) => env_config.clone(),
        };
        let deployment_config_snapshot = merged_config
            .map(|config| DeploymentConfigSnapshot::from_config(&config, HashMap::new()));

        let trigger_context =
            source_bundle_trigger_context(&job, metadata.source_bundle_id, durable_job_id);
        let new_deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!(
                "{}-{}",
                project.slug,
                &uuid::Uuid::new_v4().simple().to_string()[..12]
            )),
            state: Set("pending".to_string()),
            metadata: Set(Some(metadata)),
            context_vars: Set(Some(trigger_context)),
            deployment_config: Set(deployment_config_snapshot),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };

        let (deployment, mut post_commit_events) = match Self::create_cleared_deployment(
            db.as_ref(),
            project.id,
            environment.id,
            Replaces {
                recovery_of: job.recovery_of_deployment_id,
                only_while_current: job.yields_to_newer.then_some(job.source_deployment_id),
            },
            durable_job_id.map_or_else(
                || DeploymentDuplicateKey::SourceBundle(bundle_path.clone()),
                |job_id| DeploymentDuplicateKey::DurableSourceBundle {
                    job_id,
                    bundle_path: bundle_path.clone(),
                },
            ),
            new_deployment,
            &temps_core::QueuedClearance::Settled,
        )
        .await?
        {
            DeploymentCreationOutcome::Created {
                deployment,
                cancellation_events,
            } => (*deployment, cancellation_events),
            DeploymentCreationOutcome::Duplicate {
                deployment_id,
                state,
            } => {
                info!(
                    project_id = project.id,
                    environment_id = environment.id,
                    deployment_id,
                    state,
                    source_deployment_id = job.source_deployment_id,
                    "Uploaded-source redeploy already exists; skipping duplicate"
                );
                return Ok(());
            }
            DeploymentCreationOutcome::Yielded {
                repeated_deployment_id,
                current_deployment_id,
                newer_deployment_id,
            } => {
                log_yielded(
                    project.id,
                    environment.id,
                    repeated_deployment_id,
                    current_deployment_id,
                    newer_deployment_id,
                );
                return Ok(());
            }
            DeploymentCreationOutcome::StaleRecovery {
                source_deployment_id,
                current_deployment_id,
                newer_deployment_id,
            } => {
                info!(
                    project_id = project.id,
                    environment_id = environment.id,
                    source_deployment_id,
                    current_deployment_id = ?current_deployment_id,
                    newer_deployment_id = ?newer_deployment_id,
                    recovery_kind = "source_bundle",
                    "Skipping stale failover recovery generation"
                );
                return Ok(());
            }
        };

        info!(
            deployment_id = deployment.id,
            project_id = project.id,
            environment_id = environment.id,
            source_deployment_id = job.source_deployment_id,
            "Created uploaded-source redeploy from the retained source bundle"
        );

        post_commit_events.push(Job::DeploymentCreated(temps_core::DeploymentCreatedJob {
            deployment_id: deployment.id,
            project_id: project.id,
            environment_id: environment.id,
            environment_name: environment.name.clone(),
            branch: None,
            commit_sha: None,
        }));
        Self::send_post_commit_events(&queue, post_commit_events).await;

        // The workload being moved is the one already running, rebuilt from
        // its own stored source: there is no caller-chosen input to authorize
        // (ADR 045), the same reasoning as the image redeploy path.
        match workflow_planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await
        {
            Ok(created_jobs) => {
                info!(
                    "Created {} jobs for uploaded-source redeploy {}",
                    created_jobs.len(),
                    deployment.id
                );
                Self::gate_check_then_run(
                    &db,
                    &workflow_executor,
                    &deployment_gate,
                    project.id,
                    &environment.name,
                    deployment.id,
                )
                .await?;
            }
            Err(error) => {
                error!(
                    "Failed to plan uploaded-source redeploy {} of deployment {}: {}",
                    deployment.id, job.source_deployment_id, error
                );
                Self::mark_failed(
                    &workflow_executor,
                    deployment.id,
                    format!(
                        "Failed to plan the redeploy of uploaded-source deployment {}: {error}",
                        job.source_deployment_id
                    ),
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Fetch commit information from Git provider
    /// Returns CommitInfo struct with all commit details
    /// Falls back to generic message if commit info cannot be fetched
    async fn fetch_commit_info(
        git_provider_manager: &temps_git::GitProviderManager,
        project: &temps_entities::projects::Model,
        job: &temps_core::GitPushEventJob,
    ) -> Result<CommitInfo, anyhow::Error> {
        // Check if project has a git connection
        let connection_id = project
            .git_provider_connection_id
            .ok_or_else(|| anyhow::anyhow!("Project {} has no git connection", project.id))?;

        // Get repository API for cleaner operations
        let repo_api = git_provider_manager
            .get_repository_api(connection_id, &job.owner, &job.repo)
            .await?;

        // Fetch commit info using the repository API
        let commit = repo_api.get_commit_info(&job.commit).await?;

        // Create commit JSON
        let commit_json = serde_json::json!({
            "sha": commit.sha,
            "message": commit.message,
            "author": commit.author,
            "author_email": commit.author_email,
            "date": commit.date.to_rfc3339(),
        });

        Ok(CommitInfo {
            message: commit.message,
            author: commit.author,
            commit_json,
        })
    }

    /// Record a deployment that failed before its workflow ran as failed,
    /// publishing `DeploymentFailed` like every other failure (see
    /// [`WorkflowExecutionService::mark_deployment_failed`]).
    async fn mark_failed(
        workflow_executor: &WorkflowExecutionService,
        deployment_id: i32,
        reason: String,
    ) -> Result<(), JobProcessorError> {
        workflow_executor
            .mark_deployment_failed(deployment_id, reason)
            .await
            .map_err(|e| {
                JobProcessorError::DatabaseError(format!(
                    "Failed to record deployment {deployment_id} as failed: {e}"
                ))
            })
    }

    pub async fn update_deployment_status(
        db: &DbConnection,
        deployment_id: i32,
        status: PipelineStatus,
    ) -> Result<(), JobProcessorError> {
        Self::update_deployment_status_with_message(db, deployment_id, status, None).await
    }

    pub async fn update_deployment_status_with_message(
        db: &DbConnection,
        deployment_id: i32,
        status: PipelineStatus,
        message: Option<String>,
    ) -> Result<(), JobProcessorError> {
        let deployment = deployments::Entity::find_by_id(deployment_id)
            .one(db)
            .await
            .map_err(|e| JobProcessorError::DatabaseError(e.to_string()))?
            .ok_or_else(|| {
                JobProcessorError::DatabaseError(format!("Deployment {} not found", deployment_id))
            })?;

        let mut deployment_active: deployments::ActiveModel = deployment.into();
        deployment_active.updated_at = Set(chrono::Utc::now());

        // Update state string field to match status enum
        let state_str = match status {
            PipelineStatus::Pending => "pending",
            PipelineStatus::Running => "running",
            PipelineStatus::Built => "built",
            PipelineStatus::Completed => "completed",
            PipelineStatus::Failed => "failed",
            PipelineStatus::Cancelled => "cancelled",
        };
        deployment_active.state = Set(state_str.to_string());

        // Set the error/cancellation message if provided
        if let Some(msg) = message {
            deployment_active.cancelled_reason = Set(Some(msg));
        }

        // Set started_at if running
        if status == PipelineStatus::Running {
            deployment_active.started_at = Set(Some(chrono::Utc::now()));
        }

        // Set finished_at if completed/failed/cancelled
        if matches!(
            status,
            PipelineStatus::Completed | PipelineStatus::Failed | PipelineStatus::Cancelled
        ) {
            deployment_active.finished_at = Set(Some(chrono::Utc::now()));
        }

        deployment_active
            .update(db)
            .await
            .map_err(|e| JobProcessorError::DatabaseError(e.to_string()))?;

        Ok(())
    }

    /// Check the optional [`temps_core::DeploymentGate`] and, if allowed,
    /// transition the deployment to `Running` and execute its workflow.
    ///
    /// If a gate blocks the deployment (or errors — fail-closed), this
    /// leaves the deployment in whatever status it already had. The jobs
    /// `create_deployment_jobs` already created are untouched, so a later
    /// [`temps_core::DeploymentGateRecheckJob`] can call this same helper
    /// again once conditions change, without recreating anything.
    ///
    /// `pub` — also called directly by the manual-deploy HTTP handlers
    /// (`handlers::remote_deployments::{deploy_from_image,
    /// deploy_from_image_upload, deploy_from_static}`) and by embedding
    /// binaries that create deployments in-process, all of which run outside the job-queue dispatch loop and would
    /// otherwise skip the gate entirely.
    pub async fn gate_check_then_run(
        db: &Arc<DbConnection>,
        workflow_executor: &Arc<WorkflowExecutionService>,
        deployment_gate: &Option<Arc<dyn temps_core::DeploymentGate>>,
        project_id: i32,
        environment_name: &str,
        deployment_id: i32,
    ) -> Result<(), JobProcessorError> {
        if let Some(gate) = deployment_gate {
            match gate
                .check(project_id, environment_name, &deployment_id.to_string())
                .await
            {
                Ok(temps_core::GateDecision::Allow) => {}
                Ok(temps_core::GateDecision::Block { reason }) => {
                    info!(
                        "Deployment {} blocked pending an external gate: {}",
                        deployment_id, reason
                    );
                    return Ok(());
                }
                Err(e) => {
                    // Fail-closed: a broken gate must never fail open.
                    error!(
                        "Deployment gate check errored for deployment {} — blocking (fail-closed): {}",
                        deployment_id, e
                    );
                    return Err(JobProcessorError::PipelineError(format!(
                        "deployment gate check failed for deployment {deployment_id}: {e}"
                    )));
                }
            }
        }

        // This is the deployment admission boundary. Keep the pending-state
        // and owner-fence checks in the same UPDATE so a concurrent deletion
        // cannot resurrect a cancelled deployment after the gate returns.
        match workflow_executor
            .admit_deployment(db.as_ref(), deployment_id)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                info!(
                    "Deployment {} was not admitted because it is no longer pending or its owner is being deleted",
                    deployment_id
                );
                return Ok(());
            }
            Err(e) => {
                error!(
                    "Failed to atomically admit deployment {}: {}",
                    deployment_id, e
                );
                return Err(e);
            }
        }
        info!("Updated deployment {} status to Running", deployment_id);

        info!("Executing workflow for deployment {}", deployment_id);
        if let Err(e) = workflow_executor
            .execute_deployment_workflow(deployment_id)
            .await
        {
            let error_message = format!("{}", e);
            if e.is_workload_outcome() {
                // A failed user build/app or a cancelled run: recorded on the
                // deployment below, not a server fault.
                warn!(
                    "Workflow execution failed for deployment {}: {}",
                    deployment_id, error_message
                );
            } else {
                error!(
                    "Workflow execution failed for deployment {}: {}",
                    deployment_id, error_message
                );
            }

            // Re-read the current deployment state before writing "failed".
            // execute_deployment_workflow already skips its own "failed" write
            // when the deployment is "stopped" (superseded by a concurrent
            // rollback), but this is a second write on the same error path
            // that must honour the same invariant. Without this guard,
            // "stopped" set by stop_environment_containers would be silently
            // overwritten here, making the deployment unavailable for
            // promote/rollback even though it was successfully superseded.
            let terminal_state = deployments::Entity::find_by_id(deployment_id)
                .one(db.as_ref())
                .await
                .map_err(|error| {
                    JobProcessorError::DatabaseError(format!(
                        "load deployment {deployment_id} after workflow failure: {error}"
                    ))
                })?
                .map(|deployment| deployment.state)
                .filter(|state| {
                    matches!(
                        state.as_str(),
                        "cancelled" | "stopped" | "completed" | "failed"
                    )
                });

            if let Some(state) = terminal_state {
                info!(
                    deployment_id,
                    state,
                    "Deployment already reached a terminal state; not overwriting it with failed"
                );
            } else if let Err(update_err) =
                Self::mark_failed(workflow_executor, deployment_id, error_message).await
            {
                error!("Failed to update deployment status: {}", update_err);
                return Err(update_err);
            }
        } else {
            info!(
                "Workflow execution completed for deployment {}",
                deployment_id
            );
        }
        Ok(())
    }

    /// Handle a [`temps_core::DeploymentGateRecheckJob`] — re-evaluate the
    /// gate for a deployment that a previous check blocked. Looks the
    /// deployment up to recover its project id and environment name (the
    /// recheck job carries only the deployment id, deliberately —
    /// gate-agnostic, no plugin-specific fields).
    ///
    /// No-ops (with a log line) if the deployment is no longer `Pending`
    /// (e.g. it was cancelled while waiting, or a race already processed
    /// it) — recheck jobs must never resurrect a deployment that moved on.
    async fn process_deployment_gate_recheck_job(
        db: Arc<DbConnection>,
        workflow_executor: Arc<WorkflowExecutionService>,
        deployment_gate: Option<Arc<dyn temps_core::DeploymentGate>>,
        failover_recovery_semaphore: Arc<Semaphore>,
        job: temps_core::DeploymentGateRecheckJob,
    ) -> Result<(), JobProcessorError> {
        let deployment = match deployments::Entity::find_by_id(job.deployment_id)
            .one(db.as_ref())
            .await
        {
            Ok(Some(d)) => d,
            Ok(None) => {
                error!(
                    "DeploymentGateRecheck: deployment {} not found",
                    job.deployment_id
                );
                return Ok(());
            }
            Err(e) => {
                error!(
                    "DeploymentGateRecheck: db error loading deployment {}: {}",
                    job.deployment_id, e
                );
                return Err(JobProcessorError::DatabaseError(format!(
                    "load deployment {} for gate recheck: {e}",
                    job.deployment_id
                )));
            }
        };

        if deployment.state != "pending" {
            info!(
                "DeploymentGateRecheck: deployment {} is no longer pending (state={}), ignoring",
                deployment.id, deployment.state
            );
            return Ok(());
        }

        let environment =
            match temps_entities::environments::Entity::find_by_id(deployment.environment_id)
                .one(db.as_ref())
                .await
            {
                Ok(Some(e)) => e,
                Ok(None) => {
                    error!(
                        "DeploymentGateRecheck: environment {} for deployment {} not found",
                        deployment.environment_id, deployment.id
                    );
                    return Ok(());
                }
                Err(e) => {
                    error!(
                    "DeploymentGateRecheck: db error loading environment {} for deployment {}: {}",
                    deployment.environment_id, deployment.id, e
                );
                    return Err(JobProcessorError::DatabaseError(format!(
                        "load environment {} for gate-rechecked deployment {}: {e}",
                        deployment.environment_id, deployment.id
                    )));
                }
            };

        let recovery_of_deployment_id = Self::recovery_source(&deployment);
        let recovery_permit = match Self::acquire_failover_recovery_permit(
            failover_recovery_semaphore,
            recovery_of_deployment_id,
            deployment.project_id,
            Some(deployment.environment_id),
            "gate_recheck",
        )
        .await
        {
            Ok(permit) => permit,
            Err(error) => {
                error!(
                    project_id = deployment.project_id,
                    environment_id = deployment.environment_id,
                    deployment_id = deployment.id,
                    error = %error,
                    "Gate-rechecked failover recovery could not acquire its deployment slot"
                );
                return Err(error);
            }
        };

        if let Some(source_deployment_id) = recovery_of_deployment_id {
            match Self::validate_gate_rechecked_recovery(
                db.as_ref(),
                &deployment,
                source_deployment_id,
            )
            .await
            {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(error) => {
                    error!(
                        project_id = deployment.project_id,
                        environment_id = deployment.environment_id,
                        deployment_id = deployment.id,
                        source_deployment_id,
                        error = %error,
                        "Failed to validate gate-rechecked failover recovery"
                    );
                    return Err(error);
                }
            }
        }

        Self::gate_check_then_run(
            &db,
            &workflow_executor,
            &deployment_gate,
            deployment.project_id,
            &environment.name,
            deployment.id,
        )
        .await?;
        drop(recovery_permit);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_git_push_event_job(
        workflow_planner: Arc<WorkflowPlanner>,
        workflow_executor: Arc<WorkflowExecutionService>,
        db: Arc<DbConnection>,
        git_provider_manager: Arc<temps_git::GitProviderManager>,
        queue: Arc<dyn JobQueue>,
        deployment_gate: Option<Arc<dyn temps_core::DeploymentGate>>,
        job: temps_core::GitPushEventJob,
        durable_job_id: Option<uuid::Uuid>,
    ) -> Result<(), JobProcessorError> {
        process_git_push_event(
            workflow_planner,
            workflow_executor,
            db,
            git_provider_manager,
            queue,
            deployment_gate,
            temps_core::docker_socket_grant::process_grant(),
            job,
            durable_job_id,
        )
        .await
    }
}

/// Find all environments to deploy to for a given branch push.
/// Returns every non-preview, non-protected environment tracking this branch
/// so each can independently apply its own `automatic_deploy` policy.
/// When no named environments match and preview environments are enabled,
/// creates/finds a per-branch preview environment and returns it as the sole
/// entry. Returns an empty Vec when there are no matches and preview
/// environments are disabled, or when every preview of the branch is protected.
async fn find_environments_for_branch(
    db: Arc<DbConnection>,
    project: &temps_entities::projects::Model,
    branch_name: &str,
) -> Result<Vec<temps_entities::environments::Model>, String> {
    use temps_entities::environments;

    info!(
        "Looking for environments matching branch '{}' for project {}",
        branch_name, project.id
    );

    // Find ALL non-preview, non-protected environments tracking this branch.
    // Protected environments receive only promoted deployments, never push events.
    // Each returned environment then applies its own automatic_deploy policy.
    let matched_envs = environments::Entity::find()
        .filter(environments::Column::ProjectId.eq(project.id))
        .filter(environments::Column::Branch.eq(branch_name))
        .filter(environments::Column::IsPreview.eq(false))
        .filter(environments::Column::Protected.eq(false))
        .filter(environments::Column::DeletedAt.is_null())
        .all(db.as_ref())
        .await
        .map_err(|e| format!("Database error finding branch environments: {}", e))?;

    if !matched_envs.is_empty() {
        info!(
            "Found {} environment(s) matching branch '{}'",
            matched_envs.len(),
            branch_name
        );
        return Ok(matched_envs);
    }

    info!(
        "No environment matches branch '{}', checking preview environments",
        branch_name
    );

    // Check if preview environments are enabled for this project
    if project.enable_preview_environments {
        info!(
            "Preview environments enabled for project {}, creating/finding per-branch preview",
            project.id
        );

        // Slugify the branch name for use in environment name
        let slugified_branch = temps_core::slugify_branch_name(branch_name);

        // Try to find existing preview environment for this branch, an
        // unprotected one first.
        if let Some(existing_preview) = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project.id))
            .filter(environments::Column::IsPreview.eq(true))
            .filter(environments::Column::Branch.eq(branch_name))
            .filter(environments::Column::DeletedAt.is_null())
            .order_by_asc(environments::Column::Protected)
            .order_by_asc(environments::Column::Id)
            .one(db.as_ref())
            .await
            .map_err(|e| format!("Database error finding preview environment: {}", e))?
        {
            // Every preview of this branch is protected, since an unprotected
            // one sorts first. None may receive the push, and creating another
            // would go around that choice, so nothing deploys.
            if existing_preview.protected {
                warn!(
                    "Not deploying push to branch '{}' of project {} ({}): its preview environment '{}' (ID: {}) is protected",
                    branch_name, project.id, project.slug, existing_preview.name, existing_preview.id
                );
                return Ok(Vec::new());
            }
            info!(
                "Found existing preview environment '{}' for branch '{}'",
                existing_preview.name, branch_name
            );
            return Ok(vec![existing_preview]);
        }

        // A soft-deleted environment for this branch is deliberately NOT
        // revived here. Reviving reused the old row id, and with it every
        // `env_var_environments` / `secret_environments` link of the deleted
        // incarnation -- links that soft delete keeps on purpose, because a
        // variable left with no links at all would apply to every
        // environment. The lookup also matched any deleted environment on
        // the branch, so a push could bring back a deleted staging or
        // protected environment and hand its scoped secrets to the pushed
        // code. A push is unattended, so it gets a fresh preview whose
        // links come from the project's current `include_in_preview`
        // policy. The deleted row and its links stay as they are, out of
        // reach of any deployment. An operator who wants the old
        // environment back can still re-create it explicitly
        // (`EnvironmentService::create_environment`).
        // Create new preview environment for this branch
        return create_preview_environment(db, project, branch_name, &slugified_branch)
            .await
            .map(|env| vec![env]);
    }

    // Preview environments are off and no environment tracks this branch, so
    // nothing deploys. This used to fall back to finding or creating a shared
    // environment named "preview", which meant a project with previews turned
    // off still deployed every pushed branch into it, each push replacing the
    // last (and a production environment with no branch set lost its pushes
    // to it). Turning previews off has to mean what it says.
    warn!(
        "Not deploying push to branch '{}' of project {} ({}): no environment tracks this branch and preview environments are disabled. To deploy it, set it as an environment's branch or enable preview environments in the project settings.",
        branch_name, project.id, project.slug
    );
    Ok(Vec::new())
}

/// Create a new preview environment for a specific branch
async fn create_preview_environment(
    db: Arc<DbConnection>,
    project: &temps_entities::projects::Model,
    branch_name: &str,
    slugified_branch: &str,
) -> Result<temps_entities::environments::Model, String> {
    use chrono::Utc;
    use temps_entities::{
        deployment_config::DeploymentConfig, environments, upstream_config::UpstreamList,
    };

    info!(
        "Creating preview environment '{}' for branch '{}' in project {}",
        slugified_branch, branch_name, project.id
    );

    // When the project opts in to on-demand previews, seed the environment's
    // deployment_config with on_demand=true plus the project's idle/wake
    // timeouts so the preview scales to zero instead of running 24/7.
    // Other knobs (cpu, memory, replicas, security) stay None so the
    // inheritance chain (env → project → global defaults) still applies.
    let preview_deployment_config = if project.preview_envs_on_demand {
        Some(DeploymentConfig {
            on_demand: true,
            idle_timeout_seconds: project.preview_envs_idle_timeout_seconds,
            wake_timeout_seconds: project.preview_envs_wake_timeout_seconds,
            ..DeploymentConfig::default()
        })
    } else {
        None
    };

    let subdomain = format!("{}-{}", project.slug, slugified_branch).to_ascii_lowercase();
    let preview_env = environments::ActiveModel {
        name: Set(slugified_branch.to_string()),
        slug: Set(slugified_branch.to_string()),
        subdomain: Set(subdomain.clone()),
        host: Set(String::new()),
        branch: Set(Some(branch_name.to_string())), // Link to specific branch (used for both deployment and tracking)
        project_id: Set(project.id),
        upstreams: Set(UpstreamList::default()),
        deployment_config: Set(preview_deployment_config),
        current_deployment_id: Set(None),
        last_deployment: Set(None),
        is_preview: Set(true),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        deleted_at: Set(None),
        ..Default::default()
    };

    let txn = db
        .begin()
        .await
        .map_err(|error| format!("Failed to begin preview creation: {error}"))?;
    if environments::claim_subdomain(&txn, &subdomain, &[])
        .await
        .map_err(|error| format!("Failed to claim preview subdomain: {error}"))?
        .is_some()
    {
        return Err(format!("Preview subdomain '{subdomain}' is already in use"));
    }
    let created_env = preview_env
        .insert(&txn)
        .await
        .map_err(|e| format!("Failed to create preview environment: {}", e))?;
    txn.commit()
        .await
        .map_err(|error| format!("Failed to commit preview creation: {error}"))?;

    info!(
        "Created preview environment '{}' (ID: {}) for branch '{}'",
        created_env.name, created_env.id, branch_name
    );

    // Copy environment variables marked for preview to the new preview environment
    info!(
        "Copying environment variables marked for preview to preview environment {}",
        created_env.id
    );

    if let Err(e) =
        copy_environment_variables_to_preview(db.clone(), created_env.id, project.id).await
    {
        error!(
            "Failed to copy environment variables to preview environment {}: {}",
            created_env.id, e
        );
        // Don't fail the preview environment creation, just log the error
    } else {
        info!(
            "Successfully copied environment variables to preview environment {}",
            created_env.id
        );
    }

    Ok(created_env)
}

/// Copy project environment variables marked for preview to a preview environment
/// Creates junction table entries linking env vars with include_in_preview=true to the new environment.
///
/// A project-wide variable is left unlinked: having no link is what makes it
/// project-wide, so linking it here would take it away from every other
/// environment. Deployments give it to previews without one.
async fn copy_environment_variables_to_preview(
    db: Arc<DbConnection>,
    preview_environment_id: i32,
    project_id: i32,
) -> Result<(), String> {
    use temps_entities::{env_var_environments, env_vars};

    // Find all environment variables for this project that are marked to include in preview
    let preview_env_vars = env_vars::Entity::find()
        .filter(env_vars::Column::ProjectId.eq(project_id))
        .filter(env_vars::Column::IncludeInPreview.eq(true))
        .find_with_related(env_var_environments::Entity)
        .all(db.as_ref())
        .await
        .map_err(|e| format!("Failed to query project environment variables: {}", e))?
        .into_iter()
        .filter(|(env_var, links)| env_var.environment_id.is_some() || !links.is_empty())
        .map(|(env_var, _)| env_var)
        .collect::<Vec<_>>();

    if preview_env_vars.is_empty() {
        info!(
            "No environment variables to link to previews found in project {}",
            project_id
        );
        return Ok(());
    }

    info!(
        "Found {} environment variable(s) to link to previews in project {}",
        preview_env_vars.len(),
        project_id
    );

    // Create new env_var_environments entries for the preview environment
    let mut created_count = 0;
    let total_count = preview_env_vars.len();
    for env_var in preview_env_vars {
        let new_env_var_env = env_var_environments::ActiveModel {
            env_var_id: Set(env_var.id),
            environment_id: Set(preview_environment_id),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        };

        match new_env_var_env.insert(db.as_ref()).await {
            Ok(_) => {
                created_count += 1;
                debug!(
                    "Linked env var '{}' to preview environment {}",
                    env_var.key, preview_environment_id
                );
            }
            Err(e) => {
                error!(
                    "Failed to link env var '{}' to preview environment {}: {}",
                    env_var.key, preview_environment_id, e
                );
                // Continue copying other variables even if one fails
            }
        }
    }

    info!(
        "Successfully linked {}/{} environment variable(s) to preview environment {}",
        created_count, total_count, preview_environment_id
    );

    Ok(())
}

/// Returns true if a git push should auto-deploy given the project and
/// environment deployment configs. Environment config wins when present
/// (env can explicitly opt out even if project has auto-deploy on).
/// When both configs are absent the answer is false — auto-deploy is opt-in.
fn is_automatic_deploy_enabled(
    project_config: Option<&temps_entities::deployment_config::DeploymentConfig>,
    environment_config: Option<&temps_entities::deployment_config::DeploymentConfig>,
) -> bool {
    // Environment-level explicit value takes precedence; fall back to project then false.
    let effective = match (project_config, environment_config) {
        (_, Some(env_cfg)) => env_cfg
            .automatic_deploy
            .or_else(|| project_config.and_then(|p| p.automatic_deploy)),
        (Some(project_cfg), None) => project_cfg.automatic_deploy,
        (None, None) => None,
    };
    effective.unwrap_or(false)
}

fn git_deployment_duplicate_key(
    job: &temps_core::GitPushEventJob,
    durable_job_id: Option<uuid::Uuid>,
) -> DeploymentDuplicateKey {
    // Creation is user initiated too, but has no explicitly selected target:
    // it must coalesce with a webhook for the same initial commit.
    if job.manual_trigger
        && job.target_environment_id.is_some()
        && job.recovery_of_deployment_id.is_none()
    {
        durable_job_id.map_or(
            DeploymentDuplicateKey::Manual,
            DeploymentDuplicateKey::DurableCommand,
        )
    } else {
        DeploymentDuplicateKey::Commit(job.commit.clone())
    }
}

/// Context key recording that a person or an API call started a git
/// deployment rather than the push webhook. Manual deployments share the
/// git-push pipeline, so without it they cannot be told apart afterwards.
pub(crate) const MANUAL_TRIGGER_CONTEXT_KEY: &str = "manual_trigger";

fn should_skip_git_push_for_auto_deploy(auto_deploy_enabled: bool, manual_trigger: bool) -> bool {
    !auto_deploy_enabled && !manual_trigger
}

// Extracted free function for testing
#[allow(clippy::too_many_arguments)]
async fn process_git_push_event(
    workflow_planner: Arc<WorkflowPlanner>,
    workflow_executor: Arc<WorkflowExecutionService>,
    db: Arc<DbConnection>,
    git_provider_manager: Arc<temps_git::GitProviderManager>,
    queue: Arc<dyn JobQueue>,
    deployment_gate: Option<Arc<dyn temps_core::DeploymentGate>>,
    // The host Docker grant, injected so tests need not set the process-wide
    // one; production passes `process_grant()`.
    docker_socket_grant: &temps_core::docker_socket_grant::DockerSocketGrant,
    job: temps_core::GitPushEventJob,
    durable_job_id: Option<uuid::Uuid>,
) -> Result<(), JobProcessorError> {
    info!(
        "🔥 Processing GitPushEvent job for owner: {}, repo: {}, branch: {:?}",
        job.owner, job.repo, job.branch
    );
    debug!(
        "GitPushEvent details - owner: {}, repo: {}, branch: {:?}, tag: {:?}, commit: {}",
        job.owner, job.repo, job.branch, job.tag, job.commit
    );

    // Find the project matching this git repository
    let project = match temps_entities::projects::Entity::find()
        .filter(temps_entities::projects::Column::Id.eq(job.project_id))
        .filter(temps_entities::projects::Column::IsDeleted.eq(false))
        .one(db.as_ref())
        .await
    {
        Ok(Some(project)) => project,
        Ok(None) => {
            warn!("No project found for repository {}/{}", job.owner, job.repo);
            return Ok(());
        }
        Err(e) => {
            error!(
                "Database error while finding project for {}/{}: {}",
                job.owner, job.repo, e
            );
            return Err(JobProcessorError::DatabaseError(format!(
                "find project {} for GitPushEvent: {e}",
                job.project_id
            )));
        }
    };

    // A push to the repository of an app that runs outside Temps is not a
    // deploy request; skip it rather than record a refused deployment.
    if let Some(reason) = project.hosting.deploy_refusal(&project.name) {
        info!(project_id = project.id, "Ignoring git push: {reason}");
        return Ok(());
    }

    // A provider push, or a manual request without instance-admin authority,
    // never builds a project that holds host Docker access. It is still
    // recorded, per target environment, as a failed deployment with no jobs,
    // so the person who pushed sees why nothing deployed. The planner checks
    // again against the project it loads at execution time.
    let deploy_caller = job.effective_deploy_caller();
    let requires_instance_admin = temps_core::docker_socket_grant::deploy_requires_instance_admin(
        docker_socket_grant,
        &project.slug,
        deploy_caller,
    );
    if requires_instance_admin {
        warn!(
            project_id = project.id,
            commit = %job.commit,
            manual_trigger = job.manual_trigger,
            deploy_caller = ?deploy_caller,
            "Refusing Git deployment for a project with host Docker access: an instance \
             administrator must trigger it. Recording it as failed with no jobs."
        );
    }

    // An approval stands for the project as it was approved (ADR-136). The
    // planner compares it once more with the project it plans from.
    let refusal = if requires_instance_admin {
        Some(GitRefusal::InstanceAdminRequired)
    } else {
        job.clearance
            .ensure_built_from(|| project.built_from())
            .err()
            .map(GitRefusal::ApprovalOutOfDate)
    };

    // Resolve the deploy target(s). A manual trigger that names an explicit
    // environment (`target_environment_id`) deploys to exactly that environment,
    // bypassing branch → environment matching. Otherwise (webhook push, or a
    // manual trigger with no explicit target) find every environment tracking
    // this branch; each is deployed independently per its own automatic_deploy
    // policy (env-wins semantics).
    let environments = match resolve_target_environments(db.clone(), &project, &job).await {
        Ok(envs) => envs,
        Err(e) => {
            error!(
                "Failed to resolve target environments for project {}: {}",
                project.id, e
            );
            return Err(JobProcessorError::DatabaseError(format!(
                "resolve target environments for project {}: {e}",
                project.id
            )));
        }
    };

    if environments.is_empty() {
        info!(
            "No environments found for branch {:?} in project {}",
            job.branch, project.id
        );
        return Ok(());
    }

    use chrono::Utc;
    use sea_orm::EntityTrait;

    // Fetch commit info once — it's the same for every environment receiving this push.
    let commit_info =
        match JobProcessorService::fetch_commit_info(&git_provider_manager, &project, &job).await {
            Ok(info) => {
                info!("Fetched commit info: {} by {}", info.message, info.author);
                Some(info)
            }
            Err(e) => {
                warn!("Failed to fetch commit info: {}, using fallback", e);
                None
            }
        };

    // Deploy to each environment that opts in. Each environment applies its own
    // automatic_deploy policy so the user can have one env auto-deploy on push
    // and another deploy on demand — even when both track the same branch.
    for environment in environments {
        // ── Auto-deploy gate ───────────────────────────────────────────────
        //
        // Env-wins semantics: if the environment has an explicit automatic_deploy
        // value it takes precedence over the project setting. When both are absent
        // the answer is false (opt-in, not opt-out). Manual triggers bypass this
        // gate entirely — the user clicked deploy, so they unambiguously want one.
        //
        let auto_deploy_enabled = is_automatic_deploy_enabled(
            project.deployment_config.as_ref(),
            environment.deployment_config.as_ref(),
        );
        if should_skip_git_push_for_auto_deploy(auto_deploy_enabled, job.manual_trigger) {
            info!(
                "Skipping push event for project {} environment {} ({}): automatic_deploy is disabled",
                project.id, environment.id, environment.name
            );
            continue;
        } else if job.manual_trigger && !auto_deploy_enabled {
            info!(
                "Manual trigger for project {} environment {} ({}) — bypassing automatic_deploy=false",
                project.id, environment.id, environment.name
            );
        }

        // The slug is also the container name: allocate its number from the
        // project's atomic counter so concurrent deployments never share one.
        let slug_prefix = if environment.is_preview {
            let sanitized_branch = job
                .branch
                .as_ref()
                .map(|b| b.replace(['/', '_', '.'], "-").to_lowercase())
                .unwrap_or_else(|| "unknown".to_string());
            format!("{}-{}", project.slug, sanitized_branch)
        } else {
            project.slug.clone()
        };
        let env_slug = temps_entities::project_deployment_counters::allocate_deployment_slug(
            db.as_ref(),
            project.id,
            &slug_prefix,
        )
        .await
        .map_err(|e| {
            error!(
                "Failed to allocate the next deployment number for project {}: {}",
                project.id, e
            );
            JobProcessorError::DatabaseError(format!(
                "allocate the next deployment number for project {}: {e}",
                project.id
            ))
        })?;

        let merged_config = if let Some(project_config) = &project.deployment_config {
            if let Some(env_config) = &environment.deployment_config {
                Some(project_config.merge(env_config))
            } else {
                Some(project_config.clone())
            }
        } else {
            environment.deployment_config.clone()
        };

        let deployment_config_snapshot = merged_config
            .map(|config| DeploymentConfigSnapshot::from_config(&config, HashMap::new()));

        // A rebuild-from-source rollback rides the same git-push pipeline but
        // must be recorded as a rollback so the UI/history reflect it.
        let is_rollback = job.rollback_from_deployment_id.is_some();
        let deployment_metadata = DeploymentMetadata {
            git_push_event: Some(GitPushEvent {
                owner: job.owner.clone(),
                repo: job.repo.clone(),
                branch: job.branch.clone().unwrap_or_default(),
                commit: job.commit.clone(),
            }),
            is_rollback,
            rolled_back_from_id: job.rollback_from_deployment_id,
            ..Default::default()
        };
        let trigger_context = git_deployment_trigger_context(&job, durable_job_id);
        let new_deployment = deployments::ActiveModel {
            id: sea_orm::NotSet,
            project_id: sea_orm::Set(project.id),
            environment_id: sea_orm::Set(environment.id),
            slug: sea_orm::Set(env_slug),
            state: sea_orm::Set("pending".to_string()),
            metadata: sea_orm::Set(Some(deployment_metadata)),
            branch_ref: sea_orm::Set(job.branch.clone()),
            tag_ref: sea_orm::Set(job.tag.clone()),
            // Manual triggers (redeploy, import) carry no commit — an empty
            // string must not be stored, or checkout would use '' as a ref.
            commit_sha: sea_orm::Set((!job.commit.is_empty()).then(|| job.commit.clone())),
            commit_message: sea_orm::Set(commit_info.as_ref().map(|c| c.message.clone())),
            commit_author: sea_orm::Set(commit_info.as_ref().map(|c| c.author.clone())),
            promoted_from_deployment_id: sea_orm::Set(None),
            started_at: sea_orm::Set(None),
            finished_at: sea_orm::Set(None),
            context_vars: sea_orm::Set(Some(trigger_context)),
            deploying_at: sea_orm::Set(None),
            ready_at: sea_orm::Set(None),
            static_dir_location: sea_orm::Set(None),
            screenshot_location: sea_orm::Set(None),
            image_name: sea_orm::Set(None),
            cancelled_reason: sea_orm::Set(None),
            commit_json: sea_orm::Set(commit_info.as_ref().map(|c| c.commit_json.clone())),
            deployment_config: sea_orm::Set(deployment_config_snapshot),
            upload_request_id: sea_orm::Set(None),
            docker_socket_mounted: sea_orm::Set(false),
            // The deploy job records the image's user once it has checked it.
            runs_as_root: sea_orm::Set(false),
            image_user: sea_orm::Set(None),
            resolved_image: sea_orm::Set(None),
            created_at: sea_orm::Set(Utc::now()),
            updated_at: sea_orm::Set(Utc::now()),
        };

        if let Some(refusal) = &refusal {
            record_refused_git_deployment(
                db.as_ref(),
                queue.as_ref(),
                &project,
                &environment,
                new_deployment,
                refusal,
            )
            .await?;
            continue;
        }

        let (deployment, mut post_commit_events) =
            match JobProcessorService::create_cleared_deployment(
                db.as_ref(),
                project.id,
                environment.id,
                Replaces {
                    recovery_of: job.recovery_of_deployment_id,
                    only_while_current: job.continues_deployment_id.filter(|_| job.yields_to_newer),
                },
                git_deployment_duplicate_key(&job, durable_job_id),
                new_deployment.clone(),
                &job.clearance,
            )
            .await
            {
                Err(JobProcessorError::NeedsSecondPerson(refused)) => {
                    record_refused_git_deployment(
                        db.as_ref(),
                        queue.as_ref(),
                        &project,
                        &environment,
                        new_deployment,
                        &GitRefusal::SecondPersonRequired(refused),
                    )
                    .await?;
                    continue;
                }
                Ok(DeploymentCreationOutcome::Created {
                    deployment,
                    cancellation_events,
                }) => (*deployment, cancellation_events),
                Ok(DeploymentCreationOutcome::Duplicate {
                    deployment_id,
                    state,
                }) => {
                    info!(
                        project_id = project.id,
                        environment_id = environment.id,
                        deployment_id,
                        state,
                        commit = %job.commit,
                        "Git deployment already exists; skipping duplicate"
                    );
                    continue;
                }
                Ok(DeploymentCreationOutcome::Yielded {
                    repeated_deployment_id,
                    current_deployment_id,
                    newer_deployment_id,
                }) => {
                    log_yielded(
                        project.id,
                        environment.id,
                        repeated_deployment_id,
                        current_deployment_id,
                        newer_deployment_id,
                    );
                    continue;
                }
                Ok(DeploymentCreationOutcome::StaleRecovery {
                    source_deployment_id,
                    current_deployment_id,
                    newer_deployment_id,
                }) => {
                    info!(
                        project_id = project.id,
                        environment_id = environment.id,
                        source_deployment_id,
                        current_deployment_id = ?current_deployment_id,
                        newer_deployment_id = ?newer_deployment_id,
                        recovery_kind = "git",
                        "Skipping stale failover recovery generation"
                    );
                    continue;
                }
                Err(e) => {
                    error!(
                        "Failed to create deployment for project {} environment {}: {}",
                        project.id, environment.id, e
                    );
                    return Err(e);
                }
            };

        info!(
            "Created deployment {} for project {} environment {} from GitPushEvent",
            deployment.id, project.id, environment.id
        );

        // Only a deployment that was made counts: a refused or repeated one
        // deploys nothing. The deployment exists by now, so a failed
        // timestamp does not stop it; completing it writes the time again.
        let mut deployed_project: temps_entities::projects::ActiveModel = project.clone().into();
        deployed_project.last_deployment = sea_orm::Set(Some(Utc::now()));
        if let Err(e) = deployed_project.update(db.as_ref()).await {
            warn!(
                project_id = project.id,
                deployment_id = deployment.id,
                "Failed to update last_deployment: {e}"
            );
        }

        post_commit_events.push(Job::DeploymentCreated(temps_core::DeploymentCreatedJob {
            deployment_id: deployment.id,
            project_id: project.id,
            environment_id: environment.id,
            environment_name: environment.name.clone(),
            branch: job.branch.clone(),
            commit_sha: (!job.commit.is_empty()).then(|| job.commit.clone()),
        }));
        JobProcessorService::send_post_commit_events(&queue, post_commit_events).await;

        let create_jobs_result = workflow_planner
            .create_cleared_deployment_jobs(deployment.id, deploy_caller, &job.clearance)
            .await;
        let deployment_id = deployment.id;

        match create_jobs_result {
            Ok(created_jobs) => {
                info!(
                    "Created {} jobs for deployment {} from GitPushEvent",
                    created_jobs.len(),
                    deployment_id
                );

                // Gate check (optional — no-op when no gate is registered),
                // then transition to Running and execute the workflow.
                JobProcessorService::gate_check_then_run(
                    &db,
                    &workflow_executor,
                    &deployment_gate,
                    project.id,
                    &environment.name,
                    deployment_id,
                )
                .await?;
            }
            Err(job_error) => {
                let error_message = format!("{}", job_error);
                std::mem::drop(job_error);
                error!(
                    "Failed to create jobs for deployment {}: {}",
                    deployment_id, error_message
                );
                if let Err(update_err) = JobProcessorService::mark_failed(
                    &workflow_executor,
                    deployment_id,
                    error_message,
                )
                .await
                {
                    error!("Failed to update deployment status: {}", update_err);
                    return Err(update_err);
                }
            }
        }
    } // end for environment in environments
    Ok(())
}

fn log_yielded(
    project_id: i32,
    environment_id: i32,
    repeated_deployment_id: i32,
    current_deployment_id: Option<i32>,
    newer_deployment_id: Option<i32>,
) {
    info!(
        project_id,
        environment_id,
        repeated_deployment_id,
        ?current_deployment_id,
        ?newer_deployment_id,
        "Not repeating the running version: a newer deployment took over"
    );
}

/// Cancel all in-flight deployments for the given environment.
///
/// This implements "cancel-on-supersede": when a new deployment is triggered,
/// any currently pending/running deployments for the same environment are
/// cancelled so the newest push always wins. Cancellation is cooperative —
/// the workflow executor checks `DatabaseCancellationProvider::is_cancelled()`
/// between job batches and stops.
async fn cancel_in_flight_deployments(
    transaction: &DatabaseTransaction,
    project_id: i32,
    environment_id: i32,
    current_deployment_id: Option<i32>,
) -> Result<Vec<Job>, JobProcessorError> {
    use temps_entities::deployment_jobs;
    use temps_entities::types::JobStatus;

    let in_flight_query = deployments::Entity::find()
        .filter(deployments::Column::EnvironmentId.eq(environment_id))
        .filter(deployments::Column::ProjectId.eq(project_id))
        .filter(deployments::Column::State.is_in(supersede::SUPERSEDABLE_STATES));
    let in_flight_query = if let Some(current_deployment_id) = current_deployment_id {
        in_flight_query.filter(deployments::Column::Id.ne(current_deployment_id))
    } else {
        in_flight_query
    };
    let in_flight = in_flight_query.all(transaction).await.map_err(|error| {
        JobProcessorError::DeploymentCreationFailed {
            project_id,
            environment_id,
            operation: "query in-flight generations before superseding",
            reason: error.to_string(),
        }
    })?;

    if in_flight.is_empty() {
        return Ok(Vec::new());
    }

    info!(
        "Cancelling {} in-flight deployment(s) for environment {} (superseded by new push)",
        in_flight.len(),
        environment_id
    );

    let mut events = Vec::with_capacity(in_flight.len());
    for deployment in in_flight {
        let deployment_id = deployment.id;
        let environment_name = deployment.slug.clone();

        // Write cancellation message to any running job logs
        if let Ok(running_jobs) = deployment_jobs::Entity::find()
            .filter(deployment_jobs::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_jobs::Column::Status.eq(JobStatus::Running))
            .all(transaction)
            .await
        {
            for job in &running_jobs {
                debug!(
                    "Writing supersede cancellation to job {} log {}",
                    job.name, job.log_id
                );
            }
        }

        // Mark the deployment as cancelled, unless it ended since it was read.
        let superseded = supersede::cancel_if_in_flight(transaction, deployment_id)
            .await
            .map_err(|error| JobProcessorError::DeploymentCreationFailed {
                project_id,
                environment_id,
                operation: "cancel superseded generation before creating",
                reason: format!("deployment {deployment_id}: {error}"),
            })?;
        if !superseded {
            continue;
        }

        info!(
            "Cancelled deployment {} (superseded) for environment {}",
            deployment_id, environment_id
        );

        // Fire DeploymentCancelled event so notification systems can react
        events.push(Job::DeploymentCancelled(
            temps_core::DeploymentCancelledJob {
                deployment_id,
                project_id,
                environment_id,
                environment_name: environment_name.clone(),
            },
        ));
    }

    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::Utc;
    use mockall::mock;
    use sea_orm::{ActiveModelTrait, PaginatorTrait, Set};
    use temps_core::QueueError;
    use temps_deployment_logs::LogService;
    use temps_entities::preset::Preset;
    use temps_entities::upstream_config::UpstreamList;
    use temps_test_utils::TestDatabase;

    #[tokio::test]
    async fn test_acquire_failover_recovery_permit_ordinary_job_bypasses_occupied_slot() {
        // Arrange: a recovery already owns the sole failover slot.
        let semaphore = Arc::new(Semaphore::new(1));
        let recovery_permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("failover semaphore must be open");

        // Act: an ordinary deployment must not wait for or consume that slot.
        let ordinary_permit = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            JobProcessorService::acquire_failover_recovery_permit(
                semaphore.clone(),
                None,
                42,
                Some(7),
                "git",
            ),
        )
        .await
        .expect("ordinary job must return immediately")
        .expect("ordinary job must not fail");

        // Assert
        assert!(ordinary_permit.is_none());
        assert_eq!(semaphore.available_permits(), 0);
        drop(recovery_permit);
    }

    #[tokio::test]
    async fn test_acquire_failover_recovery_permit_serializes_recovery_jobs() {
        // Arrange: the first recovery acquires the only slot.
        let semaphore = Arc::new(Semaphore::new(1));
        let first_permit = JobProcessorService::acquire_failover_recovery_permit(
            semaphore.clone(),
            Some(99),
            42,
            Some(7),
            "git",
        )
        .await
        .expect("first recovery acquisition must succeed")
        .expect("recovery job must receive a permit");

        let second_acquisition = JobProcessorService::acquire_failover_recovery_permit(
            semaphore.clone(),
            Some(99),
            43,
            Some(8),
            "image",
        );
        tokio::pin!(second_acquisition);

        // Act + Assert: the second recovery remains pending while the first
        // owns the slot.
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                &mut second_acquisition,
            )
            .await
            .is_err(),
            "a second recovery must wait for the dedicated slot"
        );

        // Act: releasing the first permit unblocks the queued recovery.
        drop(first_permit);
        let second_permit = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            &mut second_acquisition,
        )
        .await
        .expect("second recovery must unblock after the first permit drops")
        .expect("second recovery acquisition must succeed")
        .expect("second recovery must receive the permit");

        // Assert
        assert_eq!(semaphore.available_permits(), 0);
        drop(second_permit);
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn test_gate_recheck_recovers_source_marker_and_reacquires_recovery_slot() {
        // Arrange: gate-blocked recovery deployments persist their source id in
        // context_vars while waiting for a later DeploymentGateRecheck job.
        let deployment = deployments::Model {
            id: 100,
            project_id: 42,
            environment_id: 7,
            slug: "gate-blocked-recovery".to_string(),
            state: "pending".to_string(),
            metadata: None,
            deploying_at: None,
            ready_at: None,
            started_at: None,
            finished_at: None,
            context_vars: Some(serde_json::json!({"recovery_of_deployment_id": 99})),
            branch_ref: Some("main".to_string()),
            tag_ref: None,
            commit_sha: Some("abc123".to_string()),
            commit_message: None,
            commit_author: None,
            commit_json: None,
            cancelled_reason: None,
            static_dir_location: None,
            screenshot_location: None,
            image_name: None,
            deployment_config: None,
            promoted_from_deployment_id: None,
            upload_request_id: None,
            docker_socket_mounted: false,
            runs_as_root: false,
            image_user: None,
            resolved_image: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let recovery_source = JobProcessorService::recovery_source(&deployment);
        assert_eq!(recovery_source, Some(99));

        let semaphore = Arc::new(Semaphore::new(1));
        let first_permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("first recovery owns the slot");
        let gate_recheck_acquisition = JobProcessorService::acquire_failover_recovery_permit(
            semaphore.clone(),
            recovery_source,
            deployment.project_id,
            Some(deployment.environment_id),
            "gate_recheck",
        );
        tokio::pin!(gate_recheck_acquisition);

        // Act + Assert: the recheck still behaves as recovery work and waits.
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(50),
            &mut gate_recheck_acquisition,
        )
        .await
        .is_err());

        drop(first_permit);
        let gate_recheck_permit = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            &mut gate_recheck_acquisition,
        )
        .await
        .expect("gate recheck must unblock when the recovery slot is released")
        .expect("gate recheck acquisition must succeed")
        .expect("gate recheck must reacquire the recovery permit");
        drop(gate_recheck_permit);
        assert_eq!(semaphore.available_permits(), 1);
    }

    fn create_test_config_service(db: Arc<DbConnection>) -> Arc<temps_config::ConfigService> {
        let server_config = Arc::new(
            temps_config::ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgresql://test".to_string(),
                None,
                Some("127.0.0.1:8000".to_string()),
            )
            .unwrap(),
        );
        Arc::new(temps_config::ConfigService::new(server_config, db))
    }

    fn create_test_dsn_service(db: Arc<DbConnection>) -> Arc<temps_error_tracking::DSNService> {
        Arc::new(temps_error_tracking::DSNService::new(db))
    }

    async fn database_integration_tests_available() -> bool {
        std::env::var_os("TEMPS_TEST_DATABASE_URL").is_some()
            || tokio::process::Command::new("docker")
                .arg("info")
                .output()
                .await
                .map(|output| output.status.success())
                .unwrap_or(false)
    }

    fn generation_model(
        project_id: i32,
        environment_id: i32,
        slug: &str,
        state: &str,
        commit: &str,
        created_at: chrono::DateTime<Utc>,
    ) -> deployments::ActiveModel {
        deployments::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            slug: Set(slug.to_string()),
            state: Set(state.to_string()),
            commit_sha: Set(Some(commit.to_string())),
            metadata: Set(Some(Default::default())),
            created_at: Set(created_at),
            updated_at: Set(created_at),
            ..Default::default()
        }
    }

    async fn set_current_deployment(db: &DbConnection, environment_id: i32, deployment_id: i32) {
        let environment = environments::Entity::find_by_id(environment_id)
            .one(db)
            .await
            .expect("query environment")
            .expect("environment exists");
        let mut active: environments::ActiveModel = environment.into();
        active.current_deployment_id = Set(Some(deployment_id));
        active.update(db).await.expect("set current deployment");
    }

    /// A recovery queued before its source was paused finds it paused when
    /// it runs: it creates nothing, so the pause holds.
    #[tokio::test]
    async fn test_create_deployment_recovery_of_a_paused_deployment_is_stale() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping paused recovery generation-fence test");
            return;
        }
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let source = generation_model(
            project_id,
            environment_id,
            "source",
            "paused",
            "source-commit",
            now,
        )
        .insert(db.as_ref())
        .await
        .expect("insert paused recovery source");
        set_current_deployment(db.as_ref(), environment_id, source.id).await;

        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            Some(source.id),
            DeploymentDuplicateKey::Commit("recovery-commit".to_string()),
            generation_model(
                project_id,
                environment_id,
                "paused-recovery",
                "pending",
                "recovery-commit",
                now + chrono::Duration::seconds(1),
            ),
        )
        .await
        .expect("paused recovery validation must succeed");

        match outcome {
            DeploymentCreationOutcome::StaleRecovery {
                source_deployment_id,
                current_deployment_id,
                newer_deployment_id,
            } => {
                assert_eq!(source_deployment_id, source.id);
                assert_eq!(current_deployment_id, Some(source.id));
                assert_eq!(newer_deployment_id, None);
            }
            _ => panic!("a paused source must make its recovery stale"),
        }
        let rows = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .all(db.as_ref())
            .await
            .expect("reload deployment generations");
        assert_eq!(rows.len(), 1, "a stale recovery creates no row");
        assert_eq!(rows[0].state, "paused");
    }

    /// A push that arrives after the repetition was asked for is not its to
    /// cancel, and neither is one that went live meanwhile its to undo.
    #[tokio::test]
    async fn a_repeated_deployment_yields_to_a_newer_one() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping the repeated deployment test");
            return;
        }
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let model = |slug: &str, state: &str| {
            generation_model(project_id, environment_id, slug, state, slug, now)
        };
        let serving = model("serving", "completed")
            .insert(db.as_ref())
            .await
            .expect("insert the serving deployment");
        set_current_deployment(db.as_ref(), environment_id, serving.id).await;
        let pushed = model("pushed", "running")
            .insert(db.as_ref())
            .await
            .expect("insert the pushed deployment");
        let repeat = |slug: &'static str| {
            JobProcessorService::create_cleared_deployment(
                db.as_ref(),
                project_id,
                environment_id,
                Replaces {
                    recovery_of: None,
                    only_while_current: Some(serving.id),
                },
                DeploymentDuplicateKey::Manual,
                model(slug, "pending"),
                &temps_core::QueuedClearance::Settled,
            )
        };
        let state = |id: i32| {
            let db = db.clone();
            async move {
                deployments::Entity::find_by_id(id)
                    .one(db.as_ref())
                    .await
                    .expect("reload a deployment")
                    .expect("deployment exists")
                    .state
            }
        };

        let outcome = repeat("while-pushing").await.expect("yielding succeeds");
        assert!(
            matches!(
                outcome,
                DeploymentCreationOutcome::Yielded { newer_deployment_id: Some(id), .. }
                    if id == pushed.id
            ),
            "the push is under way"
        );
        assert_eq!(state(pushed.id).await, "running");

        // The push failed: nothing else replaces what runs.
        let mut ended: deployments::ActiveModel = pushed.clone().into();
        ended.state = Set("failed".to_string());
        ended.update(db.as_ref()).await.expect("end the push");
        let outcome = repeat("after-a-failure").await.expect("creation succeeds");
        let DeploymentCreationOutcome::Created { deployment, .. } = outcome else {
            panic!("the serving version is the latest again");
        };

        // That one is live now, so the version before it must not come back.
        let mut live: deployments::ActiveModel = (*deployment).into();
        live.state = Set("completed".to_string());
        let live = live.update(db.as_ref()).await.expect("finish it");
        set_current_deployment(db.as_ref(), environment_id, live.id).await;
        let outcome = repeat("too-late").await.expect("yielding succeeds");
        assert!(matches!(
            outcome,
            DeploymentCreationOutcome::Yielded {
                newer_deployment_id: None,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn test_create_deployment_stale_recovery_preserves_newer_in_flight_generation() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping stale recovery generation-fence test");
            return;
        }

        // Arrange
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let source = generation_model(
            project_id,
            environment_id,
            "source",
            "completed",
            "source-commit",
            now,
        )
        .insert(db.as_ref())
        .await
        .expect("insert recovery source");
        set_current_deployment(db.as_ref(), environment_id, source.id).await;
        let newer = generation_model(
            project_id,
            environment_id,
            "manual-newer",
            "pending",
            "manual-commit",
            now + chrono::Duration::seconds(1),
        )
        .insert(db.as_ref())
        .await
        .expect("insert newer manual generation");

        // Act
        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            Some(source.id),
            DeploymentDuplicateKey::Commit("recovery-commit".to_string()),
            generation_model(
                project_id,
                environment_id,
                "stale-recovery",
                "pending",
                "recovery-commit",
                now + chrono::Duration::seconds(2),
            ),
        )
        .await
        .expect("stale recovery validation must succeed");

        // Assert
        match outcome {
            DeploymentCreationOutcome::StaleRecovery {
                source_deployment_id,
                current_deployment_id,
                newer_deployment_id,
            } => {
                assert_eq!(source_deployment_id, source.id);
                assert_eq!(current_deployment_id, Some(source.id));
                assert_eq!(newer_deployment_id, Some(newer.id));
            }
            _ => panic!("newer in-flight work must make recovery stale"),
        }
        let rows = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .all(db.as_ref())
            .await
            .expect("reload deployment generations");
        assert_eq!(rows.len(), 2, "stale recovery must not create a row");
        assert_eq!(
            rows.iter().find(|row| row.id == source.id).unwrap().state,
            "completed"
        );
        assert_eq!(
            rows.iter().find(|row| row.id == newer.id).unwrap().state,
            "pending",
            "stale recovery must not cancel newer work"
        );
    }

    #[tokio::test]
    async fn test_recovery_with_source_commit_creates_new_generation_instead_of_duplicate() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping recovery commit self-duplicate test");
            return;
        }

        // Arrange: the recovery rebuilds the exact commit of the currently
        // routed running deployment.
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let source = generation_model(
            project_id,
            environment_id,
            "source",
            "running",
            "same-commit",
            now,
        )
        .insert(db.as_ref())
        .await
        .expect("insert routed recovery source");
        set_current_deployment(db.as_ref(), environment_id, source.id).await;

        // Act
        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            Some(source.id),
            DeploymentDuplicateKey::Commit("same-commit".to_string()),
            generation_model(
                project_id,
                environment_id,
                "recovery",
                "pending",
                "same-commit",
                now,
            ),
        )
        .await
        .expect("create recovery generation");

        // Assert
        let recovery = match outcome {
            DeploymentCreationOutcome::Created {
                deployment,
                cancellation_events,
            } => {
                assert!(cancellation_events.is_empty());
                deployment
            }
            DeploymentCreationOutcome::Duplicate { deployment_id, .. } => panic!(
                "routed source deployment {deployment_id} must not self-match duplicate detection"
            ),
            DeploymentCreationOutcome::StaleRecovery { .. }
            | DeploymentCreationOutcome::Yielded { .. } => {
                panic!("current recovery source must not be stale")
            }
        };
        assert_ne!(recovery.id, source.id);
        assert_eq!(recovery.state, "pending");
        assert_eq!(recovery.commit_sha.as_deref(), Some("same-commit"));
        let source = deployments::Entity::find_by_id(source.id)
            .one(db.as_ref())
            .await
            .expect("reload source")
            .expect("source exists");
        assert_eq!(source.state, "running");
    }

    #[tokio::test]
    async fn test_recovery_with_source_image_creates_new_generation_instead_of_duplicate() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping recovery image self-duplicate test");
            return;
        }

        // Arrange: image recovery intentionally deploys the exact immutable
        // image already associated with the currently routed source.
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let image_ref = "registry.example/app:immutable";
        let mut source_model = generation_model(
            project_id,
            environment_id,
            "source",
            "running",
            "source-commit",
            now,
        );
        source_model.image_name = Set(Some(image_ref.to_string()));
        let source = source_model
            .insert(db.as_ref())
            .await
            .expect("insert routed recovery source");
        set_current_deployment(db.as_ref(), environment_id, source.id).await;
        let mut recovery_model = generation_model(
            project_id,
            environment_id,
            "recovery",
            "pending",
            "recovery-commit",
            now,
        );
        recovery_model.image_name = Set(Some(image_ref.to_string()));

        // Act
        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            Some(source.id),
            DeploymentDuplicateKey::Image(image_ref.to_string()),
            recovery_model,
        )
        .await
        .expect("create image recovery generation");

        // Assert
        let recovery = match outcome {
            DeploymentCreationOutcome::Created {
                deployment,
                cancellation_events,
            } => {
                assert!(cancellation_events.is_empty());
                deployment
            }
            DeploymentCreationOutcome::Duplicate { deployment_id, .. } => panic!(
                "routed source deployment {deployment_id} must not self-match duplicate detection"
            ),
            DeploymentCreationOutcome::StaleRecovery { .. }
            | DeploymentCreationOutcome::Yielded { .. } => {
                panic!("current recovery source must not be stale")
            }
        };
        assert_ne!(recovery.id, source.id);
        assert_eq!(recovery.state, "pending");
        assert_eq!(recovery.image_name.as_deref(), Some(image_ref));
        let source = deployments::Entity::find_by_id(source.id)
            .one(db.as_ref())
            .await
            .expect("reload source")
            .expect("source exists");
        assert_eq!(source.state, "running");
    }

    #[test]
    fn source_bundle_lineage_copies_only_the_uploaded_source() {
        let uploaded = DeploymentMetadata {
            source_bundle_id: Some(7),
            source_bundle_path: Some("source-bundles/app/source.zip".to_string()),
            source_bundle_content_type: Some("application/zip".to_string()),
            deployment_source_type: Some(temps_entities::source_type::SourceType::UploadedSource),
            external_image_ref: Some("registry.example/app:built".to_string()),
            static_bundle_path: Some("static-bundles/app.tar.gz".to_string()),
            ..Default::default()
        };

        let (metadata, path) = source_bundle_lineage(Some(&uploaded)).expect("bundle lineage");

        assert_eq!(path, "source-bundles/app/source.zip");
        assert_eq!(
            metadata,
            DeploymentMetadata {
                source_bundle_id: Some(7),
                source_bundle_path: Some(path.clone()),
                source_bundle_content_type: Some("application/zip".to_string()),
                deployment_source_type: Some(
                    temps_entities::source_type::SourceType::UploadedSource
                ),
                ..Default::default()
            },
            "only the uploaded source is carried into the rebuild"
        );

        assert!(source_bundle_lineage(Some(&DeploymentMetadata::default())).is_none());
        let blank = DeploymentMetadata {
            source_bundle_path: Some("  ".to_string()),
            ..Default::default()
        };
        assert!(source_bundle_lineage(Some(&blank)).is_none());
        assert!(source_bundle_lineage(None).is_none());
    }

    #[tokio::test]
    async fn test_in_flight_redeploy_of_the_same_source_bundle_is_a_duplicate() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping source bundle duplicate regression test");
            return;
        }

        // Arrange: a drain already queued a rebuild of this bundle.
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let bundle_path = "source-bundles/app/source.zip";
        let bundle_metadata = |path: &str| DeploymentMetadata {
            source_bundle_path: Some(path.to_string()),
            ..Default::default()
        };
        let mut routed =
            generation_model(project_id, environment_id, "routed", "completed", "a", now);
        routed.metadata = Set(Some(bundle_metadata(bundle_path)));
        let routed = routed.insert(db.as_ref()).await.expect("insert routed");
        set_current_deployment(db.as_ref(), environment_id, routed.id).await;
        let mut in_flight = generation_model(
            project_id,
            environment_id,
            "in-flight-rebuild",
            "pending",
            "b",
            now + chrono::Duration::seconds(1),
        );
        in_flight.metadata = Set(Some(bundle_metadata(bundle_path)));
        let in_flight = in_flight
            .insert(db.as_ref())
            .await
            .expect("insert in-flight");

        // Act: the same bundle again, then a different bundle.
        let mut again = generation_model(
            project_id,
            environment_id,
            "second-rebuild",
            "pending",
            "c",
            now + chrono::Duration::seconds(2),
        );
        again.metadata = Set(Some(bundle_metadata(bundle_path)));
        let duplicate = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::SourceBundle(bundle_path.to_string()),
            again,
        )
        .await
        .expect("fence same bundle");
        let mut other = generation_model(
            project_id,
            environment_id,
            "other-bundle",
            "pending",
            "d",
            now + chrono::Duration::seconds(3),
        );
        other.metadata = Set(Some(bundle_metadata("source-bundles/app/other.zip")));
        let created = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::SourceBundle("source-bundles/app/other.zip".to_string()),
            other,
        )
        .await
        .expect("fence other bundle");

        // Assert: the completed routed generation never matches; the
        // in-flight rebuild does.
        match duplicate {
            DeploymentCreationOutcome::Duplicate { deployment_id, .. } => {
                assert_eq!(deployment_id, in_flight.id)
            }
            _ => panic!("a second rebuild of an in-flight bundle must be a duplicate"),
        }
        assert!(matches!(created, DeploymentCreationOutcome::Created { .. }));
    }

    /// Two durable jobs for the same uploaded source (a concurrent drain, or
    /// a retried partial drain) carry different job ids. The second must find
    /// the first one's in-flight rebuild instead of cancelling it.
    #[tokio::test]
    async fn test_second_durable_job_for_an_in_flight_source_bundle_is_a_duplicate() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping durable source bundle duplicate test");
            return;
        }

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let bundle_path = "source-bundles/app/source.zip";
        let bundle_generation = |slug: &str, offset: i64| {
            let mut model = generation_model(
                project_id,
                environment_id,
                slug,
                "pending",
                slug,
                now + chrono::Duration::seconds(offset),
            );
            model.metadata = Set(Some(DeploymentMetadata {
                source_bundle_path: Some(bundle_path.to_string()),
                ..Default::default()
            }));
            model
        };

        let first = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::DurableSourceBundle {
                job_id: uuid::Uuid::new_v4(),
                bundle_path: bundle_path.to_string(),
            },
            bundle_generation("first-drain", 0),
        )
        .await
        .expect("fence first drain job");
        let DeploymentCreationOutcome::Created { deployment, .. } = first else {
            panic!("the first rebuild of the source bundle must be created");
        };

        let second = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::DurableSourceBundle {
                job_id: uuid::Uuid::new_v4(),
                bundle_path: bundle_path.to_string(),
            },
            bundle_generation("second-drain", 1),
        )
        .await
        .expect("fence second drain job");

        match second {
            DeploymentCreationOutcome::Duplicate { deployment_id, .. } => {
                assert_eq!(deployment_id, deployment.id)
            }
            _ => panic!("a second durable job for an in-flight bundle must be a duplicate"),
        }
        let first_state = deployments::Entity::find_by_id(deployment.id)
            .one(db.as_ref())
            .await
            .expect("reload first rebuild")
            .expect("first rebuild exists")
            .state;
        assert_eq!(first_state, "pending", "the first rebuild is not cancelled");
    }

    #[tokio::test]
    async fn test_ordinary_explicit_image_redeploy_same_image_creates_and_supersedes_in_flight() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping explicit image redeploy regression test");
            return;
        }

        // Arrange: a different deployment is currently routed while an
        // explicit image deployment using the requested image is still in
        // flight. Re-requesting that image is intentional, not a duplicate.
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let routed = generation_model(
            project_id,
            environment_id,
            "routed",
            "running",
            "routed-commit",
            now,
        )
        .insert(db.as_ref())
        .await
        .expect("insert routed deployment");
        set_current_deployment(db.as_ref(), environment_id, routed.id).await;

        let image_ref = "registry.example/app:immutable";
        let mut obsolete_model = generation_model(
            project_id,
            environment_id,
            "obsolete-image-deployment",
            "pending",
            "obsolete-image-request",
            now + chrono::Duration::seconds(1),
        );
        obsolete_model.image_name = Set(Some(image_ref.to_string()));
        let obsolete = obsolete_model
            .insert(db.as_ref())
            .await
            .expect("insert in-flight image deployment");
        let mut requested_model = generation_model(
            project_id,
            environment_id,
            "explicit-image-redeploy",
            "pending",
            "new-image-request",
            now + chrono::Duration::seconds(2),
        );
        requested_model.image_name = Set(Some(image_ref.to_string()));

        // Act
        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::Image(image_ref.to_string()),
            requested_model,
        )
        .await
        .expect("create explicit image redeploy");

        // Assert: a fresh generation wins and the older non-routed work is
        // superseded even though both rows reference the same image.
        let created = match outcome {
            DeploymentCreationOutcome::Created {
                deployment,
                cancellation_events,
            } => {
                assert_eq!(cancellation_events.len(), 1);
                match &cancellation_events[0] {
                    Job::DeploymentCancelled(event) => {
                        assert_eq!(event.deployment_id, obsolete.id)
                    }
                    other => panic!("unexpected cancellation event: {other:?}"),
                }
                deployment
            }
            DeploymentCreationOutcome::Duplicate { deployment_id, .. } => panic!(
                "explicit image redeploy must create a fresh generation, not reuse {deployment_id}"
            ),
            DeploymentCreationOutcome::StaleRecovery { .. }
            | DeploymentCreationOutcome::Yielded { .. } => {
                panic!("ordinary image redeploy cannot be stale recovery")
            }
        };
        assert_ne!(created.id, obsolete.id);
        assert_eq!(created.state, "pending");
        assert_eq!(created.image_name.as_deref(), Some(image_ref));

        let obsolete = deployments::Entity::find_by_id(obsolete.id)
            .one(db.as_ref())
            .await
            .expect("reload superseded image deployment")
            .expect("superseded image deployment exists");
        assert_eq!(obsolete.state, "cancelled");
        assert_eq!(
            obsolete.cancelled_reason.as_deref(),
            Some("Superseded by a newer deployment for this environment")
        );
        let routed = deployments::Entity::find_by_id(routed.id)
            .one(db.as_ref())
            .await
            .expect("reload routed deployment")
            .expect("routed deployment exists");
        assert_eq!(routed.state, "running");
    }

    #[tokio::test]
    async fn test_manual_git_receipt_replay_is_idempotent_and_new_request_redeploys() {
        if !database_integration_tests_available().await {
            return;
        }
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref()).await.unwrap();
        let make = |request_id: uuid::Uuid| {
            let mut model = generation_model(
                project_id,
                environment_id,
                "request",
                "pending",
                "same-commit",
                Utc::now(),
            );
            model.context_vars = Set(Some(serde_json::json!({"durable_job_id": request_id})));
            model
        };
        let request_id = uuid::Uuid::new_v4();
        let (a, b) = tokio::join!(
            JobProcessorService::create_deployment_with_generation_fence(
                db.as_ref(),
                project_id,
                environment_id,
                None,
                DeploymentDuplicateKey::DurableCommand(request_id),
                make(request_id)
            ),
            JobProcessorService::create_deployment_with_generation_fence(
                db.as_ref(),
                project_id,
                environment_id,
                None,
                DeploymentDuplicateKey::DurableCommand(request_id),
                make(request_id)
            ),
        );
        let mut created = None;
        let mut duplicate = None;
        for outcome in [a.unwrap(), b.unwrap()] {
            match outcome {
                DeploymentCreationOutcome::Created { deployment, .. } => {
                    created = Some(deployment.id)
                }
                DeploymentCreationOutcome::Duplicate { deployment_id, .. } => {
                    duplicate = Some(deployment_id)
                }
                _ => panic!("not a recovery request"),
            }
        }
        assert_eq!(created, duplicate);
        let first = deployments::Entity::find_by_id(created.unwrap())
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.state, "pending");
        let next_id = uuid::Uuid::new_v4();
        assert!(matches!(
            JobProcessorService::create_deployment_with_generation_fence(
                db.as_ref(),
                project_id,
                environment_id,
                None,
                DeploymentDuplicateKey::DurableCommand(next_id),
                make(next_id)
            )
            .await
            .unwrap(),
            DeploymentCreationOutcome::Created { .. }
        ));
    }

    #[tokio::test]
    async fn test_manual_git_same_commit_creates_new_generation() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping manual Git redeployment regression test");
            return;
        }
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let existing = generation_model(
            project_id,
            environment_id,
            "existing",
            "running",
            "same-commit",
            now,
        )
        .insert(db.as_ref())
        .await
        .expect("insert existing deployment");
        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::Manual,
            generation_model(
                project_id,
                environment_id,
                "manual",
                "pending",
                "same-commit",
                now + chrono::Duration::seconds(1),
            ),
        )
        .await
        .expect("create explicit redeployment");
        match outcome {
            DeploymentCreationOutcome::Created { deployment, .. } => {
                assert_ne!(deployment.id, existing.id)
            }
            _ => panic!("explicit redeploy must create a new generation"),
        }
        let obsolete = deployments::Entity::find_by_id(existing.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(obsolete.state, "cancelled");
    }

    #[tokio::test]
    async fn test_ordinary_git_same_commit_remains_deduplicated() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping ordinary Git deduplication regression test");
            return;
        }

        // Arrange: a Git delivery for this commit is already pending and is
        // not the currently routed deployment.
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let routed = generation_model(
            project_id,
            environment_id,
            "routed",
            "running",
            "routed-commit",
            now,
        )
        .insert(db.as_ref())
        .await
        .expect("insert routed deployment");
        set_current_deployment(db.as_ref(), environment_id, routed.id).await;
        let existing = generation_model(
            project_id,
            environment_id,
            "existing-git-delivery",
            "pending",
            "same-commit",
            now + chrono::Duration::seconds(1),
        )
        .insert(db.as_ref())
        .await
        .expect("insert pending Git deployment");

        // Act
        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::Commit("same-commit".to_string()),
            generation_model(
                project_id,
                environment_id,
                "duplicate-git-delivery",
                "pending",
                "same-commit",
                now + chrono::Duration::seconds(2),
            ),
        )
        .await
        .expect("deduplicate ordinary Git delivery");

        // Assert
        match outcome {
            DeploymentCreationOutcome::Duplicate {
                deployment_id,
                state,
            } => {
                assert_eq!(deployment_id, existing.id);
                assert_eq!(state, "pending");
            }
            DeploymentCreationOutcome::Created { deployment, .. } => panic!(
                "ordinary Git same-commit delivery must reuse {}, created {}",
                existing.id, deployment.id
            ),
            DeploymentCreationOutcome::StaleRecovery { .. }
            | DeploymentCreationOutcome::Yielded { .. } => {
                panic!("ordinary Git delivery cannot be stale recovery")
            }
        }
        let rows = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .all(db.as_ref())
            .await
            .expect("reload environment deployments");
        assert_eq!(rows.len(), 2, "deduplication must not insert a new row");
        let existing = rows
            .iter()
            .find(|deployment| deployment.id == existing.id)
            .expect("existing Git deployment remains");
        assert_eq!(existing.state, "pending");
        let routed = rows
            .iter()
            .find(|deployment| deployment.id == routed.id)
            .expect("routed deployment remains");
        assert_eq!(routed.state, "running");
    }

    #[tokio::test]
    async fn test_interrupted_durable_image_delivery_creates_fresh_generation() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping interrupted durable replay regression test");
            return;
        }

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let durable_job_id = uuid::Uuid::new_v4();
        let now = Utc::now();
        let mut interrupted = generation_model(
            project_id,
            environment_id,
            "interrupted-durable-image",
            "cancelled",
            "durable-image-request",
            now,
        );
        interrupted.cancelled_reason = Set(Some(SERVER_RESTART_CANCELLED_REASON.to_string()));
        interrupted.context_vars = Set(Some(serde_json::json!({
            "durable_job_id": durable_job_id,
        })));
        let interrupted = interrupted
            .insert(db.as_ref())
            .await
            .expect("insert interrupted durable deployment");

        let mut replay = generation_model(
            project_id,
            environment_id,
            "replayed-durable-image",
            "pending",
            "durable-image-request",
            now,
        );
        replay.context_vars = Set(Some(serde_json::json!({
            "durable_job_id": durable_job_id,
        })));
        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::DurableCommand(durable_job_id),
            replay,
        )
        .await
        .expect("replay interrupted durable deployment");

        let replayed = match outcome {
            DeploymentCreationOutcome::Created { deployment, .. } => deployment,
            DeploymentCreationOutcome::Duplicate {
                deployment_id,
                state,
            } => {
                panic!("interrupted deployment {deployment_id} in {state} must not consume replay")
            }
            DeploymentCreationOutcome::StaleRecovery { .. }
            | DeploymentCreationOutcome::Yielded { .. } => {
                panic!("ordinary durable replay cannot be stale recovery")
            }
        };
        assert_ne!(replayed.id, interrupted.id);
        assert_eq!(replayed.state, "pending");
        let mut second_replay = generation_model(
            project_id,
            environment_id,
            "second-replayed-durable-image",
            "pending",
            "durable-image-request",
            now,
        );
        second_replay.context_vars = Set(Some(serde_json::json!({
            "durable_job_id": durable_job_id,
        })));
        let second_outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::DurableCommand(durable_job_id),
            second_replay,
        )
        .await
        .expect("deduplicate second replay against active retry");
        match second_outcome {
            DeploymentCreationOutcome::Duplicate {
                deployment_id,
                state,
            } => {
                assert_eq!(deployment_id, replayed.id);
                assert_eq!(state, "pending");
            }
            DeploymentCreationOutcome::Created { deployment, .. } => panic!(
                "active durable retry must prevent a second workflow, created {}",
                deployment.id
            ),
            DeploymentCreationOutcome::StaleRecovery { .. }
            | DeploymentCreationOutcome::Yielded { .. } => {
                panic!("ordinary durable replay cannot be stale recovery")
            }
        }
        let rows = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .all(db.as_ref())
            .await
            .expect("load durable deployment attempts");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter()
                .find(|deployment| deployment.id == interrupted.id)
                .expect("interrupted attempt remains as history")
                .state,
            "cancelled"
        );
    }

    /// A job killed by a control-plane restart did not finish, so reconcile
    /// must close it as `Failure`. `Success` here told every status reader that
    /// an interrupted deployment step had completed.
    #[tokio::test]
    async fn test_reconcile_closes_interrupted_jobs_as_failed() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping interrupted job reconcile test");
            return;
        }

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let deployment = generation_model(
            project_id,
            environment_id,
            "interrupted",
            "running",
            "interrupted-commit",
            Utc::now(),
        )
        .insert(db.as_ref())
        .await
        .expect("insert running deployment");

        let insert_job = |job_id: &'static str, status: JobStatus, error: Option<&'static str>| {
            temps_entities::deployment_jobs::ActiveModel {
                deployment_id: Set(deployment.id),
                job_id: Set(job_id.to_string()),
                job_type: Set("BuildImageJob".to_string()),
                name: Set(job_id.to_string()),
                log_id: Set(format!("reconcile-{job_id}")),
                status: Set(status),
                error_message: Set(error.map(str::to_string)),
                ..Default::default()
            }
            .insert(db.as_ref())
        };
        let running = insert_job("running", JobStatus::Running, None)
            .await
            .expect("insert running job");
        let running_with_error = insert_job(
            "running_with_error",
            JobStatus::Running,
            Some("the job's own failure"),
        )
        .await
        .expect("insert running job with an error");
        let finished = insert_job("finished", JobStatus::Success, None)
            .await
            .expect("insert finished job");
        let pending = insert_job("pending", JobStatus::Pending, None)
            .await
            .expect("insert pending job");

        JobProcessorService::reconcile_interrupted_workflows(db.as_ref())
            .await
            .expect("reconcile interrupted workflows");

        let reload =
            |id: i32| temps_entities::deployment_jobs::Entity::find_by_id(id).one(db.as_ref());

        let running = reload(running.id)
            .await
            .expect("reload running job")
            .expect("running job still exists");
        assert_eq!(running.status, JobStatus::Failure);
        assert!(running.finished_at.is_some());
        assert_eq!(
            running.error_message.as_deref(),
            Some(CONTROL_PLANE_RESTART_JOB_REASON)
        );

        let running_with_error = reload(running_with_error.id)
            .await
            .expect("reload running job with an error")
            .expect("running job with an error still exists");
        assert_eq!(running_with_error.status, JobStatus::Failure);
        assert_eq!(
            running_with_error.error_message.as_deref(),
            Some("the job's own failure"),
            "an error the job recorded itself must survive the reconcile"
        );

        let finished = reload(finished.id)
            .await
            .expect("reload finished job")
            .expect("finished job still exists");
        assert_eq!(finished.status, JobStatus::Success);
        assert_eq!(finished.error_message, None);

        let pending = reload(pending.id)
            .await
            .expect("reload pending job")
            .expect("pending job still exists");
        assert_eq!(pending.status, JobStatus::Pending);
        assert_eq!(pending.finished_at, None);

        let deployment = deployments::Entity::find_by_id(deployment.id)
            .one(db.as_ref())
            .await
            .expect("reload deployment")
            .expect("deployment still exists");
        assert_eq!(deployment.state, "failed");
        assert_eq!(
            deployment.cancelled_reason.as_deref(),
            Some(CONTROL_PLANE_RESTART_FAILED_REASON)
        );
    }

    #[tokio::test]
    async fn test_failed_restart_durable_image_delivery_creates_fresh_generation() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping failed durable replay regression test");
            return;
        }

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let durable_job_id = uuid::Uuid::new_v4();
        let now = Utc::now();
        let mut interrupted = generation_model(
            project_id,
            environment_id,
            "failed-durable-image",
            "failed",
            "durable-image-request",
            now,
        );
        interrupted.cancelled_reason = Set(Some(CONTROL_PLANE_RESTART_FAILED_REASON.to_string()));
        interrupted.context_vars = Set(Some(serde_json::json!({
            "durable_job_id": durable_job_id,
        })));
        let interrupted = interrupted
            .insert(db.as_ref())
            .await
            .expect("insert failed durable deployment");
        let mut replay = generation_model(
            project_id,
            environment_id,
            "replayed-failed-durable-image",
            "pending",
            "durable-image-request",
            now,
        );
        replay.context_vars = Set(Some(serde_json::json!({
            "durable_job_id": durable_job_id,
        })));

        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::DurableCommand(durable_job_id),
            replay,
        )
        .await
        .expect("replay failed restart deployment");

        match outcome {
            DeploymentCreationOutcome::Created { deployment, .. } => {
                assert_ne!(deployment.id, interrupted.id);
                assert_eq!(deployment.state, "pending");
            }
            DeploymentCreationOutcome::Duplicate {
                deployment_id,
                state,
            } => panic!(
                "restart-failed deployment {deployment_id} in {state} must not consume replay"
            ),
            DeploymentCreationOutcome::StaleRecovery { .. }
            | DeploymentCreationOutcome::Yielded { .. } => {
                panic!("ordinary durable replay cannot be stale recovery")
            }
        }
    }

    #[tokio::test]
    async fn test_interrupted_durable_replay_does_not_supersede_newer_generation() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping stale durable replay regression test");
            return;
        }

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        // `paused` is an operator-controlled healthy generation and must be
        // preserved just like active or successfully completed work.
        for blocking_state in ["pending", "completed", "deployed", "paused"] {
            deployments::Entity::delete_many()
                .filter(deployments::Column::EnvironmentId.eq(environment_id))
                .exec(db.as_ref())
                .await
                .expect("clear prior blocking-state fixture");
            let durable_job_id = uuid::Uuid::new_v4();
            let now = Utc::now();
            let mut interrupted = generation_model(
                project_id,
                environment_id,
                "interrupted-old-command",
                "cancelled",
                "old-command",
                now,
            );
            interrupted.cancelled_reason = Set(Some(SERVER_RESTART_CANCELLED_REASON.to_string()));
            interrupted.context_vars = Set(Some(serde_json::json!({
                "durable_job_id": durable_job_id,
            })));
            interrupted
                .insert(db.as_ref())
                .await
                .expect("insert interrupted old command");
            let newer = generation_model(
                project_id,
                environment_id,
                "newer-manual-generation",
                blocking_state,
                "newer-command",
                now + chrono::Duration::seconds(1),
            )
            .insert(db.as_ref())
            .await
            .expect("insert newer generation");
            let mut replay = generation_model(
                project_id,
                environment_id,
                "stale-command-replay",
                "pending",
                "old-command",
                now,
            );
            replay.context_vars = Set(Some(serde_json::json!({
                "durable_job_id": durable_job_id,
            })));

            let outcome = JobProcessorService::create_deployment_with_generation_fence(
                db.as_ref(),
                project_id,
                environment_id,
                None,
                DeploymentDuplicateKey::DurableCommand(durable_job_id),
                replay,
            )
            .await
            .expect("reject stale durable replay");

            match outcome {
                DeploymentCreationOutcome::Duplicate {
                    deployment_id,
                    state,
                } => {
                    assert_eq!(deployment_id, newer.id);
                    assert_eq!(state, blocking_state);
                }
                DeploymentCreationOutcome::Created { deployment, .. } => panic!(
                    "stale durable command must not supersede newer {blocking_state} generation {}, created {}",
                    newer.id, deployment.id
                ),
                DeploymentCreationOutcome::StaleRecovery { .. }
            | DeploymentCreationOutcome::Yielded { .. } => {
                    panic!("ordinary durable replay cannot be failover recovery")
                }
            }
        }
    }

    #[tokio::test]
    async fn test_terminal_newer_generation_does_not_consume_interrupted_replay() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping terminal generation replay regression test");
            return;
        }

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");

        for terminal_state in ["failed", "cancelled", "stopped"] {
            deployments::Entity::delete_many()
                .filter(deployments::Column::EnvironmentId.eq(environment_id))
                .exec(db.as_ref())
                .await
                .expect("clear prior terminal-state fixture");
            let durable_job_id = uuid::Uuid::new_v4();
            let now = Utc::now();
            let mut interrupted = generation_model(
                project_id,
                environment_id,
                "interrupted-old-command",
                "cancelled",
                "old-command",
                now,
            );
            interrupted.cancelled_reason = Set(Some(SERVER_RESTART_CANCELLED_REASON.to_string()));
            interrupted.context_vars = Set(Some(serde_json::json!({
                "durable_job_id": durable_job_id,
            })));
            let interrupted = interrupted
                .insert(db.as_ref())
                .await
                .expect("insert interrupted old command");
            generation_model(
                project_id,
                environment_id,
                "newer-terminal-generation",
                terminal_state,
                "newer-command",
                now + chrono::Duration::seconds(1),
            )
            .insert(db.as_ref())
            .await
            .expect("insert newer terminal generation");
            let mut replay = generation_model(
                project_id,
                environment_id,
                "resumed-old-command",
                "pending",
                "old-command",
                now,
            );
            replay.context_vars = Set(Some(serde_json::json!({
                "durable_job_id": durable_job_id,
            })));

            let outcome = JobProcessorService::create_deployment_with_generation_fence(
                db.as_ref(),
                project_id,
                environment_id,
                None,
                DeploymentDuplicateKey::DurableCommand(durable_job_id),
                replay,
            )
            .await
            .expect("resume interrupted command past terminal newer generation");

            match outcome {
                DeploymentCreationOutcome::Created { deployment, .. } => {
                    assert_ne!(deployment.id, interrupted.id);
                    assert_eq!(deployment.state, "pending");
                }
                DeploymentCreationOutcome::Duplicate {
                    deployment_id,
                    state,
                } => panic!(
                    "newer {terminal_state} deployment {deployment_id} in {state} must not consume interrupted replay"
                ),
                DeploymentCreationOutcome::StaleRecovery { .. }
            | DeploymentCreationOutcome::Yielded { .. } => {
                    panic!("ordinary durable replay cannot be failover recovery")
                }
            }
        }
    }

    #[tokio::test]
    async fn test_completed_durable_image_delivery_remains_deduplicated() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping completed durable replay regression test");
            return;
        }

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let durable_job_id = uuid::Uuid::new_v4();
        let now = Utc::now();
        let mut completed = generation_model(
            project_id,
            environment_id,
            "completed-durable-image",
            "completed",
            "durable-image-request",
            now,
        );
        completed.context_vars = Set(Some(serde_json::json!({
            "durable_job_id": durable_job_id,
        })));
        let completed = completed
            .insert(db.as_ref())
            .await
            .expect("insert completed durable deployment");

        let mut duplicate = generation_model(
            project_id,
            environment_id,
            "duplicate-durable-image",
            "pending",
            "durable-image-request",
            now,
        );
        duplicate.context_vars = Set(Some(serde_json::json!({
            "durable_job_id": durable_job_id,
        })));
        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::DurableCommand(durable_job_id),
            duplicate,
        )
        .await
        .expect("deduplicate completed durable deployment");

        match outcome {
            DeploymentCreationOutcome::Duplicate {
                deployment_id,
                state,
            } => {
                assert_eq!(deployment_id, completed.id);
                assert_eq!(state, "completed");
            }
            DeploymentCreationOutcome::Created { deployment, .. } => panic!(
                "completed durable delivery must be reused, created {}",
                deployment.id
            ),
            DeploymentCreationOutcome::StaleRecovery { .. }
            | DeploymentCreationOutcome::Yielded { .. } => {
                panic!("ordinary durable replay cannot be stale recovery")
            }
        }
        let count = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .count(db.as_ref())
            .await
            .expect("count durable deployment attempts");
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn test_create_deployment_manual_generation_supersedes_recovery_normally() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping recovery then manual supersession test");
            return;
        }

        // Arrange
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let source = generation_model(
            project_id,
            environment_id,
            "source",
            "completed",
            "source-commit",
            now,
        )
        .insert(db.as_ref())
        .await
        .expect("insert recovery source");
        set_current_deployment(db.as_ref(), environment_id, source.id).await;

        let recovery = match JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            Some(source.id),
            DeploymentDuplicateKey::Commit("recovery-commit".to_string()),
            generation_model(
                project_id,
                environment_id,
                "recovery",
                "pending",
                "recovery-commit",
                now,
            ),
        )
        .await
        .expect("create recovery generation")
        {
            DeploymentCreationOutcome::Created { deployment, .. } => deployment,
            _ => panic!("first recovery must create a generation"),
        };

        // Act: ordinary/manual work participates in the normal newest-wins path.
        let manual = match JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::Commit("manual-commit".to_string()),
            generation_model(
                project_id,
                environment_id,
                "manual",
                "pending",
                "manual-commit",
                now,
            ),
        )
        .await
        .expect("create manual generation")
        {
            DeploymentCreationOutcome::Created { deployment, .. } => deployment,
            _ => panic!("manual work must create a generation"),
        };

        // Assert
        let recovery = deployments::Entity::find_by_id(recovery.id)
            .one(db.as_ref())
            .await
            .expect("reload recovery")
            .expect("recovery row exists");
        assert_eq!(recovery.state, "cancelled");
        assert_eq!(
            recovery.cancelled_reason.as_deref(),
            Some("Superseded by a newer deployment for this environment")
        );
        let manual = deployments::Entity::find_by_id(manual.id)
            .one(db.as_ref())
            .await
            .expect("reload manual generation")
            .expect("manual generation exists");
        assert_eq!(manual.state, "pending");
    }

    #[tokio::test]
    async fn test_create_deployment_supersession_preserves_current_routed_generation() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping routed generation supersession test");
            return;
        }

        // Arrange: a running deployment is currently routed while an unrelated
        // pending generation is also in flight.
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let routed = generation_model(
            project_id,
            environment_id,
            "routed",
            "running",
            "routed-commit",
            now,
        )
        .insert(db.as_ref())
        .await
        .expect("insert routed deployment");
        set_current_deployment(db.as_ref(), environment_id, routed.id).await;
        let obsolete = generation_model(
            project_id,
            environment_id,
            "obsolete-pending",
            "pending",
            "obsolete-commit",
            now + chrono::Duration::seconds(1),
        )
        .insert(db.as_ref())
        .await
        .expect("insert obsolete pending deployment");

        // Act
        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            None,
            DeploymentDuplicateKey::Commit("new-manual-commit".to_string()),
            generation_model(
                project_id,
                environment_id,
                "new-manual",
                "pending",
                "new-manual-commit",
                now + chrono::Duration::seconds(2),
            ),
        )
        .await
        .expect("create newest generation");
        let created = match outcome {
            DeploymentCreationOutcome::Created {
                deployment,
                cancellation_events,
            } => {
                assert_eq!(cancellation_events.len(), 1);
                match &cancellation_events[0] {
                    Job::DeploymentCancelled(event) => {
                        assert_eq!(event.deployment_id, obsolete.id)
                    }
                    other => panic!("unexpected cancellation event: {other:?}"),
                }
                deployment
            }
            _ => panic!("ordinary work must create a generation"),
        };

        // Assert: supersession only cancels non-routed in-flight work.
        let routed = deployments::Entity::find_by_id(routed.id)
            .one(db.as_ref())
            .await
            .expect("reload routed deployment")
            .expect("routed deployment exists");
        assert_eq!(routed.state, "running");
        let obsolete = deployments::Entity::find_by_id(obsolete.id)
            .one(db.as_ref())
            .await
            .expect("reload obsolete deployment")
            .expect("obsolete deployment exists");
        assert_eq!(obsolete.state, "cancelled");
        assert_eq!(created.state, "pending");
    }

    #[tokio::test]
    async fn test_shared_generation_insert_makes_later_recovery_stale() {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping shared generation insert ordering test");
            return;
        }

        // Arrange
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("create test database");
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref())
            .await
            .expect("seed project and environment");
        let now = Utc::now();
        let source = generation_model(
            project_id,
            environment_id,
            "source",
            "completed",
            "source-commit",
            now,
        )
        .insert(db.as_ref())
        .await
        .expect("insert recovery source");
        set_current_deployment(db.as_ref(), environment_id, source.id).await;

        // Act: model a direct/manual or source-drop path using the universal
        // insertion helper before the delayed recovery reaches its fence.
        let direct = super::super::services::insert_deployment_with_generation_lock(
            db.as_ref(),
            project_id,
            environment_id,
            &crate::services::NOBODY_ASKED,
            generation_model(
                project_id,
                environment_id,
                "direct-insert",
                "pending",
                "direct-commit",
                now,
            ),
        )
        .await
        .expect("insert direct generation under shared lock");
        let recovery = JobProcessorService::create_deployment_with_generation_fence(
            db.as_ref(),
            project_id,
            environment_id,
            Some(source.id),
            DeploymentDuplicateKey::Commit("recovery-commit".to_string()),
            generation_model(
                project_id,
                environment_id,
                "recovery",
                "pending",
                "recovery-commit",
                now,
            ),
        )
        .await
        .expect("validate delayed recovery");

        // Assert
        match recovery {
            DeploymentCreationOutcome::StaleRecovery {
                source_deployment_id,
                newer_deployment_id,
                ..
            } => {
                assert_eq!(source_deployment_id, source.id);
                assert_eq!(newer_deployment_id, Some(direct.id));
            }
            _ => panic!("direct generation must make delayed recovery stale"),
        }
        let direct = deployments::Entity::find_by_id(direct.id)
            .one(db.as_ref())
            .await
            .expect("reload direct generation")
            .expect("direct generation exists");
        assert_eq!(direct.state, "pending");
    }

    mock! {
        JobReceiver {}

        #[async_trait]
        impl JobReceiver for JobReceiver {
            async fn recv(&mut self) -> Result<Job, QueueError>;
        }
    }

    async fn setup_test_data(db: &DbConnection) -> Result<(i32, i32), Box<dyn std::error::Error>> {
        // Create test project
        let project = temps_entities::projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            git_provider_connection_id: Set(Some(1)),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            deleted_at: Set(None),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            git_url: Set(None),
            main_branch: Set("main".to_string()),
            ..Default::default()
        };
        let project = project.insert(db).await?;

        // Create test environment
        let environment = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test".to_string()),
            host: Set("test.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            current_deployment_id: Set(None),
            subdomain: Set("test.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let environment = environment.insert(db).await?;

        // Create test deployment (no pipeline needed in new system)
        let deployment = temps_entities::deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("test-deployment-123".to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let deployment = deployment.insert(db).await?;

        Ok((deployment.id, deployment.id))
    }

    /// Holds every deployment at the gate, so an admitted push ends with its
    /// jobs planned instead of running a build.
    struct HoldingGate;

    #[async_trait]
    impl temps_core::DeploymentGate for HoldingGate {
        async fn check(
            &self,
            _project_id: i32,
            _environment_name: &str,
            _deployment_id: &str,
        ) -> Result<temps_core::GateDecision, Box<dyn std::error::Error + Send + Sync>> {
            Ok(temps_core::GateDecision::Block {
                reason: "held by the test".to_string(),
            })
        }
    }

    /// Run a provider webhook push (not a manual trigger) for `slug`'s
    /// project through the whole Git push handler, with `granted_slug` as the
    /// only project this control plane grants host Docker access.
    async fn run_webhook_push(
        slug: &str,
        granted_slug: &str,
    ) -> Result<Option<(TestDatabase, temps_entities::projects::Model)>, Box<dyn std::error::Error>>
    {
        run_push(slug, granted_slug, None).await
    }

    /// A deployment asked for by hand, as it finds its environment when it
    /// leaves the queue.
    struct AskedFor {
        protected: bool,
        approvals_on: bool,
        clearance: fn(&temps_entities::projects::Model) -> temps_core::QueuedClearance,
        /// The deployment to go back to by building its commit again.
        rollback_to: Option<i32>,
    }

    async fn run_push(
        slug: &str,
        granted_slug: &str,
        asked_for: Option<AskedFor>,
    ) -> Result<Option<(TestDatabase, temps_entities::projects::Model)>, Box<dyn std::error::Error>>
    {
        if !database_integration_tests_available().await {
            eprintln!("Database unavailable; skipping Git push handler integration test");
            return Ok(None);
        }
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();

        let project = temps_entities::projects::ActiveModel {
            name: Set(format!("Push {slug}")),
            slug: Set(slug.to_string()),
            repo_owner: Set("example-owner".to_string()),
            repo_name: Set("example-repo".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            is_public_repo: Set(false),
            enable_preview_environments: Set(false),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        let environment = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            protected: Set(asked_for.as_ref().is_some_and(|asked| asked.protected)),
            host: Set(format!("{slug}.example.com")),
            branch: Set(Some("main".to_string())),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set(format!("{slug}.example.com")),
            deployment_config: Set(Some(temps_entities::deployment_config::DeploymentConfig {
                automatic_deploy: Some(true),
                ..Default::default()
            })),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;

        let config_service = create_test_config_service(db.clone());
        let encryption_service = Arc::new(temps_core::EncryptionService::new(
            "0000000000000000000000000000000000000000000000000000000000000000",
        )?);
        let external_service_manager = Arc::new(temps_providers::ExternalServiceManager::new(
            db.clone(),
            encryption_service.clone(),
            Arc::new(bollard::Docker::connect_with_local_defaults()?),
            Arc::new(temps_providers::DnsRegistry::new(db.clone())),
        ));
        let workflow_planner = Arc::new(WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            external_service_manager,
            config_service.clone(),
            create_test_dsn_service(db.clone()),
            encryption_service.clone(),
        ));
        use crate::services::workflow_execution_service::tests as executor_tests;
        let workflow_executor = Arc::new(
            executor_tests::service_with_docker_handle(
                db.clone(),
                executor_tests::disabled_docker_handle(),
            )
            .await?,
        );
        let (queue, _events) = temps_queue::BroadcastQueueService::create_broadcast_channel(64);
        let queue: Arc<dyn JobQueue> = Arc::new(queue);
        let git_provider_manager = Arc::new(temps_git::GitProviderManager::new(
            db.clone(),
            encryption_service,
            queue.clone(),
            config_service,
            Arc::new(temps_core::NoopAuditLogger),
        ));

        let push = temps_core::GitPushEventJob {
            owner: "example-owner".to_string(),
            repo: "example-repo".to_string(),
            branch: Some("main".to_string()),
            tag: None,
            commit: "0123456789abcdef".to_string(),
            project_id: project.id,
            manual_trigger: asked_for.is_some(),
            // A webhook cannot claim authority, whatever the message says.
            deploy_caller: temps_core::docker_socket_grant::DeployCaller::InstanceAdmin,
            rollback_from_deployment_id: asked_for.as_ref().and_then(|asked| asked.rollback_to),
            target_environment_id: asked_for.as_ref().map(|_| environment.id),
            recovery_of_deployment_id: None,
            continues_deployment_id: None,
            yields_to_newer: false,
            commits: Vec::new(),
            clearance: asked_for
                .as_ref()
                .map_or(temps_core::QueuedClearance::Settled, |asked| {
                    (asked.clearance)(&project)
                }),
        };
        if asked_for.is_some_and(|asked| asked.approvals_on) {
            turn_approvals_on(db.as_ref()).await?;
        }
        process_git_push_event(
            workflow_planner,
            workflow_executor,
            db.clone(),
            git_provider_manager,
            queue,
            Some(Arc::new(HoldingGate)),
            &temps_core::docker_socket_grant::DockerSocketGrant::parse(Some(granted_slug)),
            push,
            None,
        )
        .await?;

        Ok(Some((test_db, project)))
    }

    async fn turn_approvals_on(db: &DbConnection) -> Result<(), sea_orm::DbErr> {
        use sea_orm::ConnectionTrait;
        let turned_on = db
            .execute_unprepared("UPDATE approval_settings SET enabled = true")
            .await?;
        assert_eq!(turned_on.rows_affected(), 1);
        Ok(())
    }

    async fn deployments_with_job_counts(
        db: &DbConnection,
        project_id: i32,
    ) -> Result<Vec<(deployments::Model, u64)>, sea_orm::DbErr> {
        let mut rows = Vec::new();
        for deployment in deployments::Entity::find()
            .filter(deployments::Column::ProjectId.eq(project_id))
            .all(db)
            .await?
        {
            let jobs = temps_entities::deployment_jobs::Entity::find()
                .filter(temps_entities::deployment_jobs::Column::DeploymentId.eq(deployment.id))
                .count(db)
                .await?;
            rows.push((deployment, jobs));
        }
        Ok(rows)
    }

    /// A provider push to a project holding host Docker access creates
    /// exactly one failed deployment that names the instance-administrator
    /// requirement, and no jobs.
    #[tokio::test]
    async fn webhook_push_to_a_granted_project_records_one_refused_deployment(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Arrange + Act
        let Some((test_db, project)) =
            run_webhook_push("host-docker-app", "host-docker-app").await?
        else {
            return Ok(());
        };
        let db = test_db.connection_arc();

        // Assert
        let rows = deployments_with_job_counts(db.as_ref(), project.id).await?;
        assert_eq!(rows.len(), 1, "exactly one deployment row: {rows:?}");
        let (deployment, jobs) = &rows[0];
        assert_eq!(deployment.state, "failed");
        assert_eq!(*jobs, 0, "a refused push must not create jobs");
        assert_eq!(deployment.commit_sha.as_deref(), Some("0123456789abcdef"));
        let reason = deployment.cancelled_reason.as_deref().unwrap_or_default();
        assert!(
            reason.contains("not an instance administrator") && reason.contains("Ask an admin"),
            "the deployment must say an instance administrator is required: {reason}"
        );
        let project = temps_entities::projects::Entity::find_by_id(project.id)
            .one(db.as_ref())
            .await?
            .expect("project should exist");
        assert_eq!(
            project.last_deployment, None,
            "a refused push deploys nothing"
        );
        Ok(())
    }

    /// The same push to a project without host Docker access deploys as
    /// before: one pending deployment with its jobs planned, held only by the
    /// test's gate.
    #[tokio::test]
    async fn webhook_push_to_an_ungranted_project_deploys_normally(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Arrange + Act
        let Some((test_db, project)) = run_webhook_push("ordinary-app", "host-docker-app").await?
        else {
            return Ok(());
        };
        let db = test_db.connection_arc();

        // Assert
        let rows = deployments_with_job_counts(db.as_ref(), project.id).await?;
        assert_eq!(rows.len(), 1, "exactly one deployment row: {rows:?}");
        let (deployment, jobs) = &rows[0];
        assert_eq!(deployment.state, "pending");
        assert_eq!(deployment.cancelled_reason, None);
        assert!(*jobs > 0, "an ordinary push must plan its deployment jobs");
        let project = temps_entities::projects::Entity::find_by_id(project.id)
            .one(db.as_ref())
            .await?
            .expect("project should exist");
        assert!(project.last_deployment.is_some());
        Ok(())
    }

    /// ADR-136: what let a deployment past its gate is confirmed again when
    /// it leaves the queue. Between the two, somebody may have changed the
    /// project an approver read about, protected the environment or turned
    /// approvals on.
    #[tokio::test]
    async fn a_queued_deployment_is_made_only_while_its_clearance_holds(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_core::QueuedClearance;
        type Clear = fn(&temps_entities::projects::Model) -> QueuedClearance;
        let not_asked: Clear = |_| QueuedClearance::NotAsked;
        let approved: Clear = |project| QueuedClearance::Approved {
            request_id: 41,
            built_from: project.built_from(),
        };
        let approved_before_a_change: Clear = |project| QueuedClearance::Approved {
            request_id: 41,
            built_from: temps_entities::projects::Model {
                repo_name: "what-was-approved".to_string(),
                ..project.clone()
            }
            .built_from(),
        };
        for (slug, protected, approvals_on, clearance, refused) in [
            (
                "unasked",
                true,
                true,
                not_asked,
                Some(("second_person_required", "nobody approved")),
            ),
            ("unasked-unprotected", false, true, not_asked, None),
            ("unasked-off", true, false, not_asked, None),
            ("approved", true, true, approved, None),
            (
                "approved-changed",
                true,
                true,
                approved_before_a_change,
                Some(("approval_out_of_date", "Approval request 41")),
            ),
        ] {
            let Some((test_db, project)) = run_push(
                slug,
                "host-docker-app",
                Some(AskedFor {
                    protected,
                    approvals_on,
                    clearance,
                    rollback_to: None,
                }),
            )
            .await?
            else {
                return Ok(());
            };
            let db = test_db.connection_arc();
            let rows = deployments_with_job_counts(db.as_ref(), project.id).await?;
            assert_eq!(rows.len(), 1, "{slug}: {rows:?}");
            let (deployment, jobs) = &rows[0];
            let project = temps_entities::projects::Entity::find_by_id(project.id)
                .one(db.as_ref())
                .await?
                .expect("project should exist");
            assert_eq!(
                project.last_deployment.is_some(),
                refused.is_none(),
                "{slug}: only a deployment that was made moves the time"
            );
            let Some((marker, says)) = refused else {
                assert_eq!(deployment.state, "pending", "{slug}");
                assert!(*jobs > 0, "{slug}");
                continue;
            };
            assert_eq!(deployment.state, "failed", "{slug}");
            assert_eq!(*jobs, 0, "{slug}: nothing was planned");
            let reason = deployment.cancelled_reason.as_deref().unwrap_or_default();
            assert!(reason.contains(says), "{slug}: {reason}");
            assert_eq!(
                deployment.context_vars.as_ref().unwrap()[REFUSED_DEPLOYMENT_CONTEXT_KEY],
                marker,
                "{slug}"
            );
        }
        Ok(())
    }

    /// A rollback that builds its target again is made by the queue consumer,
    /// not where it was asked for. The deployment says that it is a rollback,
    /// so its admission stops the environment's image source (ADR-140 D13).
    #[tokio::test]
    async fn a_rollback_built_from_source_stops_the_image_source_when_it_is_admitted(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_entities::environment_image_sources as sources;

        let Some((test_db, project)) = run_push(
            "rebuilt-rollback",
            "",
            Some(AskedFor {
                protected: true,
                approvals_on: false,
                clearance: |_| temps_core::QueuedClearance::NotAsked,
                rollback_to: Some(41),
            }),
        )
        .await?
        else {
            return Ok(());
        };
        let db = test_db.connection_arc();
        let rows = deployments_with_job_counts(db.as_ref(), project.id).await?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let rollback = &rows[0].0;
        assert_eq!(rollback.state, "pending");
        let source = sources::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(rollback.environment_id),
            registry_host: Set("ghcr.io".to_string()),
            repository: Set("org/app".to_string()),
            policy: Set("tag".to_string()),
            tag: Set(Some("latest".to_string())),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;

        assert!(JobProcessorService::try_admit_deployment(db.as_ref(), None, rollback.id).await?);

        let source = sources::Entity::find_by_id(source.id)
            .one(db.as_ref())
            .await?
            .expect("the source is still there");
        assert_eq!(
            source.pause_reason.as_deref(),
            Some(sources::PAUSED_AFTER_ROLLBACK)
        );
        Ok(())
    }

    /// Nobody approved it, so it does not cancel what is under way either,
    /// and the refusal is recorded once for the job, however often the queue
    /// delivers it. Asked for again, it is a job, and a record, of its own.
    #[tokio::test]
    async fn an_unapproved_deployment_leaves_the_running_one_alone_and_is_recorded_once_per_job(
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !database_integration_tests_available().await {
            eprintln!("Database unavailable; skipping unapproved deployment test");
            return Ok(());
        }
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref()).await?;
        turn_approvals_on(db.as_ref()).await?;
        let project = temps_entities::projects::Entity::find_by_id(project_id)
            .one(db.as_ref())
            .await?
            .expect("project should exist");
        let mut environment: temps_entities::environments::ActiveModel =
            temps_entities::environments::Entity::find_by_id(environment_id)
                .one(db.as_ref())
                .await?
                .expect("environment should exist")
                .into();
        environment.protected = Set(true);
        let environment = environment.update(db.as_ref()).await?;
        let now = Utc::now();
        let model = |slug: &str, state: &str, commit: &str| {
            generation_model(project_id, environment_id, slug, state, commit, now)
        };
        let under_way = model("under-way", "running", "approved-commit")
            .insert(db.as_ref())
            .await?;

        let refused = JobProcessorService::create_cleared_deployment(
            db.as_ref(),
            project_id,
            environment_id,
            Replaces::default(),
            DeploymentDuplicateKey::Commit("unasked-commit".to_string()),
            model("unasked", "pending", "unasked-commit"),
            &temps_core::QueuedClearance::NotAsked,
        )
        .await;
        let Err(JobProcessorError::NeedsSecondPerson(refused)) = refused else {
            panic!("nobody approved this deployment");
        };
        let refusal = GitRefusal::SecondPersonRequired(refused);

        let (queue, _events) = temps_queue::BroadcastQueueService::create_broadcast_channel(16);
        let mut recorded = Vec::new();
        for (slug, job) in [("first", "job-a"), ("again", "job-a"), ("new", "job-b")] {
            let mut deployment = model(slug, "pending", "unasked-commit");
            deployment.context_vars = Set(Some(serde_json::json!({ "durable_job_id": job })));
            recorded.push(
                record_refused_git_deployment(
                    db.as_ref(),
                    &queue,
                    &project,
                    &environment,
                    deployment,
                    &refusal,
                )
                .await?
                .is_some(),
            );
        }
        assert_eq!(recorded, [true, false, true]);
        let under_way = deployments::Entity::find_by_id(under_way.id)
            .one(db.as_ref())
            .await?
            .expect("still there");
        assert_eq!(under_way.state, "running");
        Ok(())
    }

    /// The queue may deliver a job again after its deployment was made, and
    /// the project may have changed by then. The deployment was approved and
    /// is there, so its history gets no refusal; one that a restart cut
    /// short is not there, and is refused.
    #[tokio::test]
    async fn a_refusal_is_not_recorded_for_a_job_that_was_already_deployed() {
        const JOB: &str = "11111111-1111-4111-8111-111111111111";
        let now = Utc::now();
        let environment = crate::test_utils::environment_row(9, 5, "production");
        let earlier = |state: &str, cancelled_reason: Option<&str>| deployments::Model {
            state: state.to_string(),
            cancelled_reason: cancelled_reason.map(str::to_string),
            context_vars: Some(serde_json::json!({ "durable_job_id": JOB })),
            ..crate::test_utils::deployment_row(70, 5, 9)
        };
        for (what, row, records) in [
            ("live", earlier("completed", None), false),
            ("under way", earlier("running", None), false),
            (
                "failed on its own",
                earlier("failed", Some("build failed")),
                false,
            ),
            (
                "cut short by a restart",
                earlier("cancelled", Some(SERVER_RESTART_CANCELLED_REASON)),
                true,
            ),
        ] {
            let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![environment.clone()]])
                .append_query_results([vec![row.clone()], vec![row]])
                .into_connection();
            let (queue, _events) = temps_queue::BroadcastQueueService::create_broadcast_channel(4);
            let mut deployment = generation_model(5, 9, "again", "pending", "commit", now);
            deployment.context_vars = Set(Some(serde_json::json!({ "durable_job_id": JOB })));

            let recorded = record_refused_git_deployment(
                &db,
                &queue,
                &crate::test_utils::project_row(5, "shop"),
                &environment,
                deployment,
                &GitRefusal::ApprovalOutOfDate(temps_core::ClearanceRefused::Stale {
                    request_id: 41,
                    action: "deploy_to_protected_environment".to_string(),
                }),
            )
            .await
            .unwrap_or_else(|error| panic!("{what}: {error}"));

            assert_eq!(recorded.is_some(), records, "{what}");
            // The mock ignores conditions: the lookup has to find any
            // deployment of the job, not only an earlier refusal.
            let log = db.into_transaction_log();
            let lookup = log
                .iter()
                .flat_map(|transaction| transaction.statements())
                .find(|statement| statement.sql.contains("durable_job_id"))
                .unwrap_or_else(|| panic!("{what}: {log:?}"));
            assert!(
                !lookup.sql.contains(REFUSED_DEPLOYMENT_CONTEXT_KEY),
                "{what}: {}",
                lookup.sql
            );
        }
    }

    /// A Git deployment of a project that only an instance administrator may
    /// deploy is recorded as failed, with the reason and no jobs, so the push
    /// is visible instead of silently doing nothing. It must not supersede an
    /// administrator's in-flight deployment, and a redelivered webhook for the
    /// same commit records nothing new.
    #[tokio::test]
    async fn refused_git_deployment_is_recorded_as_failed_without_jobs(
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping refused Git deployment integration test");
            return Ok(());
        }

        // Arrange
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref()).await?;
        let project = temps_entities::projects::Entity::find_by_id(project_id)
            .one(db.as_ref())
            .await?
            .expect("project should exist");
        let environment = temps_entities::environments::Entity::find_by_id(environment_id)
            .one(db.as_ref())
            .await?
            .expect("environment should exist");
        let admin_deployment = deployments::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            slug: Set("git-push-test-1".to_string()),
            state: Set("running".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        let pushed = |slug: &str| deployments::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            slug: Set(slug.to_string()),
            state: Set("pending".to_string()),
            commit_sha: Set(Some("abc123".to_string())),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let (queue, mut events) = temps_queue::BroadcastQueueService::create_broadcast_channel(16);

        // Act
        let recorded = record_refused_git_deployment(
            db.as_ref(),
            &queue,
            &project,
            &environment,
            pushed("git-push-test-2"),
            &GitRefusal::InstanceAdminRequired,
        )
        .await?
        .expect("the refused deployment should be recorded");
        let redelivered = record_refused_git_deployment(
            db.as_ref(),
            &queue,
            &project,
            &environment,
            pushed("git-push-test-3"),
            &GitRefusal::InstanceAdminRequired,
        )
        .await?;

        // Assert
        assert_eq!(recorded.state, "failed");
        assert!(recorded.finished_at.is_some());
        let reason = recorded
            .cancelled_reason
            .clone()
            .expect("the refusal must say why");
        assert!(
            reason.contains("not an instance administrator") && reason.contains("Ask an admin"),
            "the reason must name the requirement and the remedy: {reason}"
        );
        let jobs = temps_entities::deployment_jobs::Entity::find()
            .filter(temps_entities::deployment_jobs::Column::DeploymentId.eq(recorded.id))
            .count(db.as_ref())
            .await?;
        assert_eq!(jobs, 0, "a refused deployment must not create jobs");
        assert!(
            redelivered.is_none(),
            "a redelivered push must not record a second refusal"
        );
        let refusals = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .filter(deployments::Column::State.eq("failed"))
            .count(db.as_ref())
            .await?;
        assert_eq!(refusals, 1);
        let admin_deployment = deployments::Entity::find_by_id(admin_deployment.id)
            .one(db.as_ref())
            .await?
            .expect("the administrator's deployment should remain");
        assert_eq!(
            admin_deployment.state, "running",
            "a refused push must not supersede an in-flight deployment"
        );
        let event = loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await?? {
                Job::DeploymentFailed(event) => break event,
                _ => continue,
            }
        };
        assert_eq!(
            recorded
                .context_vars
                .as_ref()
                .and_then(|vars| vars.get(REFUSED_DEPLOYMENT_CONTEXT_KEY))
                .and_then(|value| value.as_str()),
            Some(REFUSED_INSTANCE_ADMIN_REQUIRED),
            "the refusal must be marked so route promotion skips it"
        );
        assert_eq!(event.deployment_id, recorded.id);
        assert_eq!(event.error_message.as_deref(), Some(reason.as_str()));

        Ok(())
    }

    /// Two deliveries of the same push that arrive together record one
    /// refusal and send one DeploymentFailed event: the lookup and the insert
    /// run under the environment's generation lock.
    #[tokio::test]
    async fn concurrent_redeliveries_record_one_refused_git_deployment(
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping concurrent refused Git deployment test");
            return Ok(());
        }

        // Arrange
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref()).await?;
        let project = temps_entities::projects::Entity::find_by_id(project_id)
            .one(db.as_ref())
            .await?
            .expect("project should exist");
        let environment = temps_entities::environments::Entity::find_by_id(environment_id)
            .one(db.as_ref())
            .await?
            .expect("environment should exist");
        let pushed = |slug: &str| deployments::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            slug: Set(slug.to_string()),
            state: Set("pending".to_string()),
            commit_sha: Set(Some("def456".to_string())),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let (queue, mut events) = temps_queue::BroadcastQueueService::create_broadcast_channel(16);

        // Act
        let (first, second) = tokio::join!(
            record_refused_git_deployment(
                db.as_ref(),
                &queue,
                &project,
                &environment,
                pushed("git-push-concurrent-1"),
                &GitRefusal::InstanceAdminRequired,
            ),
            record_refused_git_deployment(
                db.as_ref(),
                &queue,
                &project,
                &environment,
                pushed("git-push-concurrent-2"),
                &GitRefusal::InstanceAdminRequired,
            ),
        );

        // Assert
        let recorded: Vec<_> = [first?, second?].into_iter().flatten().collect();
        assert_eq!(
            recorded.len(),
            1,
            "exactly one delivery records the refusal"
        );
        let refusals = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .filter(deployments::Column::State.eq("failed"))
            .count(db.as_ref())
            .await?;
        assert_eq!(refusals, 1);
        let mut failed_events = Vec::new();
        while let Ok(Ok(job)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), events.recv()).await
        {
            if let Job::DeploymentFailed(event) = job {
                failed_events.push(event.deployment_id);
            }
        }
        assert_eq!(failed_events, vec![recorded[0].id]);

        Ok(())
    }

    /// A newer push supersedes the deployments it read as in flight. One
    /// that failed in between (its failure written but not yet committed
    /// when the supersession read it) keeps `failed` and its reason, and no
    /// `DeploymentCancelled` is returned for it; the one still running next
    /// to it is cancelled and announced.
    #[tokio::test]
    async fn superseding_a_deployment_that_just_failed_keeps_it_failed_and_announces_nothing(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use sea_orm::TransactionTrait;

        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping deployment supersession integration test");
            return Ok(());
        }

        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let (deployment_id, _) = setup_test_data(db.as_ref()).await?;
        let deployment = deployments::Entity::find_by_id(deployment_id)
            .one(db.as_ref())
            .await?
            .ok_or("deployment should exist")?;
        let mut running: deployments::ActiveModel = deployment.into();
        running.state = Set("running".to_string());
        let deployment = running.update(db.as_ref()).await?;
        let still_running = generation_model(
            deployment.project_id,
            deployment.environment_id,
            "still-running",
            "running",
            "1111111",
            Utc::now(),
        )
        .insert(db.as_ref())
        .await?;

        // The failure, written but not yet committed: the supersession
        // still reads `running`, and its own write waits for this one.
        let failing = db.begin().await?;
        let mut failed: deployments::ActiveModel = deployment.clone().into();
        failed.state = Set("failed".to_string());
        failed.cancelled_reason = Set(Some("Deploy failed: container exited".to_string()));
        failed.update(&failing).await?;

        let superseding = db.begin().await?;
        let supersession = cancel_in_flight_deployments(
            &superseding,
            deployment.project_id,
            deployment.environment_id,
            None,
        );
        let failure_commits = async {
            tokio::time::sleep(std::time::Duration::from_millis(750)).await;
            failing.commit().await
        };
        let (events, committed) = tokio::join!(supersession, failure_commits);
        committed?;
        let events = events?;
        superseding.commit().await?;

        let cancelled_ids: Vec<i32> = events
            .iter()
            .filter_map(|event| match event {
                Job::DeploymentCancelled(event) => Some(event.deployment_id),
                _ => None,
            })
            .collect();
        assert_eq!(
            cancelled_ids,
            vec![still_running.id],
            "only the deployment that was cancelled is announced"
        );
        let persisted = deployments::Entity::find_by_id(deployment.id)
            .one(db.as_ref())
            .await?
            .ok_or("failed deployment disappeared")?;
        assert_eq!(persisted.state, "failed");
        assert_eq!(
            persisted.cancelled_reason.as_deref(),
            Some("Deploy failed: container exited")
        );
        let superseded = deployments::Entity::find_by_id(still_running.id)
            .one(db.as_ref())
            .await?
            .ok_or("running deployment disappeared")?;
        assert_eq!(superseded.state, "cancelled");
        assert_eq!(
            superseded.cancelled_reason.as_deref(),
            Some("Superseded by a newer deployment for this environment")
        );
        Ok(())
    }

    #[tokio::test]
    async fn deployment_admission_is_atomic_with_owner_and_state_fences(
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping deployment admission integration test");
            return Ok(());
        }

        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let (deployment_id, _) = setup_test_data(db.as_ref()).await?;

        assert!(JobProcessorService::try_admit_deployment(db.as_ref(), None, deployment_id).await?);

        let deployment = deployments::Entity::find_by_id(deployment_id)
            .one(db.as_ref())
            .await?
            .expect("deployment should exist");
        assert_eq!(deployment.state, "running");
        assert!(
            deployment.started_at.is_some(),
            "admitting a deployment must record when it started"
        );
        assert_eq!(
            deployment.started_at,
            Some(deployment.updated_at),
            "the running transition timestamps must come from the same atomic update"
        );

        let mut cancelled: deployments::ActiveModel = deployment.into();
        cancelled.state = Set("cancelled".to_string());
        let cancelled = cancelled.update(db.as_ref()).await?;
        assert!(
            !JobProcessorService::try_admit_deployment(db.as_ref(), None, cancelled.id).await?,
            "a gate recheck must not resurrect a cancelled deployment"
        );

        let pending = deployments::ActiveModel {
            project_id: Set(cancelled.project_id),
            environment_id: Set(cancelled.environment_id),
            slug: Set("owner-fenced-deployment".to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;

        let project = temps_entities::projects::Entity::find_by_id(cancelled.project_id)
            .one(db.as_ref())
            .await?
            .expect("project should exist");
        let mut deleting: temps_entities::projects::ActiveModel = project.into();
        deleting.is_deleted = Set(true);
        deleting.update(db.as_ref()).await?;

        assert!(
            !JobProcessorService::try_admit_deployment(db.as_ref(), None, pending.id).await?,
            "a deployment owned by a deleting project must not be admitted"
        );
        let denied = deployments::Entity::find_by_id(pending.id)
            .one(db.as_ref())
            .await?
            .expect("denied deployment should remain for history");
        assert_eq!(denied.state, "cancelled");
        assert_eq!(
            denied.cancelled_reason.as_deref(),
            Some("Deployment owner is being deleted")
        );
        assert!(
            denied.started_at.is_none(),
            "a deployment denied admission must not receive a start timestamp"
        );

        Ok(())
    }

    /// Astra on #2572: a deployment cancelled while it was being planned
    /// still gets its job rows, and is then denied admission. Denial closes
    /// them, or the stages view polls them forever. A running deployment's
    /// pending rows are its executor's to run, and are left alone.
    #[tokio::test]
    async fn denied_admission_closes_the_pending_jobs_of_an_ended_deployment(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_entities::deployment_jobs;
        use temps_entities::types::JobStatus;

        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping denied admission integration test");
            return Ok(());
        }
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let (deployment_id, _) = setup_test_data(db.as_ref()).await?;
        let pending_job = |deployment_id: i32, job_id: &str| deployment_jobs::ActiveModel {
            deployment_id: Set(deployment_id),
            job_id: Set(job_id.to_string()),
            job_type: Set("TestJob".to_string()),
            name: Set(format!("Test job {job_id}")),
            status: Set(JobStatus::Pending),
            log_id: Set(format!("test-log-{deployment_id}-{job_id}")),
            execution_order: Set(Some(1)),
            ..Default::default()
        };

        let deployment = deployments::Entity::find_by_id(deployment_id)
            .one(db.as_ref())
            .await?
            .expect("deployment should exist");
        let mut cancelled: deployments::ActiveModel = deployment.clone().into();
        cancelled.state = Set("cancelled".to_string());
        cancelled.update(db.as_ref()).await?;
        let planned = pending_job(deployment_id, "build")
            .insert(db.as_ref())
            .await?;

        let running = deployments::ActiveModel {
            project_id: Set(deployment.project_id),
            environment_id: Set(deployment.environment_id),
            slug: Set("admitted-elsewhere".to_string()),
            state: Set("running".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        let running_job = pending_job(running.id, "deploy")
            .insert(db.as_ref())
            .await?;

        assert!(
            !JobProcessorService::try_admit_deployment(db.as_ref(), None, deployment_id).await?
        );
        assert!(!JobProcessorService::try_admit_deployment(db.as_ref(), None, running.id).await?);

        let planned = deployment_jobs::Entity::find_by_id(planned.id)
            .one(db.as_ref())
            .await?
            .expect("job should exist");
        assert_eq!(planned.status, JobStatus::Cancelled);
        assert!(planned.finished_at.is_some());
        let running_job = deployment_jobs::Entity::find_by_id(running_job.id)
            .one(db.as_ref())
            .await?
            .expect("job should exist");
        assert_eq!(
            running_job.status,
            JobStatus::Pending,
            "a running deployment keeps its pending jobs"
        );
        Ok(())
    }

    #[tokio::test]
    async fn image_deployment_target_is_scoped_to_one_environment(
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !database_integration_tests_available().await {
            eprintln!("Docker unavailable; skipping image target integration test");
            return Ok(());
        }

        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let project = temps_entities::projects::ActiveModel {
            name: Set("Image Target Project".to_string()),
            slug: Set("image-target-project".to_string()),
            repo_owner: Set("temps-e2e".to_string()),
            repo_name: Set("image-target-project".to_string()),
            preset: Set(Preset::Dockerfile),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;

        let make_environment = |name: &str, slug: &str| temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set(name.to_string()),
            slug: Set(slug.to_string()),
            host: Set(format!("{slug}.example.com")),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set(format!("{slug}.example.com")),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let production = make_environment("Production", "production")
            .insert(db.as_ref())
            .await?;
        let staging = make_environment("Staging", "staging")
            .insert(db.as_ref())
            .await?;

        let targeted = JobProcessorService::resolve_image_target_environments(
            db.as_ref(),
            project.id,
            Some(staging.id),
        )
        .await?;
        assert_eq!(targeted.len(), 1);
        assert_eq!(targeted[0].id, staging.id);

        let project_wide =
            JobProcessorService::resolve_image_target_environments(db.as_ref(), project.id, None)
                .await?;
        assert_eq!(project_wide.len(), 2);
        assert!(project_wide.iter().any(|env| env.id == production.id));
        assert!(project_wide.iter().any(|env| env.id == staging.id));
        Ok(())
    }

    async fn setup_git_push_test_data(
        db: &DbConnection,
    ) -> Result<(i32, i32), Box<dyn std::error::Error>> {
        // Create test project with git repo info
        let project = temps_entities::projects::ActiveModel {
            name: Set("Git Push Test Project".to_string()),
            slug: Set("git-push-test".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            git_provider_connection_id: Set(Some(1)),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            deleted_at: Set(None),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            git_url: Set(None),
            main_branch: Set("main".to_string()),
            // Enable vulnerability scanning so the scan_vulnerabilities job is included
            // in the workflow plan (the assertion below checks for it by name).
            vulnerability_scanning_enabled: Set(true),
            ..Default::default()
        };
        let project = project.insert(db).await?;

        // Create test environment
        let environment = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("test-production.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            current_deployment_id: Set(None),
            subdomain: Set("test-production.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let environment = environment.insert(db).await?;

        Ok((project.id, environment.id))
    }

    #[tokio::test]
    async fn test_git_push_event_job_missing_project() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();

        // Create GitPushEventJob for non-existent project
        let git_push_job = temps_core::GitPushEventJob {
            owner: "nonexistent-owner".to_string(),
            repo: "nonexistent-repo".to_string(),
            branch: Some("main".to_string()),
            tag: None,
            commit: "abc123".to_string(),
            project_id: 0,
            manual_trigger: false,
            deploy_caller: temps_core::docker_socket_grant::DeployCaller::ProjectWriter,
            rollback_from_deployment_id: None,
            target_environment_id: None,
            recovery_of_deployment_id: None,
            continues_deployment_id: None,
            yields_to_newer: false,
            commits: Vec::new(),
            clearance: temps_core::QueuedClearance::Settled,
        };

        // Try to find the project (should return None)
        let project = temps_entities::projects::Entity::find()
            .filter(temps_entities::projects::Column::RepoOwner.eq(&git_push_job.owner))
            .filter(temps_entities::projects::Column::RepoName.eq(&git_push_job.repo))
            .one(db.as_ref())
            .await?;

        assert!(project.is_none(), "Project should not exist");

        // Verify no deployments were created (no pipeline needed in new system)
        let deployments = temps_entities::deployments::Entity::find()
            .all(db.as_ref())
            .await?;

        assert_eq!(deployments.len(), 0);

        Ok(())
    }

    #[tokio::test]
    async fn test_git_push_event_job_missing_environment() -> Result<(), Box<dyn std::error::Error>>
    {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();

        // Create project without environment
        use chrono::Utc;
        use sea_orm::Set;

        let project = temps_entities::projects::ActiveModel {
            name: Set("Project Without Environment".to_string()),
            slug: Set("no-env-project".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("no-env-repo".to_string()),
            git_provider_connection_id: Set(Some(1)),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            deleted_at: Set(None),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            git_url: Set(None),
            main_branch: Set("main".to_string()),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await?;

        // Verify no environment exists for this project
        let environment = temps_entities::environments::Entity::find()
            .filter(temps_entities::environments::Column::ProjectId.eq(project.id))
            .one(db.as_ref())
            .await?;

        assert!(environment.is_none(), "Environment should not exist");

        Ok(())
    }

    #[tokio::test]
    async fn test_workflow_planner_integration() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());

        // Create ExternalServiceManager with minimal setup
        let encryption_service = Arc::new(
            temps_core::EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect("Failed to create encryption service"),
        );
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults().expect("Docker required for tests"),
        );
        let external_service_manager = Arc::new(temps_providers::ExternalServiceManager::new(
            db.clone(),
            encryption_service.clone(),
            docker,
            Arc::new(temps_providers::DnsRegistry::new(db.clone())),
        ));

        let workflow_planner = Arc::new(WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            external_service_manager,
            config_service,
            dsn_service,
            encryption_service.clone(),
        ));

        // Create test project, environment, and deployment
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref()).await?;

        // Create deployment
        let deployment = deployments::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            slug: Set("test-deployment".to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let deployment = deployment.insert(db.as_ref()).await?;

        // Test workflow planner creates jobs
        let jobs = workflow_planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;

        // Verify jobs were created (nextjs project should create 11 jobs including
        // persist_static_assets, configure_crons, configure_metric_alerts,
        // configure_agents, deployment_workflows, scan_vulnerabilities, and capture_source_maps)
        let job_ids: Vec<String> = jobs.iter().map(|j| j.job_id.clone()).collect();
        assert_eq!(
            jobs.len(),
            11,
            "Expected 11 jobs but got {}: {:?}",
            jobs.len(),
            job_ids
        );

        // Verify all expected jobs are present
        assert!(job_ids.contains(&"download_repo".to_string()));
        assert!(job_ids.contains(&"build_image".to_string()));
        assert!(job_ids.contains(&"deploy_container".to_string()));
        assert!(job_ids.contains(&"persist_static_assets".to_string()));
        assert!(job_ids.contains(&"mark_deployment_complete".to_string()));
        assert!(job_ids.contains(&"deployment_workflows".to_string()));
        assert!(job_ids.contains(&"configure_crons".to_string()));
        assert!(job_ids.contains(&"configure_metric_alerts".to_string()));
        assert!(job_ids.contains(&"scan_vulnerabilities".to_string()));
        assert!(job_ids.contains(&"capture_source_maps".to_string()));

        // Verify all jobs are in pending state
        for job in &jobs {
            assert_eq!(job.status, temps_entities::types::JobStatus::Pending);
            assert_eq!(job.deployment_id, deployment.id);
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_deployment_without_git_info() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());

        // Create ExternalServiceManager with minimal setup
        let encryption_service = Arc::new(
            temps_core::EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect("Failed to create encryption service"),
        );
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults().expect("Docker required for tests"),
        );
        let external_service_manager = Arc::new(temps_providers::ExternalServiceManager::new(
            db.clone(),
            encryption_service.clone(),
            docker,
            Arc::new(temps_providers::DnsRegistry::new(db.clone())),
        ));

        let workflow_planner = Arc::new(WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            external_service_manager,
            config_service,
            dsn_service,
            encryption_service.clone(),
        ));

        // Create project without git info (empty repo_owner and repo_name)
        use temps_entities::{environments, projects};
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project-no-git".to_string()),
            repo_owner: Set("".to_string()), // Empty - no git info
            repo_name: Set("".to_string()),  // Empty - no git info
            main_branch: Set("main".to_string()),

            git_provider_connection_id: Set(None),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await?;

        // Create environment
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("test.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("test.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let environment = environment.insert(db.as_ref()).await?;

        // Create deployment
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("test-deployment".to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let deployment = deployment.insert(db.as_ref()).await?;

        // Create jobs - should skip download_repo
        let jobs = workflow_planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;

        // Should create 4 jobs (no download_repo): build_image, deploy_container, persist_static_assets, mark_deployment_complete
        let job_ids: Vec<String> = jobs.iter().map(|j| j.job_id.clone()).collect();
        assert_eq!(
            jobs.len(),
            4,
            "Expected 4 jobs but got {}: {:?}",
            jobs.len(),
            job_ids
        );

        assert!(!job_ids.contains(&"download_repo".to_string()));
        assert!(job_ids.contains(&"build_image".to_string()));
        assert!(job_ids.contains(&"deploy_container".to_string()));
        assert!(job_ids.contains(&"persist_static_assets".to_string()));
        assert!(job_ids.contains(&"mark_deployment_complete".to_string()));

        Ok(())
    }

    #[tokio::test]
    async fn test_job_status_transitions() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());

        // Create ExternalServiceManager with minimal setup
        let encryption_service = Arc::new(
            temps_core::EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect("Failed to create encryption service"),
        );
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults().expect("Docker required for tests"),
        );
        let external_service_manager = Arc::new(temps_providers::ExternalServiceManager::new(
            db.clone(),
            encryption_service.clone(),
            docker,
            Arc::new(temps_providers::DnsRegistry::new(db.clone())),
        ));

        let workflow_planner = Arc::new(WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            external_service_manager,
            config_service,
            dsn_service,
            encryption_service.clone(),
        ));

        // Create test setup
        let (project_id, environment_id) = setup_git_push_test_data(db.as_ref()).await?;

        let deployment = deployments::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            slug: Set("test-deployment".to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let deployment = deployment.insert(db.as_ref()).await?;

        // Create jobs
        let jobs = workflow_planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;

        // Verify all jobs start as Pending
        use temps_entities::types::JobStatus;
        for job in &jobs {
            assert_eq!(job.status, JobStatus::Pending);
        }

        // Test updating job status
        let first_job = &jobs[0];
        let mut updated_job: temps_entities::deployment_jobs::ActiveModel =
            first_job.clone().into();
        updated_job.status = Set(JobStatus::Running);
        let updated_job = updated_job.update(db.as_ref()).await?;

        assert_eq!(updated_job.status, JobStatus::Running);

        Ok(())
    }

    /// Test that a branch with an exact environment match uses that environment
    #[tokio::test]
    async fn test_find_environment_with_exact_branch_match(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();

        // Create test project
        let project = temps_entities::projects::ActiveModel {
            name: Set("Branch Match Test".to_string()),
            slug: Set("branch-match-test".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            git_provider_connection_id: Set(Some(1)),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            deleted_at: Set(None),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            git_url: Set(None),
            main_branch: Set("main".to_string()),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await?;

        // Create environment with specific branch
        let production_env = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("production.example.com".to_string()),
            branch: Set(Some("main".to_string())), // Matches "main" branch
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("production.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let production_env = production_env.insert(db.as_ref()).await?;

        // Test finding environment for "main" branch
        let found_envs = find_environments_for_branch(db.clone(), &project, "main").await?;

        assert_eq!(found_envs.len(), 1, "exactly one env matches branch 'main'");
        let found_env = &found_envs[0];
        assert_eq!(found_env.id, production_env.id);
        assert_eq!(found_env.name, "Production");
        assert_eq!(found_env.branch, Some("main".to_string()));

        Ok(())
    }

    /// A manual trigger that names an explicit `target_environment_id` deploys to
    /// exactly that environment, bypassing branch matching. This reproduces the
    /// temps-sre-demo bug: neither environment had a branch configured, so a
    /// branch-based resolve would miss "production" entirely and fall through to
    /// the env named "preview" — but an explicit target must still hit production.
    #[tokio::test]
    async fn test_resolve_target_environments_honors_explicit_target(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();

        let project = temps_entities::projects::ActiveModel {
            name: Set("Target Test".to_string()),
            slug: Set("target-test".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            is_public_repo: Set(false),
            main_branch: Set("main".to_string()),
            // Preview envs disabled — the legacy "named preview" fallback path.
            error_source_context_enabled: Set(false),
            error_source_root: Set(None),
            enable_preview_environments: Set(false),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await?;

        // Production: NO branch configured (like the real temps-sre-demo).
        let production = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            host: Set("prod.example.com".to_string()),
            branch: Set(None),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("prod.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let production = production.insert(db.as_ref()).await?;

        // An env literally named "preview" — what the branch fallback would pick.
        let preview = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("preview".to_string()),
            slug: Set("preview".to_string()),
            host: Set("preview.example.com".to_string()),
            branch: Set(None),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("preview.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let preview = preview.insert(db.as_ref()).await?;

        let base_job = |target: Option<i32>| temps_core::GitPushEventJob {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
            branch: Some("main".to_string()),
            tag: None,
            commit: "abc123".to_string(),
            project_id: project.id,
            manual_trigger: true,
            deploy_caller: temps_core::docker_socket_grant::DeployCaller::ProjectWriter,
            rollback_from_deployment_id: None,
            target_environment_id: target,
            recovery_of_deployment_id: None,
            continues_deployment_id: None,
            yields_to_newer: false,
            commits: Vec::new(),
            clearance: temps_core::QueuedClearance::Settled,
        };

        // Explicit target → exactly production, despite no branch match.
        let job = base_job(Some(production.id));
        let envs = resolve_target_environments(db.clone(), &project, &job).await?;
        assert_eq!(envs.len(), 1, "explicit target yields exactly one env");
        assert_eq!(
            envs[0].id, production.id,
            "explicit target_environment_id must win over branch matching"
        );

        // No explicit target → branch matching, and with previews disabled
        // nothing tracks "main": nothing deploys. It used to land on the env
        // named "preview", which is how this project's production pushes were
        // lost in the first place.
        let job = base_job(None);
        let envs = resolve_target_environments(db.clone(), &project, &job).await?;
        assert!(
            envs.is_empty(),
            "without a target, previews disabled and no branch match deploys nowhere, not to {:?} (preview env {})",
            envs.iter().map(|e| &e.name).collect::<Vec<_>>(),
            preview.id
        );

        Ok(())
    }

    /// Previews disabled: an unmatched branch does not deploy into an existing
    /// environment named "preview" (the removed legacy fallback).
    #[tokio::test]
    async fn test_disabled_previews_skip_an_existing_preview_env(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();

        // Create test project
        let project = temps_entities::projects::ActiveModel {
            name: Set("Existing Preview Test".to_string()),
            slug: Set("existing-preview-test".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            git_provider_connection_id: Set(Some(1)),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            deleted_at: Set(None),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            git_url: Set(None),
            main_branch: Set("main".to_string()),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await?;

        // Create production environment with branch
        let _production_env = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("production.example.com".to_string()),
            branch: Set(Some("main".to_string())),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("production.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let _production_env = _production_env.insert(db.as_ref()).await?;

        // Create preview environment
        let preview_env = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("preview".to_string()),
            slug: Set("preview".to_string()),
            host: Set(String::new()),
            branch: Set(None), // No specific branch
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("existing-preview-test-preview".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let preview_env = preview_env.insert(db.as_ref()).await?;

        // Test finding environment for "feature-auth" branch (no exact match)
        let found_envs = find_environments_for_branch(db.clone(), &project, "feature-auth").await?;

        assert!(
            found_envs.is_empty(),
            "must not fall back to the shared preview env {}",
            preview_env.id
        );

        Ok(())
    }

    /// Previews disabled: an unmatched branch neither deploys nor creates a
    /// shared "preview" environment.
    #[tokio::test]
    async fn test_disabled_previews_create_no_preview_env() -> Result<(), Box<dyn std::error::Error>>
    {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();

        // Create test project
        let project = temps_entities::projects::ActiveModel {
            name: Set("Auto Create Preview Test".to_string()),
            slug: Set("auto-create-preview-test".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            git_provider_connection_id: Set(Some(1)),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            deleted_at: Set(None),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            git_url: Set(None),
            main_branch: Set("main".to_string()),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await?;

        // Create only production environment (no preview)
        let _production_env = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("production.example.com".to_string()),
            branch: Set(Some("main".to_string())),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("production.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let _production_env = _production_env.insert(db.as_ref()).await?;

        // Verify no preview environment exists
        let preview_before = temps_entities::environments::Entity::find()
            .filter(temps_entities::environments::Column::ProjectId.eq(project.id))
            .filter(temps_entities::environments::Column::Name.eq("preview"))
            .one(db.as_ref())
            .await?;
        assert!(preview_before.is_none(), "Preview should not exist yet");

        let found_envs = find_environments_for_branch(db.clone(), &project, "feature-xyz").await?;
        assert!(found_envs.is_empty(), "an unmatched branch deploys nowhere");

        let preview_after = temps_entities::environments::Entity::find()
            .filter(temps_entities::environments::Column::ProjectId.eq(project.id))
            .filter(temps_entities::environments::Column::Name.eq("preview"))
            .one(db.as_ref())
            .await?;
        assert!(preview_after.is_none(), "no shared preview env is created");

        Ok(())
    }

    /// Previews disabled: several unmatched branches all deploy nowhere and
    /// leave the project's environments untouched.
    #[tokio::test]
    async fn test_disabled_previews_ignore_every_unmatched_branch(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();

        // Create test project
        let project = temps_entities::projects::ActiveModel {
            name: Set("Multi Branch Preview Test".to_string()),
            slug: Set("multi-branch-preview-test".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            git_provider_connection_id: Set(Some(1)),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            deleted_at: Set(None),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            git_url: Set(None),
            main_branch: Set("main".to_string()),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await?;

        // Create production environment
        let _production_env = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("production.example.com".to_string()),
            branch: Set(Some("main".to_string())),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("production.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let _production_env = _production_env.insert(db.as_ref()).await?;

        for branch in ["feature-auth", "feature-payments", "bugfix-login"] {
            let envs = find_environments_for_branch(db.clone(), &project, branch).await?;
            assert!(envs.is_empty(), "branch '{branch}' must deploy nowhere");
        }

        // The tracked branch still deploys to its environment.
        let main = find_environments_for_branch(db.clone(), &project, "main").await?;
        assert_eq!(main.len(), 1);
        assert_eq!(main[0].name, "Production");

        let all_envs = temps_entities::environments::Entity::find()
            .filter(temps_entities::environments::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await?;
        assert_eq!(all_envs.len(), 1, "no environment was created");

        Ok(())
    }

    /// Test that deleted environments are ignored
    #[tokio::test]
    async fn test_find_environment_ignores_deleted_environments(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();

        // Create test project
        let project = temps_entities::projects::ActiveModel {
            name: Set("Deleted Env Test".to_string()),
            slug: Set("deleted-env-test".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            git_provider_connection_id: Set(Some(1)),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            deleted_at: Set(None),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            git_url: Set(None),
            main_branch: Set("main".to_string()),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await?;

        // A soft-deleted environment that tracked the pushed branch
        let deleted_env = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("staging".to_string()),
            slug: Set("staging".to_string()),
            host: Set(String::new()),
            branch: Set(Some("feature-test".to_string())),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("deleted-env-test-staging".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            deleted_at: Set(Some(Utc::now())), // Mark as deleted
            ..Default::default()
        };
        let deleted_env = deleted_env.insert(db.as_ref()).await?;

        // Create active production environment
        let _production_env = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("production.example.com".to_string()),
            branch: Set(Some("main".to_string())),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("production.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            deleted_at: Set(None),
            ..Default::default()
        };
        let _production_env = _production_env.insert(db.as_ref()).await?;

        // The deleted environment is not a match, and previews are disabled.
        let found_envs = find_environments_for_branch(db.clone(), &project, "feature-test").await?;
        assert!(
            found_envs.is_empty(),
            "a deleted environment must not receive the push"
        );

        // And it is not revived.
        let still_deleted = temps_entities::environments::Entity::find_by_id(deleted_env.id)
            .one(db.as_ref())
            .await?
            .expect("row still exists");
        assert!(still_deleted.deleted_at.is_some());

        Ok(())
    }

    /// A push to a branch whose preview was deleted gets a fresh preview:
    /// the deleted row's variable links stay with the deleted row instead of
    /// being handed to the pushed code, and no link is dropped (which would
    /// widen a variable to every environment).
    #[tokio::test]
    async fn test_push_creates_fresh_preview_instead_of_reviving_deleted_one(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_entities::{env_var_environments, env_vars, environments};

        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();

        let project = temps_entities::projects::ActiveModel {
            name: Set("Preview Revival Test".to_string()),
            slug: Set("preview-revival".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            enable_preview_environments: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;

        let deleted_preview = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("feature-x".to_string()),
            slug: Set("feature-x".to_string()),
            host: Set(String::new()),
            branch: Set(Some("feature-x".to_string())),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("preview-revival-feature-x".to_string()),
            is_preview: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            deleted_at: Set(Some(Utc::now())),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;

        let new_var = |key: &str, include_in_preview: bool| env_vars::ActiveModel {
            project_id: Set(project.id),
            key: Set(key.to_string()),
            value: Set("value".to_string()),
            include_in_preview: Set(include_in_preview),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        // Scoped only to the deleted incarnation.
        let stale = new_var("OLD_PREVIEW_TOKEN", false)
            .insert(db.as_ref())
            .await?;
        env_var_environments::ActiveModel {
            env_var_id: Set(stale.id),
            environment_id: Set(deleted_preview.id),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        // What the project currently says every preview receives.
        let production = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("preview-revival-production".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        let policy = new_var("PREVIEW_API_URL", true).insert(db.as_ref()).await?;
        env_var_environments::ActiveModel {
            env_var_id: Set(policy.id),
            environment_id: Set(production.id),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        // Bound to no environment: a link to the preview would take it away
        // from production.
        new_var("PROJECT_WIDE_URL", true)
            .insert(db.as_ref())
            .await?;

        let found = find_environments_for_branch(db.clone(), &project, "feature-x").await?;
        assert_eq!(found.len(), 1);
        let preview = &found[0];
        assert_ne!(
            preview.id, deleted_preview.id,
            "the deleted row must not be revived"
        );
        assert!(preview.is_preview);

        let linked: Vec<i32> = env_var_environments::Entity::find()
            .filter(env_var_environments::Column::EnvironmentId.eq(preview.id))
            .all(db.as_ref())
            .await?
            .into_iter()
            .map(|link| link.env_var_id)
            .collect();
        assert_eq!(linked, vec![policy.id], "only the preview policy is linked");

        let old = environments::Entity::find_by_id(deleted_preview.id)
            .one(db.as_ref())
            .await?
            .expect("deleted row still exists");
        assert!(old.deleted_at.is_some());
        let stale_links = env_var_environments::Entity::find()
            .filter(env_var_environments::Column::EnvVarId.eq(stale.id))
            .all(db.as_ref())
            .await?;
        assert_eq!(
            stale_links.len(),
            1,
            "the stale variable keeps its link, so it never becomes global"
        );

        Ok(())
    }

    fn cfg_with_auto_deploy(value: bool) -> temps_entities::deployment_config::DeploymentConfig {
        temps_entities::deployment_config::DeploymentConfig {
            automatic_deploy: Some(value),
            ..Default::default()
        }
    }

    #[test]
    fn auto_deploy_disabled_when_both_configs_missing() {
        assert!(!is_automatic_deploy_enabled(None, None));
    }

    #[test]
    fn auto_deploy_disabled_when_project_off_and_env_missing() {
        let project_cfg = cfg_with_auto_deploy(false);
        assert!(!is_automatic_deploy_enabled(Some(&project_cfg), None));
    }

    #[test]
    fn auto_deploy_enabled_when_project_on_and_env_missing() {
        let project_cfg = cfg_with_auto_deploy(true);
        assert!(is_automatic_deploy_enabled(Some(&project_cfg), None));
    }

    #[test]
    fn auto_deploy_disabled_when_both_sides_off() {
        let project_cfg = cfg_with_auto_deploy(false);
        let env_cfg = cfg_with_auto_deploy(false);
        assert!(!is_automatic_deploy_enabled(
            Some(&project_cfg),
            Some(&env_cfg)
        ));
    }

    #[test]
    fn auto_deploy_enabled_when_env_overrides_project_off() {
        let project_cfg = cfg_with_auto_deploy(false);
        let env_cfg = cfg_with_auto_deploy(true);
        assert!(is_automatic_deploy_enabled(
            Some(&project_cfg),
            Some(&env_cfg)
        ));
    }

    #[test]
    fn auto_deploy_enabled_when_only_env_set_on() {
        let env_cfg = cfg_with_auto_deploy(true);
        assert!(is_automatic_deploy_enabled(None, Some(&env_cfg)));
    }

    #[test]
    fn auto_deploy_env_false_overrides_project_true() {
        // Env explicitly opts out even though project is on — env wins.
        let project_cfg = cfg_with_auto_deploy(true);
        let env_cfg = cfg_with_auto_deploy(false);
        assert!(!is_automatic_deploy_enabled(
            Some(&project_cfg),
            Some(&env_cfg)
        ));
    }

    #[test]
    fn webhook_push_is_skipped_when_auto_deploy_disabled_even_for_first_deploy() {
        assert!(should_skip_git_push_for_auto_deploy(false, false));
    }

    #[test]
    fn initial_creation_coalesces_with_webhook_but_explicit_redeploy_does_not() {
        let mut job = temps_core::GitPushEventJob {
            owner: "owner".into(),
            repo: "repo".into(),
            branch: Some("main".into()),
            tag: None,
            commit: "abc123".into(),
            project_id: 1,
            manual_trigger: true,
            deploy_caller: temps_core::docker_socket_grant::DeployCaller::ProjectWriter,
            rollback_from_deployment_id: None,
            target_environment_id: None,
            recovery_of_deployment_id: None,
            continues_deployment_id: None,
            yields_to_newer: false,
            commits: Vec::new(),
            clearance: temps_core::QueuedClearance::Settled,
        };
        assert!(
            matches!(git_deployment_duplicate_key(&job, None), DeploymentDuplicateKey::Commit(ref commit) if commit == "abc123")
        );
        job.target_environment_id = Some(2);
        let receipt_id = uuid::Uuid::new_v4();
        assert!(
            matches!(git_deployment_duplicate_key(&job, Some(receipt_id)), DeploymentDuplicateKey::DurableCommand(id) if id == receipt_id)
        );
        assert!(matches!(
            git_deployment_duplicate_key(&job, None),
            DeploymentDuplicateKey::Manual
        ));
        job.recovery_of_deployment_id = Some(3);
        assert!(matches!(
            git_deployment_duplicate_key(&job, None),
            DeploymentDuplicateKey::Commit(_)
        ));
    }

    #[test]
    fn manual_trigger_bypasses_auto_deploy_disabled() {
        assert!(!should_skip_git_push_for_auto_deploy(false, true));
    }

    #[test]
    fn auto_deploy_enabled_allows_webhook_push() {
        assert!(!should_skip_git_push_for_auto_deploy(true, false));
    }

    #[test]
    fn auto_deploy_env_none_inherits_project_true() {
        // Env has no explicit setting — inherits project's true.
        let project_cfg = cfg_with_auto_deploy(true);
        let env_cfg = temps_entities::deployment_config::DeploymentConfig {
            automatic_deploy: None,
            ..Default::default()
        };
        assert!(is_automatic_deploy_enabled(
            Some(&project_cfg),
            Some(&env_cfg)
        ));
    }
}
