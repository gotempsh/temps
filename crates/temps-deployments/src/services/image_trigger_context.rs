// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a deployment created from a queued image job records about why it
//! exists, and whether a job an image source queued still applies.

use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use temps_entities::{deployments, environment_image_sources, environments};

/// Why a queued image deployment exists, as stored in the deployment's
/// `context_vars`. A failover names the deployment it recovers, an
/// image-source scan (ADR-140) names the source and what it resolved, and
/// anything else is the template one-click flow.
pub(super) fn image_deployment_trigger_context(
    job: &temps_core::DeployImageRequestedJob,
    durable_job_id: Option<uuid::Uuid>,
) -> serde_json::Value {
    if let Some(source_deployment_id) = job.recovery_of_deployment_id {
        return serde_json::json!({
            "trigger": "failover_recovery",
            "source": "docker_image",
            "recovery_of_deployment_id": source_deployment_id,
            "durable_job_id": durable_job_id,
        });
    }
    match &job.image_automation {
        Some(automation) => serde_json::json!({
            "trigger": "image_automation",
            "source": "docker_image",
            "image_source_id": automation.source_id,
            "image_tag": automation.tag,
            "image_digest": automation.digest,
            "image_attempt_id": automation.attempt_id,
            "durable_job_id": durable_job_id,
        }),
        None => serde_json::json!({
            "trigger": "template_image",
            "source": "docker_image",
            "durable_job_id": durable_job_id,
        }),
    }
}

/// Why the queued attempt of an image source must not be deployed any more,
/// or `None` when it still applies (ADR-140 D11).
///
/// A job can wait in the queue while a person rolls back, deploys something
/// else, pauses the environment, or pauses, repoints or removes the source.
/// Deploying it then would undo what they did. Call with the environment row locked: every path that
/// creates a deployment holds that lock, so none can appear between this
/// check and the insert.
///
/// A failover recovery is not somebody's decision, so it does not count: it
/// replaced a lost node's copy of what ran before, and the update still goes
/// ahead.
pub(super) async fn stale_image_attempt(
    transaction: &sea_orm::DatabaseTransaction,
    environment: &environments::Model,
    source_id: i32,
    attempt_id: uuid::Uuid,
) -> Result<Option<String>, DbErr> {
    let Some(source) = environment_image_sources::Entity::find_by_id(source_id)
        .filter(environment_image_sources::Column::EnvironmentId.eq(environment.id))
        .lock_exclusive()
        .one(transaction)
        .await?
    else {
        return Ok(Some(format!("image source {source_id} was removed")));
    };
    if source.paused {
        return Ok(Some(format!("image source {source_id} is paused")));
    }
    if source.attempt_id != Some(attempt_id) {
        return Ok(Some(format!(
            "image source {source_id} was changed or found a newer image"
        )));
    }
    // Pausing changes the running deployment and adds none, so it has to be
    // looked at by itself. The source holds the image and sends it again once
    // the environment is resumed.
    if let Some(current_id) = environment.current_deployment_id {
        let paused = deployments::Entity::find_by_id(current_id)
            .filter(deployments::Column::EnvironmentId.eq(environment.id))
            .filter(deployments::Column::State.eq("paused"))
            .one(transaction)
            .await?;
        if paused.is_some() {
            return Ok(Some(format!(
                "the environment's deployment {current_id} is paused"
            )));
        }
    }
    let deployed_since = deployments::Entity::find()
        .select_only()
        .column(deployments::Column::Id)
        .filter(deployments::Column::EnvironmentId.eq(environment.id))
        .filter(
            deployments::Column::Id.gt(source.attempt_baseline_deployment_id.unwrap_or_default()),
        )
        .filter(Expr::cust_with_values(
            "context_vars ->> 'image_attempt_id' IS DISTINCT FROM $1 \
             AND context_vars ->> 'trigger' IS DISTINCT FROM 'failover_recovery'",
            [attempt_id.to_string()],
        ))
        .order_by_desc(deployments::Column::Id)
        .into_tuple::<i32>()
        .one(transaction)
        .await?;
    Ok(deployed_since.map(|deployment_id| {
        format!("deployment {deployment_id} was requested after image source {source_id} was read")
    }))
}

#[cfg(test)]
mod tests {
    use temps_core::{DeployImageRequestedJob, ImageAutomationTrigger};

    use super::*;

    fn image_job() -> DeployImageRequestedJob {
        DeployImageRequestedJob {
            project_id: 1,
            target_environment_id: Some(2),
            image_ref: "ghcr.io/org/app@sha256:abc".to_string(),
            health_check_path: None,
            command: None,
            recovery_of_deployment_id: None,
            docker_socket_authorized: false,
            image_automation: None,
        }
    }

    #[test]
    fn an_image_deployment_records_why_it_exists() {
        let durable = uuid::Uuid::nil();

        let template = image_deployment_trigger_context(&image_job(), Some(durable));
        assert_eq!(template["trigger"], "template_image");
        assert_eq!(template["source"], "docker_image");
        assert_eq!(template["durable_job_id"], durable.to_string());
        assert!(template.get("image_source_id").is_none());

        let mut scanned = image_job();
        scanned.image_automation = Some(ImageAutomationTrigger {
            source_id: 9,
            tag: "v1.4.0".to_string(),
            digest: "sha256:abc".to_string(),
            attempt_id: Some(uuid::Uuid::from_u128(7)),
        });
        let automation = image_deployment_trigger_context(&scanned, None);
        assert_eq!(automation["trigger"], "image_automation");
        assert_eq!(automation["source"], "docker_image");
        assert_eq!(automation["image_source_id"], 9);
        assert_eq!(automation["image_tag"], "v1.4.0");
        assert_eq!(automation["image_digest"], "sha256:abc");
        assert_eq!(
            automation["image_attempt_id"],
            uuid::Uuid::from_u128(7).to_string()
        );
        assert!(automation["durable_job_id"].is_null());

        // A failover recovery of a deployment that an image source created is
        // still a recovery: it names the deployment it replaces.
        scanned.recovery_of_deployment_id = Some(55);
        let recovery = image_deployment_trigger_context(&scanned, None);
        assert_eq!(recovery["trigger"], "failover_recovery");
        assert_eq!(recovery["recovery_of_deployment_id"], 55);
    }
}
