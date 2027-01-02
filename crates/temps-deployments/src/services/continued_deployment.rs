// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A deployment that moves a running workload to another node, because its
//! own is drained or lost, instead of asking for a new image. It runs the
//! exact image of the deployment it continues.

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use temps_core::DeployImageRequestedJob;
use temps_database::DbConnection;
use temps_entities::deployments;

use super::job_processor::JobProcessorError;

/// What a deployment repeats of the one it continues.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ContinuedImage {
    /// The digest reference it ran.
    pub resolved: Option<String>,
    /// Whether the image was uploaded to this server, which no registry has.
    pub uploaded_locally: bool,
    /// The ID of an uploaded image, checked before it is started.
    pub uploaded_image_id: Option<String>,
}

/// The image the deployment `job` continues ran, when it is the one `job`
/// names. Empty when it continues nothing.
pub(crate) async fn continued_image(
    db: &DbConnection,
    environment_id: i32,
    job: &DeployImageRequestedJob,
) -> Result<ContinuedImage, JobProcessorError> {
    // A job queued by an earlier release names only the deployment it
    // recovers.
    let Some(deployment_id) = job
        .continues_deployment_id
        .or(job.recovery_of_deployment_id)
    else {
        return Ok(ContinuedImage::default());
    };
    let deployment = deployments::Entity::find_by_id(deployment_id)
        .filter(deployments::Column::ProjectId.eq(job.project_id))
        .filter(deployments::Column::EnvironmentId.eq(environment_id))
        .one(db)
        .await
        .map_err(|source| JobProcessorError::RepeatedDeployment {
            deployment_id,
            project_id: job.project_id,
            source,
        })?;
    let Some(deployment) = deployment else {
        return Ok(ContinuedImage::default());
    };
    let metadata = deployment.metadata.unwrap_or_default();
    if metadata.external_image_ref.as_deref() != Some(job.image_ref.as_str()) {
        return Ok(ContinuedImage::default());
    }
    Ok(ContinuedImage {
        resolved: deployment.resolved_image,
        uploaded_locally: metadata.image_uploaded_locally,
        uploaded_image_id: metadata.uploaded_image_id,
    })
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
            image_automation: None,
            continues_deployment_id: continues,
            yields_to_newer: false,
            docker_socket_authorized: false,
        }
    }

    /// The digest is taken over only from the deployment that is repeated:
    /// same project, same environment, same image.
    #[tokio::test]
    async fn a_moved_workload_keeps_the_digest_of_its_own_deployment(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let pinned = format!("registry.example.com/team/app@sha256:{}", "a".repeat(64));
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping the moved workload test: {error}");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let db = test_db.connection_arc();
        let (project, environment, deployment) = setup_test_data(&db).await?;
        let mut deployment: deployments::ActiveModel = deployment.into();
        deployment.metadata = Set(Some(deployments::DeploymentMetadata {
            external_image_ref: Some(TAG.to_string()),
            image_uploaded_locally: true,
            uploaded_image_id: Some("sha256:0f3c9a".to_string()),
            ..Default::default()
        }));
        deployment.resolved_image = Set(Some(pinned.clone()));
        let id = deployment.update(db.as_ref()).await?.id;

        // An uploaded image is in no registry: repeating it without saying so
        // would try to pull it and fail.
        let same = ContinuedImage {
            resolved: Some(pinned),
            uploaded_locally: true,
            uploaded_image_id: Some("sha256:0f3c9a".to_string()),
        };
        let nothing = ContinuedImage::default();
        for (project_id, environment_id, image, expected) in [
            (project.id, environment.id, TAG, &same),
            (project.id, environment.id, "nginx:1", &nothing),
            (project.id, environment.id + 1, TAG, &nothing),
            (project.id + 1, environment.id, TAG, &nothing),
        ] {
            let job = job(project_id, image, Some(id));
            let continued = continued_image(&db, environment_id, &job).await?;
            assert_eq!(&continued, expected, "{environment_id} {image}");
        }

        // As a failover queued it before the deployment was named separately.
        let mut earlier = job(project.id, TAG, None);
        earlier.recovery_of_deployment_id = Some(id);
        let continued = continued_image(&db, environment.id, &earlier).await?;
        assert_eq!(continued, same);

        // A request for an image continues nothing, whatever ran before.
        let request = job(project.id, TAG, None);
        let continued = continued_image(&db, environment.id, &request).await?;
        assert_eq!(continued, nothing);
        Ok(())
    }
}
