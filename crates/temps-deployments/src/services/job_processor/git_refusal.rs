// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Git deployments that are recorded without being made.

use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set,
    TransactionTrait,
};
use temps_core::{Job, JobQueue};
use temps_database::DbConnection;
use temps_entities::deployments;
use tracing::{info, warn};

use super::JobProcessorError;

/// Why a Git deployment of a project holding host Docker access was recorded
/// without being built: the caller was not an instance administrator.
pub(super) fn instance_admin_required_git_deployment_reason(project_slug: &str) -> String {
    format!(
        "Not deployed: this deployment was requested by a Git push or by someone who is not an \
         instance administrator, and no jobs were created. {}",
        temps_core::docker_socket_grant::granted_project_deploy_reason(project_slug)
    )
}

/// `context_vars` key marking a deployment recorded only to show a refusal.
pub(crate) const REFUSED_DEPLOYMENT_CONTEXT_KEY: &str = "refused";

/// [`REFUSED_DEPLOYMENT_CONTEXT_KEY`] value of a Git deployment refused
/// because only an instance administrator may deploy the project.
pub(crate) const REFUSED_INSTANCE_ADMIN_REQUIRED: &str = "instance_admin_required";

/// [`REFUSED_DEPLOYMENT_CONTEXT_KEY`] value of a deployment asked for by hand
/// that nobody approved, in an environment that needs it by now.
const REFUSED_SECOND_PERSON_REQUIRED: &str = "second_person_required";

/// [`REFUSED_DEPLOYMENT_CONTEXT_KEY`] value of an approved deployment whose
/// project changed before it was made.
const REFUSED_APPROVAL_OUT_OF_DATE: &str = "approval_out_of_date";

/// Why a Git deployment is recorded without being made.
#[derive(Debug)]
pub(super) enum GitRefusal {
    /// Only an instance administrator may deploy the project (ADR 045).
    InstanceAdminRequired,
    /// Nobody was asked, and the environment needs a second person by now
    /// (ADR-136).
    SecondPersonRequired(crate::services::services::DeploymentInsertError),
    /// Approved for a project that has changed since.
    ApprovalOutOfDate(temps_core::ClearanceRefused),
}

impl GitRefusal {
    fn marker(&self) -> &'static str {
        match self {
            Self::InstanceAdminRequired => REFUSED_INSTANCE_ADMIN_REQUIRED,
            Self::SecondPersonRequired(_) => REFUSED_SECOND_PERSON_REQUIRED,
            Self::ApprovalOutOfDate(_) => REFUSED_APPROVAL_OUT_OF_DATE,
        }
    }

    fn reason(&self, project_slug: &str) -> String {
        match self {
            Self::InstanceAdminRequired => {
                instance_admin_required_git_deployment_reason(project_slug)
            }
            Self::SecondPersonRequired(refused) => {
                format!("Not deployed: {refused}. Deploy again to have it held for approval.")
            }
            Self::ApprovalOutOfDate(refused) => format!("Not deployed: {refused}."),
        }
    }

    /// What an earlier delivery of the same request left behind, which this
    /// one must not add to: the same refusal of the same commit for a push;
    /// any deployment of the same job for one somebody asked for, who may ask
    /// for that commit again. That includes the deployment itself, when it
    /// was made before the project changed.
    fn earlier_delivery(
        &self,
        deployment: &deployments::ActiveModel,
    ) -> Option<sea_orm::Condition> {
        match self {
            Self::InstanceAdminRequired => match &deployment.commit_sha {
                sea_orm::ActiveValue::Set(Some(commit)) => Some(
                    sea_orm::Condition::all()
                        .add(deployments::Column::State.eq("failed"))
                        .add(deployments::Column::CommitSha.eq(commit.as_str()))
                        .add(Expr::cust(format!(
                            "context_vars ->> '{REFUSED_DEPLOYMENT_CONTEXT_KEY}' = '{}'",
                            self.marker()
                        ))),
                ),
                _ => None,
            },
            Self::SecondPersonRequired(_) | Self::ApprovalOutOfDate(_) => {
                let job_id = match &deployment.context_vars {
                    sea_orm::ActiveValue::Set(Some(context)) => {
                        context.get("durable_job_id")?.as_str()?.to_string()
                    }
                    _ => return None,
                };
                Some(sea_orm::Condition::all().add(Expr::cust_with_values(
                    "context_vars ->> 'durable_job_id' = $1",
                    [job_id],
                )))
            }
        }
    }
}

