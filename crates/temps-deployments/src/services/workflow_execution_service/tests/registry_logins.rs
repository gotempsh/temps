// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The registry logins the deployment jobs pull private images with.

use super::*;
use crate::jobs::{BuildImageJob, DeployImageJob, PullExternalImageJob};
use crate::services::workflow_execution_service::job_registry::{FromJobRecord, JobRecord};
use temps_registry_logins::{RegistryCredentialSource, RegistryCredentials};

const IMAGE: &str = "registry.example.com/team/app:1";

/// One login: this project's, for this image's registry.
struct OneLogin {
    project_id: i32,
}

#[async_trait]
impl RegistryCredentialSource for OneLogin {
    async fn credentials(&self, project_id: i32, image: &str) -> Option<RegistryCredentials> {
        (project_id == self.project_id && image == IMAGE).then(|| RegistryCredentials {
            login_id: 1,
            server_address: "registry.example.com".to_string(),
            username: "robot".to_string(),
            password: "s3cret-one".into(),
        })
    }

    async fn credentials_for_builds(&self, project_id: i32) -> Vec<RegistryCredentials> {
        self.credentials(project_id, IMAGE)
            .await
            .into_iter()
            .collect()
    }
}

/// The control plane pulls with the login, a worker is given the same one, and
/// a build gets it for its base images.
#[tokio::test]
async fn pulls_and_builds_use_the_projects_login() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(test_db) => test_db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, environment, deployment) = create_test_data(&db).await?;
    let service = WorkflowExecutionService {
        registry_logins: Arc::new(OneLogin {
            project_id: project.id,
        }),
        ..service_with_docker_handle(db.clone(), disabled_docker_handle()).await?
    };

    for (image, expected) in [(IMAGE, Some("s3cret-one")), ("nginx:1", None)] {
        let mut pull = planned_job(deployment.id, JOB_UNDER_TEST, "PullExternalImageJob");
        pull.job_config = Some(serde_json::json!({ "image_ref": image }));
        let mut deploy = planned_job(deployment.id, JOB_UNDER_TEST, "DeployImageJob");
        deploy.job_config = Some(serde_json::json!({
            "use_external_image": true,
            "image_name": image,
        }));
        let record = |db_job| JobRecord {
            service: &service,
            project: &project,
            environment: &environment,
            deployment: &deployment,
            db_job,
        };

        let here = PullExternalImageJob::from_record(&record(&pull))
            .await?
            .registry_credentials;
        assert_eq!(
            here.as_ref().and_then(|login| login.password.as_deref()),
            expected
        );
        let on_a_worker = DeployImageJob::from_record(&record(&deploy))
            .await?
            .registry_credentials;
        assert_eq!(
            on_a_worker
                .as_ref()
                .and_then(|login| login.password.as_deref()),
            expected
        );
        if let (Some(here), Some(on_a_worker)) = (here, on_a_worker) {
            assert_eq!(here.serveraddress.as_deref(), Some("registry.example.com"));
            assert_eq!(on_a_worker.server_address, here.serveraddress);
            assert_eq!(on_a_worker.username, here.username);
        }
    }

    let build = planned_job(deployment.id, JOB_UNDER_TEST, "BuildImageJob");
    for (project_id, expected) in [
        (
            project.id,
            vec!["registry.example.com", "registry.example.com:443"],
        ),
        (project.id + 1, vec![]),
    ] {
        let service = WorkflowExecutionService {
            registry_logins: Arc::new(OneLogin { project_id }),
            ..service_with_docker_handle(db.clone(), disabled_docker_handle()).await?
        };
        let job = BuildImageJob::from_record(&JobRecord {
            service: &service,
            project: &project,
            environment: &environment,
            deployment: &deployment,
            db_job: &build,
        })
        .await?;
        assert_eq!(
            job.registry_credentials().registries().collect::<Vec<_>>(),
            expected
        );
    }
    Ok(())
}
