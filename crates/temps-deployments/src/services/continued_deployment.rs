// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A deployment that moves a running workload to another node, because its
//! own is drained or lost, instead of asking for a new image. It runs the
//! exact image of the deployment it continues, and is not held to an image
//! policy turned on since that one started.

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use temps_core::DeployImageRequestedJob;
use temps_database::DbConnection;
use temps_entities::deployments;

use super::job_processor::JobProcessorError;

/// `context_vars` key naming the deployment that is continued. Written only
/// by the server, when it queues such a move.
pub(crate) const CONTINUES_DEPLOYMENT_KEY: &str = "continues_deployment_id";

/// The deployment whose running workload `deployment` moves, if it moves one.
pub(crate) fn continued_deployment(deployment: &deployments::Model) -> Option<i64> {
    deployment
        .context_vars
        .as_ref()?
        .get(CONTINUES_DEPLOYMENT_KEY)?
        .as_i64()
}

/// What a queued image deployment takes over from the one it continues.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ContinuedDeployment {
    deployment_id: Option<i32>,
    /// The digest reference that deployment recorded for the same image.
    pub resolved_image: Option<String>,
}

impl ContinuedDeployment {
    pub(crate) async fn of_job(
        db: &DbConnection,
        environment_id: i32,
        job: &DeployImageRequestedJob,
    ) -> Result<Self, JobProcessorError> {
        // A job queued by an earlier release names only the deployment it
        // recovers.
        let Some(deployment_id) = job
            .continues_deployment_id
            .or(job.recovery_of_deployment_id)
        else {
            return Ok(Self::default());
        };
        let deployment = deployments::Entity::find_by_id(deployment_id)
            .filter(deployments::Column::ProjectId.eq(job.project_id))
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .one(db)
            .await
            .map_err(|e| {
                JobProcessorError::DatabaseError(format!(
                    "load deployment {deployment_id} of project {} to repeat its image: {e}",
                    job.project_id
                ))
            })?;
        let same_image = |deployment: &deployments::Model| {
            deployment
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.external_image_ref.as_deref())
                == Some(job.image_ref.as_str())
        };
        Ok(Self {
            deployment_id: Some(deployment_id),
            resolved_image: deployment
                .filter(same_image)
                .and_then(|deployment| deployment.resolved_image),
        })
    }

    /// The new deployment's `context_vars`: why it exists, and which one it
    /// continues.
    pub(crate) fn trigger_context(
        &self,
        job: &DeployImageRequestedJob,
        durable_job_id: Option<uuid::Uuid>,
    ) -> serde_json::Value {
        let mut context = serde_json::Map::new();
        let trigger = match job.recovery_of_deployment_id {
            Some(source_deployment_id) => {
                context.insert(
                    "recovery_of_deployment_id".to_string(),
                    source_deployment_id.into(),
                );
                "failover_recovery"
            }
            None => "template_image",
        };
        context.insert("trigger".to_string(), trigger.into());
        context.insert("source".to_string(), "docker_image".into());
        context.insert(
            "durable_job_id".to_string(),
            durable_job_id.map(|id| id.to_string()).into(),
        );
        if let Some(id) = self.deployment_id {
            context.insert(CONTINUES_DEPLOYMENT_KEY.to_string(), id.into());
        }
        context.into()
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::{ActiveModelTrait, Set};
    use temps_test_utils::TestDatabase;

    use super::super::services::tests::setup_test_data;
    use super::*;

    const TAG: &str = "registry.example.com/team/app:main";

    fn job(project_id: i32, image: &str, continues: Option<i32>) -> DeployImageRequestedJob {
        DeployImageRequestedJob {
            project_id,
            target_environment_id: None,
            image_ref: image.to_string(),
            health_check_path: None,
            command: None,
            recovery_of_deployment_id: None,
            continues_deployment_id: continues,
            docker_socket_authorized: false,
        }
    }

    /// The digest is taken over only from the deployment that is repeated:
    /// same project, same environment, same image.
    #[tokio::test]
    async fn a_moved_workload_keeps_the_digest_of_its_own_deployment(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let pinned = format!("registry.example.com/team/app@sha256:{}", "a".repeat(64));
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let (project, environment, deployment) = setup_test_data(&db).await?;
        let mut deployment: deployments::ActiveModel = deployment.into();
        deployment.metadata = Set(Some(deployments::DeploymentMetadata {
            external_image_ref: Some(TAG.to_string()),
            ..Default::default()
        }));
        deployment.resolved_image = Set(Some(pinned.clone()));
        let id = deployment.update(db.as_ref()).await?.id;

        for (project_id, environment_id, image, expected) in [
            (project.id, environment.id, TAG, Some(pinned.clone())),
            (project.id, environment.id, "nginx:1", None),
            (project.id, environment.id + 1, TAG, None),
            (project.id + 1, environment.id, TAG, None),
        ] {
            let job = job(project_id, image, Some(id));
            let continued = ContinuedDeployment::of_job(&db, environment_id, &job).await?;
            assert_eq!(
                continued.resolved_image, expected,
                "{environment_id} {image}"
            );
        }

        // As a failover queued it before the deployment was named separately.
        let mut earlier = job(project.id, TAG, None);
        earlier.recovery_of_deployment_id = Some(id);
        let continued = ContinuedDeployment::of_job(&db, environment.id, &earlier).await?;
        assert_eq!(continued.resolved_image, Some(pinned));
        assert_eq!(
            continued.trigger_context(&earlier, Some(uuid::Uuid::nil())),
            serde_json::json!({
                "trigger": "failover_recovery",
                "source": "docker_image",
                "recovery_of_deployment_id": id,
                "continues_deployment_id": id,
                "durable_job_id": uuid::Uuid::nil().to_string(),
            })
        );

        // A request for an image continues nothing, whatever ran before.
        let request = job(project.id, TAG, None);
        let continued = ContinuedDeployment::of_job(&db, environment.id, &request).await?;
        assert_eq!(continued, ContinuedDeployment::default());
        assert_eq!(
            continued.trigger_context(&request, None),
            serde_json::json!({
                "trigger": "template_image",
                "source": "docker_image",
                "durable_job_id": null,
            })
        );
        Ok(())
    }
}