/// SQL condition that holds for every deployment except one recorded only to
/// show a refusal. NULL-safe: a deployment with no `context_vars`, or without
/// the key, is not refused.
pub(crate) fn not_refused_sql() -> String {
    format!("COALESCE(deployments.context_vars->>'{REFUSED_DEPLOYMENT_CONTEXT_KEY}', '') = ''")
}

/// Record a Git deployment that was refused, so the refusal is visible in the
/// project's deployment history instead of a push or a request silently doing
/// nothing.
///
/// The row is written directly as `failed` with no jobs and is marked refused
/// in its `context_vars`: it never passes the generation fence, the route
/// promotion check skips it (so it does not supersede an in-flight deployment
/// that was allowed), and it never becomes the environment's current
/// deployment. The lookup for an earlier record of the same refusal and the
/// insert run in one transaction under the environment's generation lock, so
/// concurrent redeliveries record one refusal and send one event.
pub(super) async fn record_refused_git_deployment(
    db: &DbConnection,
    queue: &dyn JobQueue,
    project: &temps_entities::projects::Model,
    environment: &temps_entities::environments::Model,
    mut new_deployment: deployments::ActiveModel,
    refusal: &GitRefusal,
) -> Result<Option<deployments::Model>, JobProcessorError> {
    let reason = refusal.reason(&project.slug);
    let creation_failed = |operation: &'static str, error: sea_orm::DbErr| {
        JobProcessorError::DeploymentCreationFailed {
            project_id: project.id,
            environment_id: environment.id,
            operation,
            reason: error.to_string(),
        }
    };

    let transaction = db
        .begin()
        .await
        .map_err(|e| creation_failed("start recording a refused Git deployment", e))?;
    crate::services::services::lock_environment_for_deployment_generation(
        &transaction,
        project.id,
        environment.id,
    )
    .await
    .map_err(|e| creation_failed("lock the environment to record a refused Git deployment", e))?;

    if let Some(earlier) = refusal.earlier_delivery(&new_deployment) {
        let existing = deployments::Entity::find()
            .filter(deployments::Column::ProjectId.eq(project.id))
            .filter(deployments::Column::EnvironmentId.eq(environment.id))
            .filter(earlier)
            .order_by_desc(deployments::Column::CreatedAt)
            .order_by_desc(deployments::Column::Id)
            .one(&transaction)
            .await
            .map_err(|e| creation_failed("look up an earlier delivery of a Git deployment", e))?
            // Made again by its redelivery, so refused there instead.
            .filter(|existing| !super::is_restart_interrupted_durable_deployment(existing));
        if let Some(existing) = existing {
            info!(
                project_id = project.id,
                environment_id = environment.id,
                deployment_id = existing.id,
                state = existing.state,
                refused = refusal.marker(),
                "An earlier delivery of this Git deployment was already handled"
            );
            return Ok(None);
        }
    }

    let mut context_vars = match new_deployment.context_vars.take().flatten() {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    context_vars.insert(
        REFUSED_DEPLOYMENT_CONTEXT_KEY.to_string(),
        serde_json::Value::String(refusal.marker().to_string()),
    );
    let now = chrono::Utc::now();
    new_deployment.context_vars = Set(Some(serde_json::Value::Object(context_vars)));
    new_deployment.state = Set("failed".to_string());
    new_deployment.cancelled_reason = Set(Some(reason.clone()));
    new_deployment.created_at = Set(now);
    new_deployment.finished_at = Set(Some(now));
    new_deployment.updated_at = Set(now);
    let deployment = new_deployment
        .insert(&transaction)
        .await
        .map_err(|e| creation_failed("record a refused Git deployment", e))?;
    transaction
        .commit()
        .await
        .map_err(|e| creation_failed("commit a refused Git deployment", e))?;

    info!(
        project_id = project.id,
        environment_id = environment.id,
        deployment_id = deployment.id,
        refused = refusal.marker(),
        "Recorded a refused Git deployment as failed"
    );

    // Notify like any other failed deployment (webhooks, plugins). The row is
    // already the durable record, so a lost event only loses the notification.
    if let Err(e) = queue
        .send(Job::DeploymentFailed(temps_core::DeploymentFailedJob {
            deployment_id: deployment.id,
            project_id: project.id,
            environment_id: environment.id,
            environment_name: environment.name.clone(),
            error_message: Some(reason),
        }))
        .await
    {
        warn!(
            deployment_id = deployment.id,
            project_id = project.id,
            "Failed to send DeploymentFailed event for a refused Git deployment: {e}"
        );
    }

    Ok(Some(deployment))
}
