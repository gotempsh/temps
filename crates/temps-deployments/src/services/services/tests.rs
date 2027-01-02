// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::cleanup::{recorded_container_ownership, RecordedContainerOwnership};
use super::redeploy::check_redeploy_plan_batch;
use super::reuse::deployment_asset_origin;
use super::*;
use axum::http::StatusCode;
use temps_deployer::image_admission::{
    ImageAdmission, ImageAdmissionDecision, ImageAdmissionRequest,
};
use temps_presets::stored_preset::StoredPresetConfigExt;

use chrono::Utc;
use mockall::mock;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};

use std::sync::Arc;
use temps_core::EncryptionService;

struct NoopImageBuilder;

#[async_trait::async_trait]
impl temps_deployer::ImageBuilder for NoopImageBuilder {
    async fn build_image(
        &self,
        request: temps_deployer::BuildRequest,
    ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
        Ok(temps_deployer::BuildResult {
            image_id: "sha256:test".to_string(),
            image_name: request.image_name,
            size_bytes: 0,
            build_duration_ms: 0,
        })
    }

    async fn build_image_with_callback(
        &self,
        request: temps_deployer::BuildRequestWithCallback,
    ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
        self.build_image(request.request).await
    }

    async fn import_image(
        &self,
        _image_path: std::path::PathBuf,
        _tag: &str,
    ) -> Result<String, temps_deployer::BuilderError> {
        Ok("sha256:test".to_string())
    }

    async fn save_image(
        &self,
        _image_name: &str,
        _output_path: &std::path::Path,
    ) -> Result<(), temps_deployer::BuilderError> {
        Ok(())
    }

    async fn extract_from_image(
        &self,
        _image_name: &str,
        _source_path: &str,
        _destination_path: &std::path::Path,
    ) -> Result<(), temps_deployer::BuilderError> {
        Ok(())
    }

    async fn list_images(&self) -> Result<Vec<String>, temps_deployer::BuilderError> {
        Ok(Vec::new())
    }

    async fn remove_image(&self, _image_name: &str) -> Result<(), temps_deployer::BuilderError> {
        Ok(())
    }

    async fn inspect_image(
        &self,
        image_name: &str,
    ) -> Result<temps_deployer::ImageInfo, temps_deployer::BuilderError> {
        Ok(temps_deployer::ImageInfo {
            id: "sha256:test".to_string(),
            architecture: "amd64".to_string(),
            os: "linux".to_string(),
            platform: "linux/amd64".to_string(),
            size_bytes: 0,
            tags: vec![image_name.to_string()],
            created: None,
            working_dir: None,
            config: None,
            repo_digests: Vec::new(),
        })
    }

    /// Docker lists the registry digest an image was asked for by.
    async fn image_identity(
        &self,
        image_name: &str,
    ) -> Result<temps_deployer::LocalImageIdentity, temps_deployer::BuilderError> {
        Ok(temps_deployer::LocalImageIdentity {
            id: "sha256:test".to_string(),
            repo_digests: image_name
                .contains('@')
                .then(|| image_name.to_string())
                .into_iter()
                .collect(),
        })
    }

    fn get_native_platform(&self) -> String {
        "linux/amd64".to_string()
    }
}

#[test]
fn record_not_inserted_is_not_treated_as_a_unique_violation() {
    // This insert never uses `on_conflict().do_nothing()`, so a bare
    // `RecordNotInserted` cannot be produced by the race this check
    // exists to catch, and must not be misclassified as one.
    assert!(!is_unique_violation(&sea_orm::DbErr::RecordNotInserted));
}

#[test]
fn unrelated_database_errors_are_not_treated_as_a_unique_violation() {
    assert!(!is_unique_violation(&sea_orm::DbErr::Custom(
        "connection reset by peer".to_string()
    )));
}

use temps_entities::deployment_jobs;
use temps_entities::types::JobStatus;
use temps_entities::{
    deployment_config::DeploymentConfig, deployments, env_vars, environments, preset::Preset,
    projects, upstream_config::UpstreamList,
};
use temps_test_utils::TestDatabase;

// Mock for other services
mock! {
    LogService {}
}

mock! {
    ConfigService {}
}

mock! {
    QueueService {}
    #[async_trait::async_trait]
    impl temps_core::JobQueue for QueueService {
        async fn send(&self, job: temps_core::Job) -> Result<(), temps_core::QueueError>;
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver>;
    }
}

mock! {
    DockerLogService {}
}

mock! {
    JobReceiver {}
    #[async_trait::async_trait]
    impl temps_core::JobReceiver for JobReceiver {
        async fn recv(&mut self) -> Result<temps_core::Job, temps_core::QueueError>;
    }
}

mock! {
    pub(crate) ContainerDeployer {}
    #[async_trait::async_trait]
    impl temps_deployer::ContainerDeployer for ContainerDeployer {
        async fn exec_in_container(&self, container_id: &str, command: Vec<String>, timeout: std::time::Duration) -> Result<temps_deployer::ExecResult, temps_deployer::DeployerError>;
        async fn deploy_container(&self, request: temps_deployer::DeployRequest) -> Result<temps_deployer::DeployResult, temps_deployer::DeployerError>;
        async fn start_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
        async fn stop_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
        async fn stop_container_with_grace(&self, container_id: &str, grace: std::time::Duration) -> Result<(), temps_deployer::DeployerError>;
        async fn pause_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
        async fn resume_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
        async fn remove_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
        async fn get_container_info(&self, container_id: &str) -> Result<temps_deployer::ContainerInfo, temps_deployer::DeployerError>;
        async fn get_container_stats(&self, container_id: &str) -> Result<temps_deployer::ContainerStats, temps_deployer::DeployerError>;
        async fn list_containers(&self) -> Result<Vec<temps_deployer::ContainerInfo>, temps_deployer::DeployerError>;
        async fn get_container_logs(&self, container_id: &str) -> Result<String, temps_deployer::DeployerError>;
        async fn stream_container_logs(&self, container_id: &str) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, temps_deployer::DeployerError>;
        async fn image_exists(&self, image_name: &str) -> Result<bool, temps_deployer::DeployerError>;
    }
}
fn create_test_external_service_manager(
    db: Arc<temps_database::DbConnection>,
) -> Arc<temps_providers::ExternalServiceManager> {
    let encryption_service = create_test_encryption_service();
    let docker = Arc::new(bollard::Docker::connect_with_local_defaults().ok().unwrap());
    let dns_registry = Arc::new(temps_providers::DnsRegistry::new(db.clone()));
    Arc::new(temps_providers::ExternalServiceManager::new(
        db,
        encryption_service,
        docker,
        dns_registry,
    ))
}

fn create_test_encryption_service() -> Arc<EncryptionService> {
    Arc::new(
        EncryptionService::new("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
            .unwrap(),
    )
}

pub(crate) async fn setup_test_data(
    db: &Arc<temps_database::DbConnection>,
) -> Result<(projects::Model, environments::Model, deployments::Model), Box<dyn std::error::Error>>
{
    // Create test project
    let project = projects::ActiveModel {
        name: Set("Test Project".to_string()),
        slug: Set("test-project".to_string()),
        repo_owner: Set("test-owner".to_string()),
        repo_name: Set("test-repo".to_string()),
        main_branch: Set("main".to_string()),
        git_provider_connection_id: Set(Some(1)),
        preset: Set(Preset::NextJs),
        directory: Set("/".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        deleted_at: Set(None),
        is_deleted: Set(false),
        deployment_config: Set(Some(DeploymentConfig::default())),
        last_deployment: Set(None),
        ..Default::default()
    };
    let project = project.insert(db.as_ref()).await?;
    // As a project from before the choice of API access: full access.
    temps_entities::project_deployment_api_access::Entity::delete_by_id(project.id)
        .exec(db.as_ref())
        .await?;

    // Create test environment
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Test Environment".to_string()),
        slug: Set("test".to_string()),
        host: Set("test.example.com".to_string()), // Add required host field
        upstreams: Set(UpstreamList::default()),   // Add required upstreams field (empty array)
        current_deployment_id: Set(None),
        subdomain: Set("test.example.com".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let environment = environment.insert(db.as_ref()).await?;

    // Create test deployment
    let deployment = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("test-deployment-123".to_string()),
        state: Set("deployed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        image_name: Set(Some("nginx:latest".to_string())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let deployment = deployment.insert(db.as_ref()).await?;

    Ok((project, environment, deployment))
}

/// ADR 045: proves `DeployImageJob::persist_docker_socket_mounted`'s
/// write is visible through the *exact* read path exec authorization
/// uses -- `DeploymentService::deployment_docker_socket_mounted` --
/// against a real database, and that it does not disturb a sibling
/// deployment's row. `guard_exec_against`'s own tests exercise the
/// boolean as a hand-supplied literal, which would keep passing even if
/// this write silently stopped happening; this is the test that would
/// actually fail in that case.
#[tokio::test]
async fn persist_docker_socket_mounted_is_visible_through_the_deployment_service() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return;
        }
        Err(error) => panic!("failed to prepare test database: {error}"),
    };
    let db = test_db.connection_arc();
    let (project, environment, deployment) = setup_test_data(&db)
        .await
        .expect("create deployment fixtures");
    // A second deployment of the *same* project/environment -- the write
    // must target only the row it was asked to persist, not every
    // deployment of that project.
    let sibling_deployment = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("test-deployment-sibling".to_string()),
        state: Set("deployed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert sibling deployment");

    let deployment_service = create_deployment_service_for_test(db.clone());
    assert!(
        !deployment_service
            .deployment_docker_socket_mounted(deployment.id)
            .await
            .expect("read freshly-created deployment"),
        "a freshly-created deployment must not already read as socket-mounted"
    );

    let job = crate::jobs::DeployImageJobBuilder::new(
        project.slug.clone(),
        temps_core::docker_socket_grant::DeployCaller::Platform,
    )
    .job_id("deploy".to_string())
    .build_job_id("build".to_string())
    .target(crate::jobs::DeploymentTarget::Docker {
        registry_url: "local".to_string(),
        network: None,
    })
    .service_name(project.slug.clone())
    .failed_container_retention(db.clone(), deployment.id)
    .build(Arc::new(MockContainerDeployer::new()))
    .expect("valid deploy job");
    let context = crate::workflow::WorkflowContext::new(
        "run-persist".to_string(),
        deployment.id,
        project.id,
        environment.id,
        Arc::new(NoopLogWriter),
    );

    job.persist_docker_socket_mounted(&context).await;

    assert!(
        deployment_service
            .deployment_docker_socket_mounted(deployment.id)
            .await
            .expect("read the deployment after the write"),
        "the write must be visible through the read path exec authorization uses"
    );
    assert!(
        !deployment_service
            .deployment_docker_socket_mounted(sibling_deployment.id)
            .await
            .expect("read the sibling deployment"),
        "persisting one deployment's mount must not affect a sibling deployment's row"
    );
}

/// The hosting check used by rollback and promotion: it lives in the
/// service so the handlers never read the project row themselves.
#[tokio::test]
async fn externally_hosted_projects_are_refused_before_a_deployment_is_created() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return;
        }
        Err(error) => panic!("failed to prepare test database: {error}"),
    };
    let db = test_db.connection_arc();
    let (project, _environment, _deployment) = setup_test_data(&db)
        .await
        .expect("create deployment fixtures");
    let service = create_deployment_service_for_test(db.clone());

    assert!(
        service
            .ensure_project_hosted_locally(project.id)
            .await
            .is_ok(),
        "a hosted project may be deployed"
    );
    // A missing project is left for the operation itself to report.
    assert!(service
        .ensure_project_hosted_locally(project.id + 10_000)
        .await
        .is_ok());

    let mut external: projects::ActiveModel = project.clone().into();
    external.hosting = Set(temps_entities::types::Hosting::External);
    external
        .update(db.as_ref())
        .await
        .expect("mark the project external");

    match service.ensure_project_hosted_locally(project.id).await {
        Err(DeploymentError::ProjectHostedExternally {
            project_id,
            project_name,
            reason,
        }) => {
            assert_eq!(project_id, project.id);
            assert_eq!(project_name, project.name);
            assert!(reason.contains(&project.name), "{reason}");
        }
        other => panic!("expected ProjectHostedExternally, got {other:?}"),
    }
}

struct NoopLogWriter;

#[async_trait::async_trait]
impl crate::workflow::LogWriter for NoopLogWriter {
    async fn write_log(&self, _message: String) -> Result<(), crate::workflow::WorkflowError> {
        Ok(())
    }

    fn stage_id(&self) -> i32 {
        1
    }
}

#[tokio::test]
async fn legacy_asset_origin_walks_partial_reuse_metadata_to_original_build() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) => {
            println!("Test database not available, skipping: {error}");
            return;
        }
    };
    let db = test_db.connection_arc().clone();
    let (project, environment, original) = setup_test_data(&db)
        .await
        .expect("create deployment fixtures");

    let first_reuse = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("legacy-promotion".to_string()),
        state: Set("deployed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        context_vars: Set(Some(serde_json::json!({
            "trigger": "promotion",
            "source_deployment_id": original.id,
            "source_environment_id": original.environment_id,
        }))),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert legacy promotion");

    let second_reuse = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("legacy-rollback".to_string()),
        state: Set("deployed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        context_vars: Set(Some(serde_json::json!({
            "trigger": "rollback",
            "source_deployment_id": first_reuse.id,
        }))),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert legacy rollback");

    let origin = deployment_asset_origin(db.as_ref(), &second_reuse)
        .await
        .expect("legacy reuse metadata should resolve");

    assert_eq!(origin.deployment_id, original.id);
    assert_eq!(origin.environment_id, original.environment_id);
    assert_eq!(origin.slug, original.slug);
}

#[tokio::test]
async fn latest_deployment_media_keeps_current_media_and_reports_latest_attempt() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) => {
            println!("Test database not available, skipping: {error}");
            return;
        }
    };
    let db = test_db.connection_arc().clone();
    let (project, environment, old_deployment) = setup_test_data(&db)
        .await
        .expect("create deployment fixtures");
    let service = create_deployment_service_for_test(db.clone());
    let status_without_media = service
        .get_latest_deployment_media(&[project.id])
        .await
        .expect("query a latest attempt without current or historical media");
    assert_eq!(status_without_media.len(), 1);
    assert_eq!(status_without_media[0].latest_attempt_status, "deployed");
    assert_eq!(status_without_media[0].url, None);
    assert_eq!(status_without_media[0].screenshot_location, None);

    let old_screenshot = "screenshots/old.webp".to_string();
    let mut old: deployments::ActiveModel = old_deployment.into();
    old.screenshot_location = Set(Some(old_screenshot));
    old.created_at = Set(Utc::now() - chrono::Duration::hours(1));
    old.update(db.as_ref())
        .await
        .expect("update old deployment");

    let newest_slug = "newest-deployment".to_string();
    let newest_screenshot = "screenshots/newest.webp".to_string();
    let newest = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set(newest_slug.clone()),
        state: Set("completed".to_string()),
        screenshot_location: Set(Some(newest_screenshot.clone())),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert newest deployment");
    let mut environment: environments::ActiveModel = environment.into();
    environment.current_deployment_id = Set(Some(newest.id));
    let environment = environment
        .update(db.as_ref())
        .await
        .expect("set current deployment");

    let media = service
        .get_latest_deployment_media(&[project.id, i32::MAX])
        .await
        .expect("query latest deployment media");

    assert_eq!(media.len(), 1);
    assert_eq!(media[0].project_id, project.id);
    assert_eq!(media[0].latest_attempt_status, "completed");
    assert_eq!(
        media[0].screenshot_location.as_deref(),
        Some(newest_screenshot.as_str())
    );
    assert!(media[0]
        .url
        .as_deref()
        .is_some_and(|url| url.contains(&newest_slug)));

    let failed_attempt = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("failed-attempt".to_string()),
        state: Set("failed".to_string()),
        screenshot_location: Set(None),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        created_at: Set(Utc::now() + chrono::Duration::seconds(1)),
        updated_at: Set(Utc::now() + chrono::Duration::seconds(1)),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert failed latest attempt");
    let media_after_failure = service
        .get_latest_deployment_media(&[project.id])
        .await
        .expect("query current media after a failed attempt");
    assert_eq!(media_after_failure[0].latest_attempt_status, "failed");
    assert_eq!(
        media_after_failure[0].screenshot_location.as_deref(),
        Some(newest_screenshot.as_str())
    );
    assert!(media_after_failure[0]
        .url
        .as_deref()
        .is_some_and(|url| url.contains(&newest_slug)));
    assert_ne!(failed_attempt.id, newest.id);

    let mut environment: environments::ActiveModel = environment.into();
    environment.current_deployment_id = Set(None);
    environment
        .update(db.as_ref())
        .await
        .expect("clear current deployment");
    let historical_media = service
        .get_latest_deployment_media(&[project.id])
        .await
        .expect("query historical screenshot fallback");
    assert_eq!(historical_media.len(), 1);
    assert_eq!(historical_media[0].latest_attempt_status, "failed");
    assert_eq!(historical_media[0].url, None);
    assert_eq!(
        historical_media[0].screenshot_location.as_deref(),
        Some(newest_screenshot.as_str())
    );
}

async fn setup_test_environment_variables(
    db: &Arc<temps_database::DbConnection>,
    project_id: i32,
    environment_id: i32,
) -> Result<(), Box<dyn std::error::Error>> {
    // Create project-level environment variables
    let project_env = env_vars::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(None),
        key: Set("PROJECT_VAR".to_string()),
        value: Set("project_value".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    project_env.insert(db.as_ref()).await?;

    // Create environment-specific environment variables
    let env_specific = env_vars::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(Some(environment_id)),
        key: Set("ENV_VAR".to_string()),
        value: Set("env_value".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    env_specific.insert(db.as_ref()).await?;

    // Override project var at environment level
    let env_override = env_vars::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(Some(environment_id)),
        key: Set("PROJECT_VAR".to_string()),
        value: Set("overridden_value".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    env_override.insert(db.as_ref()).await?;

    Ok(())
}

fn spawn_test_readiness_proxy() -> String {
    let listener =
        std::net::TcpListener::bind("127.0.0.1:0").expect("bind rollback readiness proxy");
    listener
        .set_nonblocking(true)
        .expect("make rollback readiness proxy nonblocking");
    let address = listener.local_addr().expect("read readiness proxy address");
    let listener =
        tokio::net::TcpListener::from_std(listener).expect("create async rollback readiness proxy");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });
    address.to_string()
}

/// What a test's mock deployer says when a rollback asks whether this
/// control plane still holds an image.
#[derive(Clone, Copy, Debug)]
pub(super) enum ControlPlaneImages {
    /// Every image asked about is still here.
    Held,
    /// Every image asked about was removed (image retention, a prune).
    Gone,
    /// The test fails if any image is asked about.
    NeverChecked,
}

fn expect_control_plane_images(deployer: &mut MockContainerDeployer, images: ControlPlaneImages) {
    match images {
        ControlPlaneImages::Held => {
            deployer.expect_image_exists().returning(|_| Ok(true));
        }
        ControlPlaneImages::Gone => {
            deployer.expect_image_exists().returning(|_| Ok(false));
        }
        ControlPlaneImages::NeverChecked => {
            deployer.expect_image_exists().times(0);
        }
    }
}

/// A deployer whose containers always start, and whose published port is
/// `host_port`, so a test decides what the deploy job's readiness probe sees.
fn mock_deployer_serving_on_port(host_port: u16) -> MockContainerDeployer {
    mock_deployer_serving_on_port_with(host_port, ControlPlaneImages::Held)
}

/// [`mock_deployer_serving_on_port`], answering image checks with `images`.
fn mock_deployer_serving_on_port_with(
    host_port: u16,
    images: ControlPlaneImages,
) -> MockContainerDeployer {
    let mut deployer = MockContainerDeployer::new();
    deployer.expect_deploy_container().returning(move |_| {
        Ok(temps_deployer::DeployResult {
            container_id: "test-container".to_string(),
            container_name: "test-container".to_string(),
            container_port: 3000,
            host_port,
            status: temps_deployer::ContainerStatus::Running,
            docker_socket_mounted: false,
        })
    });
    deployer.expect_start_container().returning(|_| Ok(()));
    deployer.expect_stop_container().returning(|_| Ok(()));
    deployer
        .expect_stop_container_with_grace()
        .returning(|_, _| Ok(()));
    deployer.expect_pause_container().returning(|_| Ok(()));
    deployer.expect_resume_container().returning(|_| Ok(()));
    deployer.expect_remove_container().returning(|_| Ok(()));
    deployer
        .expect_get_container_logs()
        .returning(|_| Ok("test logs".to_string()));
    deployer.expect_get_container_info().returning(|_| {
        use std::collections::HashMap;
        Ok(temps_deployer::ContainerInfo {
            container_id: "test-container".to_string(),
            container_name: "test-container".to_string(),
            image_name: "nginx:latest".to_string(),
            created_at: chrono::Utc::now(),
            ports: vec![],
            environment_vars: HashMap::new(),
            status: temps_deployer::ContainerStatus::Running,
            restart_count: Some(0),
            labels: std::collections::HashMap::new(),
            ..Default::default()
        })
    });
    deployer.expect_list_containers().returning(|| Ok(vec![]));
    deployer.expect_stream_container_logs().returning(|_| {
        use futures::stream;
        let stream = stream::empty();
        Ok(Box::new(stream))
    });
    expect_control_plane_images(&mut deployer, images);
    deployer
}

/// Stands in for the candidate container's HTTP server: answers every
/// request with `status_line` and records each request line it received.
fn spawn_recording_app_server(
    status_line: &'static str,
) -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake app server");
    listener
        .set_nonblocking(true)
        .expect("make fake app server nonblocking");
    let port = listener.local_addr().expect("read fake app port").port();
    let listener =
        tokio::net::TcpListener::from_std(listener).expect("create async fake app server");
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let recorded = recorded.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut request = [0_u8; 1024];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&request[..read]);
                if let Some(line) = text.lines().next() {
                    recorded.lock().unwrap().push(line.to_string());
                }
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (port, requests)
}

pub(super) fn create_deployment_service_for_test(
    db: Arc<temps_database::DbConnection>,
) -> DeploymentService {
    create_deployment_service_for_test_with(db, ControlPlaneImages::Held)
}

/// A Docker client for a service whose test sends Docker nothing: without a
/// local socket it is one that would only fail when used.
fn lazy_docker_client() -> bollard::Docker {
    bollard::Docker::connect_with_local_defaults()
        .or_else(|_| bollard::Docker::connect_with_http_defaults())
        .expect("create a Docker client")
}

/// [`create_deployment_service_for_test`], whose deployer answers image
/// checks with `images`.
pub(super) fn create_deployment_service_for_test_with(
    db: Arc<temps_database::DbConnection>,
    images: ControlPlaneImages,
) -> DeploymentService {
    // Create mock log service
    let log_service = Arc::new(temps_deployment_logs::LogService::new(std::env::temp_dir()));

    // Create a minimal real config service for testing
    // We need to provide the database URL that the test database is using
    let test_db_url = "postgresql://test_user:test_password@localhost:5432/test_db";
    let proxy_address = spawn_test_readiness_proxy();
    let readiness_host_port = proxy_address
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .expect("read test readiness proxy port");
    let server_config = Arc::new(
        temps_config::ServerConfig::new(
            proxy_address,
            test_db_url.to_string(),
            None,
            Some("127.0.0.1:3001".to_string()),
        )
        .expect("Failed to create test server config"),
    );
    let config_service = Arc::new(temps_config::ConfigService::new(server_config, db.clone()));

    // Use a real broadcast queue so that mark_complete's route-ready
    // wait can be satisfied. We spawn a background task that listens for
    // any job on the queue and automatically responds with a
    // RouteTableUpdated event, simulating what the PG route listener does
    // in production.
    let (queue_service, _keep_alive) =
        temps_queue::BroadcastQueueService::create_job_queue_arc_with_receiver(64);
    {
        let queue_for_auto_responder = queue_service.clone();
        let mut auto_rx = queue_service.subscribe();
        tokio::spawn(async move {
            loop {
                match auto_rx.recv().await {
                    Ok(temps_core::Job::RouteTableUpdated(_)) => {
                        // Don't echo RouteTableUpdated events (avoid infinite loop)
                    }
                    Ok(_job) => {
                        // Ignore other jobs — the route table update is
                        // triggered by the DB PG trigger, not by queue
                        // events. We just need to keep this receiver alive.
                    }
                    Err(_) => break,
                }
            }
            drop(queue_for_auto_responder);
        });
    }
    // Spawn a second task that periodically sends RouteTableUpdated for
    // any deployment currently going through mark_complete. Since we don't
    // know the exact IDs, we listen for the `current_deployment_id` DB
    // change. In tests, instead we just send a broadly-matching event
    // after a short delay.
    //
    // In practice, for integration tests the simplest approach is to have
    // `wait_for_route_ready` accept an environment_id of None as a
    // wildcard, but that would weaken production safety. Instead, we
    // directly send the right event from a monitoring task on the DB.
    //
    // For unit tests: we use a simpler approach — we send the
    // RouteTableUpdated from a DB-watching perspective. Since tests use
    // real DB, we poll the environments table for current_deployment_id
    // changes and then send the corresponding RouteTableUpdated.
    {
        let queue_for_watcher = queue_service.clone();
        let db_for_watcher = db.clone();
        tokio::spawn(async move {
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
            // Poll every 50ms for environments with a current_deployment_id
            // that doesn't have a matching completed deployment yet.
            // This simulates the PG route listener.
            let mut seen: std::collections::HashSet<(i32, i32)> = std::collections::HashSet::new();
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;

                let envs = match temps_entities::environments::Entity::find()
                    .filter(temps_entities::environments::Column::CurrentDeploymentId.is_not_null())
                    .all(db_for_watcher.as_ref())
                    .await
                {
                    Ok(envs) => envs,
                    Err(_) => continue,
                };

                for env in envs {
                    if let Some(dep_id) = env.current_deployment_id {
                        if seen.insert((env.id, dep_id)) {
                            let _ = queue_for_watcher
                                .send(temps_core::Job::RouteTableUpdated(
                                    temps_core::RouteTableUpdatedJob {
                                        environment_id: Some(env.id),
                                        deployment_id: Some(dep_id),
                                        route_count: 1,
                                        request_id: None,
                                    },
                                ))
                                .await;
                        }
                    }
                }
            }
        });
    }

    // Create real docker log service for testing
    // For tests, we'll create a basic Docker connection (may fail but that's OK for tests)
    let docker = Arc::new(lazy_docker_client());
    let docker_handle = Arc::new(temps_core::DockerHandle::available(docker.clone()));
    let docker_log_service = Arc::new(temps_deployment_logs::DockerLogService::new(
        docker_handle.clone(),
    ));

    let deployer: Arc<dyn temps_deployer::ContainerDeployer> = Arc::new(
        mock_deployer_serving_on_port_with(readiness_host_port, images),
    );

    // For tests, we'll create a service that directly accepts the trait
    DeploymentService {
        db,
        log_service,
        config_service,
        queue_service,
        docker_log_service,
        docker_handle,
        deployer,
        image_builder: Arc::new(NoopImageBuilder),
        encryption_service: create_test_encryption_service(),
        host_policy: temps_host_policy::LocalHostPolicy::unrestricted(),
        registry_logins: temps_registry_logins::NoRegistryLogins::source(),
        telemetry: std::sync::OnceLock::new(),
        environment_addresses: std::sync::OnceLock::new(),
        env_resolver: std::sync::OnceLock::new(),
        compose_executor: std::sync::OnceLock::new(),
        audit_logger: std::sync::OnceLock::new(),
        node_scheduler: std::sync::OnceLock::new(),
        egress_recorder: std::sync::OnceLock::new(),
        public_ports: std::sync::OnceLock::new(),
        image_admission: std::sync::OnceLock::new(),
        workflow_planner: std::sync::OnceLock::new(),
        workload_plane: std::sync::OnceLock::new(),
        workload_sources: temps_core::WorkloadSources::default(),
        exit: temps_core::HandoffGates::standalone(),
    }
}

pub(super) async fn configure_test_service_for_http_readiness(
    service: &DeploymentService,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut settings = service.config_service.get_settings().await?;
    settings.external_url = Some("http://temps-test.local".to_string());
    service.config_service.update_settings(settings).await?;
    Ok(())
}

/// Stub `get_container_info` so the runtime ownership check in
/// `cleanup_project_containers` sees a container whose labels match the
/// project/environment being deleted.
///
/// Cleanup refuses to remove a container that is not provably ours, so
/// every cleanup test has to present the labels a real managed container
/// would carry — otherwise the test fails on the guard rather than on the
/// behaviour it is actually asserting.
fn expect_owned_container_info(
    deployer: &mut MockContainerDeployer,
    project_id: i32,
    environment_id: i32,
) {
    deployer.expect_get_container_info().returning(move |id| {
        Ok(temps_deployer::ContainerInfo {
            container_id: id.to_string(),
            container_name: id.to_string(),
            image_name: "nginx:latest".to_string(),
            created_at: Utc::now(),
            ports: vec![],
            environment_vars: std::collections::HashMap::new(),
            status: temps_deployer::ContainerStatus::Running,
            restart_count: Some(0),
            labels: std::collections::HashMap::from([
                ("sh.temps.managed".to_string(), "true".to_string()),
                ("sh.temps.project_id".to_string(), project_id.to_string()),
                (
                    "sh.temps.environment".to_string(),
                    environment_id.to_string(),
                ),
            ]),
            ..Default::default()
        })
    });
}

pub(crate) fn create_cleanup_service_for_test(
    db: Arc<temps_database::DbConnection>,
    deployer: Arc<dyn temps_deployer::ContainerDeployer>,
) -> DeploymentService {
    let (queue, _receiver) =
        temps_queue::BroadcastQueueService::create_job_queue_arc_with_receiver(8);
    create_cleanup_service_with_queue(db, deployer, queue)
}

/// The same service on a queue the test listens to.
pub(crate) fn create_cleanup_service_with_queue(
    db: Arc<temps_database::DbConnection>,
    deployer: Arc<dyn temps_deployer::ContainerDeployer>,
    queue_service: Arc<dyn temps_core::JobQueue>,
) -> DeploymentService {
    let server_config = Arc::new(
        temps_config::ServerConfig::new(
            "127.0.0.1:8080".to_string(),
            "postgresql://test_user:test_password@localhost:5432/test_db".to_string(),
            None,
            None,
        )
        .expect("create test server config"),
    );
    let config_service = Arc::new(temps_config::ConfigService::new(server_config, db.clone()));
    let docker = Arc::new(
        bollard::Docker::connect_with_local_defaults().expect("create Docker client config"),
    );
    let docker_handle = Arc::new(temps_core::DockerHandle::available(docker));

    DeploymentService {
        db,
        log_service: Arc::new(temps_deployment_logs::LogService::new(std::env::temp_dir())),
        config_service,
        queue_service,
        docker_log_service: Arc::new(temps_deployment_logs::DockerLogService::new(
            docker_handle.clone(),
        )),
        docker_handle,
        deployer,
        image_builder: Arc::new(NoopImageBuilder),
        encryption_service: create_test_encryption_service(),
        host_policy: temps_host_policy::LocalHostPolicy::unrestricted(),
        registry_logins: temps_registry_logins::NoRegistryLogins::source(),
        telemetry: std::sync::OnceLock::new(),
        environment_addresses: std::sync::OnceLock::new(),
        env_resolver: std::sync::OnceLock::new(),
        compose_executor: std::sync::OnceLock::new(),
        audit_logger: std::sync::OnceLock::new(),
        node_scheduler: std::sync::OnceLock::new(),
        egress_recorder: std::sync::OnceLock::new(),
        public_ports: std::sync::OnceLock::new(),
        image_admission: std::sync::OnceLock::new(),
        workflow_planner: std::sync::OnceLock::new(),
        workload_plane: std::sync::OnceLock::new(),
        workload_sources: temps_core::WorkloadSources::default(),
        exit: temps_core::HandoffGates::standalone(),
    }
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

#[tokio::test]
async fn cleanup_does_not_discover_foreign_containers_with_colliding_database_ids(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping cleanup isolation integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _environment, _deployment, container) = setup_test_deployment(&db).await?;
    deployment_containers::Entity::delete_by_id(container.id)
        .exec(db.as_ref())
        .await?;
    // Another database can own live containers carrying identical numeric
    // project/environment labels. Discovery is not an ownership authority.
    let mut deployer = MockContainerDeployer::new();
    let label = project.id.to_string();
    deployer.expect_list_containers().returning(move || {
        Ok(vec![temps_deployer::ContainerInfo {
            container_id: "foreign-container".to_string(),
            labels: HashMap::from([
                ("sh.temps.managed".to_string(), "true".to_string()),
                ("sh.temps.project_id".to_string(), label.clone()),
            ]),
            ..Default::default()
        }])
    });
    deployer.expect_get_container_info().never();
    deployer.expect_remove_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));
    let result =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await;
    assert!(
        result.is_ok(),
        "recorded cleanup should finish while preserving ambiguous resources: {result:?}"
    );
    assert!(projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await?
        .is_some());
    Ok(())
}

/// Record `container` as the replica the workload plane started for
/// `deployment` in a Firecracker microVM, as an `enforce` deploy does.
async fn insert_plane_replica(
    db: &sea_orm::DatabaseConnection,
    deployment: &deployments::Model,
    container: &deployment_containers::Model,
) -> Result<(), Box<dyn std::error::Error>> {
    let now = chrono::Utc::now();
    let workload = temps_entities::workloads::ActiveModel {
        owner_kind: Set(crate::services::plane_deployer::DEPLOYMENT_OWNER_KIND.to_string()),
        owner_id: Set(i64::from(deployment.id)),
        name: Set(container.container_name.clone()),
        spec: Set(serde_json::json!({})),
        generation: Set(1),
        observed_generation: Set(1),
        change_seq: Set(0),
        status: Set(serde_json::json!({})),
        phase: Set("running".to_string()),
        owner_workload_id: Set(None),
        finalizers: Set(Vec::new()),
        expires_at: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await?;
    temps_entities::workload_instances::ActiveModel {
        workload_id: Set(workload.id),
        revision: Set(1),
        attempt: Set(1),
        node_id: Set(None),
        driver: Set("firecracker".to_string()),
        handle: Set(serde_json::json!({ "id": container.container_id })),
        address: Set(None),
        phase: Set("running".to_string()),
        ready: Set(true),
        conditions: Set(serde_json::json!([])),
        exit_code: Set(None),
        published_ports: Set(serde_json::json!([])),
        started_at: Set(Some(now)),
        finished_at: Set(None),
        change_seq: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await?;
    Ok(())
}

/// Tearing down a deployment retires a replica the workload plane
/// started instead of asking this host's Docker, which cannot see a
/// microVM: without a plane the teardown fails and keeps the row; once
/// the workload is retired, the row is tombstoned and Docker is still
/// never asked.
#[tokio::test]
async fn teardown_retires_a_plane_replica_instead_of_stopping_it_in_docker(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping plane replica teardown integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _environment, deployment, container) = setup_test_deployment(&db).await?;
    insert_plane_replica(db.as_ref(), &deployment, &container).await?;

    let mut deployer = MockContainerDeployer::new();
    deployer.expect_stop_container().never();
    deployer.expect_stop_container_with_grace().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    let error = service
        .teardown_deployment(project.id, deployment.id)
        .await
        .expect_err("no plane runs to retire the replica");
    assert!(
        matches!(
            error,
            DeploymentError::ReplicaRetire(
                crate::services::plane_deployer::ReplicaRetireError::PlaneUnavailable { .. }
            )
        ),
        "{error}"
    );
    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert!(
        row.deleted_at.is_none(),
        "an unretired replica keeps its row"
    );

    temps_entities::workloads::Entity::update_many()
        .col_expr(
            temps_entities::workloads::Column::DeletedAt,
            sea_orm::sea_query::Expr::value(chrono::Utc::now()),
        )
        .exec(db.as_ref())
        .await?;
    service
        .teardown_deployment(project.id, deployment.id)
        .await?;
    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert!(row.deleted_at.is_some());
    assert_eq!(row.status.as_deref(), Some("stopped"));
    Ok(())
}

/// A replica started through the workload plane is retired by the
/// plane, never by the node's Docker: without a plane to retire it, the
/// cleanup fails and the row stays fenced (`removing`) rather than being
/// recorded as removed off a Docker 404.
#[tokio::test]
async fn cleanup_never_tombstones_a_plane_replica_it_could_not_retire(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping plane replica cleanup integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _environment, deployment, container) = setup_test_deployment(&db).await?;
    insert_plane_replica(db.as_ref(), &deployment, &container).await?;

    // Docker would answer 404 for a microVM: it is never asked.
    let mut deployer = MockContainerDeployer::new();
    deployer
        .expect_list_containers()
        .returning(|| Ok(Vec::new()));
    deployer.expect_get_container_info().never();
    deployer.expect_remove_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));
    let result =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await;
    let error = result.expect_err("no plane runs to retire the replica");
    assert!(
        error.to_string().contains(&container.container_id),
        "{error}"
    );
    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert_eq!(row.status.as_deref(), Some("removing"));
    Ok(())
}

struct AcceptingPlaneAudit;

#[async_trait::async_trait]
impl temps_core::AuditLogger for AcceptingPlaneAudit {
    async fn create_audit_log(
        &self,
        _operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Ok(())
    }
}

/// A workload plane holding `container` as the Firecracker microVM
/// replica of `deployment`, as an `enforce` deploy with microVM isolation
/// records it.
pub(crate) async fn plane_with_micro_vm_replica(
    db: &Arc<temps_database::DbConnection>,
    deployment: &deployments::Model,
    container: &deployment_containers::Model,
) -> Result<Arc<temps_workload_plane::WorkloadPlane>, Box<dyn std::error::Error>> {
    use crate::services::plane_deployer::{deployment_owner, deployment_workload_spec};
    let plane = Arc::new(temps_workload_plane::WorkloadPlane::new(
        db.clone(),
        temps_workload_plane::NodeDriver(None),
        Arc::new(temps_workload_plane::NoEnvSource),
        Arc::new(AcceptingPlaneAudit),
        temps_workload_plane::PlaneConfig::new("container-lifecycle-test"),
    ));
    let request = temps_deployer::DeployRequest {
        image_name: "registry.example.test/shop/app:1".into(),
        container_name: container.container_name.clone(),
        environment_vars: HashMap::new(),
        secrets: HashMap::new(),
        port_mappings: Vec::new(),
        network_name: None,
        extra_networks: Vec::new(),
        resource_limits: temps_deployer::ResourceLimits {
            cpu_limit: None,
            memory_limit_mb: None,
            disk_limit_mb: None,
        },
        restart_policy: temps_deployer::RestartPolicy::UnlessStopped,
        log_path: "/tmp/app.log".into(),
        command: None,
        entrypoint: None,
        log_config: None,
        labels: HashMap::new(),
        project_slug: Some("shop".into()),
        control_plane_grants_socket: false,
        allowed_capabilities: Vec::new(),
        read_only_root: None,
        cluster_dns_hosts: Vec::new(),
    };
    let spec = deployment_workload_spec(
        &request,
        deployment.id,
        temps_workload_plane::scheduler::CONTROL_PLANE_NODE_ID,
        "staged:k".into(),
        temps_workload::Isolation::MicroVm,
    )?;
    let workload_id = plane
        .apply(temps_workload_plane::ApplyRequest {
            owner: deployment_owner(deployment.id),
            name: container.container_name.clone(),
            spec,
            project_slug: Some("shop".into()),
            finalizers: Vec::new(),
        })
        .await?;
    let now = Utc::now();
    temps_entities::workload_instances::ActiveModel {
        workload_id: Set(workload_id),
        revision: Set(1),
        attempt: Set(1),
        node_id: Set(None),
        driver: Set("firecracker".to_string()),
        handle: Set(serde_json::json!({
            "driver": "firecracker",
            "id": container.container_id,
            "name": container.container_name,
        })),
        address: Set(None),
        phase: Set("running".to_string()),
        ready: Set(true),
        conditions: Set(serde_json::json!([])),
        exit_code: Set(None),
        published_ports: Set(serde_json::json!([])),
        started_at: Set(Some(now)),
        finished_at: Set(None),
        change_seq: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    Ok(plane)
}

/// Run `operation` (stop, start or restart) through `DeploymentService` on a
/// microVM replica and check it is refused before any deployer is asked:
/// the plane has no stopped state for one, and Docker has never heard of
/// it. The row keeps its status, and the deployer mock fails the test if
/// it is called at all.
async fn assert_container_lifecycle_refuses_a_micro_vm_replica(
    operation: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping microVM container {operation} integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, deployment, container) = setup_test_deployment(&db).await?;
    let plane = plane_with_micro_vm_replica(&db, &deployment, &container).await?;

    let mut deployer = MockContainerDeployer::new();
    deployer.expect_stop_container().never();
    deployer.expect_stop_container_with_grace().never();
    deployer.expect_start_container().never();
    deployer.expect_remove_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));
    service.set_workload_plane(plane);

    let id = container.container_id.clone();
    let result = match operation {
        "stop" => service.stop_container(project.id, environment.id, id).await,
        "start" => {
            service
                .start_container(project.id, environment.id, id)
                .await
        }
        "restart" => {
            service
                .restart_container(project.id, environment.id, id)
                .await
        }
        other => return Err(format!("unknown container operation {other}").into()),
    };
    let error = result.expect_err("a microVM replica is refused");
    let message = error.to_string();
    assert!(
        matches!(error, DeploymentError::InvalidDeploymentState(_)),
        "{operation}: {message}"
    );
    assert!(
        message.contains(&format!(
            "Cannot {operation} container {}",
            container.container_id
        )),
        "{operation}: {message}"
    );
    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert_eq!(
        row.status.as_deref(),
        Some("running"),
        "{operation} must not record a status change for a refused replica"
    );
    assert!(row.finished_at.is_none(), "{operation}");
    Ok(())
}

#[tokio::test]
async fn stop_container_refuses_a_micro_vm_replica_without_touching_docker(
) -> Result<(), Box<dyn std::error::Error>> {
    assert_container_lifecycle_refuses_a_micro_vm_replica("stop").await
}

#[tokio::test]
async fn start_container_refuses_a_micro_vm_replica_without_touching_docker(
) -> Result<(), Box<dyn std::error::Error>> {
    assert_container_lifecycle_refuses_a_micro_vm_replica("start").await
}

#[tokio::test]
async fn restart_container_refuses_a_micro_vm_replica_without_touching_docker(
) -> Result<(), Box<dyn std::error::Error>> {
    assert_container_lifecycle_refuses_a_micro_vm_replica("restart").await
}

struct DisposableNetwork(String);
impl Drop for DisposableNetwork {
    fn drop(&mut self) {
        let _ = std::process::Command::new("docker")
            .args(["network", "rm", &self.0])
            .output();
    }
}

#[tokio::test]
async fn cleanup_preserves_ambiguous_compose_network_with_executor_initialized(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        return Ok(());
    }
    let docker = match bollard::Docker::connect_with_local_defaults() {
        Ok(docker) if docker.ping().await.is_ok() => docker,
        _ => return Ok(()),
    };
    if !tokio::process::Command::new("docker")
        .arg("info")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    // Use a random high database-local ID so even a regressed teardown
    // cannot select another live instance's ordinary Compose namespace.
    let nonce = uuid::Uuid::new_v4();
    let project_sequence = 1_000_000_000_i64
        + i64::from(u32::from_be_bytes(nonce.as_bytes()[..4].try_into().unwrap()) % 900_000_000);
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT setval(pg_get_serial_sequence('projects', 'id'), $1)",
        [project_sequence.into()],
    ))
    .await?;

    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;
    deployment_containers::Entity::delete_by_id(container.id)
        .exec(db.as_ref())
        .await?;
    let network_name = format!("temps-cleanup-isolation-{}", uuid::Uuid::new_v4());
    let label = format!(
        "com.docker.compose.project=temps-{}-{}",
        project.id, environment.id
    );
    let created = tokio::process::Command::new("docker")
        .args(["network", "create", "--label", &label, &network_name])
        .output()
        .await?;
    assert!(
        created.status.success(),
        "create disposable network: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let _network_guard = DisposableNetwork(network_name.clone());
    let mut deployer = MockContainerDeployer::new();
    deployer.expect_list_containers().returning(|| Ok(vec![]));
    deployer.expect_remove_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));
    let directory = tempfile::tempdir()?;
    service.set_compose_executor(Arc::new(temps_deployer::compose::ComposeExecutor::new(
        Arc::new(docker),
        directory.path().to_path_buf(),
    )));
    let result =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await;
    let survived = tokio::process::Command::new("docker")
        .args(["network", "inspect", &network_name])
        .output()
        .await?;
    let cleanup = tokio::process::Command::new("docker")
        .args(["network", "rm", &network_name])
        .output()
        .await?;
    assert!(
        cleanup.status.success(),
        "remove only the disposable network"
    );
    assert!(
        survived.status.success(),
        "cleanup must preserve the ambiguous foreign network"
    );
    assert!(
        result.is_ok(),
        "recorded cleanup should finish while preserving ambiguous resources: {result:?}"
    );
    Ok(())
}

#[tokio::test]
async fn cleanup_project_containers_removes_container_before_database_cascade(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping project container cleanup integration test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;

    let expected_container_id = container.container_id.clone();
    let mut deployer = MockContainerDeployer::new();
    deployer.expect_list_containers().returning(|| Ok(vec![]));
    expect_owned_container_info(&mut deployer, project.id, environment.id);
    deployer
        .expect_remove_container()
        .withf(move |container_id| container_id == expected_container_id)
        .times(1)
        .returning(|_| Ok(()));
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    let removed =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await?;
    assert_eq!(removed, 1);

    let cleaned = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .expect("container cleanup record remains until project cascade");
    assert_eq!(cleaned.status.as_deref(), Some("removed"));
    assert!(cleaned.deleted_at.is_some());

    projects::Entity::delete_by_id(project.id)
        .exec(db.as_ref())
        .await?;
    assert!(
        deployment_containers::Entity::find_by_id(container.id)
            .one(db.as_ref())
            .await?
            .is_none(),
        "the database cascade must happen only after external cleanup succeeds"
    );

    Ok(())
}

#[tokio::test]
async fn cleanup_proceeds_when_optional_resource_listings_fail(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;
    let expected_id = container.container_id.clone();
    let mut deployer = MockContainerDeployer::new();
    deployer.expect_list_containers().returning(|| {
        Err(temps_deployer::DeployerError::Other(
            "listing unavailable".into(),
        ))
    });
    expect_owned_container_info(&mut deployer, project.id, environment.id);
    deployer
        .expect_remove_container()
        .withf(move |id| id == expected_id)
        .times(1)
        .returning(|_| Ok(()));
    let mut service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));
    // A closed loopback endpoint fails both optional Compose list calls.
    // The recorded container's independent executor still works.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    drop(listener);
    let docker = Arc::new(bollard::Docker::connect_with_http(
        &format!("http://{address}"),
        1,
        bollard::API_DEFAULT_VERSION,
    )?);
    service.docker_handle = Arc::new(temps_core::DockerHandle::available(docker.clone()));
    let directory = tempfile::tempdir()?;
    service.set_compose_executor(Arc::new(temps_deployer::compose::ComposeExecutor::new(
        docker,
        directory.path().to_path_buf(),
    )));
    let removed =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await?;
    assert_eq!(removed, 1);
    assert_eq!(
        deployment_containers::Entity::find_by_id(container.id)
            .one(db.as_ref())
            .await?
            .unwrap()
            .status
            .as_deref(),
        Some("removed")
    );
    Ok(())
}

#[tokio::test]
async fn ambiguous_cleanup_failure_keeps_container_fenced_for_retry(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping cleanup failure integration test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;

    let mut deployer = MockContainerDeployer::new();
    deployer.expect_list_containers().returning(|| Ok(vec![]));
    expect_owned_container_info(&mut deployer, project.id, environment.id);
    deployer.expect_remove_container().times(1).returning(|_| {
        Err(temps_deployer::DeployerError::NetworkError(
            "worker unavailable".to_string(),
        ))
    });
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    let result =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await;
    assert!(matches!(
        result,
        Err(temps_core::ContainerCleanupError::NodeUnreachable { .. })
    ));

    let fenced = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .expect("failed cleanup must preserve the container record");
    assert_eq!(fenced.status.as_deref(), Some("removing"));
    assert!(fenced.deleted_at.is_some());
    assert!(
        projects::Entity::find_by_id(project.id)
            .one(db.as_ref())
            .await?
            .is_some(),
        "the project must remain recoverable after container cleanup fails"
    );

    Ok(())
}

/// The runtime ownership guard is the last line of defence against
/// deleting a container that merely *recorded* a matching id: if the
/// container Docker actually has under that id belongs to someone else,
/// cleanup must refuse to touch it rather than remove another tenant's
/// workload.
#[tokio::test]
async fn cleanup_refuses_to_remove_a_container_owned_by_another_project(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping cleanup ownership integration test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;

    let mut deployer = MockContainerDeployer::new();
    deployer.expect_list_containers().returning(|| Ok(vec![]));
    // Same container id, but the running container claims a different project.
    expect_owned_container_info(&mut deployer, project.id + 1, environment.id);
    // The whole point: removal must never be attempted.
    deployer.expect_remove_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    let result =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await;
    assert!(
        matches!(
            result,
            Err(temps_core::ContainerCleanupError::Removal { .. })
        ),
        "cleanup must fail closed when runtime labels do not match, got {result:?}"
    );

    let preserved = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .expect("a refused cleanup must preserve the container record");
    assert!(
        preserved.deleted_at.is_none(),
        "a container we refused to touch must not be marked deleted"
    );

    Ok(())
}

fn runtime_container(id: &str, labels: &[(&str, &str)]) -> temps_deployer::ContainerInfo {
    temps_deployer::ContainerInfo {
        container_id: id.to_string(),
        labels: labels
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
        ..Default::default()
    }
}

/// Docker returns the full 64-character ID; rows may record it in full or
/// as a prefix.
const RUNTIME_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn ownership_accepts_a_container_with_matching_labels() {
    let info = runtime_container(
        RUNTIME_ID,
        &[
            ("sh.temps.managed", "true"),
            ("sh.temps.project_id", "11"),
            ("sh.temps.environment", "22"),
        ],
    );
    assert_eq!(
        recorded_container_ownership(RUNTIME_ID, &info, 11, 22),
        Ok(RecordedContainerOwnership::Labelled)
    );
    // Labels are authoritative enough when they fully match, even if the
    // row recorded a reference Docker resolved by name.
    assert_eq!(
        recorded_container_ownership("app-production", &info, 11, 22),
        Ok(RecordedContainerOwnership::Labelled)
    );
}

#[test]
fn ownership_falls_back_to_the_recorded_id_for_unlabelled_containers() {
    let unlabelled = runtime_container(RUNTIME_ID, &[]);
    assert_eq!(
        recorded_container_ownership(RUNTIME_ID, &unlabelled, 11, 22),
        Ok(RecordedContainerOwnership::Recorded {
            missing_labels: vec![
                "sh.temps.managed",
                "sh.temps.project_id",
                "sh.temps.environment"
            ],
        })
    );
}

#[test]
fn ownership_accepts_legacy_label_schemes_on_the_recorded_container() {
    // Before `sh.temps.managed` existed.
    let pre_managed = runtime_container(
        RUNTIME_ID,
        &[
            ("sh.temps.project_id", "11"),
            ("sh.temps.environment", "22"),
        ],
    );
    assert_eq!(
        recorded_container_ownership(RUNTIME_ID, &pre_managed, 11, 22),
        Ok(RecordedContainerOwnership::Recorded {
            missing_labels: vec!["sh.temps.managed"],
        })
    );
    // The first label scheme wrote the project as a UUID.
    let uuid_project = runtime_container(
        RUNTIME_ID,
        &[
            (
                "sh.temps.project_id",
                "00000000-0000-5000-8000-000000000000",
            ),
            ("sh.temps.environment", "22"),
        ],
    );
    assert!(recorded_container_ownership(RUNTIME_ID, &uuid_project, 11, 22).is_ok());
    // Early Compose stacks used `sh.temps.environment_id`.
    let compose_environment_id = runtime_container(
        RUNTIME_ID,
        &[
            ("sh.temps.managed", "true"),
            ("sh.temps.project_id", "11"),
            ("sh.temps.environment_id", "22"),
        ],
    );
    assert_eq!(
        recorded_container_ownership(RUNTIME_ID, &compose_environment_id, 11, 22),
        Ok(RecordedContainerOwnership::Labelled)
    );
}

#[test]
fn ownership_refuses_containers_labelled_for_another_owner() {
    let cases: &[&[(&str, &str)]] = &[
        &[
            ("sh.temps.managed", "true"),
            ("sh.temps.project_id", "12"),
            ("sh.temps.environment", "22"),
        ],
        &[
            ("sh.temps.managed", "true"),
            ("sh.temps.project_id", "11"),
            ("sh.temps.environment", "23"),
        ],
        // Legacy key, different environment.
        &[
            ("sh.temps.project_id", "11"),
            ("sh.temps.environment_id", "23"),
        ],
        // The current key matches but the legacy one contradicts it.
        &[
            ("sh.temps.project_id", "11"),
            ("sh.temps.environment", "22"),
            ("sh.temps.environment_id", "23"),
        ],
        // Explicitly not managed by Temps.
        &[
            ("sh.temps.managed", "false"),
            ("sh.temps.project_id", "11"),
            ("sh.temps.environment", "22"),
        ],
    ];
    for labels in cases {
        // Refused even though Docker resolved the recorded ID exactly: a
        // label naming someone else outweighs our own record.
        let info = runtime_container(RUNTIME_ID, labels);
        let reason = recorded_container_ownership(RUNTIME_ID, &info, 11, 22)
            .expect_err(&format!("labels {labels:?} must be refused"));
        assert!(
            reason.contains("different owner") && reason.contains("project 11"),
            "{reason}"
        );
    }
}

#[test]
fn ownership_refuses_an_unlabelled_container_docker_resolved_elsewhere() {
    // The recorded reference is a name that now resolves to a container
    // carrying no labels: nothing ties it to this project.
    let info = runtime_container(RUNTIME_ID, &[]);
    let reason = recorded_container_ownership("app-production", &info, 11, 22)
        .expect_err("a renamed-onto container must be refused");
    assert!(reason.contains(RUNTIME_ID), "{reason}");
    assert!(recorded_container_ownership("", &info, 11, 22).is_err());
    // Docker resolves unique ID prefixes, so a short value -- a short ID,
    // or an importer's source app name that happens to be hex -- can
    // land on any container. Only the full, exact ID is an identity.
    for reference in [&RUNTIME_ID[..2], &RUNTIME_ID[..12], &RUNTIME_ID[..63]] {
        assert!(
            recorded_container_ownership(reference, &info, 11, 22).is_err(),
            "prefix {reference} must not prove ownership"
        );
    }
    let uppercase = RUNTIME_ID.to_uppercase();
    let uppercase_info = runtime_container(&uppercase, &[]);
    assert!(recorded_container_ownership(&uppercase, &uppercase_info, 11, 22).is_err());
}

/// The bug this guards: a project whose container predates Temps'
/// ownership labels (and was stopped by scaling to zero) could never be
/// deleted, because cleanup refused its own recorded container.
#[tokio::test]
async fn cleanup_removes_a_recorded_container_that_predates_ownership_labels(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping legacy-label cleanup integration test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _environment, _deployment, container) = setup_test_deployment(&db).await?;
    let mut stopped: deployment_containers::ActiveModel = container.clone().into();
    stopped.status = Set(Some("stopped".to_string()));
    stopped.container_id = Set(RUNTIME_ID.to_string());
    stopped.update(db.as_ref()).await?;

    let expected_container_id = RUNTIME_ID.to_string();
    let mut deployer = MockContainerDeployer::new();
    deployer.expect_list_containers().returning(|| Ok(vec![]));
    deployer.expect_get_container_info().returning(|id| {
        Ok(temps_deployer::ContainerInfo {
            container_id: id.to_string(),
            status: temps_deployer::ContainerStatus::Stopped,
            ..Default::default()
        })
    });
    deployer
        .expect_remove_container()
        .withf(move |container_id| container_id == expected_container_id)
        .times(1)
        .returning(|_| Ok(()));
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    let removed =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await?;
    assert_eq!(removed, 1);

    let cleaned = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .expect("container cleanup record remains until project cascade");
    assert_eq!(cleaned.status.as_deref(), Some("removed"));
    Ok(())
}

/// A row may record a reference Docker resolves (a name). Once that
/// resolved container is verified as ours, removal must target its exact
/// ID -- re-resolving the reference could reach a different container.
#[tokio::test]
async fn cleanup_removes_the_inspected_container_id_not_the_recorded_reference(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping resolved-id cleanup integration test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;
    let (project_id, environment_id) = (project.id, environment.id);

    let mut deployer = MockContainerDeployer::new();
    deployer.expect_list_containers().returning(|| Ok(vec![]));
    deployer.expect_get_container_info().returning(move |_| {
        Ok(runtime_container(
            RUNTIME_ID,
            &[
                ("sh.temps.managed", "true"),
                ("sh.temps.project_id", &project_id.to_string()),
                ("sh.temps.environment", &environment_id.to_string()),
            ],
        ))
    });
    deployer
        .expect_remove_container()
        .withf(|container_id| container_id == RUNTIME_ID)
        .times(1)
        .returning(|_| Ok(()));
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    let removed =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await?;
    assert_eq!(removed, 1);
    assert_ne!(container.container_id, RUNTIME_ID);
    Ok(())
}

/// A stopped container's environment label still has to match: a
/// recorded ID that carries another environment of the same project is
/// refused, and its row is left untouched.
#[tokio::test]
async fn cleanup_refuses_a_container_labelled_for_another_environment(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping cleanup environment integration test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;

    let mut deployer = MockContainerDeployer::new();
    deployer.expect_list_containers().returning(|| Ok(vec![]));
    expect_owned_container_info(&mut deployer, project.id, environment.id + 1);
    deployer.expect_remove_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    let result =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await;
    assert!(
        matches!(
            &result,
            Err(temps_core::ContainerCleanupError::Removal { reason, .. })
                if reason.contains("sh.temps.environment")
        ),
        "cleanup must refuse a container labelled for another environment, got {result:?}"
    );
    let preserved = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .expect("a refused cleanup must preserve the container record");
    assert!(preserved.deleted_at.is_none());
    assert_eq!(preserved.status, container.status);
    Ok(())
}

/// A scaled-to-zero environment's container may already be gone from
/// Docker. That is the state cleanup wants, not an error.
#[tokio::test]
async fn cleanup_treats_an_already_gone_container_as_removed(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping gone-container cleanup integration test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _environment, _deployment, container) = setup_test_deployment(&db).await?;
    let mut stopped: deployment_containers::ActiveModel = container.clone().into();
    stopped.status = Set(Some("stopped".to_string()));
    stopped.update(db.as_ref()).await?;

    let mut deployer = MockContainerDeployer::new();
    deployer.expect_list_containers().returning(|| Ok(vec![]));
    deployer
        .expect_get_container_info()
        .times(1)
        .returning(|id| {
            Err(temps_deployer::DeployerError::ContainerNotFound(format!(
                "Container {id} not found"
            )))
        });
    deployer.expect_remove_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    let removed =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await?;
    assert_eq!(removed, 1);
    let finalized = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .expect("cleanup record remains until project cascade");
    assert_eq!(finalized.status.as_deref(), Some("removed"));
    assert!(finalized.deleted_at.is_some());
    Ok(())
}

#[tokio::test]
async fn interrupted_cleanup_is_idempotent_when_container_is_already_absent(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping interrupted cleanup integration test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _environment, _deployment, container) = setup_test_deployment(&db).await?;

    let mut interrupted: deployment_containers::ActiveModel = container.clone().into();
    interrupted.status = Set(Some("removing".to_string()));
    interrupted.deleted_at = Set(Some(Utc::now()));
    interrupted.update(db.as_ref()).await?;

    let mut deployer = MockContainerDeployer::new();
    deployer.expect_list_containers().returning(|| Ok(vec![]));
    deployer
        .expect_get_container_info()
        .times(1)
        .returning(|_| {
            Err(temps_deployer::DeployerError::ContainerNotFound(
                "already removed".to_string(),
            ))
        });
    deployer.expect_remove_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    let removed =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await?;
    assert_eq!(removed, 1);

    let finalized = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .expect("cleanup record remains until project cascade");
    assert_eq!(finalized.status.as_deref(), Some("removed"));
    assert!(finalized.deleted_at.is_some());

    Ok(())
}

/// Rows Temps knows are gone or no longer manages -- removed, or
/// orphaned by a node removal -- never block a project deletion, even on
/// a control plane with no Docker daemon. A row with no node that may
/// still exist does block it, and the error names both places it can be:
/// a local container from when this server ran workloads, or a worker
/// removed before Temps recorded orphaned containers.
/// Redeploy planning works in bounded batches: an oversized request is
/// refused before anything is loaded.
#[test]
fn redeploy_planning_is_limited_to_one_batch() {
    assert!(check_redeploy_plan_batch(0).is_ok());
    assert!(check_redeploy_plan_batch(MAX_REDEPLOY_PLAN_BATCH).is_ok());
    let error = check_redeploy_plan_batch(MAX_REDEPLOY_PLAN_BATCH + 1).unwrap_err();
    assert!(
        matches!(&error, DeploymentError::InvalidInput(message)
            if message.contains(&format!("{}", MAX_REDEPLOY_PLAN_BATCH + 1))),
        "{error:?}"
    );
}

#[tokio::test]
async fn cleanup_on_a_control_plane_skips_only_rows_known_to_be_gone(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping control-plane cleanup integration test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _environment, _deployment, container) = setup_test_deployment(&db).await?;
    let insert_row = |suffix: &'static str, status: &'static str| {
        let mut row: deployment_containers::ActiveModel = container.clone().into();
        row.id = sea_orm::ActiveValue::NotSet;
        row.container_id = Set(format!("{}-{suffix}", container.container_id));
        row.status = Set(Some(status.to_string()));
        row.deleted_at = Set(Some(Utc::now()));
        row.node_id = Set(None);
        row
    };
    let mut known_gone = Vec::new();
    for (suffix, status) in [
        ("removed", CONTAINER_STATUS_REMOVED),
        ("orphaned", CONTAINER_STATUS_ORPHANED),
    ] {
        known_gone.push(insert_row(suffix, status).insert(db.as_ref()).await?);
    }
    deployment_containers::Entity::delete_by_id(container.id)
        .exec(db.as_ref())
        .await?;
    let control_plane = |db: Arc<temps_database::DbConnection>| {
        let mut deployer = MockContainerDeployer::new();
        deployer.expect_list_containers().returning(|| Ok(vec![]));
        deployer.expect_get_container_info().never();
        deployer.expect_remove_container().never();
        let mut service = create_cleanup_service_for_test(db, Arc::new(deployer));
        service.docker_handle = Arc::new(temps_core::DockerHandle::disabled(
            "control-plane",
            "started with --profile control-plane",
        ));
        service
    };

    // Only rows known to be gone: nothing removed, nothing failed.
    let removed = temps_core::DeploymentContainerCleaner::cleanup_project_containers(
        &control_plane(db.clone()),
        project.id,
    )
    .await?;
    assert_eq!(removed, 0);
    for row in &known_gone {
        let unchanged = deployment_containers::Entity::find_by_id(row.id)
            .one(db.as_ref())
            .await?
            .expect("row remains until the project cascade");
        assert_eq!(unchanged.status, row.status);
    }

    // A row that may still exist stops the deletion and explains why.
    insert_row("retired", "retired").insert(db.as_ref()).await?;
    let result = temps_core::DeploymentContainerCleaner::cleanup_project_containers(
        &control_plane(db.clone()),
        project.id,
    )
    .await;
    match result {
        Err(temps_core::ContainerCleanupError::Removal {
            node_id: None,
            reason,
            ..
        }) => {
            assert!(reason.contains("records no node"), "{reason}");
            assert!(reason.contains("profile that runs workloads"), "{reason}");
            assert!(reason.contains("docker rm -f"), "{reason}");
        }
        other => panic!("expected the deletion to stop, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn cleanup_still_fails_for_an_unreachable_container_not_known_to_be_gone(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping unreachable-node cleanup integration test");
        return Ok(());
    }

    // Arrange: the container's worker still exists but cannot be reached.
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _environment, _deployment, container) = setup_test_deployment(&db).await?;
    // No agent token, so the node can never be dialled.
    let node = nodes::ActiveModel {
        name: Set("worker-unreachable".to_string()),
        token_hash: Set("unused".to_string()),
        token_encrypted: Set(None),
        address: Set("https://127.0.0.1:1".to_string()),
        private_address: Set("127.0.0.1".to_string()),
        role: Set("worker".to_string()),
        status: Set("offline".to_string()),
        labels: Set(serde_json::json!({})),
        capacity: Set(serde_json::json!({})),
        dns_resolver_consecutive_failures: Set(0),
        build_limits: Set(None),
        public_ingress_enabled: Set(false),
        public_ingress_unsupported_reasons: Set(serde_json::json!([])),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let mut active: deployment_containers::ActiveModel = container.clone().into();
    active.node_id = Set(Some(node.id));
    active.status = Set(Some("retired".to_string()));
    active.deleted_at = Set(Some(Utc::now()));
    active.update(db.as_ref()).await?;
    let mut deployer = MockContainerDeployer::new();
    deployer.expect_list_containers().returning(|| Ok(vec![]));
    deployer.expect_remove_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    // Act
    let result =
        temps_core::DeploymentContainerCleaner::cleanup_project_containers(&service, project.id)
            .await;

    // Assert: it may still exist on that node, so deletion must stop and
    // say which container and node.
    match result {
        Err(temps_core::ContainerCleanupError::Removal {
            container_id,
            node_id,
            ..
        }) => {
            assert_eq!(container_id, container.container_id);
            assert_eq!(node_id, Some(node.id));
        }
        other => panic!("expected a removal failure, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn cancel_all_project_deployments_is_project_scoped() -> Result<(), Box<dyn std::error::Error>>
{
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping project cancellation integration test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _environment, deployment, _container) = setup_test_deployment(&db).await?;
    let mut active: deployments::ActiveModel = deployment.clone().into();
    active.state = Set("running".to_string());
    active.update(db.as_ref()).await?;
    let stopped_deployment = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(deployment.environment_id),
        state: Set("stopped".to_string()),
        slug: Set("stopped-deployment".to_string()),
        metadata: Set(Some(Default::default())),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let other_project = projects::ActiveModel {
        name: Set("Other Project".to_string()),
        slug: Set("other-project".to_string()),
        repo_name: Set("other-repo".to_string()),
        repo_owner: Set("other-owner".to_string()),
        preset: Set(Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let other_environment = environments::ActiveModel {
        project_id: Set(other_project.id),
        name: Set("Production".to_string()),
        slug: Set("other-prod".to_string()),
        host: Set("other.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("other.example.com".to_string()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let other_deployment = deployments::ActiveModel {
        project_id: Set(other_project.id),
        environment_id: Set(other_environment.id),
        state: Set("running".to_string()),
        slug: Set("other-deployment".to_string()),
        metadata: Set(Some(Default::default())),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let service = create_deployment_service_for_test(db.clone());
    let cancelled = service.cancel_all_project_deployments(project.id).await?;
    assert_eq!(cancelled, 1);

    let cancelled_deployment = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .expect("target deployment remains for history");
    assert_eq!(cancelled_deployment.state, "cancelled");
    assert_eq!(
        cancelled_deployment.cancelled_reason.as_deref(),
        Some("Project deleted")
    );

    let untouched = deployments::Entity::find_by_id(other_deployment.id)
        .one(db.as_ref())
        .await?
        .expect("other project deployment remains");
    assert_eq!(untouched.state, "running");
    let stopped = deployments::Entity::find_by_id(stopped_deployment.id)
        .one(db.as_ref())
        .await?
        .expect("stopped deployment remains for history");
    assert_eq!(stopped.state, "stopped");
    assert_ne!(project.id, other_project.id);

    Ok(())
}

#[tokio::test]
async fn test_pause_deployment() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data
    let (_project, _environment, deployment) = setup_test_data(&db).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test pause deployment
    deployment_service
        .pause_deployment(deployment.project_id, deployment.id)
        .await?;

    // Verify deployment state was updated
    let updated_deployment = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_deployment.state, "paused");

    Ok(())
}

#[tokio::test]
async fn test_resume_deployment() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data
    let (_project, environment, mut deployment) = setup_test_data(&db).await?;
    setup_test_environment_variables(&db, deployment.project_id, environment.id).await?;

    // Set deployment to paused state
    let mut active_deployment: deployments::ActiveModel = deployment.clone().into();
    active_deployment.state = Set("paused".to_string());
    deployment = active_deployment.update(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test resume deployment
    deployment_service
        .resume_deployment(deployment.project_id, deployment.id)
        .await?;

    // Verify deployment state was updated
    let updated_deployment = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_deployment.state, "deployed");

    Ok(())
}

// Regression coverage for the pause/resume Docker-op mismatch bug: the
// two tests above use `setup_test_data`, which never inserts a
// `deployment_containers` row, so the container loop inside
// `pause_deployment`/`resume_deployment` never actually executes and
// neither test can observe which Docker operation gets called. These
// two variants use `setup_test_deployment` (which inserts one real
// container) and pin down the *exact* deployer method invoked via a
// narrowly-scoped mock, so a regression back to `pause_container`/
// `resume_container` (the old, broken ops) — or simply forgetting to
// touch the container at all — fails the test instead of passing it
// silently.
#[tokio::test]
async fn test_pause_deployment_stops_real_container() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    let (_project, _environment, deployment, container) = setup_test_deployment(&db).await?;
    assert_eq!(container.status.as_deref(), Some("running"));

    // Only a graceful stop is wired up on this mock. If pause
    // regressed to calling `pause_container`/`resume_container`
    // instead, the mock has no expectation for that method and panics.
    // Nothing configures a stop timeout here: the platform default applies.
    let expected_container_id = container.container_id.clone();
    let mut deployer = MockContainerDeployer::new();
    deployer
        .expect_stop_container_with_grace()
        .withf(move |id, grace| {
            id == expected_container_id && *grace == std::time::Duration::from_secs(10)
        })
        .times(1)
        .returning(|_, _| Ok(()));
    let deployer: Arc<dyn temps_deployer::ContainerDeployer> = Arc::new(deployer);

    let deployment_service = create_cleanup_service_for_test(db.clone(), deployer);

    deployment_service
        .pause_deployment(deployment.project_id, deployment.id)
        .await?;

    let updated_deployment = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_deployment.state, "paused");

    let updated_container = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_container.status.as_deref(), Some("stopped"));

    Ok(())
}

/// A worker agent for pause/resume tests: answers container stop/start with a
/// scripted status and records which container ids it was asked about.
#[derive(Clone)]
struct FakeWorkerAgent {
    /// HTTP status the next stop/start answers with.
    status: Arc<std::sync::atomic::AtomicU16>,
    stopped: Arc<std::sync::Mutex<Vec<String>>>,
    started: Arc<std::sync::Mutex<Vec<String>>>,
}

impl FakeWorkerAgent {
    async fn spawn() -> Result<(Self, String), Box<dyn std::error::Error>> {
        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use axum::routing::post;

        fn answer(agent: &FakeWorkerAgent) -> (StatusCode, axum::Json<serde_json::Value>) {
            let status =
                StatusCode::from_u16(agent.status.load(std::sync::atomic::Ordering::SeqCst))
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let body = if status.is_success() {
                serde_json::json!({"success": true, "data": "ok", "error": null})
            } else {
                serde_json::json!({"success": false, "data": null, "error": "scripted failure"})
            };
            (status, axum::Json(body))
        }

        let agent = Self {
            status: Arc::new(std::sync::atomic::AtomicU16::new(200)),
            stopped: Arc::default(),
            started: Arc::default(),
        };
        let router = axum::Router::new()
            .route(
                "/agent/containers/{id}/stop",
                post(
                    |State(agent): State<FakeWorkerAgent>, Path(id): Path<String>| async move {
                        agent.stopped.lock().expect("stopped ids").push(id);
                        answer(&agent)
                    },
                ),
            )
            .route(
                "/agent/containers/{id}/start",
                post(
                    |State(agent): State<FakeWorkerAgent>, Path(id): Path<String>| async move {
                        agent.started.lock().expect("started ids").push(id);
                        answer(&agent)
                    },
                ),
            )
            .with_state(agent.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok((agent, address))
    }

    fn answer_with(&self, status: u16) {
        self.status
            .store(status, std::sync::atomic::Ordering::SeqCst);
    }

    fn stopped(&self) -> Vec<String> {
        self.stopped.lock().expect("stopped ids").clone()
    }

    fn started(&self) -> Vec<String> {
        self.started.lock().expect("started ids").clone()
    }
}

/// Register a worker reachable at `address` and place `container` on it.
async fn place_on_worker(
    db: &Arc<temps_database::DbConnection>,
    container: &deployment_containers::Model,
    address: &str,
) -> Result<(nodes::Model, deployment_containers::Model), Box<dyn std::error::Error>> {
    let node = nodes::ActiveModel {
        name: Set("worker-a".to_string()),
        token_hash: Set("unused".to_string()),
        token_encrypted: Set(Some(
            create_test_encryption_service().encrypt(b"agent-token")?,
        )),
        address: Set(address.to_string()),
        private_address: Set("127.0.0.1".to_string()),
        role: Set("worker".to_string()),
        status: Set("active".to_string()),
        labels: Set(serde_json::json!({})),
        capacity: Set(serde_json::json!({})),
        dns_resolver_consecutive_failures: Set(0),
        build_limits: Set(None),
        public_ingress_enabled: Set(false),
        public_ingress_unsupported_reasons: Set(serde_json::json!([])),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let mut active: deployment_containers::ActiveModel = container.clone().into();
    active.node_id = Set(Some(node.id));
    let container = active.update(db.as_ref()).await?;
    Ok((node, container))
}

/// The reported bug: this host's Docker cannot see a worker's container, so a
/// pause must reach it through the worker's agent, and only then call it
/// stopped.
#[tokio::test]
async fn pause_stops_a_worker_container_through_its_node() -> Result<(), Box<dyn std::error::Error>>
{
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping worker pause integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment, container) = setup_test_deployment(&db).await?;
    let (agent, address) = FakeWorkerAgent::spawn().await?;
    let (_node, container) = place_on_worker(&db, &container, &address).await?;

    let mut local = MockContainerDeployer::new();
    local.expect_stop_container().never();
    local.expect_stop_container_with_grace().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(local));

    service
        .pause_deployment(deployment.project_id, deployment.id)
        .await?;

    assert_eq!(agent.stopped(), vec![container.container_id.clone()]);
    let deployment = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("deployment row")?;
    assert_eq!(deployment.state, "paused");
    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert_eq!(row.status.as_deref(), Some("stopped"));
    assert!(row.finished_at.is_some());
    Ok(())
}

/// A stop that fails means the container is still running. The pause says so,
/// records nothing false, and can be asked for again once the worker is back.
#[tokio::test]
async fn pause_fails_and_stays_retryable_when_a_worker_cannot_stop_the_container(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping failed worker pause integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment, container) = setup_test_deployment(&db).await?;
    let (agent, address) = FakeWorkerAgent::spawn().await?;
    let (node, container) = place_on_worker(&db, &container, &address).await?;
    agent.answer_with(500);

    let mut local = MockContainerDeployer::new();
    local.expect_stop_container().never();
    local.expect_stop_container_with_grace().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(local));

    let error = service
        .pause_deployment(deployment.project_id, deployment.id)
        .await
        .expect_err("a container that did not stop must fail the pause");
    assert!(
        matches!(
            error,
            DeploymentError::DeploymentPauseIncomplete {
                stopped: 0,
                total: 1,
                ..
            }
        ),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(message.contains(&container.container_id), "{message}");
    assert!(
        message.contains(&format!("node {}", node.id)),
        "the failure must name the node: {message}"
    );

    let after_failure = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("deployment row")?;
    assert_eq!(after_failure.state, "deployed", "it is still running");
    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert_eq!(row.status.as_deref(), Some("running"));
    assert!(row.finished_at.is_none());

    // The worker recovers: the same request now completes.
    agent.answer_with(200);
    service
        .pause_deployment(deployment.project_id, deployment.id)
        .await?;
    let after_retry = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("deployment row")?;
    assert_eq!(after_retry.state, "paused");
    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert_eq!(row.status.as_deref(), Some("stopped"));
    Ok(())
}

/// One replica failing does not stop the others from being stopped, and the
/// report counts both. A replica that did stop is not started again: the
/// operator is pausing to stop work overlapping.
#[tokio::test]
async fn pause_reports_a_partial_stop_and_keeps_stopped_replicas_stopped(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping partial pause integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment, worker_container) = setup_test_deployment(&db).await?;
    let (agent, address) = FakeWorkerAgent::spawn().await?;
    let (_node, worker_container) = place_on_worker(&db, &worker_container, &address).await?;
    agent.answer_with(500);
    let now = Utc::now();
    let local_container = deployment_containers::ActiveModel {
        deployment_id: Set(deployment.id),
        container_id: Set("container-local".to_string()),
        container_name: Set("test-container-2".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("nginx:latest".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let mut local = MockContainerDeployer::new();
    local
        .expect_stop_container_with_grace()
        .withf(|id, _| id == "container-local")
        .times(1)
        .returning(|_, _| Ok(()));
    local.expect_start_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(local));

    let error = service
        .pause_deployment(deployment.project_id, deployment.id)
        .await
        .expect_err("one replica is still running");
    assert!(
        matches!(
            error,
            DeploymentError::DeploymentPauseIncomplete {
                stopped: 1,
                total: 2,
                ..
            }
        ),
        "{error:?}"
    );
    let stopped = deployment_containers::Entity::find_by_id(local_container.id)
        .one(db.as_ref())
        .await?
        .ok_or("local row")?;
    assert_eq!(stopped.status.as_deref(), Some("stopped"));
    let running = deployment_containers::Entity::find_by_id(worker_container.id)
        .one(db.as_ref())
        .await?
        .ok_or("worker row")?;
    assert_eq!(running.status.as_deref(), Some("running"));
    Ok(())
}

/// A container its own node no longer has (pruned, removed by hand) is not
/// running, which is all a pause asks for. Failing here would make such a
/// deployment impossible to pause.
#[tokio::test]
async fn pause_counts_a_container_gone_from_its_node_as_stopped(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping missing container pause integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment, container) = setup_test_deployment(&db).await?;
    let (agent, address) = FakeWorkerAgent::spawn().await?;
    let (_node, container) = place_on_worker(&db, &container, &address).await?;
    agent.answer_with(404);

    let mut local = MockContainerDeployer::new();
    local.expect_stop_container().never();
    local.expect_stop_container_with_grace().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(local));

    service
        .pause_deployment(deployment.project_id, deployment.id)
        .await?;

    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert_eq!(row.status.as_deref(), Some("stopped"));
    Ok(())
}

/// The plane can only retire a microVM for good, so a pause would either
/// leave it running or destroy what a resume needs. It is refused up front,
/// before the deployment reads as paused.
#[tokio::test]
async fn pause_refuses_a_micro_vm_replica_before_changing_anything(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping microVM pause integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment, container) = setup_test_deployment(&db).await?;
    let plane = plane_with_micro_vm_replica(&db, &deployment, &container).await?;

    let mut local = MockContainerDeployer::new();
    local.expect_stop_container().never();
    local.expect_stop_container_with_grace().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(local));
    service.set_workload_plane(plane);

    let error = service
        .pause_deployment(deployment.project_id, deployment.id)
        .await
        .expect_err("a microVM replica cannot be paused");
    assert!(
        matches!(error, DeploymentError::MicroVmReplicaCannotBePaused { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains(&container.container_id));

    let after = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("deployment row")?;
    assert_eq!(after.state, "deployed");
    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert_eq!(row.status.as_deref(), Some("running"));
    Ok(())
}

/// What a replica is does not depend on a plane running in this process: one
/// that failed to start must not let a pause ask Docker about a microVM, whose
/// 404 would read as stopped and leave the VM running under a "paused" row.
#[tokio::test]
async fn pause_refuses_a_micro_vm_replica_without_a_workload_plane(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping microVM pause integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment, container) = setup_test_deployment(&db).await?;
    plane_with_micro_vm_replica(&db, &deployment, &container).await?;

    let mut local = MockContainerDeployer::new();
    local.expect_stop_container().never();
    local.expect_stop_container_with_grace().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(local));

    let error = service
        .pause_deployment(deployment.project_id, deployment.id)
        .await
        .expect_err("a microVM replica cannot be paused");
    assert!(
        matches!(error, DeploymentError::MicroVmReplicaCannotBePaused { .. }),
        "{error:?}"
    );
    let after = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("deployment row")?;
    assert_eq!(after.state, "deployed");
    Ok(())
}

#[tokio::test]
async fn resume_starts_a_worker_container_through_its_node(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping worker resume integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment, container) = setup_test_deployment(&db).await?;
    let (agent, address) = FakeWorkerAgent::spawn().await?;
    let (node, container) = place_on_worker(&db, &container, &address).await?;
    let mut active_deployment: deployments::ActiveModel = deployment.clone().into();
    active_deployment.state = Set("paused".to_string());
    let deployment = active_deployment.update(db.as_ref()).await?;
    let mut active_container: deployment_containers::ActiveModel = container.clone().into();
    active_container.status = Set(Some("stopped".to_string()));
    let container = active_container.update(db.as_ref()).await?;

    let mut local = MockContainerDeployer::new();
    local.expect_start_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(local));

    // A failed start names the container and node, and leaves it paused.
    agent.answer_with(500);
    let error = service
        .resume_deployment(deployment.project_id, deployment.id)
        .await
        .expect_err("the worker refused the start");
    let message = error.to_string();
    assert!(message.contains(&container.container_id), "{message}");
    assert!(message.contains(&format!("node {}", node.id)), "{message}");
    let after_failure = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("deployment row")?;
    assert_eq!(after_failure.state, "paused");

    agent.answer_with(200);
    service
        .resume_deployment(deployment.project_id, deployment.id)
        .await?;
    assert_eq!(
        agent.started(),
        [
            container.container_id.clone(),
            container.container_id.clone()
        ]
    );
    let resumed = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("deployment row")?;
    assert_eq!(resumed.state, "deployed");
    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert_eq!(row.status.as_deref(), Some("running"));
    Ok(())
}

/// A microVM paused before pause refused them never stopped, and no runtime
/// can start it: resuming only has to put the deployment back.
#[tokio::test]
async fn resume_leaves_a_micro_vm_replica_to_the_plane() -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping microVM resume integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment, container) = setup_test_deployment(&db).await?;
    let plane = plane_with_micro_vm_replica(&db, &deployment, &container).await?;
    let mut active_deployment: deployments::ActiveModel = deployment.clone().into();
    active_deployment.state = Set("paused".to_string());
    let deployment = active_deployment.update(db.as_ref()).await?;

    let mut local = MockContainerDeployer::new();
    local.expect_start_container().never();
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(local));
    service.set_workload_plane(plane);

    service
        .resume_deployment(deployment.project_id, deployment.id)
        .await?;

    let resumed = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("deployment row")?;
    assert_eq!(resumed.state, "deployed");
    Ok(())
}

#[tokio::test]
async fn test_resume_deployment_starts_real_container() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    let (_project, _environment, deployment, container) = setup_test_deployment(&db).await?;

    // Simulate the post-pause state: deployment "paused", container
    // "stopped" but not removed (pause_deployment keeps the Docker
    // container object around rather than force-removing it).
    let mut active_deployment: deployments::ActiveModel = deployment.clone().into();
    active_deployment.state = Set("paused".to_string());
    let deployment = active_deployment.update(db.as_ref()).await?;

    let mut active_container: deployment_containers::ActiveModel = container.clone().into();
    active_container.status = Set(Some("stopped".to_string()));
    let container = active_container.update(db.as_ref()).await?;

    // Only `start_container` (a plain `docker start`) is wired up. If
    // resume regressed to calling `resume_container` (Docker's
    // unpause/cgroup-freeze reverse, which always fails against a
    // container that was merely stopped, not paused), the mock has no
    // expectation for that method and panics.
    let expected_container_id = container.container_id.clone();
    let mut deployer = MockContainerDeployer::new();
    deployer
        .expect_start_container()
        .withf(move |id| id == expected_container_id)
        .times(1)
        .returning(|_| Ok(()));
    let deployer: Arc<dyn temps_deployer::ContainerDeployer> = Arc::new(deployer);

    let deployment_service = create_cleanup_service_for_test(db.clone(), deployer);

    deployment_service
        .resume_deployment(deployment.project_id, deployment.id)
        .await?;

    let updated_deployment = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_deployment.state, "deployed");

    let updated_container = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_container.status.as_deref(), Some("running"));

    Ok(())
}

#[tokio::test]
async fn test_rollback_to_deployment() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data
    let (_project, mut environment, target_deployment) = setup_test_data(&db).await?;
    let expected_command = vec!["start".to_string(), "--optimized".to_string()];
    let expected_runtime = temps_entities::preset::ContainerRuntimeOverrides {
        command: Some(vec!["worker".into(), "argument with spaces".into()]),
        entrypoint: Some(vec![]),
    };
    let expected_health_check_path = "/realms/master".to_string();
    let mut active_target: deployments::ActiveModel = target_deployment.into();
    active_target.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
        command: Some(expected_command.clone()),
        runtime_overrides: Some(expected_runtime.clone()),
        health_check_path: Some(expected_health_check_path.clone()),
        ..Default::default()
    }));
    let target_deployment = active_target.update(db.as_ref()).await?;
    setup_test_environment_variables(&db, target_deployment.project_id, environment.id).await?;

    // Create container for target deployment (required for rollback)
    let now = Utc::now();
    let target_container = deployment_containers::ActiveModel {
        deployment_id: Set(target_deployment.id),
        container_id: Set("container-rollback-target".to_string()),
        container_name: Set("app-rollback-target".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("nginx:target".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    target_container.insert(db.as_ref()).await?;

    // Create current deployment that will be stopped
    let current_deployment = deployments::ActiveModel {
        project_id: Set(target_deployment.project_id),
        environment_id: Set(environment.id),
        slug: Set("current-deployment-456".to_string()),
        state: Set("deployed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        image_name: Set(Some("nginx:current".to_string())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let current_deployment = current_deployment.insert(db.as_ref()).await?;

    // Create container for current deployment
    let current_container = deployment_containers::ActiveModel {
        deployment_id: Set(current_deployment.id),
        container_id: Set("container-rollback-current".to_string()),
        container_name: Set("app-rollback-current".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("nginx:current".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    current_container.insert(db.as_ref()).await?;

    // Update environment to point to current deployment
    let mut active_environment: environments::ActiveModel = environment.into();
    active_environment.current_deployment_id = Set(Some(current_deployment.id));
    environment = active_environment.update(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&deployment_service).await?;

    // Test rollback
    let result = deployment_service
        .rollback_to_deployment(target_deployment.project_id, target_deployment.id)
        .await?;

    // Verify result - rollback now creates a NEW deployment record
    // The returned deployment ID should be different from the target (it's the new rollback deployment)
    assert_ne!(result.id, target_deployment.id);
    assert!(result.is_current);

    // Verify the new rollback deployment has the correct metadata
    let rollback_dep = deployments::Entity::find_by_id(result.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    let metadata = rollback_dep.metadata.unwrap();
    assert!(metadata.is_rollback);
    assert_eq!(metadata.rolled_back_from_id, Some(target_deployment.id));
    assert_eq!(metadata.runtime_overrides, Some(expected_runtime.clone()));
    assert_eq!(metadata.command, Some(expected_command));
    assert_eq!(
        metadata.health_check_path.as_deref(),
        Some(expected_health_check_path.as_str())
    );

    // Verify environment was updated to point to the NEW rollback deployment
    let updated_environment = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_environment.current_deployment_id, Some(result.id));

    // Changing the project to static uploads must not reinterpret an
    // older deployment that retained a container image.
    let project = projects::Entity::find_by_id(target_deployment.project_id)
        .one(db.as_ref())
        .await?
        .ok_or("rollback project disappeared")?;
    let mut active_project: projects::ActiveModel = project.into();
    active_project.source_type = Set(temps_entities::source_type::SourceType::StaticFiles);
    active_project.update(db.as_ref()).await?;
    let repeated = deployment_service
        .rollback_to_deployment(target_deployment.project_id, target_deployment.id)
        .await?;
    let persisted = deployments::Entity::find_by_id(repeated.id)
        .one(db.as_ref())
        .await?
        .ok_or("container rollback was not persisted")?;
    assert_eq!(persisted.image_name, target_deployment.image_name);
    assert_eq!(persisted.static_dir_location, None);
    assert_eq!(
        persisted.metadata.unwrap().runtime_overrides,
        Some(expected_runtime)
    );

    Ok(())
}

/// A rollback and a promotion record the variables their containers were
/// started with, as a normal deployment does: that is where a cron finds the
/// `CRON_SECRET` the app compares with. It is the deployment's own secret,
/// not its API token, so an environment whose token was deactivated still
/// gets one and its crons stay authenticated.
#[tokio::test]
async fn rollback_and_promotion_record_the_cron_secret_they_start_with(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, environment, source) = setup_test_data(&db).await?;
    let target_environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Promotion Target".to_string()),
        slug: Set("promotion-target".to_string()),
        host: Set("promotion-target.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("promotion-target.example.com".to_string()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&service).await?;
    let encryption_service = service.encryption_service.clone();
    let tokens = Arc::new(
        crate::services::deployment_token_service::DeploymentTokenService::new(
            db.clone(),
            encryption_service.clone(),
        ),
    );
    service.set_env_resolver(Arc::new(
        crate::services::env_resolver::DeploymentEnvResolver {
            db: db.clone(),
            encryption_service: encryption_service.clone(),
            config_service: service.config_service.clone(),
            external_service_manager: create_test_external_service_manager(db.clone()),
            dsn_service: Arc::new(temps_error_tracking::DSNService::new(db.clone())),
            deployment_token_service: tokens.clone(),
            secrets_resolver: Arc::new(tokio::sync::RwLock::new(None)),
        },
    ));

    // The promotion target's token is deactivated: its deployments get no
    // API token, but still a cron secret.
    let withheld = tokens
        .get_or_create_deployment_token(project.id, Some(target_environment.id), None)
        .await?;
    let crate::services::deployment_token_service::DeploymentTokenForDeploy::Issued(withheld) =
        withheld
    else {
        return Err("the new token is issued".into());
    };
    tokens
        .update_token(
            project.id,
            withheld.token_id,
            crate::services::deployment_token_service::UpdateDeploymentTokenRequest {
                is_active: Some(false),
                ..Default::default()
            },
        )
        .await?;

    let rolled_back = service
        .rollback_to_deployment(project.id, source.id)
        .await?;
    let promoted = service
        .promote_deployment(project.id, source.id, target_environment.id)
        .await?;

    let mut recorded = Vec::new();
    for (deployment_id, api_token) in [
        (
            rolled_back.id,
            tokens
                .get_or_create_deployment_token(project.id, Some(environment.id), None)
                .await?
                .into_token(),
        ),
        (promoted.id, None),
    ] {
        let config = temps_entities::deployment_jobs::Entity::find()
            .filter(temps_entities::deployment_jobs::Column::DeploymentId.eq(deployment_id))
            .filter(temps_entities::deployment_jobs::Column::JobType.eq("DeployImageJob"))
            .one(db.as_ref())
            .await?
            .and_then(|job| job.job_config)
            .ok_or("the deploy job records no variables")?;
        let mut variables = crate::services::sensitive_envelope::read_sealed(
            &config,
            Some(&encryption_service),
            "environment_variables",
        )?;
        let secret = variables
            .remove("CRON_SECRET")
            .ok_or("no CRON_SECRET among the recorded variables")?;
        assert_eq!(
            secret,
            crate::services::env_resolver::cron_secret(&encryption_service, deployment_id)
        );
        assert_eq!(
            variables.remove("TEMPS_API_TOKEN"),
            api_token,
            "the API token is injected only where it is not withheld"
        );
        assert_ne!(Some(&secret), api_token.as_ref(), "it is not the API token");
        assert!(!config.to_string().contains(&secret), "stored sealed");
        recorded.push(secret);
    }
    assert_ne!(recorded[0], recorded[1], "each deployment has its own");

    Ok(())
}

#[tokio::test]
async fn test_promote_deployment_preserves_image_runtime() -> Result<(), Box<dyn std::error::Error>>
{
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    let (project, _source_environment, source) = setup_test_data(&db).await?;
    // A new project source type does not change the stored image artifact.
    let mut active_project: projects::ActiveModel = project.clone().into();
    active_project.source_type = Set(temps_entities::source_type::SourceType::StaticFiles);
    active_project.update(db.as_ref()).await?;
    let expected_command = vec!["start".to_string(), "--optimized".to_string()];
    let expected_runtime = temps_entities::preset::ContainerRuntimeOverrides {
        command: Some(vec!["worker".into(), "argument with spaces".into()]),
        entrypoint: Some(vec!["/app/entrypoint.sh".into()]),
    };
    let expected_health_check_path = "/realms/master".to_string();
    let mut active_source: deployments::ActiveModel = source.into();
    active_source.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
        command: Some(expected_command.clone()),
        runtime_overrides: Some(expected_runtime.clone()),
        health_check_path: Some(expected_health_check_path.clone()),
        ..Default::default()
    }));
    let source = active_source.update(db.as_ref()).await?;

    let now = Utc::now();
    let target_environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Promotion Target".to_string()),
        slug: Set("promotion-target".to_string()),
        host: Set("promotion-target.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        current_deployment_id: Set(None),
        subdomain: Set("promotion-target.example.com".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let deployment_service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&deployment_service).await?;

    let promoted = deployment_service
        .promote_deployment(project.id, source.id, target_environment.id)
        .await?;

    let promoted_model = deployments::Entity::find_by_id(promoted.id)
        .one(db.as_ref())
        .await?
        .ok_or("promoted deployment was not persisted")?;
    assert_eq!(promoted_model.image_name, source.image_name);
    assert_eq!(promoted_model.static_dir_location, None);
    let metadata = promoted_model
        .metadata
        .ok_or("promoted deployment metadata was not persisted")?;
    assert_eq!(metadata.runtime_overrides, Some(expected_runtime));
    assert_eq!(metadata.command, Some(expected_command));
    assert_eq!(
        metadata.health_check_path.as_deref(),
        Some(expected_health_check_path.as_str())
    );

    Ok(())
}

#[tokio::test]
async fn static_vite_rollback_reuses_bundle_without_an_image(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, target) = setup_test_data(&db).await?;

    let mut active_project: projects::ActiveModel = project.clone().into();
    active_project.source_type = Set(temps_entities::source_type::SourceType::StaticFiles);
    active_project.preset = Set(temps_entities::preset::Preset::Vite);
    active_project.preset_config = Set(Some(
        temps_entities::preset::PresetConfig::default_for_preset(
            temps_entities::preset::Preset::Vite,
        ),
    ));
    active_project.update(db.as_ref()).await?;

    let mut active_target: deployments::ActiveModel = target.into();
    active_target.state = Set("stopped".to_string());
    active_target.image_name = Set(None);
    active_target.static_dir_location = Set(Some("cas/static/original-bundle".to_string()));
    let target = active_target.update(db.as_ref()).await?;

    let current = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("current-static-bundle".to_string()),
        state: Set("completed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        static_dir_location: Set(Some("cas/static/replacement-bundle".to_string())),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let mut active_environment: environments::ActiveModel = environment.into();
    active_environment.current_deployment_id = Set(Some(current.id));
    let environment = active_environment.update(db.as_ref()).await?;

    let service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&service).await?;
    let rolled_back = service
        .rollback_to_deployment(project.id, target.id)
        .await?;

    assert_ne!(rolled_back.id, target.id);
    let persisted = deployments::Entity::find_by_id(rolled_back.id)
        .one(db.as_ref())
        .await?
        .ok_or("static rollback was not persisted")?;
    assert_eq!(persisted.state, "completed");
    assert_eq!(persisted.image_name, None);
    assert_eq!(persisted.static_dir_location, target.static_dir_location);
    let metadata = persisted
        .metadata
        .ok_or("rollback metadata was not persisted")?;
    assert!(metadata.is_rollback);
    assert_eq!(metadata.rolled_back_from_id, Some(target.id));
    let environment = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .ok_or("static environment disappeared")?;
    assert_eq!(environment.current_deployment_id, Some(rolled_back.id));
    Ok(())
}

#[tokio::test]
async fn static_promotion_reuses_assets_without_an_image() -> Result<(), Box<dyn std::error::Error>>
{
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _source_environment, source) = setup_test_data(&db).await?;

    let mut active_project: projects::ActiveModel = project.clone().into();
    active_project.preset = Set(temps_entities::preset::Preset::Static);
    active_project.preset_config = Set(Some(
        temps_entities::preset::PresetConfig::default_for_preset(
            temps_entities::preset::Preset::Static,
        ),
    ));
    active_project.update(db.as_ref()).await?;

    let mut active_source: deployments::ActiveModel = source.into();
    active_source.image_name = Set(None);
    active_source.static_dir_location = Set(Some("cas/static/site-asset".to_string()));
    let source = active_source.update(db.as_ref()).await?;

    let target_environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Static Target".to_string()),
        slug: Set("static-target".to_string()),
        host: Set("static-target.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("static-target.example.com".to_string()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let deployment_service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&deployment_service).await?;
    let promoted = deployment_service
        .promote_deployment(project.id, source.id, target_environment.id)
        .await?;

    let persisted = deployments::Entity::find_by_id(promoted.id)
        .one(db.as_ref())
        .await?
        .ok_or("static promotion was not persisted")?;
    assert_eq!(persisted.state, "completed");
    assert_eq!(persisted.image_name, None);
    assert_eq!(persisted.static_dir_location, source.static_dir_location);
    assert_eq!(persisted.promoted_from_deployment_id, Some(source.id));

    let target_environment = environments::Entity::find_by_id(target_environment.id)
        .one(db.as_ref())
        .await?
        .ok_or("static target environment disappeared")?;
    assert_eq!(target_environment.current_deployment_id, Some(promoted.id));
    Ok(())
}

/// ADR-136: a promotion or a rollback runs what the deployment and the
/// project say when it runs. An approval of it stands only for those.
#[tokio::test]
async fn an_approved_rollback_or_promotion_is_refused_when_the_project_changed(
) -> Result<(), Box<dyn std::error::Error>> {
    use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter};
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, source) = setup_test_data(&db).await?;
    let clearance = temps_core::Clearance::Approved {
        request_id: 41,
        action: "deploy_to_protected_environment".to_string(),
        held_state: Some(rebuild_state(&source, &project)),
    };
    let mut changed: projects::ActiveModel = project.clone().into();
    changed.repo_name = Set("elsewhere".to_string());
    changed.update(db.as_ref()).await?;
    let service = create_deployment_service_for_test(db.clone());
    let caller = temps_core::docker_socket_grant::DeployCaller::default();

    for refused in [
        service
            .rollback_to_deployment_as(project.id, source.id, caller, &clearance)
            .await,
        service
            .promote_deployment_as(project.id, source.id, environment.id, caller, &clearance)
            .await,
    ] {
        match refused {
            Err(DeploymentError::Clearance(refused)) => {
                assert!(refused.to_string().contains("Approval request 41"))
            }
            Err(other) => panic!("refused for another reason: {other}"),
            Ok(_) => panic!("a changed project was deployed on an old approval"),
        }
    }
    assert_eq!(
        deployments::Entity::find()
            .filter(deployments::Column::ProjectId.eq(project.id))
            .count(db.as_ref())
            .await?,
        1,
        "only the deployment that was there"
    );
    Ok(())
}

#[tokio::test]
async fn static_artifact_promotion_uses_bundle_when_project_preset_changes(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _environment, source) = setup_test_data(&db).await?;

    // The default Node project represents a changed framework. The
    // immutable source deployment still contains a static bundle.
    let mut active_source: deployments::ActiveModel = source.into();
    active_source.image_name = Set(None);
    active_source.static_dir_location = Set(Some("cas/static/retained-bundle".to_string()));
    let source = active_source.update(db.as_ref()).await?;
    let target_environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Static Target".to_string()),
        slug: Set("static-target".to_string()),
        host: Set("static-target.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("static-target.example.com".to_string()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&service).await?;
    let promoted = service
        .promote_deployment(project.id, source.id, target_environment.id)
        .await?;
    let persisted = deployments::Entity::find_by_id(promoted.id)
        .one(db.as_ref())
        .await?
        .ok_or("static promotion was not persisted")?;
    assert_eq!(persisted.state, "completed");
    assert_eq!(persisted.image_name, None);
    assert_eq!(persisted.static_dir_location, source.static_dir_location);
    Ok(())
}

#[tokio::test]
async fn static_reuse_cannot_activate_behind_a_newer_generation(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _) = setup_test_data(&db).await?;
    let mut active_project: projects::ActiveModel = project.clone().into();
    active_project.preset = Set(temps_entities::preset::Preset::Static);
    active_project.update(db.as_ref()).await?;

    let now = Utc::now();
    let candidate = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("static-candidate".to_string()),
        state: Set("running".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        static_dir_location: Set(Some("cas/static/candidate".to_string())),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("newer-static-candidate".to_string()),
        state: Set("running".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        static_dir_location: Set(Some("cas/static/newer".to_string())),
        created_at: Set(now + chrono::Duration::seconds(1)),
        updated_at: Set(now + chrono::Duration::seconds(1)),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let service = create_deployment_service_for_test(db.clone());
    let result = service
        .complete_static_reuse(&project, &environment, &candidate, now)
        .await;
    assert!(result.is_err());

    let persisted_candidate = deployments::Entity::find_by_id(candidate.id)
        .one(db.as_ref())
        .await?
        .ok_or("static candidate disappeared")?;
    assert_eq!(persisted_candidate.state, "stopped");
    let persisted_environment = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .ok_or("environment disappeared")?;
    assert_ne!(
        persisted_environment.current_deployment_id,
        Some(candidate.id)
    );
    Ok(())
}

#[tokio::test]
async fn static_post_completion_error_returns_success_when_release_is_live(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, previous) = setup_test_data(&db).await?;
    let completed = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("completed-static-reuse".to_string()),
        state: Set("completed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        static_dir_location: Set(Some("cas/static/completed".to_string())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let mut active_environment: environments::ActiveModel = environment.into();
    active_environment.current_deployment_id = Set(Some(completed.id));
    active_environment.sleeping = Set(true);
    active_environment.update(db.as_ref()).await?;

    let service = create_deployment_service_for_test(db.clone());
    let mut event_receiver = service.queue_service.subscribe();
    service
        .reconcile_static_completion_error(
            completed.environment_id,
            completed.id,
            Some(previous.id),
            "project timestamp write failed",
        )
        .await?;

    let success_event = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match event_receiver.recv().await {
                Ok(temps_core::Job::DeploymentSucceeded(event))
                    if event.deployment_id == completed.id =>
                {
                    break event;
                }
                Ok(_) => continue,
                Err(error) => panic!("queue closed before success event: {error}"),
            }
        }
    })
    .await?;
    assert_eq!(success_event.environment_id, completed.environment_id);

    let persisted_environment = environments::Entity::find_by_id(completed.environment_id)
        .one(db.as_ref())
        .await?
        .ok_or("environment disappeared")?;
    assert_eq!(
        persisted_environment.current_deployment_id,
        Some(completed.id)
    );
    assert!(
        !persisted_environment.sleeping,
        "a reconciled completed static release must be routable"
    );
    Ok(())
}

#[tokio::test]
async fn static_pre_completion_error_restores_previous_selected_release(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, previous) = setup_test_data(&db).await?;
    let candidate = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("incomplete-static-reuse".to_string()),
        state: Set("running".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        static_dir_location: Set(Some("cas/static/incomplete".to_string())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let mut active_environment: environments::ActiveModel = environment.into();
    active_environment.current_deployment_id = Set(Some(candidate.id));
    active_environment.update(db.as_ref()).await?;

    let service = create_deployment_service_for_test(db.clone());
    let result = service
        .reconcile_static_completion_error(
            candidate.environment_id,
            candidate.id,
            Some(previous.id),
            "route confirmation log failed",
        )
        .await;
    assert!(result.is_err());

    let persisted_environment = environments::Entity::find_by_id(candidate.environment_id)
        .one(db.as_ref())
        .await?
        .ok_or("environment disappeared")?;
    assert_eq!(
        persisted_environment.current_deployment_id,
        Some(previous.id)
    );
    Ok(())
}

/// The variables are recorded before anything is started: when they cannot be,
/// a rollback and a promotion fail and leave the environment's current
/// deployment alone, instead of running an app whose crons cannot authenticate.
#[tokio::test]
async fn a_reuse_whose_variables_cannot_be_recorded_starts_nothing(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, environment, source) = setup_test_data(&db).await?;
    let mut active_environment: environments::ActiveModel = environment.into();
    active_environment.current_deployment_id = Set(Some(source.id));
    let environment = active_environment.update(db.as_ref()).await?;
    let service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&service).await?;

    // Every write that records variables fails; the others still work.
    db.execute_unprepared(
        "CREATE FUNCTION refuse_job_config() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'no room for variables'; END $$; \
         CREATE TRIGGER refuse_job_config BEFORE UPDATE ON deployment_jobs FOR EACH ROW \
         WHEN (NEW.job_config::text IS DISTINCT FROM OLD.job_config::text) \
         EXECUTE FUNCTION refuse_job_config();",
    )
    .await?;

    let rollback = service.rollback_to_deployment(project.id, source.id).await;
    let promotion = service
        .promote_deployment(project.id, source.id, environment.id)
        .await;
    for (action, outcome) in [("rollback", rollback), ("promotion", promotion)] {
        let Err(error) = outcome else {
            return Err(format!("the {action} went ahead without its variables").into());
        };
        assert!(
            error.to_string().contains("Failed to record the variables"),
            "{action}: {error}"
        );
    }

    let attempts = deployments::Entity::find()
        .filter(deployments::Column::Id.ne(source.id))
        .all(db.as_ref())
        .await?;
    assert_eq!(attempts.len(), 2);
    for attempt in attempts {
        assert_eq!(attempt.state, "failed");
        let containers = temps_entities::deployment_containers::Entity::find()
            .filter(temps_entities::deployment_containers::Column::DeploymentId.eq(attempt.id))
            .all(db.as_ref())
            .await?;
        assert!(containers.is_empty(), "nothing was started");

        let jobs = deployment_jobs::Entity::find()
            .filter(deployment_jobs::Column::DeploymentId.eq(attempt.id))
            .order_by_asc(deployment_jobs::Column::ExecutionOrder)
            .all(db.as_ref())
            .await?;
        assert_eq!(
            jobs.iter()
                .map(|job| (job.job_id.as_str(), job.status.clone()))
                .collect::<Vec<_>>(),
            [
                ("deploy_container", JobStatus::Failure),
                ("mark_deployment_complete", JobStatus::Cancelled),
            ],
            "no job is left for the console to wait for"
        );
        for job in jobs {
            assert!(job.finished_at.is_some(), "{}", job.job_id);
            assert!(job
                .error_message
                .is_some_and(|message| message.contains("Failed to record the variables")));
        }
    }
    let environment = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .ok_or("the environment disappeared")?;
    assert_eq!(environment.current_deployment_id, Some(source.id));
    Ok(())
}

#[tokio::test]
async fn reuse_setup_failure_persists_terminal_deployment_state(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;
    let service = create_deployment_service_for_test(db.clone());

    let mut active_deployment: deployments::ActiveModel = deployment.into();
    active_deployment.state = Set("running".to_string());
    let deployment = active_deployment.update(db.as_ref()).await?;

    let error = service
        .fail_reuse_deployment(
            deployment.id,
            "Failed to configure remote worker",
            "worker registry pull failed",
        )
        .await;
    assert!(error.to_string().contains("worker registry pull failed"));

    let persisted = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("failed deployment disappeared")?;
    assert_eq!(persisted.state, "failed");
    assert!(persisted.finished_at.is_some());
    assert!(persisted
        .cancelled_reason
        .as_deref()
        .is_some_and(
            |reason| reason.contains("Failed to configure remote worker")
                && reason.contains("worker registry pull failed")
        ));
    Ok(())
}

/// Every DeploymentFailed `events` receives until it is quiet for 500 ms.
async fn failures_published(
    events: &mut Box<dyn temps_core::JobReceiver>,
) -> Vec<temps_core::DeploymentFailedJob> {
    let mut failed = Vec::new();
    while let Ok(Ok(job)) =
        tokio::time::timeout(std::time::Duration::from_millis(500), events.recv()).await
    {
        if let temps_core::Job::DeploymentFailed(event) = job {
            failed.push(event);
        }
    }
    failed
}

/// A failed promotion or rollback publishes DeploymentFailed once, like a
/// failed build pipeline does, so the failure alarm and webhooks hear of it,
/// even when both its inner and outer error handlers mark it failed. The
/// event carries the classified cause: webhooks and plugins forward it as it
/// is, and the raw reason can hold a credential.
#[tokio::test]
async fn reuse_failure_publishes_deployment_failed_once_without_the_raw_reason(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (_project, environment, deployment) = setup_test_data(&db).await?;
    let service = create_deployment_service_for_test(db.clone());
    let mut events = service.queue_service.subscribe();

    let mut active_deployment: deployments::ActiveModel = deployment.into();
    active_deployment.state = Set("running".to_string());
    let deployment = active_deployment.update(db.as_ref()).await?;

    let secret = "s3cr3t-T0ken-value";
    let cause = format!("health check timed out probing /ready?token={secret}");
    // The inner handler, then the outer one, as a failed static promotion
    // does.
    service
        .fail_reuse_deployment(deployment.id, "Failed to activate promotion", &cause)
        .await;
    service
        .fail_reuse_deployment(deployment.id, "Promotion artifact reuse failed", &cause)
        .await;

    let failed = failures_published(&mut events).await;
    let [event] = failed.as_slice() else {
        panic!("one DeploymentFailed: {failed:?}");
    };
    assert_eq!(event.deployment_id, deployment.id);
    assert_eq!(event.environment_id, environment.id);
    assert_eq!(event.environment_name, environment.name);
    assert!(
        event
            .error_message
            .as_deref()
            .is_some_and(|message| !message.contains(secret) && !message.is_empty()),
        "{event:?}"
    );
    // The full reason stays on the deployment, behind its permissions.
    let persisted = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("failed deployment disappeared")?;
    assert!(persisted
        .cancelled_reason
        .as_deref()
        .is_some_and(|reason| reason.contains(secret)));
    Ok(())
}

/// The deployment is failed before its DeploymentFailed is built from a
/// second read, and no later call announces it again. One read that fails
/// (a dropped connection) must not leave the failure without its alarm and
/// webhooks: it is read again. The rows are real ones, replayed by a
/// connection whose first read fails.
#[tokio::test]
async fn the_read_a_reuse_failure_is_published_from_is_tried_again_when_it_fails(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (_project, environment, deployment) = setup_test_data(&db).await?;
    let dropped = || sea_orm::DbErr::Conn(sea_orm::RuntimeErr::Internal("connection reset".into()));
    let retry =
        temps_core::retry::RetryConfig::new(3).with_base_delay(std::time::Duration::from_millis(1));

    let flaky = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_errors([dropped()])
        .append_query_results([vec![(deployment.clone(), environment.clone())]])
        .into_connection();
    let found = super::reuse::load_failed_reuse_deployment(&flaky, deployment.id, &retry).await?;
    assert_eq!(found, Some((deployment.clone(), Some(environment))));
    assert_eq!(flaky.into_transaction_log().len(), 2, "one read, one retry");

    // A read that never succeeds is given up on after the configured
    // attempts, with the error of the last one.
    let down = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_errors([dropped(), dropped(), dropped()])
        .into_connection();
    let gave_up = super::reuse::load_failed_reuse_deployment(&down, deployment.id, &retry).await;
    assert!(
        matches!(gave_up, Err(sea_orm::DbErr::Conn(_))),
        "{gave_up:?}"
    );
    assert_eq!(down.into_transaction_log().len(), 3);
    Ok(())
}

/// A deployment whose failed deploy step already marked it failed (and
/// published that) or that was cancelled publishes nothing more.
#[tokio::test]
async fn reuse_failure_of_a_terminal_deployment_publishes_nothing(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;
    let service = create_deployment_service_for_test(db.clone());
    let mut events = service.queue_service.subscribe();

    for state in ["failed", "cancelled"] {
        let mut active_deployment: deployments::ActiveModel =
            deployments::Entity::find_by_id(deployment.id)
                .one(db.as_ref())
                .await?
                .ok_or("deployment disappeared")?
                .into();
        active_deployment.state = Set(state.to_string());
        active_deployment.finished_at = Set(Some(Utc::now()));
        active_deployment.update(db.as_ref()).await?;
        service
            .fail_reuse_deployment(deployment.id, "Promotion artifact reuse failed", "boom")
            .await;
    }

    let failed = failures_published(&mut events).await;
    assert!(failed.is_empty(), "{failed:?}");
    Ok(())
}

/// The completion job of a promotion or rollback, built as they build it.
fn completion_job_for(
    service: &DeploymentService,
    deployment_id: i32,
) -> crate::jobs::MarkDeploymentCompleteJob {
    crate::jobs::MarkDeploymentCompleteJobBuilder::new()
        .job_id("mark_deployment_complete".to_string())
        .deployment_id(deployment_id)
        .db(service.db.clone())
        .log_service(service.log_service.clone())
        .container_deployer(service.deployer.clone())
        .queue(service.queue_service.clone())
        .config_service(service.config_service.clone())
        .encryption_service(service.encryption_service.clone())
        .build()
        .expect("a completion job")
}

/// A promotion or rollback whose completion job rejects the deployment (the
/// proxy never confirmed its routes, or a worker never applied them) is
/// marked failed by that job, in the transaction that restores the previous
/// route. The outer handler then finds nothing left to mark, and used to
/// publish nothing: the deployment showed as failed with no alarm,
/// notification or webhook. The failure is published once, where the job's
/// error is handled.
#[tokio::test]
async fn a_reuse_its_completion_job_rejected_publishes_deployment_failed_once(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, environment, deployment) = setup_test_data(&db).await?;
    let service = create_deployment_service_for_test(db.clone());
    let mut events = service.queue_service.subscribe();

    let mut active_deployment: deployments::ActiveModel = deployment.into();
    active_deployment.state = Set("running".to_string());
    let deployment = active_deployment.update(db.as_ref()).await?;
    let mut active_environment: environments::ActiveModel = environment.clone().into();
    active_environment.current_deployment_id = Set(Some(deployment.id));
    active_environment.update(db.as_ref()).await?;

    // What the job does when the route confirmation times out, and the
    // error it then returns to the promotion or rollback.
    let job = completion_job_for(&service, deployment.id);
    job.reject_unusable_deployment(
        environment.id,
        None,
        "Route table confirmation failed: no route table update within 60s",
        false,
    )
    .await?;
    let error = crate::workflow::WorkflowError::JobExecutionFailed(
        "Route table did not confirm new routes within 60s — deployment rolled back".to_string(),
    );
    let context = crate::workflow::WorkflowContext::new(
        "run-rejected".to_string(),
        deployment.id,
        project.id,
        environment.id,
        Arc::new(NoopLogWriter),
    );
    service
        .end_failed_completion(&job, &context, &error, "promotion")
        .await;
    service
        .fail_reuse_deployment(deployment.id, "Promotion artifact reuse failed", &error)
        .await;

    let failed = failures_published(&mut events).await;
    let [event] = failed.as_slice() else {
        panic!("one DeploymentFailed: {failed:?}");
    };
    assert_eq!(event.deployment_id, deployment.id);
    assert_eq!(event.project_id, project.id);
    assert_eq!(event.environment_id, environment.id);
    assert_eq!(event.environment_name, environment.name);
    let persisted = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("rejected deployment disappeared")?;
    assert_eq!(persisted.state, "failed");
    assert!(persisted
        .cancelled_reason
        .as_deref()
        .is_some_and(|reason| reason.starts_with("Route table confirmation failed")));
    Ok(())
}

/// A static promotion or rollback runs its completion job through
/// `complete_static_reuse`, not through the image branches. When that job
/// rejects the deployment (here a worker gate that cannot be evaluated, after
/// the route was confirmed) it marks it failed and restores the previous
/// route itself; the reconciliation and the outer handler then find nothing
/// left to do, and used to publish nothing. The failure is published once.
#[tokio::test]
async fn a_static_reuse_its_completion_job_rejected_publishes_deployment_failed_once(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, environment, previous) = setup_test_data(&db).await?;
    let mut active_environment: environments::ActiveModel = environment.clone().into();
    active_environment.current_deployment_id = Set(Some(previous.id));
    let environment = active_environment.update(db.as_ref()).await?;
    let now = Utc::now();
    let candidate = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("rejected-static-reuse".to_string()),
        state: Set("running".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        static_dir_location: Set(Some("cas/static/rejected".to_string())),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    // No route generation to compare the workers with: the gate after the
    // route confirmation fails at once, and the job rejects the deployment.
    db.execute_unprepared("DELETE FROM route_generation WHERE id = 1")
        .await?;

    let service = create_deployment_service_for_test(db.clone());
    let mut events = service.queue_service.subscribe();
    let Err(error) = service
        .complete_static_reuse(&project, &environment, &candidate, now)
        .await
    else {
        return Err("the rejected static deployment was reported as completed".into());
    };
    // The outer handler of a static promotion.
    service
        .fail_reuse_deployment(candidate.id, "Failed to activate static promotion", error)
        .await;

    let failed = failures_published(&mut events).await;
    let [event] = failed.as_slice() else {
        panic!("one DeploymentFailed: {failed:?}");
    };
    assert_eq!(event.deployment_id, candidate.id);
    assert_eq!(event.project_id, project.id);
    assert_eq!(event.environment_id, environment.id);
    assert_eq!(event.environment_name, environment.name);
    let persisted = deployments::Entity::find_by_id(candidate.id)
        .one(db.as_ref())
        .await?
        .ok_or("rejected static deployment disappeared")?;
    assert_eq!(persisted.state, "failed");
    assert!(
        persisted
            .cancelled_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("propagation did not complete")),
        "{:?}",
        persisted.cancelled_reason
    );
    let restored = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .ok_or("environment disappeared")?;
    assert_eq!(restored.current_deployment_id, Some(previous.id));
    Ok(())
}

/// A deployment cancelled while its completion job waited keeps that state
/// when the job rejects it: the job did not mark it failed, so its failed
/// completion publishes no failure.
#[tokio::test]
async fn a_reuse_cancelled_before_its_completion_job_rejected_it_publishes_nothing(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, environment, deployment) = setup_test_data(&db).await?;
    let service = create_deployment_service_for_test(db.clone());
    let mut events = service.queue_service.subscribe();

    let mut active_deployment: deployments::ActiveModel = deployment.into();
    active_deployment.state = Set("cancelled".to_string());
    active_deployment.cancelled_reason = Set(Some("Cancelled by user".to_string()));
    let deployment = active_deployment.update(db.as_ref()).await?;

    let job = completion_job_for(&service, deployment.id);
    job.reject_unusable_deployment(environment.id, None, "Late route failure", false)
        .await?;
    let error = crate::workflow::WorkflowError::JobExecutionFailed("late".to_string());
    let context = crate::workflow::WorkflowContext::new(
        "run-cancelled".to_string(),
        deployment.id,
        project.id,
        environment.id,
        Arc::new(NoopLogWriter),
    );
    service
        .end_failed_completion(&job, &context, &error, "rollback")
        .await;
    service
        .fail_reuse_deployment(deployment.id, "Rollback artifact reuse failed", &error)
        .await;

    let failed = failures_published(&mut events).await;
    assert!(failed.is_empty(), "{failed:?}");
    let persisted = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("cancelled deployment disappeared")?;
    assert_eq!(persisted.state, "cancelled");
    assert_eq!(
        persisted.cancelled_reason.as_deref(),
        Some("Cancelled by user")
    );
    Ok(())
}

/// A deployment that fails while its cancellation is still on its way (the
/// cancellation read `running`, then wrote its log line) stays failed: the
/// failure was already published, and overwriting it left a cancelled
/// deployment with a failure alarm nothing would close. The cancellation is
/// refused, and publishes no DeploymentCancelled.
#[tokio::test]
async fn a_cancellation_that_loses_to_a_failure_leaves_the_deployment_failed(
) -> Result<(), Box<dyn std::error::Error>> {
    use sea_orm::TransactionTrait;

    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, _environment, deployment) = setup_test_data(&db).await?;
    let service = create_deployment_service_for_test(db.clone());
    let mut events = service.queue_service.subscribe();

    let mut active_deployment: deployments::ActiveModel = deployment.into();
    active_deployment.state = Set("running".to_string());
    let deployment = active_deployment.update(db.as_ref()).await?;

    // The failure, written but not yet committed: the cancellation still
    // reads `running`, and its own write waits for this one.
    let failing = db.begin().await?;
    let mut failed: deployments::ActiveModel = deployment.clone().into();
    failed.state = Set("failed".to_string());
    failed.cancelled_reason = Set(Some("Deploy failed: container exited".to_string()));
    failed.update(&failing).await?;

    let cancellation = service.cancel_deployment(project.id, deployment.id);
    let failure_commits = async {
        tokio::time::sleep(std::time::Duration::from_millis(750)).await;
        failing.commit().await
    };
    let (cancelled, committed) = tokio::join!(cancellation, failure_commits);
    committed?;

    let refused = format!(
        "Cannot cancel deployment {} of project {} in 'failed' state",
        deployment.id, project.id
    );
    assert!(
        matches!(&cancelled, Err(DeploymentError::InvalidInput(reason)) if reason.starts_with(&refused)),
        "the cancellation is refused: {cancelled:?}"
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
    let mut cancellations = 0;
    while let Ok(Ok(job)) =
        tokio::time::timeout(std::time::Duration::from_millis(500), events.recv()).await
    {
        if matches!(job, temps_core::Job::DeploymentCancelled(_)) {
            cancellations += 1;
        }
    }
    assert_eq!(
        cancellations, 0,
        "no DeploymentCancelled for a failed deployment"
    );
    Ok(())
}

#[tokio::test]
async fn cancelling_a_deployment_the_project_does_not_have_names_both() {
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([Vec::<deployments::Model>::new()])
        .into_connection();
    let service = create_deployment_service_for_test(Arc::new(db));

    let cancelled = service.cancel_deployment(7, 42).await;
    assert!(
        matches!(&cancelled, Err(DeploymentError::NotFound(reason))
            if reason == "Cannot cancel deployment 42: not found in project 7"),
        "{cancelled:?}"
    );
}

/// Cancels the deployment created after `previous_id` once its deploy step
/// probes the candidate, as recorded in `probes`.
async fn cancel_in_deploy_step(
    service: &DeploymentService,
    project_id: i32,
    previous_id: i32,
    probes: &std::sync::Mutex<Vec<String>>,
) -> Result<i32, Box<dyn std::error::Error>> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while probes.lock().unwrap().is_empty() {
        if tokio::time::Instant::now() >= deadline {
            return Err("the deploy step never probed its candidate".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let deploying = deployments::Entity::find()
        .filter(deployments::Column::Id.gt(previous_id))
        .one(service.db.as_ref())
        .await?
        .ok_or("no deployment was created")?;
    service.cancel_deployment(project_id, deploying.id).await?;
    Ok(deploying.id)
}

/// Cancelling a rollback or promotion while its deploy step runs leaves it
/// cancelled and publishes no DeploymentFailed: the user stopped it, so
/// there is nothing to alert about.
#[tokio::test]
async fn cancelling_a_reuse_in_its_deploy_step_is_not_a_failure(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, _environment, source) = setup_test_data(&db).await?;
    let target_environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Promotion Target".to_string()),
        slug: Set("promotion-target".to_string()),
        host: Set("promotion-target.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("promotion-target.example.com".to_string()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let mut previous_id = source.id;
    for operation in ["rollback", "promotion"] {
        // Never ready, so the deploy step runs until it is cancelled.
        let (app_port, probes) = spawn_recording_app_server("500 Internal Server Error");
        let mut service = create_deployment_service_for_test(db.clone());
        service.deployer = Arc::new(mock_deployer_serving_on_port(app_port));
        configure_test_service_for_http_readiness(&service).await?;
        let mut events = service.queue_service.subscribe();

        let reuse = async {
            if operation == "rollback" {
                service
                    .rollback_to_deployment(project.id, source.id)
                    .await
                    .map(|_| ())
            } else {
                service
                    .promote_deployment(project.id, source.id, target_environment.id)
                    .await
                    .map(|_| ())
            }
        };
        let (outcome, cancelled) = tokio::join!(
            reuse,
            cancel_in_deploy_step(&service, project.id, previous_id, &probes)
        );
        let cancelled_id = cancelled?;
        assert!(outcome.is_err(), "a cancelled {operation} does not succeed");

        let persisted = deployments::Entity::find_by_id(cancelled_id)
            .one(db.as_ref())
            .await?
            .ok_or("cancelled deployment disappeared")?;
        assert_eq!(persisted.state, "cancelled", "{operation}");
        assert_eq!(
            persisted.cancelled_reason.as_deref(),
            Some("Cancelled by user"),
            "{operation}"
        );
        let failed = failures_published(&mut events).await;
        assert!(failed.is_empty(), "{operation}: {failed:?}");
        previous_id = cancelled_id;
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_reuse_closes_only_its_own_unfinished_jobs(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, environment, neighbour) = setup_test_data(&db).await?;
    let service = create_deployment_service_for_test(db.clone());

    let planned = [
        JobStatus::Success,
        JobStatus::Skipped,
        JobStatus::Running,
        JobStatus::Waiting,
        JobStatus::Pending,
    ];
    let add_jobs = |deployment_id: i32| {
        let db = db.clone();
        let planned = planned.clone();
        async move {
            for (order, status) in (0_i32..).zip(planned) {
                deployment_jobs::ActiveModel {
                    deployment_id: Set(deployment_id),
                    job_id: Set(format!("job-{order}")),
                    job_type: Set("TestJob".to_string()),
                    name: Set(format!("Job {order}")),
                    status: Set(status),
                    log_id: Set(format!("log-{deployment_id}-{order}")),
                    execution_order: Set(Some(order)),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await?;
            }
            Ok::<(), sea_orm::DbErr>(())
        }
    };
    let statuses = |deployment_id: i32| {
        let db = db.clone();
        async move {
            Ok::<Vec<JobStatus>, sea_orm::DbErr>(
                deployment_jobs::Entity::find()
                    .filter(deployment_jobs::Column::DeploymentId.eq(deployment_id))
                    .order_by_asc(deployment_jobs::Column::ExecutionOrder)
                    .all(db.as_ref())
                    .await?
                    .into_iter()
                    .map(|job| job.status)
                    .collect(),
            )
        }
    };

    add_jobs(neighbour.id).await?;
    for (state, state_after, jobs_after) in [
        (
            "running",
            "failed",
            [
                JobStatus::Success,
                JobStatus::Skipped,
                JobStatus::Failure,
                JobStatus::Cancelled,
                JobStatus::Cancelled,
            ],
        ),
        (
            "cancelled",
            "cancelled",
            [
                JobStatus::Success,
                JobStatus::Skipped,
                JobStatus::Cancelled,
                JobStatus::Cancelled,
                JobStatus::Cancelled,
            ],
        ),
        ("completed", "completed", planned.clone()),
    ] {
        let attempt = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("attempt-{state}")),
            state: Set(state.to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        add_jobs(attempt.id).await?;

        service
            .fail_reuse_deployment(attempt.id, "Rollback failed", "the worker went away")
            .await;

        let ended = deployments::Entity::find_by_id(attempt.id)
            .one(db.as_ref())
            .await?
            .ok_or("the attempt disappeared")?;
        assert_eq!(ended.state, state_after);
        assert_eq!(statuses(attempt.id).await?, jobs_after, "{state}");
    }
    assert_eq!(statuses(neighbour.id).await?, planned);
    Ok(())
}

#[tokio::test]
async fn reuse_failure_preserves_existing_cancellation() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;
    let mut active_deployment: deployments::ActiveModel = deployment.into();
    active_deployment.state = Set("cancelled".to_string());
    active_deployment.cancelled_reason = Set(Some("cancelled by user".to_string()));
    active_deployment.finished_at = Set(Some(Utc::now()));
    let deployment = active_deployment.update(db.as_ref()).await?;

    let service = create_deployment_service_for_test(db.clone());
    let error = service
        .fail_reuse_deployment(deployment.id, "Failed after cancellation", "worker stopped")
        .await;
    assert!(error
        .to_string()
        .contains("terminal state 'cancelled' was preserved"));

    // An image refused after the cancellation does not hide it.
    let error = service
        .end_failed_reuse(
            deployment.id,
            "Rollback artifact reuse failed",
            DeploymentError::ImageRefused {
                deployment_id: deployment.id,
                reason: "it is not signed".to_string(),
            },
        )
        .await
        .to_string();
    for part in [
        "it is not signed",
        "terminal state 'cancelled' was preserved: cancelled by user",
    ] {
        assert!(error.contains(part), "{error}");
    }

    let persisted = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("cancelled deployment disappeared")?;
    assert_eq!(persisted.state, "cancelled");
    assert_eq!(
        persisted.cancelled_reason.as_deref(),
        Some("cancelled by user")
    );
    Ok(())
}

/// When the target deployment carries a git commit on a git-sourced
/// project AND the stored image is gone (pruned), rollback should rebuild
/// from source (enqueue a GitPushEvent) rather than fail. We assert it does
/// NOT take the image-reuse path: that path synchronously inserts a
/// brand-new deployment row (different id) and flips the environment
/// pointer. The rebuild path enqueues an async job, so within the test the
/// only deployments present are the originals — no extra image-reuse row.
#[tokio::test]
async fn test_rollback_rebuilds_pruned_local_git_image_from_recorded_source(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // setup_test_data creates a Git-source project (SourceType default).
    let (_project, _environment, target_deployment) = setup_test_data(&db).await?;

    // A normal Git build stores a local-only image name. Once that image is
    // pruned, no worker can pull it from a registry, so the recorded commit
    // is the durable recovery source.
    let mut active: deployments::ActiveModel = target_deployment.clone().into();
    active.commit_sha = Set(Some("abc1234deadbeef".to_string()));
    active.branch_ref = Set(Some("main".to_string()));
    active.image_name = Set(Some(format!("temps-test-project:{}", target_deployment.id)));
    let target_deployment = active.update(db.as_ref()).await?;

    let count_before = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(target_deployment.project_id))
        .count(db.as_ref())
        .await?;

    // A local-only generated image reference must rebuild from source.
    let deployment_service = create_deployment_service_for_rebuild(db.clone());

    let result = deployment_service
        .rollback_to_deployment(target_deployment.project_id, target_deployment.id)
        .await?;

    // The image-reuse path would have inserted a new deployment row and
    // returned its (different) id. The rebuild path enqueues a job instead,
    // so no synchronous row is added and we get the target back as a
    // stand-in (the queued pipeline row isn't visible in-test).
    let count_after = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(target_deployment.project_id))
        .count(db.as_ref())
        .await?;
    assert_eq!(
        count_before, count_after,
        "rebuild-from-source must not synchronously create an image-reuse deployment"
    );
    assert_eq!(
        result.id, target_deployment.id,
        "rebuild path returns the target as a stand-in while the job is queued"
    );

    Ok(())
}

/// ADR-140 D13. A rollback pauses the image source of a protected
/// environment, says so in the audit log once, and retires what the source had
/// asked for. One that is refused because it needs a second person (ADR-136)
/// rolled nothing back, and the source goes on as it was. So does one that has
/// only been asked for: a rollback that builds its target again is still in
/// the queue then, and stops the source when it is admitted to run
/// (`job_processor::admission`). The neighbour keeps following.
#[tokio::test]
async fn a_rollback_pauses_the_environments_image_source() -> Result<(), Box<dyn std::error::Error>>
{
    use temps_entities::environment_image_sources as sources;

    if !database_integration_tests_available().await {
        eprintln!("Skipping rollback image source test: no database and no Docker");
        return Ok(());
    }

    #[derive(Default)]
    struct Operations(std::sync::Mutex<Vec<(String, Option<i32>, String)>>);
    #[async_trait::async_trait]
    impl temps_core::AuditLogger for Operations {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.0.lock().unwrap().push((
                operation.operation_type(),
                operation.user_id(),
                operation.serialize()?,
            ));
            Ok(())
        }
    }

    for rebuild in [false, true] {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let (project, environment, target) = setup_test_data(&db).await?;
        let mut protected: environments::ActiveModel = environment.clone().into();
        protected.name = Set("staging".to_string());
        protected.slug = Set("staging".to_string());
        protected.protected = Set(true);
        protected.update(db.as_ref()).await?;
        let neighbour = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Neighbour".to_string()),
            slug: Set("neighbour".to_string()),
            host: Set("neighbour.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("neighbour.example.com".to_string()),
            protected: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        let mut followed = Vec::new();
        for environment_id in [environment.id, neighbour.id] {
            followed.push(
                sources::ActiveModel {
                    project_id: Set(project.id),
                    environment_id: Set(environment_id),
                    registry_host: Set("ghcr.io".to_string()),
                    repository: Set("org/app".to_string()),
                    policy: Set("tag".to_string()),
                    tag: Set(Some("latest".to_string())),
                    last_attempt_seq: Set(Some(4)),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await?,
            );
        }
        let service = if rebuild {
            let mut built: deployments::ActiveModel = target.clone().into();
            built.commit_sha = Set(Some("abc1234deadbeef".to_string()));
            built.branch_ref = Set(Some("main".to_string()));
            built.image_name = Set(Some(format!("temps-test-project:{}", target.id)));
            built.update(db.as_ref()).await?;
            create_deployment_service_for_rebuild(db.clone())
        } else {
            let service = create_deployment_service_for_test(db.clone());
            configure_test_service_for_http_readiness(&service).await?;
            service
        };
        let audit = Arc::new(Operations::default());
        service.set_audit_logger(audit.clone());
        let followed_now = || async {
            sources::Entity::find_by_id(followed[0].id)
                .one(db.as_ref())
                .await
        };

        if !rebuild {
            db.execute_unprepared("UPDATE approval_settings SET enabled = true")
                .await?;
            let refused = service.rollback_to_deployment(project.id, target.id).await;
            assert!(
                matches!(
                    refused,
                    Err(DeploymentError::EnvironmentNeedsSecondPerson { .. })
                ),
                "{refused:?}"
            );
            assert_eq!(followed_now().await?.as_ref(), Some(&followed[0]));
            db.execute_unprepared("UPDATE approval_settings SET enabled = false")
                .await?;
        }

        service
            .rollback_to_deployment(project.id, target.id)
            .await?;

        if rebuild {
            assert_eq!(followed_now().await?.as_ref(), Some(&followed[0]));
            assert!(audit.0.lock().unwrap().is_empty());
            continue;
        }
        let paused = followed_now().await?.ok_or("image source")?;
        assert!(paused.paused);
        assert_eq!(
            paused.pause_reason.as_deref(),
            Some(sources::PAUSED_AFTER_ROLLBACK)
        );
        assert_eq!(paused.last_attempt_seq, None);
        let untouched = sources::Entity::find_by_id(followed[1].id)
            .one(db.as_ref())
            .await?;
        assert_eq!(untouched.as_ref(), Some(&followed[1]));
        let entries: Vec<_> = audit
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(operation, ..)| operation == "IMAGE_SOURCE_PAUSED_FOR_ROLLBACK")
            .cloned()
            .collect();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].1, None, "nobody asked for the pause");
        assert!(
            entries[0]
                .2
                .contains(&format!(r#""target_deployment_id":{}"#, target.id)),
            "{entries:?}"
        );
    }
    Ok(())
}

/// When the target deployment carries a git commit on a git-sourced project
/// AND the stored image reference remains available, rollback should REUSE
/// that image rather
/// than pay for a full rebuild from source. Reuse is near-instant and
/// byte-identical to the deployment we're rolling back to. We assert it
/// takes the image-reuse path: that path synchronously inserts a brand-new
/// rollback deployment row (a different id from the target) and returns it.
#[tokio::test]
async fn test_rollback_reuses_stored_image_for_git_projects(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // setup_test_data creates a Git-source project (SourceType default)
    // with a non-static preset (NextJs) and image_name "nginx:latest".
    let (_project, _environment, target_deployment) = setup_test_data(&db).await?;

    // A git commit does not force a rebuild while the deployment still
    // carries a reusable image reference.
    let mut active: deployments::ActiveModel = target_deployment.clone().into();
    active.commit_sha = Set(Some("abc1234deadbeef".to_string()));
    active.branch_ref = Set(Some("main".to_string()));
    let target_deployment = active.update(db.as_ref()).await?;

    let count_before = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(target_deployment.project_id))
        .count(db.as_ref())
        .await?;

    // The stored image reference is sufficient; execution verifies it on
    // the selected node without consulting the control-plane cache.
    let deployment_service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&deployment_service).await?;

    let result = deployment_service
        .rollback_to_deployment(target_deployment.project_id, target_deployment.id)
        .await?;

    // The image-reuse path synchronously inserts a fresh rollback row, so
    // the count grows and the returned id differs from the target's. (The
    // rebuild path would have left the count unchanged and returned the
    // target as a stand-in.)
    let count_after = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(target_deployment.project_id))
        .count(db.as_ref())
        .await?;
    assert_eq!(
        count_before + 1,
        count_after,
        "image reuse must synchronously create a new rollback deployment"
    );
    assert_ne!(
        result.id, target_deployment.id,
        "image reuse returns the freshly-created rollback deployment, not the target"
    );

    Ok(())
}

/// A rollback of an image deployment records the image it runs, so the
/// rollback itself can be redeployed or moved to another node.
#[tokio::test]
async fn a_rollback_of_an_image_deployment_keeps_its_image_lineage(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, target_deployment) = setup_test_data(&db).await?;

    let mut active_project: projects::ActiveModel = project.into();
    active_project.source_type = Set(temps_entities::source_type::SourceType::DockerImage);
    let project = active_project.update(db.as_ref()).await?;

    let image_ref = "registry.example/app:v1".to_string();
    let mut active_target: deployments::ActiveModel = target_deployment.into();
    active_target.image_name = Set(Some(image_ref.clone()));
    active_target.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
        external_image_ref: Some(image_ref.clone()),
        deployment_source_type: Some(temps_entities::source_type::SourceType::DockerImage),
        pulled_image_id: Some("sha256:0123456789abcdef".to_string()),
        health_check_path: Some("/healthz".to_string()),
        build_duration_ms: Some(1_200),
        ..Default::default()
    }));
    let target_deployment = active_target.update(db.as_ref()).await?;

    let service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&service).await?;

    let rollback = service
        .rollback_to_deployment(project.id, target_deployment.id)
        .await?;
    assert_ne!(rollback.id, target_deployment.id);

    let metadata = deployments::Entity::find_by_id(rollback.id)
        .one(db.as_ref())
        .await?
        .and_then(|deployment| deployment.metadata)
        .ok_or("rollback metadata was not persisted")?;
    assert!(metadata.is_rollback);
    assert_eq!(metadata.rolled_back_from_id, Some(target_deployment.id));
    assert_eq!(
        metadata.external_image_ref.as_deref(),
        Some(image_ref.as_str())
    );
    assert_eq!(
        metadata.deployment_source_type,
        Some(temps_entities::source_type::SourceType::DockerImage)
    );
    assert_eq!(
        metadata.pulled_image_id.as_deref(),
        Some("sha256:0123456789abcdef")
    );
    assert_eq!(metadata.health_check_path.as_deref(), Some("/healthz"));
    // The target's own build timing is not the rollback's.
    assert_eq!(metadata.build_duration_ms, None);

    // What a node drain or a failover asks before moving the rollback.
    let mut plans = service
        .plan_redeploys(&[(project.id, environment.id, rollback.id)])
        .await?;
    match plans.pop().ok_or("no redeploy plan")?? {
        RedeploySource::Image {
            image_ref: planned, ..
        } => assert_eq!(planned, image_ref),
        other => panic!("expected the rollback to redeploy from its image, got {other:?}"),
    }
    Ok(())
}

/// Rollback and promotion reuse an existing image, so they hand the deploy
/// job its tag directly — which must not make every such image look
/// registry-sourced. The source is classified from the deployment that
/// produced the image, since the rollback/promotion rows in between record
/// no image metadata of their own.
#[tokio::test]
async fn test_reuse_image_provenance_classifies_from_origin_deployment(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::jobs::DeployImageSource;

    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(e) => {
            println!("Docker/Postgres not available, skipping: {e}");
            return Ok(());
        }
    };
    let db = test_db.connection_arc();
    // A Git-source project whose deployment was built on the control plane.
    let (project, environment, origin) = setup_test_data(&db).await?;
    let service = create_deployment_service_for_test(db.clone());

    let local_build = origin.image_name.clone().unwrap_or_default();
    assert_eq!(
        service
            .reuse_image_provenance(&project, &origin, origin.id, &local_build)
            .await?
            .source,
        DeployImageSource::ControlPlaneLocal,
        "a control-plane git build must be streamed, never pulled"
    );

    // A rollback row, as `rollback_to_deployment_as` writes it: no image
    // metadata, pointing back at its origin.
    let rollback_row = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set(format!("{}-rollback", project.slug)),
        state: Set("completed".to_string()),
        metadata: Set(Some(temps_entities::deployments::DeploymentMetadata {
            is_rollback: true,
            rolled_back_from_id: Some(origin.id),
            ..Default::default()
        })),
        context_vars: Set(Some(serde_json::json!({
            "trigger": "rollback",
            "source_deployment_id": origin.id,
            "source_deployment_slug": origin.slug.clone(),
            "source_environment_id": origin.environment_id,
        }))),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    // External registry image at the origin → registry, even though the
    // rollback row alone (git project, no metadata) would read as local.
    let registry_image = "ghcr.io/example-org/app:v1";
    let mut active: deployments::ActiveModel = origin.clone().into();
    active.image_name = Set(Some(registry_image.to_string()));
    active.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
        external_image_ref: Some(registry_image.to_string()),
        deployment_source_type: Some(temps_entities::source_type::SourceType::DockerImage),
        ..Default::default()
    }));
    let origin = active.update(db.as_ref()).await?;
    assert_eq!(
        service
            .reuse_image_provenance(&project, &rollback_row, origin.id, registry_image)
            .await?
            .source,
        DeployImageSource::Registry
    );
    assert_eq!(
        service
            .reuse_image_provenance(&project, &rollback_row, rollback_row.id, registry_image)
            .await?
            .source,
        DeployImageSource::ControlPlaneLocal,
        "without its origin the rollback row carries no evidence of a registry"
    );
    assert_eq!(
        service
            .reuse_image_provenance(&project, &rollback_row, origin.id, registry_image)
            .await?
            .expected_identity,
        None,
        "no registered external image: nothing to verify a local copy against"
    );

    // A registered external image with a recorded digest binds the reuse
    // to that exact image, so a re-pointed tag on the control plane is
    // never exported in its place.
    let external_image = temps_entities::external_images::ActiveModel {
        project_id: Set(project.id),
        image_ref: Set(registry_image.to_string()),
        digest: Set(Some("sha256:0d1e2f".to_string())),
        tag: Set(Some("v1".to_string())),
        pushed_at: Set(Utc::now()),
        created_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let mut active: deployments::ActiveModel = origin.clone().into();
    active.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
        external_image_ref: Some(registry_image.to_string()),
        external_image_id: Some(external_image.id),
        deployment_source_type: Some(temps_entities::source_type::SourceType::DockerImage),
        ..Default::default()
    }));
    let origin = active.update(db.as_ref()).await?;
    let provenance = service
        .reuse_image_provenance(&project, &rollback_row, origin.id, registry_image)
        .await?;
    assert_eq!(provenance.source, DeployImageSource::Registry);
    assert_eq!(
        provenance.expected_identity,
        Some(crate::jobs::ExpectedImageIdentity::RepoDigest(
            "sha256:0d1e2f".to_string()
        ))
    );

    // The tag moved between the registration and the deployment: what the
    // deployment resolved and ran is what its rollback or promotion starts.
    let mut resolved_row = rollback_row.clone();
    resolved_row.resolved_image = Some("ghcr.io/example-org/app@sha256:3a4b5c".to_string());
    let expected = service
        .reuse_image_provenance(&project, &resolved_row, origin.id, registry_image)
        .await?
        .expected_identity
        .ok_or("no expected identity")?;
    let held = |digest: &str| temps_deployer::LocalImageIdentity {
        id: "sha256:local".to_string(),
        repo_digests: vec![format!("ghcr.io/example-org/app@{digest}")],
    };
    assert!(expected.matches(&held("sha256:3a4b5c")), "{expected}");
    assert!(!expected.matches(&held("sha256:0d1e2f")), "{expected}");

    // Uploaded image at the origin → control-plane-local, even though the
    // upload handler also records it as a docker_image deployment with an
    // external_image_ref.
    let uploaded_image = format!(
        "temps.internal/project-{}/environment-{}/upload-0f3c9a:immutable",
        project.id, environment.id
    );
    let mut active: deployments::ActiveModel = origin.clone().into();
    active.image_name = Set(Some(uploaded_image.clone()));
    active.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
        external_image_ref: Some(uploaded_image.clone()),
        deployment_source_type: Some(temps_entities::source_type::SourceType::DockerImage),
        image_uploaded_locally: true,
        uploaded_image_id: Some("sha256:0f3c9a".to_string()),
        ..Default::default()
    }));
    let origin = active.update(db.as_ref()).await?;
    assert_eq!(
        service
            .reuse_image_provenance(&project, &rollback_row, origin.id, &uploaded_image)
            .await?
            .source,
        DeployImageSource::ControlPlaneLocal,
        "an uploaded image must be streamed from the control plane, never pulled"
    );

    Ok(())
}

#[tokio::test]
async fn test_rollback_to_deployment_invalid_state() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data
    let (_project, environment, mut target_deployment) = setup_test_data(&db).await?;

    // Update the deployment state to "failed" to make it invalid for rollback
    let mut active_deployment: deployments::ActiveModel = target_deployment.into();
    active_deployment.state = Set("failed".to_string());
    target_deployment = active_deployment.update(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test rollback to invalid deployment state
    let result = deployment_service
        .rollback_to_deployment(target_deployment.project_id, target_deployment.id)
        .await;

    // Verify error is thrown
    assert!(result.is_err());
    match result.unwrap_err() {
        DeploymentError::InvalidDeploymentState(msg) => {
            assert!(msg.contains("failed"));
            assert!(msg.contains("deployed"));
        }
        e => panic!("Expected InvalidDeploymentState error, got: {:?}", e),
    }

    // A second, distinct invalid state must still be rejected too --
    // this isn't just re-asserting "failed" from above. Reuse the same
    // project/environment (rather than calling `setup_test_data` again,
    // which would collide on its hard-coded project slug) with a fresh
    // deployment row.
    let other_target = deployments::ActiveModel {
        project_id: Set(target_deployment.project_id),
        environment_id: Set(environment.id),
        slug: Set("test-deployment-creating".to_string()),
        state: Set("creating".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let other_target = other_target.insert(db.as_ref()).await?;

    let result = deployment_service
        .rollback_to_deployment(other_target.project_id, other_target.id)
        .await;
    assert!(result.is_err());
    match result.unwrap_err() {
        DeploymentError::InvalidDeploymentState(msg) => {
            assert!(msg.contains("creating"));
        }
        e => panic!("Expected InvalidDeploymentState error, got: {:?}", e),
    }

    Ok(())
}

// Regression coverage for `valid_rollback_states` gaining "stopped":
// the only pre-existing invalid-state test above only ever asserted on
// "failed" being rejected, so a regression that dropped "stopped" from
// the allow-list (reintroducing "Cannot rollback to deployment in
// 'stopped' state" for the primary real-world rollback target -- a
// superseded, previously-successful deployment) would pass every
// existing test in this file.
#[tokio::test]
async fn test_rollback_to_deployment_accepts_stopped_state(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data
    let (_project, mut environment, target_deployment) = setup_test_data(&db).await?;
    setup_test_environment_variables(&db, target_deployment.project_id, environment.id).await?;

    // Create container for target deployment (required for rollback)
    let now = Utc::now();
    let target_container = deployment_containers::ActiveModel {
        deployment_id: Set(target_deployment.id),
        container_id: Set("container-rollback-stopped-target".to_string()),
        container_name: Set("app-rollback-stopped-target".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("nginx:target".to_string())),
        status: Set(Some("stopped".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    target_container.insert(db.as_ref()).await?;

    // This is the state `cancel_previous_deployments`/`teardown_deployment`
    // actually leave a superseded-but-successful deployment in -- the
    // primary real-world rollback target.
    let mut active_target: deployments::ActiveModel = target_deployment.into();
    active_target.state = Set("stopped".to_string());
    let target_deployment = active_target.update(db.as_ref()).await?;

    // Create current deployment that will be stopped by the rollback
    let current_deployment = deployments::ActiveModel {
        project_id: Set(target_deployment.project_id),
        environment_id: Set(environment.id),
        slug: Set("current-deployment-for-stopped-rollback".to_string()),
        state: Set("deployed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        image_name: Set(Some("nginx:current".to_string())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let current_deployment = current_deployment.insert(db.as_ref()).await?;

    let current_container = deployment_containers::ActiveModel {
        deployment_id: Set(current_deployment.id),
        container_id: Set("container-rollback-stopped-current".to_string()),
        container_name: Set("app-rollback-stopped-current".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("nginx:current".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    current_container.insert(db.as_ref()).await?;

    let mut active_environment: environments::ActiveModel = environment.into();
    active_environment.current_deployment_id = Set(Some(current_deployment.id));
    environment = active_environment.update(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());
    // Phase 2.75 probes the public URL over HTTP via the test proxy.
    // Without this the URL scheme defaults to "https", which causes the
    // TLS handshake to fail against the plain-HTTP test proxy and the
    // readiness gate times out rather than succeeding.
    configure_test_service_for_http_readiness(&deployment_service).await?;

    // Rollback to a "stopped" target must succeed, not bounce off the
    // InvalidDeploymentState guard.
    let result = deployment_service
        .rollback_to_deployment(target_deployment.project_id, target_deployment.id)
        .await?;

    assert_ne!(result.id, target_deployment.id);
    assert!(result.is_current);

    let updated_environment = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_environment.current_deployment_id, Some(result.id));

    Ok(())
}

/// Minimal service for the source-rebuild path, which has no container job.
fn create_deployment_service_for_rebuild(
    db: Arc<temps_database::DbConnection>,
) -> DeploymentService {
    let log_service = Arc::new(temps_deployment_logs::LogService::new(std::env::temp_dir()));
    let test_db_url = "postgresql://test_user:test_password@localhost:5432/test_db";
    let server_config = Arc::new(
        temps_config::ServerConfig::new(
            "127.0.0.1:8080".to_string(),
            test_db_url.to_string(),
            None,
            None,
        )
        .expect("Failed to create test server config"),
    );
    let config_service = Arc::new(temps_config::ConfigService::new(server_config, db.clone()));

    let mut queue_service = MockQueueService::new();
    queue_service.expect_send().returning(|_| Ok(()));
    queue_service
        .expect_subscribe()
        .returning(|| Box::new(MockJobReceiver::new()));
    let queue_service: Arc<dyn temps_core::JobQueue> = Arc::new(queue_service);

    let docker = Arc::new(bollard::Docker::connect_with_local_defaults().unwrap());
    let docker_handle = Arc::new(temps_core::DockerHandle::available(docker));
    let docker_log_service = Arc::new(temps_deployment_logs::DockerLogService::new(
        docker_handle.clone(),
    ));

    let mut deployer = MockContainerDeployer::new();
    deployer.expect_deploy_container().returning(|_| {
        Ok(temps_deployer::DeployResult {
            container_id: "test-container".to_string(),
            container_name: "test-container".to_string(),
            container_port: 3000,
            host_port: 3000,
            status: temps_deployer::ContainerStatus::Running,
            docker_socket_mounted: false,
        })
    });
    deployer.expect_stop_container().returning(|_| Ok(()));
    deployer
        .expect_stop_container_with_grace()
        .returning(|_, _| Ok(()));
    deployer.expect_remove_container().returning(|_| Ok(()));
    deployer
        .expect_get_container_info()
        .returning(|container_id| {
            Ok(temps_deployer::ContainerInfo {
                container_id: container_id.to_string(),
                container_name: "test-container".to_string(),
                image_name: "nginx:latest".to_string(),
                created_at: chrono::Utc::now(),
                status: temps_deployer::ContainerStatus::Running,
                ..Default::default()
            })
        });
    deployer
        .expect_list_containers()
        .returning(|| Ok(Vec::new()));
    deployer
        .expect_stream_container_logs()
        .returning(|_| Ok(Box::new(futures::stream::empty())));
    deployer.expect_image_exists().times(0);
    let deployer: Arc<dyn temps_deployer::ContainerDeployer> = Arc::new(deployer);

    DeploymentService {
        db,
        log_service,
        config_service,
        queue_service,
        docker_log_service,
        docker_handle,
        deployer,
        image_builder: Arc::new(NoopImageBuilder),
        encryption_service: create_test_encryption_service(),
        host_policy: temps_host_policy::LocalHostPolicy::unrestricted(),
        registry_logins: temps_registry_logins::NoRegistryLogins::source(),
        telemetry: std::sync::OnceLock::new(),
        environment_addresses: std::sync::OnceLock::new(),
        env_resolver: std::sync::OnceLock::new(),
        compose_executor: std::sync::OnceLock::new(),
        audit_logger: std::sync::OnceLock::new(),
        node_scheduler: std::sync::OnceLock::new(),
        egress_recorder: std::sync::OnceLock::new(),
        public_ports: std::sync::OnceLock::new(),
        image_admission: std::sync::OnceLock::new(),
        workflow_planner: std::sync::OnceLock::new(),
        workload_plane: std::sync::OnceLock::new(),
        workload_sources: temps_core::WorkloadSources::default(),
        exit: temps_core::HandoffGates::standalone(),
    }
}

#[tokio::test]
async fn test_rollback_does_not_probe_control_plane_image_cache(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data (creates a non-static project with a deployed deployment)
    let (_project, _environment, target_deployment) = setup_test_data(&db).await?;
    let mut active: deployments::ActiveModel = target_deployment.clone().into();
    active.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
        external_image_ref: target_deployment.image_name.clone(),
        ..Default::default()
    }));
    let target_deployment = active.update(db.as_ref()).await?;

    // Artifact reuse proceeds without asking the control plane about the
    // image: the selected worker owns verification/pull of this registry
    // image, and the control plane may have no Docker daemon at all.
    let deployment_service =
        create_deployment_service_for_test_with(db.clone(), ControlPlaneImages::NeverChecked);
    configure_test_service_for_http_readiness(&deployment_service).await?;

    let result = deployment_service
        .rollback_to_deployment(target_deployment.project_id, target_deployment.id)
        .await?;

    assert_ne!(result.id, target_deployment.id);
    let persisted = deployments::Entity::find_by_id(result.id)
        .one(db.as_ref())
        .await?
        .ok_or("rollback deployment was not persisted")?;
    assert_eq!(persisted.image_name, target_deployment.image_name);
    assert_eq!(persisted.state, "completed");

    Ok(())
}

/// A Git build's image lives only in this control plane's image store, under
/// the deployment's own tag. Once image retention or a prune removed it, a
/// rollback rebuilds the recorded commit instead of starting a container
/// from an image that is gone, and records no failed deployment for it.
#[tokio::test]
async fn a_rollback_whose_built_image_was_removed_rebuilds_the_recorded_commit(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, target_deployment) = setup_test_data(&db).await?;

    let mut active: deployments::ActiveModel = target_deployment.clone().into();
    active.commit_sha = Set(Some("0123456789abcdef0123456789abcdef01234567".to_string()));
    active.branch_ref = Set(Some("main".to_string()));
    active.image_name = Set(Some(format!("{}:latest", target_deployment.slug)));
    let target_deployment = active.update(db.as_ref()).await?;

    let deployments_before = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(project.id))
        .count(db.as_ref())
        .await?;

    let service = create_deployment_service_for_test_with(db.clone(), ControlPlaneImages::Gone);
    configure_test_service_for_http_readiness(&service).await?;
    let mut receiver = service.queue_service.subscribe();

    service
        .rollback_to_deployment(project.id, target_deployment.id)
        .await?;

    let deployments_after = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(project.id))
        .count(db.as_ref())
        .await?;
    assert_eq!(
        deployments_before, deployments_after,
        "no deployment may be created for the image that is gone"
    );

    // A rollback that reused the image queues no rebuild: bound the wait so
    // that regression fails here instead of hanging the test run.
    let job = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match receiver.recv().await {
                Ok(temps_core::Job::GitPushEvent(job)) => break job,
                Ok(_) => continue,
                Err(e) => panic!("queue closed before GitPushEvent arrived: {e}"),
            }
        }
    })
    .await
    .map_err(|_| "the rollback queued no rebuild of the recorded commit")?;
    assert_eq!(job.project_id, project.id);
    assert_eq!(job.target_environment_id, Some(environment.id));
    assert_eq!(job.commit, "0123456789abcdef0123456789abcdef01234567");
    assert_eq!(job.rollback_from_deployment_id, Some(target_deployment.id));
    Ok(())
}

/// An image uploaded to this server has no source to rebuild it from. Once
/// it was removed, a rollback to it is refused as a conflict that names the
/// image, before any deployment is created.
#[tokio::test]
async fn a_rollback_whose_uploaded_image_was_removed_is_refused_without_a_deployment(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, _environment, target_deployment) = setup_test_data(&db).await?;

    let mut active_project: projects::ActiveModel = project.into();
    active_project.source_type = Set(temps_entities::source_type::SourceType::DockerImage);
    let project = active_project.update(db.as_ref()).await?;

    let mut active: deployments::ActiveModel = target_deployment.into();
    active.image_name = Set(Some("uploaded-app:v1".to_string()));
    active.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
        image_uploaded_locally: true,
        deployment_source_type: Some(temps_entities::source_type::SourceType::DockerImage),
        ..Default::default()
    }));
    let target_deployment = active.update(db.as_ref()).await?;

    let deployments_before = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(project.id))
        .count(db.as_ref())
        .await?;

    let service = create_deployment_service_for_test_with(db.clone(), ControlPlaneImages::Gone);
    configure_test_service_for_http_readiness(&service).await?;

    let error = match service
        .rollback_to_deployment(project.id, target_deployment.id)
        .await
    {
        Err(error) => error,
        Ok(deployment) => panic!("a rollback to a removed image succeeded: {}", deployment.id),
    };
    match &error {
        DeploymentError::RollbackImageMissing {
            project_id,
            deployment_id,
            image,
        } => {
            assert_eq!(*project_id, project.id);
            assert_eq!(*deployment_id, target_deployment.id);
            assert_eq!(image, "uploaded-app:v1");
        }
        other => panic!("expected RollbackImageMissing, got {other:?}"),
    }
    assert!(error.to_string().contains("'uploaded-app:v1'"), "{error}");
    let problem = temps_core::problemdetails::Problem::from(error);
    assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);

    let deployments_after = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(project.id))
        .count(db.as_ref())
        .await?;
    assert_eq!(
        deployments_before, deployments_after,
        "a refused rollback must not leave a failed deployment behind"
    );
    Ok(())
}

#[tokio::test]
async fn failed_rollback_keeps_current_deployment_active() -> Result<(), Box<dyn std::error::Error>>
{
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, target_deployment) = setup_test_data(&db).await?;

    let current_deployment = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("current-deployment-before-failed-rollback".to_string()),
        state: Set("completed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        image_name: Set(Some("nginx:current".to_string())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let mut active_environment: environments::ActiveModel = environment.clone().into();
    active_environment.current_deployment_id = Set(Some(current_deployment.id));
    active_environment.update(db.as_ref()).await?;

    let mut failing_deployer = MockContainerDeployer::new();
    failing_deployer
        .expect_deploy_container()
        .times(1)
        .returning(|_| {
            Err(temps_deployer::DeployerError::DeploymentFailed(
                "candidate failed to start".to_string(),
            ))
        });
    // The target's image was built on this control plane and is still here.
    expect_control_plane_images(&mut failing_deployer, ControlPlaneImages::Held);

    let mut service = create_deployment_service_for_test(db.clone());
    service.deployer = Arc::new(failing_deployer);
    let result = service
        .rollback_to_deployment(project.id, target_deployment.id)
        .await;
    assert!(result.is_err());

    let persisted_environment = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .ok_or("environment disappeared")?;
    assert_eq!(
        persisted_environment.current_deployment_id,
        Some(current_deployment.id),
        "a failed candidate must not replace the active deployment"
    );
    let persisted_current = deployments::Entity::find_by_id(current_deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("current deployment disappeared")?;
    assert_eq!(
        persisted_current.state, "completed",
        "a failed candidate must not stop the active deployment"
    );

    Ok(())
}

/// The version rolled back to ran three replicas; the environment has claimed
/// a public port since, and only one container can publish that.
#[tokio::test]
async fn a_rollback_of_an_environment_with_a_public_port_runs_one_replica(
) -> Result<(), Box<dyn std::error::Error>> {
    use temps_entities::workload_public_ports::{self, PublicPortState, PublicPortTransport};
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, target) = setup_test_data(&db).await?;
    let mut target: deployments::ActiveModel = target.into();
    target.deployment_config = Set(Some(
        temps_entities::deployment_config::DeploymentConfigSnapshot {
            replicas: 3,
            ..Default::default()
        },
    ));
    let target = target.update(db.as_ref()).await?;
    let now = Utc::now();
    workload_public_ports::ActiveModel {
        workload_kind: Set("deployment".to_string()),
        workload_id: Set(i64::from(environment.id)),
        project_id: Set(project.id),
        environment_id: Set(Some(environment.id)),
        node_id: Set(None),
        transport: Set(PublicPortTransport::Udp),
        public_port: Set(7777),
        container_port: Set(7777),
        service_name: Set(None),
        name: Set("game".to_string()),
        state: Set(PublicPortState::Pending),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let mut deployer = MockContainerDeployer::new();
    let started = Arc::new(std::sync::Mutex::new(Vec::new()));
    let names = started.clone();
    deployer
        .expect_deploy_container()
        .returning(move |request| {
            names.lock().unwrap().push(request.container_name);
            Err(temps_deployer::DeployerError::DeploymentFailed(
                "far enough for this test".to_string(),
            ))
        });
    expect_control_plane_images(&mut deployer, ControlPlaneImages::Held);
    let mut service = create_deployment_service_for_test(db.clone());
    service.deployer = Arc::new(deployer);
    let result = service.rollback_to_deployment(project.id, target.id).await;
    assert!(result.is_err());
    let rollback = deployments::Entity::find()
        .filter(deployments::Column::EnvironmentId.eq(environment.id))
        .order_by_desc(deployments::Column::Id)
        .one(db.as_ref())
        .await?
        .ok_or("no rollback deployment")?;
    assert_ne!(rollback.id, target.id);
    assert_eq!(
        *started.lock().unwrap(),
        [rollback.slug.as_str()],
        "the only replica, so its name has no number"
    );
    assert_eq!(
        rollback.deployment_config.map(|config| config.replicas),
        Some(1),
        "and the deployment records what it runs"
    );

    // Without the port, the version comes back as it was.
    workload_public_ports::Entity::delete_many()
        .exec(db.as_ref())
        .await?;
    let config = service.rollback_config(&target).await?;
    assert_eq!(config.map(|config| config.replicas), Some(3));
    Ok(())
}

/// A plugin's deployment check that gives the same answer about every image.
struct AnswersEveryImage(Result<ImageAdmissionDecision, &'static str>);

#[async_trait::async_trait]
impl ImageAdmission for AnswersEveryImage {
    async fn admit(
        &self,
        _: &ImageAdmissionRequest,
    ) -> Result<ImageAdmissionDecision, Box<dyn std::error::Error + Send + Sync>> {
        self.0.clone().map_err(Into::into)
    }
}

/// A refused image is the caller's to change, so it is a 422 that says why. A
/// check that broke says nothing about the image and stays a 500. Either way
/// nothing starts and the environment keeps what it runs.
#[tokio::test]
async fn a_rollback_or_promotion_whose_image_is_refused_answers_422(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, environment, target) = setup_test_data(&db).await?;

    for (answer, status, reason) in [
        (
            Ok(ImageAdmissionDecision::Refuse {
                reason: "it is not signed".to_string(),
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "it is not signed",
        ),
        (
            Err("the check broke"),
            StatusCode::INTERNAL_SERVER_ERROR,
            "the check broke",
        ),
    ] {
        for rollback in [true, false] {
            // Creating a container panics: the mock expects none.
            let mut deployer = MockContainerDeployer::new();
            expect_control_plane_images(&mut deployer, ControlPlaneImages::Held);
            let mut service = create_deployment_service_for_test(db.clone());
            service.deployer = Arc::new(deployer);
            service.set_image_admission(Arc::new(AnswersEveryImage(answer.clone())));

            let error = if rollback {
                service.rollback_to_deployment(project.id, target.id).await
            } else {
                service
                    .promote_deployment(project.id, target.id, environment.id)
                    .await
            }
            .expect_err("the image is not run");

            let attempt = deployments::Entity::find()
                .filter(deployments::Column::EnvironmentId.eq(environment.id))
                .order_by_desc(deployments::Column::Id)
                .one(db.as_ref())
                .await?
                .ok_or("the attempt is recorded")?;
            assert_ne!(attempt.id, target.id);
            assert_eq!(attempt.state, "failed");
            assert!(
                attempt
                    .cancelled_reason
                    .is_some_and(|stored| stored.contains(reason)),
                "rollback: {rollback}"
            );

            let problem = temps_core::problemdetails::Problem::from(error);
            assert_eq!(problem.status_code, status, "rollback: {rollback}");
            let body = serde_json::to_string(&problem.body)?;
            assert!(body.contains(reason), "{body}");
            assert!(body.contains(&attempt.id.to_string()), "{body}");

            let environment = environments::Entity::find_by_id(environment.id)
                .one(db.as_ref())
                .await?
                .ok_or("environment disappeared")?;
            assert_ne!(environment.current_deployment_id, Some(attempt.id));
        }
    }
    Ok(())
}

#[tokio::test]
async fn tearing_down_a_missing_environment_is_not_found() -> Result<(), Box<dyn std::error::Error>>
{
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Docker unavailable; skipping missing-environment teardown test");
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, environment, _deployment) = setup_test_data(&db).await?;
    let deployment_service = create_deployment_service_for_test(db.clone());

    for (project_id, environment_id) in [
        // No such environment, and one that belongs to another project.
        (project.id, environment.id + 1000),
        (project.id + 1000, environment.id),
    ] {
        let error = deployment_service
            .teardown_environment(project_id, environment_id)
            .await
            .expect_err("nothing to tear down");
        assert!(
            matches!(error, DeploymentError::NotFound(ref message)
                if message.contains(&environment_id.to_string())),
            "{error:?}"
        );
    }
    Ok(())
}

/// A rollback runs the old image against the environment's *current*
/// variables, so the image having passed once proves nothing about whether
/// it works now. With no health path configured the candidate must still
/// face the default `/` probe, and the live deployment must survive it.
#[tokio::test]
async fn rollback_without_health_path_refuses_an_app_failing_the_default_probe(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, environment, target_deployment) = setup_test_data(&db).await?;
    assert_eq!(
        target_deployment
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.health_check_path.as_deref()),
        None,
        "this test is about a target with no recorded health path"
    );

    let current_deployment = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("current-deployment-before-unhealthy-rollback".to_string()),
        state: Set("completed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        image_name: Set(Some("nginx:current".to_string())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let mut active_environment: environments::ActiveModel = environment.clone().into();
    active_environment.current_deployment_id = Set(Some(current_deployment.id));
    // The shortest budget accepted, so the probe gives up within the test.
    active_environment.deployment_config =
        Set(Some(temps_entities::deployment_config::DeploymentConfig {
            health_check_timeout_seconds: Some(
                temps_entities::deployment_config::MIN_HEALTH_CHECK_TIMEOUT_SECONDS,
            ),
            ..Default::default()
        }));
    active_environment.update(db.as_ref()).await?;

    let (app_port, requests) = spawn_recording_app_server("500 Internal Server Error");
    let mut service = create_deployment_service_for_test(db.clone());
    service.deployer = Arc::new(mock_deployer_serving_on_port(app_port));
    configure_test_service_for_http_readiness(&service).await?;

    let error = service
        .rollback_to_deployment(project.id, target_deployment.id)
        .await
        .expect_err("an app answering 500 on / must not go live");

    assert!(
        error.to_string().contains("HTTP 500"),
        "the failure should say what the probe saw, got: {error}"
    );
    let requests = requests.lock().unwrap().clone();
    assert!(
        !requests.is_empty() && requests.iter().all(|line| line.starts_with("GET / ")),
        "with no configured path the probe targets /, got: {requests:?}"
    );
    let persisted_environment = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .ok_or("environment disappeared")?;
    assert_eq!(
        persisted_environment.current_deployment_id,
        Some(current_deployment.id),
        "an unhealthy rollback must not replace the active deployment"
    );
    let persisted_current = deployments::Entity::find_by_id(current_deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("current deployment disappeared")?;
    assert_eq!(
        persisted_current.state, "completed",
        "an unhealthy rollback must not stop the active deployment"
    );

    Ok(())
}

#[tokio::test]
async fn promotion_without_health_path_runs_the_default_probe(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, _source_environment, source) = setup_test_data(&db).await?;

    let now = Utc::now();
    let target_environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Promotion Target".to_string()),
        slug: Set("promotion-target".to_string()),
        host: Set("promotion-target.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        current_deployment_id: Set(None),
        subdomain: Set("promotion-target.example.com".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let (app_port, requests) = spawn_recording_app_server("200 OK");
    let mut service = create_deployment_service_for_test(db.clone());
    service.deployer = Arc::new(mock_deployer_serving_on_port(app_port));
    configure_test_service_for_http_readiness(&service).await?;

    service
        .promote_deployment(project.id, source.id, target_environment.id)
        .await?;

    let requests = requests.lock().unwrap().clone();
    assert!(
        requests.iter().any(|line| line.starts_with("GET / ")),
        "a promoted image runs against another environment's variables and \
         must be probed before going live, got: {requests:?}"
    );

    Ok(())
}

/// Dropping the rollback's blanket skip must not start HTTP-probing services
/// that declare they have no HTTP endpoint.
#[tokio::test]
async fn rollback_with_process_health_does_not_probe_http() -> Result<(), Box<dyn std::error::Error>>
{
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, environment, target_deployment) = setup_test_data(&db).await?;

    let mut active_environment: environments::ActiveModel = environment.into();
    active_environment.deployment_config =
        Set(Some(temps_entities::deployment_config::DeploymentConfig {
            health: Some(temps_core::repo_config::HealthCheckConfig {
                probe_type: Some("process".to_string()),
                stable_for: 1,
                ..Default::default()
            }),
            ..Default::default()
        }));
    active_environment.update(db.as_ref()).await?;

    let (app_port, requests) = spawn_recording_app_server("500 Internal Server Error");
    let mut service = create_deployment_service_for_test(db.clone());
    service.deployer = Arc::new(mock_deployer_serving_on_port(app_port));
    configure_test_service_for_http_readiness(&service).await?;

    service
        .rollback_to_deployment(project.id, target_deployment.id)
        .await?;

    assert_eq!(
        requests.lock().unwrap().clone(),
        Vec::<String>::new(),
        "health.type: process must not be HTTP-probed"
    );

    Ok(())
}

#[tokio::test]
async fn test_teardown_deployment() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data
    let (_project, _environment, deployment) = setup_test_data(&db).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test teardown deployment
    deployment_service
        .teardown_deployment(deployment.project_id, deployment.id)
        .await?;

    // Verify deployment state was updated
    let updated_deployment = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_deployment.state, "stopped");

    Ok(())
}

#[tokio::test]
async fn test_teardown_environment() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data with multiple deployments
    let (_project, environment, deployment1) = setup_test_data(&db).await?;

    // Create second deployment in same environment
    let deployment2 = deployments::ActiveModel {
        project_id: Set(deployment1.project_id),
        environment_id: Set(environment.id),
        slug: Set("deployment2-456".to_string()),
        state: Set("deployed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let deployment2 = deployment2.insert(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test teardown environment
    deployment_service
        .teardown_environment(deployment1.project_id, environment.id)
        .await?;

    // Verify both deployments were stopped
    let updated_deployment1 = deployments::Entity::find_by_id(deployment1.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_deployment1.state, "stopped");

    let updated_deployment2 = deployments::Entity::find_by_id(deployment2.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_deployment2.state, "stopped");

    Ok(())
}

#[tokio::test]
async fn test_get_last_deployment_distinguishes_empty_project_from_missing_project(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping get_last_deployment integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let service = create_deployment_service_for_test(db.clone());

    // Project with a deployment -> Some(latest).
    let (project, _environment, deployment) = setup_test_data(&db).await?;
    let last = service
        .get_last_deployment(project.id)
        .await?
        .expect("project with a deployment must return it");
    assert_eq!(last.id, deployment.id);

    // Project that exists but was never deployed -> Ok(None).
    let empty_project = projects::ActiveModel {
        name: Set("Never Deployed".to_string()),
        slug: Set("never-deployed".to_string()),
        repo_owner: Set("test-owner".to_string()),
        repo_name: Set("test-repo-empty".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::NextJs),
        directory: Set("/".to_string()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    assert!(service
        .get_last_deployment(empty_project.id)
        .await?
        .is_none());

    // A soft-deleted project keeps its deployment rows but reads as not found.
    let mut deleted: projects::ActiveModel = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await?
        .expect("project exists")
        .into();
    deleted.is_deleted = Set(true);
    deleted.update(db.as_ref()).await?;
    let result = service.get_last_deployment(project.id).await;
    assert!(matches!(
        result,
        Err(DeploymentError::NotFound(message))
            if message == format!("project {} not found", project.id)
    ));

    // Unknown project -> NotFound naming the project.
    let missing_id = empty_project.id + 10_000;
    let result = service.get_last_deployment(missing_id).await;
    assert!(matches!(
        result,
        Err(DeploymentError::NotFound(message))
            if message == format!("project {missing_id} not found")
    ));
    Ok(())
}

#[tokio::test]
async fn test_deployment_not_found() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    let deployment_service = create_deployment_service_for_test(db);

    // Test with non-existent deployment
    let result = deployment_service.pause_deployment(999, 999).await;
    assert!(result.is_err());

    if let Err(DeploymentError::NotFound(_)) = result {
        // Expected error type
    } else {
        panic!("Expected NotFound error");
    }

    Ok(())
}

#[tokio::test]
async fn test_deployment_without_container() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data
    let (_project, _environment, deployment) = setup_test_data(&db).await?;

    // Note: container_id field no longer exists after workflow refactoring

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test pause deployment without container - should succeed but not call stop_containers
    deployment_service
        .pause_deployment(deployment.project_id, deployment.id)
        .await?;

    // Verify deployment state was still updated
    let updated_deployment = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    assert_eq!(updated_deployment.state, "paused");

    Ok(())
}

#[tokio::test]
async fn test_deployment_jobs_creation() -> Result<(), Box<dyn std::error::Error>> {
    use crate::services::workflow_planner::WorkflowPlanner;
    use temps_entities::deployment_jobs;

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let log_service = Arc::new(temps_deployment_logs::LogService::new(std::env::temp_dir()));
    // Setup test data
    let (_project, _environment, deployment) = setup_test_data(&db).await?;
    // Create config service
    let server_config = Arc::new(
        temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgresql://test".to_string(),
            None,
            Some("127.0.0.1:8000".to_string()),
        )
        .unwrap(),
    );
    let config_service = Arc::new(temps_config::ConfigService::new(server_config, db.clone()));
    // Create workflow planner
    let dsn_service = Arc::new(temps_error_tracking::DSNService::new(db.clone()));
    let external_service_manager = create_test_external_service_manager(db.clone());
    let workflow_planner = WorkflowPlanner::new(
        db.clone(),
        log_service.clone(),
        external_service_manager.clone(),
        config_service,
        dsn_service,
        create_test_encryption_service(),
    );

    // Create deployment jobs using workflow planner
    let created_jobs = workflow_planner
        .create_deployment_jobs(
            deployment.id,
            temps_core::docker_socket_grant::DeployCaller::Platform,
        )
        .await?;

    // Verify jobs were created
    assert!(
        !created_jobs.is_empty(),
        "Should have created at least one job"
    );

    // Verify jobs are in database
    let db_jobs = deployment_jobs::Entity::find()
        .filter(deployment_jobs::Column::DeploymentId.eq(deployment.id))
        .all(db.as_ref())
        .await?;

    assert_eq!(
        db_jobs.len(),
        created_jobs.len(),
        "Number of jobs in DB should match created jobs"
    );

    // Verify job properties
    for job in &db_jobs {
        assert_eq!(job.deployment_id, deployment.id);
        assert!(!job.job_id.is_empty(), "Job ID should not be empty");
        assert!(!job.job_type.is_empty(), "Job type should not be empty");
        assert!(!job.name.is_empty(), "Job name should not be empty");
        assert_eq!(job.status, temps_entities::types::JobStatus::Pending);

        // Verify execution order was set
        assert!(
            job.execution_order.is_some(),
            "Execution order should be set"
        );
    }
    // Verify first job is download_repo (for projects with git info)
    let first_job = db_jobs.first().expect("Should have at least one job");
    assert_eq!(first_job.job_id, "download_repo");
    assert_eq!(first_job.job_type, "DownloadRepoJob");

    // Verify job has no dependencies (should be first)
    assert!(
        first_job.dependencies.is_none()
            || first_job
                .dependencies
                .as_ref()
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty(),
        "First job should have no dependencies"
    );

    Ok(())
}

#[tokio::test]
async fn test_deployment_jobs_with_log_ids() -> Result<(), Box<dyn std::error::Error>> {
    use crate::services::workflow_planner::WorkflowPlanner;

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let log_service = Arc::new(temps_deployment_logs::LogService::new(std::env::temp_dir()));
    // Setup test data
    let (_project, _environment, deployment) = setup_test_data(&db).await?;

    // Create config service
    let server_config = Arc::new(
        temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgresql://test".to_string(),
            None,
            Some("127.0.0.1:8000".to_string()),
        )
        .unwrap(),
    );
    let config_service = Arc::new(temps_config::ConfigService::new(server_config, db.clone()));

    // Create workflow planner
    let dsn_service = Arc::new(temps_error_tracking::DSNService::new(db.clone()));
    let external_service_manager = create_test_external_service_manager(db.clone());
    let workflow_planner = WorkflowPlanner::new(
        db.clone(),
        log_service.clone(),
        external_service_manager.clone(),
        config_service,
        dsn_service,
        create_test_encryption_service(),
    );

    // Create deployment jobs
    let created_jobs = workflow_planner
        .create_deployment_jobs(
            deployment.id,
            temps_core::docker_socket_grant::DeployCaller::Platform,
        )
        .await?;

    // Verify each job can be used to generate a log_id
    for job in &created_jobs {
        let log_id = format!("deployment-{}-job-{}", deployment.id, job.job_id);

        // Log IDs should be unique and well-formed
        assert!(!log_id.is_empty());
        assert!(log_id.starts_with(&format!("deployment-{}", deployment.id)));
        assert!(log_id.contains(&job.job_id));

        println!("Job '{}' has log_id: {}", job.name, log_id);
    }

    Ok(())
}

#[tokio::test]
async fn test_list_environment_containers() -> Result<(), Box<dyn std::error::Error>> {
    use temps_entities::deployment_containers;

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data
    let (_project, mut environment, deployment) = setup_test_data(&db).await?;

    // Update environment to have current deployment
    let mut active_environment: environments::ActiveModel = environment.into();
    active_environment.current_deployment_id = Set(Some(deployment.id));
    environment = active_environment.update(db.as_ref()).await?;

    // Create deployment_containers entries
    let now = Utc::now();
    let container1 = deployment_containers::ActiveModel {
        deployment_id: Set(deployment.id),
        container_id: Set("container-123".to_string()),
        container_name: Set("test-container-1".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("nginx:latest".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    container1.insert(db.as_ref()).await?;

    let container2 = deployment_containers::ActiveModel {
        deployment_id: Set(deployment.id),
        container_id: Set("container-456".to_string()),
        container_name: Set("test-container-2".to_string()),
        container_port: Set(Some(5432)),
        image_name: Set(Some("postgres:15".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    container2.insert(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test list containers
    let containers = deployment_service
        .list_environment_containers(deployment.project_id, environment.id)
        .await?;

    // Verify we got container info (mocked deployer returns container info)
    assert_eq!(containers.len(), 2, "Should return 2 containers");

    Ok(())
}

#[tokio::test]
async fn test_list_environment_containers_no_deployment() -> Result<(), Box<dyn std::error::Error>>
{
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data without current deployment
    let (project, environment, _deployment) = setup_test_data(&db).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test list containers - should return empty for no active deployment
    let containers = deployment_service
        .list_environment_containers(project.id, environment.id)
        .await?;

    assert_eq!(
        containers.len(),
        0,
        "Should return no containers when no active deployment"
    );

    Ok(())
}

#[tokio::test]
async fn test_get_container_logs_by_id_validation() -> Result<(), Box<dyn std::error::Error>> {
    use temps_entities::deployment_containers;

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup test data
    let (_project, mut environment, deployment) = setup_test_data(&db).await?;

    // Update environment to have current deployment
    let mut active_environment: environments::ActiveModel = environment.into();
    active_environment.current_deployment_id = Set(Some(deployment.id));
    environment = active_environment.update(db.as_ref()).await?;

    // Create a container for the deployment
    let now = Utc::now();
    let container = deployment_containers::ActiveModel {
        deployment_id: Set(deployment.id),
        container_id: Set("valid-container-id".to_string()),
        container_name: Set("test-container".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("nginx:latest".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    container.insert(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test with invalid container ID - should fail
    let result = deployment_service
        .get_container_logs_by_id(
            deployment.project_id,
            environment.id,
            "invalid-container-id".to_string(),
            ContainerLogParams {
                start_date: None,
                end_date: None,
                tail: None,
                timestamps: false,
                follow: false,
            },
        )
        .await;

    assert!(result.is_err(), "Should fail with invalid container ID");
    match result {
        Err(DeploymentError::NotFound(msg)) => {
            assert!(
                msg.contains("Container"),
                "Error should mention container not found"
            );
        }
        _ => panic!("Expected NotFound error"),
    }

    Ok(())
}

#[tokio::test]
async fn retained_failed_compose_container_passes_log_ownership_lookup(
) -> Result<(), Box<dyn std::error::Error>> {
    use temps_entities::deployment_containers;

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, current_deployment) = setup_test_data(&db).await?;

    let mut active_environment: environments::ActiveModel = environment.clone().into();
    active_environment.current_deployment_id = Set(Some(current_deployment.id));
    active_environment.update(db.as_ref()).await?;

    let failed_deployment = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("failed-compose-candidate".to_string()),
        state: Set("failed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    deployment_containers::ActiveModel {
        deployment_id: Set(failed_deployment.id),
        container_id: Set("retained-failed-container".to_string()),
        container_name: Set("temps-retained-app-1".to_string()),
        container_port: Set(Some(80)),
        image_name: Set(Some("nginx:alpine".to_string())),
        status: Set(Some("retained:running".to_string())),
        service_name: Set(Some("app".to_string())),
        created_at: Set(Utc::now()),
        deployed_at: Set(Utc::now()),
        ready_at: Set(None),
        deleted_at: Set(None),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let deployment_service = create_deployment_service_for_test(db.clone());
    let result = deployment_service
        .get_container_logs_by_id(
            project.id,
            environment.id,
            "retained-failed-container".to_string(),
            ContainerLogParams {
                start_date: None,
                end_date: None,
                tail: Some("10".to_string()),
                timestamps: false,
                follow: false,
            },
        )
        .await;

    assert!(
        !matches!(result, Err(DeploymentError::NotFound(_))),
        "a live retained container must pass project/environment ownership lookup even when another deployment is current"
    );

    Ok(())
}

#[tokio::test]
async fn test_list_containers_not_server_project() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Create a non-server project (static site)
    let project = projects::ActiveModel {
        name: Set("Static Site".to_string()),
        slug: Set("static-site".to_string()),
        repo_name: Set("static-site-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        preset: Set(Preset::Static), // Static preset doesn't require a server
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let project = project.insert(db.as_ref()).await?;

    // Create environment
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Test".to_string()),
        slug: Set("test".to_string()),
        host: Set("test.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("test.example.com".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let environment = environment.insert(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test list containers on non-server project - should fail
    let result = deployment_service
        .list_environment_containers(project.id, environment.id)
        .await;

    assert!(result.is_err(), "Should fail for non-server projects");
    match result {
        Err(DeploymentError::Other(msg)) => {
            assert!(
                msg.contains("server-type"),
                "Error should mention server-type projects"
            );
        }
        _ => panic!("Expected Other error"),
    }

    Ok(())
}

#[tokio::test]
async fn test_get_container_detail_success() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup: Create project, environment, deployment, and container
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test: Get container detail
    let (result_container, result_env) = deployment_service
        .get_container_detail(project.id, environment.id, container.container_id.clone())
        .await?;

    // Verify container details
    assert_eq!(result_container.id, container.id);
    assert_eq!(result_container.container_id, "container-123");
    assert_eq!(result_container.container_name, "test-container-1");
    assert_eq!(result_container.status, Some("running".to_string()));

    // Verify environment info
    assert_eq!(result_env.id, environment.id);
    assert_eq!(result_env.name, environment.name);

    Ok(())
}

#[tokio::test]
async fn test_get_container_detail_not_found() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup: Create project and environment (no container)
    let project = projects::ActiveModel {
        name: Set("Test Project".to_string()),
        slug: Set("test-project".to_string()),
        repo_name: Set("test-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        preset: Set(Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let project = project.insert(db.as_ref()).await?;

    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Production".to_string()),
        slug: Set("prod".to_string()),
        host: Set("prod.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("prod.example.com".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let environment = environment.insert(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test: Try to get non-existent container
    let result = deployment_service
        .get_container_detail(project.id, environment.id, "non-existent".to_string())
        .await;

    assert!(result.is_err(), "Should fail when container not found");
    match result {
        Err(DeploymentError::NotFound(msg)) => {
            assert!(msg.contains("Container"));
        }
        _ => panic!("Expected NotFound error"),
    }

    Ok(())
}

#[tokio::test]
async fn test_list_environment_container_history_filters_by_deployment_and_limits(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // First deployment/container comes from the shared fixture.
    let (project, environment, deployment_one, container_one) = setup_test_deployment(&db).await?;

    // A second deployment on the SAME environment, with three containers
    // that have all since been superseded by a later redeploy (deleted_at
    // set) — simulates an environment with a lot of replaced history.
    let deployment_two = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        state: Set("deployed".to_string()),
        slug: Set("test-deployment-two".to_string()),
        metadata: Set(Some(Default::default())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let deployment_two = deployment_two.insert(db.as_ref()).await?;

    let now = Utc::now();
    for (idx, container_id) in ["container-456", "container-789", "container-999"]
        .iter()
        .enumerate()
    {
        let container = deployment_containers::ActiveModel {
            deployment_id: Set(deployment_two.id),
            container_id: Set(container_id.to_string()),
            container_name: Set(format!("test-container-{}", idx + 2)),
            container_port: Set(Some(8080)),
            image_name: Set(Some("nginx:latest".to_string())),
            status: Set(Some("stopped".to_string())),
            created_at: Set(now + chrono::Duration::seconds(idx as i64 + 1)),
            deployed_at: Set(now + chrono::Duration::seconds(idx as i64 + 1)),
            deleted_at: Set(Some(now + chrono::Duration::seconds(idx as i64 + 10))),
            ..Default::default()
        };
        container.insert(db.as_ref()).await?;
    }

    let deployment_service = create_deployment_service_for_test(db.clone());

    // No filter, no limit override: sees every container across both
    // deployments (1 current + 3 replaced), and total_count matches.
    let (all, all_total) = deployment_service
        .list_environment_container_history(project.id, environment.id, None, None)
        .await?;
    assert_eq!(all.len(), 4);
    assert_eq!(all_total, 4);

    // Filtered to deployment_two: only its three (replaced) containers
    // come back, deployment_one's current container is excluded.
    let (filtered, filtered_total) = deployment_service
        .list_environment_container_history(
            project.id,
            environment.id,
            Some(deployment_two.id),
            None,
        )
        .await?;
    assert_eq!(filtered_total, 3);
    assert!(filtered
        .iter()
        .all(|c| c.deployment_id == deployment_two.id));
    assert!(!filtered.iter().any(|c| c.id == container_one.id));

    // limit=1 across all deployments: the single currently-running
    // container (container_one) is NEVER subject to the cap -- only
    // replaced containers are capped, so exactly 1 (of 3) replaced rows
    // joins it. total_count still reports the unfiltered total (4).
    let (limited, limited_total) = deployment_service
        .list_environment_container_history(project.id, environment.id, None, Some(1))
        .await?;
    assert_eq!(limited.len(), 2);
    assert_eq!(limited_total, 4);
    assert!(
        limited.iter().any(|c| c.id == container_one.id),
        "the running container must never be dropped by `limit`"
    );
    assert_eq!(
        limited.iter().filter(|c| c.deleted_at.is_some()).count(),
        1,
        "limit=1 should cap replaced containers to exactly 1"
    );

    // Filtering by a deployment ID from a different environment 404s
    // rather than silently returning nothing.
    let other_project = projects::ActiveModel {
        name: Set("Other Project".to_string()),
        slug: Set("other-project".to_string()),
        repo_name: Set("other-repo".to_string()),
        repo_owner: Set("other-owner".to_string()),
        preset: Set(Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let other_project = other_project.insert(db.as_ref()).await?;
    let other_environment = environments::ActiveModel {
        project_id: Set(other_project.id),
        name: Set("Other".to_string()),
        slug: Set("other".to_string()),
        host: Set("other.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("other.example.com".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let other_environment = other_environment.insert(db.as_ref()).await?;
    let result = deployment_service
        .list_environment_container_history(
            other_project.id,
            other_environment.id,
            Some(deployment_one.id),
            None,
        )
        .await;
    assert!(matches!(result, Err(DeploymentError::NotFound(_))));

    Ok(())
}

#[tokio::test]
async fn test_stop_container_success() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test: Stop container
    deployment_service
        .stop_container(project.id, environment.id, container.container_id.clone())
        .await?;

    // Verify: Check that container status is updated in database
    let updated_container = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .expect("Container should exist");

    assert_eq!(updated_container.status, Some("stopped".to_string()));
    assert!(
        updated_container.finished_at.is_some(),
        "the stop time is recorded for the health monitor"
    );

    Ok(())
}

#[tokio::test]
async fn test_start_container_success() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup
    let (project, environment, _deployment, mut container) = setup_test_deployment(&db).await?;

    // Set container status to stopped
    let mut active_container: deployment_containers::ActiveModel = container.into();
    active_container.status = Set(Some("stopped".to_string()));
    container = active_container.update(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test: Start container
    deployment_service
        .start_container(project.id, environment.id, container.container_id.clone())
        .await?;

    // Verify: Check that container status is updated to running
    let updated_container = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .expect("Container should exist");

    assert_eq!(updated_container.status, Some("running".to_string()));

    Ok(())
}

#[tokio::test]
async fn test_restart_container_success() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test: Restart container (stop + start)
    deployment_service
        .restart_container(project.id, environment.id, container.container_id.clone())
        .await?;

    // Verify: Container should be running after restart
    let updated_container = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .expect("Container should exist");

    assert_eq!(updated_container.status, Some("running".to_string()));

    Ok(())
}

#[tokio::test]
async fn test_get_container_env_variables() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test: Get container environment variables
    let env_vars = deployment_service
        .get_container_env_variables(project.id, environment.id, container.container_id.clone())
        .await?;

    // The mock returns empty HashMap, so we should get empty vec
    assert_eq!(env_vars.len(), 0);

    Ok(())
}

#[tokio::test]
async fn test_container_operations_wrong_environment() -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup: Create two environments
    let project = projects::ActiveModel {
        name: Set("Test Project".to_string()),
        slug: Set("test-project".to_string()),
        repo_name: Set("test-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        preset: Set(Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let project = project.insert(db.as_ref()).await?;

    let env1 = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Environment 1".to_string()),
        slug: Set("env1".to_string()),
        host: Set("env1.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("env1.example.com".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let env1 = env1.insert(db.as_ref()).await?;

    let env2 = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Environment 2".to_string()),
        slug: Set("env2".to_string()),
        host: Set("env2.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("env2.example.com".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let env2 = env2.insert(db.as_ref()).await?;

    // Create deployment and container in env1
    let deployment = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(env1.id),
        state: Set("deployed".to_string()),
        slug: Set("test-deployment".to_string()),
        metadata: Set(Some(Default::default())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let deployment = deployment.insert(db.as_ref()).await?;

    let now = Utc::now();
    let container = deployment_containers::ActiveModel {
        deployment_id: Set(deployment.id),
        container_id: Set("container-123".to_string()),
        container_name: Set("test-container".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("nginx:latest".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    container.insert(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());

    // Test: Try to operate on container from wrong environment
    let result = deployment_service
        .get_container_detail(project.id, env2.id, "container-123".to_string())
        .await;

    assert!(
        result.is_err(),
        "Should fail when environment doesn't match"
    );

    Ok(())
}

#[tokio::test]
async fn test_rollback_to_multiple_deployments_with_deleted_containers(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    // Setup: Create project and environment
    let project = projects::ActiveModel {
        name: Set("Multi-Deploy Project".to_string()),
        slug: Set("multi-deploy".to_string()),
        repo_name: Set("test-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        preset: Set(Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let project = project.insert(db.as_ref()).await?;

    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Production".to_string()),
        slug: Set("prod".to_string()),
        host: Set("prod.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("prod.example.com".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let environment = environment.insert(db.as_ref()).await?;

    // Create 3 deployments
    let deployment1 = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        state: Set("deployed".to_string()),
        slug: Set("deployment-1".to_string()),
        image_name: Set(Some("app:v1".to_string())),
        metadata: Set(Some(Default::default())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let deployment1 = deployment1.insert(db.as_ref()).await?;

    let deployment2 = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        state: Set("deployed".to_string()),
        slug: Set("deployment-2".to_string()),
        image_name: Set(Some("app:v2".to_string())),
        metadata: Set(Some(Default::default())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let deployment2 = deployment2.insert(db.as_ref()).await?;

    let deployment3 = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        state: Set("deployed".to_string()),
        slug: Set("deployment-3".to_string()),
        image_name: Set(Some("app:v3".to_string())),
        metadata: Set(Some(Default::default())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let deployment3 = deployment3.insert(db.as_ref()).await?;

    // Create containers for each deployment
    let now = Utc::now();

    let container1 = deployment_containers::ActiveModel {
        deployment_id: Set(deployment1.id),
        container_id: Set("container-v1".to_string()),
        container_name: Set("app-container-v1".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("app:v1".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    container1.insert(db.as_ref()).await?;

    let container2 = deployment_containers::ActiveModel {
        deployment_id: Set(deployment2.id),
        container_id: Set("container-v2".to_string()),
        container_name: Set("app-container-v2".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("app:v2".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    container2.insert(db.as_ref()).await?;

    let container3 = deployment_containers::ActiveModel {
        deployment_id: Set(deployment3.id),
        container_id: Set("container-v3".to_string()),
        container_name: Set("app-container-v3".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("app:v3".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    container3.insert(db.as_ref()).await?;

    // Set current deployment to deployment3
    let mut active_environment: environments::ActiveModel = environment.into();
    active_environment.current_deployment_id = Set(Some(deployment3.id));
    let environment = active_environment.update(db.as_ref()).await?;

    let deployment_service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&deployment_service).await?;

    // Test 1: Rollback to deployment2
    // Rollback now creates a NEW deployment record with is_rollback metadata
    println!("Test 1: Rolling back to deployment 2");
    let rollback1 = deployment_service
        .rollback_to_deployment(project.id, deployment2.id)
        .await?;

    // Verify the new rollback deployment is now current (not the original deployment2)
    let updated_env = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .expect("Environment should exist");
    assert_eq!(updated_env.current_deployment_id, Some(rollback1.id));
    // Verify rollback metadata points to the original deployment
    let rollback1_dep = deployments::Entity::find_by_id(rollback1.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    let meta1 = rollback1_dep.metadata.unwrap();
    assert!(meta1.is_rollback);
    assert_eq!(meta1.rolled_back_from_id, Some(deployment2.id));

    // Test 2: Rollback to deployment1 (containers redeployed)
    println!("Test 2: Rolling back to deployment 1 (containers redeployed)");
    let rollback2 = deployment_service
        .rollback_to_deployment(project.id, deployment1.id)
        .await?;

    // Verify the new rollback deployment is now current
    let updated_env = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .expect("Environment should exist");
    assert_eq!(updated_env.current_deployment_id, Some(rollback2.id));
    let rollback2_dep = deployments::Entity::find_by_id(rollback2.id)
        .one(db.as_ref())
        .await?
        .unwrap();
    let meta2 = rollback2_dep.metadata.unwrap();
    assert!(meta2.is_rollback);
    assert_eq!(meta2.rolled_back_from_id, Some(deployment1.id));

    // Test 3: Verify rollback chain (3 -> 2 -> 1)
    println!("Test 3: Full rollback chain (3 -> 2 -> 1)");

    let rollback3 = deployment_service
        .rollback_to_deployment(project.id, deployment3.id)
        .await?;
    let updated_env = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .expect("Environment should exist");
    assert_eq!(updated_env.current_deployment_id, Some(rollback3.id));

    let rollback4 = deployment_service
        .rollback_to_deployment(project.id, deployment2.id)
        .await?;
    let updated_env = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .expect("Environment should exist");
    assert_eq!(updated_env.current_deployment_id, Some(rollback4.id));

    let rollback5 = deployment_service
        .rollback_to_deployment(project.id, deployment1.id)
        .await?;
    let updated_env = environments::Entity::find_by_id(environment.id)
        .one(db.as_ref())
        .await?
        .expect("Environment should exist");
    assert_eq!(updated_env.current_deployment_id, Some(rollback5.id));

    println!("All rollback tests passed!");
    Ok(())
}

/// A worker's `/agent/*` API clears a container's variables, so a job
/// run beside a container on a worker must get them recomputed from its
/// deployment, never an empty import. Recomputing them never mints a
/// deployment token.
#[tokio::test]
async fn a_job_beside_a_worker_container_gets_its_deployments_variables(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::services::workflow_planner::WorkflowPlanner;
    use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter};
    use temps_entities::{env_var_environments, env_vars};

    const SEEDED: &str = "seeded-job-import-value-5f1c";
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping the worker job import test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;
    let node = nodes::ActiveModel {
        name: Set("worker-a".to_string()),
        token_hash: Set("unused".to_string()),
        token_encrypted: Set(None),
        address: Set("https://127.0.0.1:1".to_string()),
        private_address: Set("127.0.0.1".to_string()),
        role: Set("worker".to_string()),
        status: Set("active".to_string()),
        labels: Set(serde_json::json!({})),
        capacity: Set(serde_json::json!({})),
        dns_resolver_consecutive_failures: Set(0),
        build_limits: Set(None),
        public_ingress_enabled: Set(false),
        public_ingress_unsupported_reasons: Set(serde_json::json!([])),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let mut active: deployment_containers::ActiveModel = container.clone().into();
    active.node_id = Set(Some(node.id));
    active.update(db.as_ref()).await?;
    let var = env_vars::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(Some(environment.id)),
        key: Set("APP_SECRET".to_string()),
        value: Set(SEEDED.to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    env_var_environments::ActiveModel {
        env_var_id: Set(var.id),
        environment_id: Set(environment.id),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let service = create_deployment_service_for_test(db.clone());

    // Without the planner the import is refused by name, never empty.
    let refused = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await
        .expect_err("a worker container's variables cannot be read without the planner");
    let message = refused.to_string();
    assert!(
        message.contains("container-123") && message.contains(&format!("node {}", node.id)),
        "{message}"
    );

    let server_config = Arc::new(temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgresql://test".to_string(),
        None,
        Some("127.0.0.1:8000".to_string()),
    )?);
    let planner = WorkflowPlanner::new(
        db.clone(),
        Arc::new(temps_deployment_logs::LogService::new(std::env::temp_dir())),
        create_test_external_service_manager(db.clone()),
        Arc::new(temps_config::ConfigService::new(server_config, db.clone())),
        Arc::new(temps_error_tracking::DSNService::new(db.clone())),
        create_test_encryption_service(),
    );
    service.set_workflow_planner(Arc::new(planner));

    let imported = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await?;
    assert!(
        imported.secret_files.is_empty(),
        "an environment on env delivery imports variables only"
    );
    let vars: HashMap<String, String> = imported.vars.into_iter().collect();
    assert_eq!(vars.get("APP_SECRET").map(String::as_str), Some(SEEDED));
    assert_eq!(vars.get("HOST").map(String::as_str), Some("0.0.0.0"));
    assert!(vars.contains_key("TEMPS_ASSET_PREFIX"), "{:?}", vars.keys());

    // #2585: a job's import is not a deploy, so it never mints a token. The
    // API address is resolved, so the token was looked up, and with none
    // injected the job gets no TEMPS_API_TOKEN and no token is created.
    let token_rows = || async {
        temps_entities::deployment_tokens::Entity::find()
            .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project.id))
            .count(db.as_ref())
            .await
    };
    assert!(vars.contains_key("TEMPS_API_URL"), "{:?}", vars.keys());
    assert!(!vars.contains_key("TEMPS_API_TOKEN"));
    assert_eq!(token_rows().await?, 0);
    // An injected token that exists is passed on; once it is deleted, the
    // next import gets none and no replacement is minted.
    let tokens = crate::services::deployment_token_service::DeploymentTokenService::new(
        db.clone(),
        create_test_encryption_service(),
    );
    let issued = tokens
        .get_or_create_deployment_token(project.id, Some(environment.id), None)
        .await?;
    let crate::services::deployment_token_service::DeploymentTokenForDeploy::Issued(issued) =
        issued
    else {
        return Err("a new token is issued".into());
    };
    let import = || async {
        service
            .job_import_env_variables(project.id, environment.id, container.container_id.clone())
            .await
            .map(|imported| {
                imported
                    .vars
                    .into_iter()
                    .collect::<HashMap<String, String>>()
            })
    };
    assert_eq!(import().await?.get("TEMPS_API_TOKEN"), Some(&issued.token));
    tokens.delete_token(project.id, issued.token_id).await?;
    assert!(!import().await?.contains_key("TEMPS_API_TOKEN"));
    assert_eq!(token_rows().await?, 0, "the import minted no token");

    // ADR-137: this worker cannot say how it created the container, so the
    // environment's setting decides. Under `file` the run gets the
    // credentials as files and its variables carry none of them.
    let mut active: environments::ActiveModel = environment.clone().into();
    active.credential_delivery =
        Set(temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery::File);
    active.update(db.as_ref()).await?;
    let imported = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await?;
    let vars: HashMap<String, String> = imported.vars.into_iter().collect();
    assert!(!vars.contains_key("APP_SECRET"));
    assert!(
        vars.values().all(|value| !value.contains(SEEDED)),
        "a variable still carries the credential"
    );
    assert_eq!(
        vars.get("APP_SECRET_FILE").map(String::as_str),
        Some("/run/secrets/APP_SECRET")
    );
    assert_eq!(vars.get("HOST").map(String::as_str), Some("0.0.0.0"));
    let file = imported
        .secret_files
        .iter()
        .find(|file| file.name == "APP_SECRET")
        .ok_or("a file for APP_SECRET")?;
    assert_eq!(file.value, SEEDED);

    // An unknown container is not found, by name.
    let other = service
        .job_import_env_variables(project.id, environment.id, "no-such-container".to_string())
        .await;
    assert!(matches!(other, Err(DeploymentError::NotFound(_))));
    Ok(())
}

/// A deployer whose containers say they were created under `file` delivery
/// while `under_file` holds, and hold `variables` in their environment.
fn deployer_reporting_delivery(
    under_file: Arc<std::sync::atomic::AtomicBool>,
    variables: &[(&str, &str)],
) -> MockContainerDeployer {
    let variables: HashMap<String, String> = variables
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    let mut deployer = MockContainerDeployer::new();
    deployer.expect_get_container_info().returning(move |id| {
        let mut labels = HashMap::new();
        if under_file.load(std::sync::atomic::Ordering::Relaxed) {
            crate::services::credential_delivery::label_delivery(
                &mut labels,
                temps_workload_env::CredentialDelivery::File,
            );
        }
        Ok(temps_deployer::ContainerInfo {
            container_id: id.to_string(),
            container_name: id.to_string(),
            image_name: "nginx:latest".to_string(),
            created_at: Utc::now(),
            environment_vars: variables.clone(),
            status: temps_deployer::ContainerStatus::Running,
            labels,
            ..Default::default()
        })
    });
    deployer
}

/// A changed setting applies to the next deployment. Until then a job run
/// starts the running deployment's image, so it gets the credentials the way
/// that deployment did, in both directions.
#[tokio::test]
async fn a_job_beside_a_container_gets_credentials_as_that_container_did_until_the_next_deployment(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::services::workflow_planner::WorkflowPlanner;
    use temps_entities::{env_var_environments, env_vars};

    const SEEDED: &str = "seeded-switch-back-value-8d2e";
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping the switch-back job import test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;
    let var = env_vars::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(Some(environment.id)),
        key: Set("APP_SECRET".to_string()),
        value: Set(SEEDED.to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    env_var_environments::ActiveModel {
        env_var_id: Set(var.id),
        environment_id: Set(environment.id),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    // The running container was created under `file`; the environment is
    // on `env` (its default) now.
    let created_under_file = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let deployer = deployer_reporting_delivery(
        Arc::clone(&created_under_file),
        &[
            ("APP_SECRET", "in-the-running-container"),
            ("HOST", "0.0.0.0"),
        ],
    );
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));
    let server_config = Arc::new(temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgresql://test".to_string(),
        None,
        Some("127.0.0.1:8000".to_string()),
    )?);
    service.set_workflow_planner(Arc::new(WorkflowPlanner::new(
        db.clone(),
        Arc::new(temps_deployment_logs::LogService::new(std::env::temp_dir())),
        create_test_external_service_manager(db.clone()),
        Arc::new(temps_config::ConfigService::new(server_config, db.clone())),
        Arc::new(temps_error_tracking::DSNService::new(db.clone())),
        create_test_encryption_service(),
    )));

    let imported = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await?;
    assert!(imported
        .secret_files
        .iter()
        .any(|file| file.name == "APP_SECRET" && file.value == SEEDED));
    let vars: HashMap<String, String> = imported.vars.into_iter().collect();
    assert!(!vars.contains_key("APP_SECRET"), "{:?}", vars.keys());
    assert_eq!(
        vars.get("APP_SECRET_FILE").map(String::as_str),
        Some("/run/secrets/APP_SECRET")
    );

    // The other way round: created under `env`, and the environment switched
    // to `file` with no deployment since. Its code reads the environment, so
    // the run copies what the container has.
    created_under_file.store(false, std::sync::atomic::Ordering::Relaxed);
    let mut active: environments::ActiveModel = environment.clone().into();
    active.credential_delivery =
        Set(temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery::File);
    active.update(db.as_ref()).await?;
    let imported = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await?;
    assert!(imported.secret_files.is_empty());
    let vars: HashMap<String, String> = imported.vars.into_iter().collect();
    assert_eq!(vars.len(), 2, "{:?}", vars.keys());
    assert_eq!(
        vars.get("APP_SECRET").map(String::as_str),
        Some("in-the-running-container")
    );
    Ok(())
}

/// A container on this host that cannot be inspected refuses the import, and
/// the error keeps what the deployer said for a caller that matches on it.
#[tokio::test]
async fn a_job_import_keeps_why_its_container_could_not_be_read(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping the unreadable container job import test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;
    let mut deployer = MockContainerDeployer::new();
    deployer.expect_get_container_info().returning(|id| {
        Err(temps_deployer::DeployerError::ContainerNotFound(
            id.to_string(),
        ))
    });
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    let error = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await
        .expect_err("a container that cannot be read gives no variables");
    assert!(
        matches!(
            &error,
            DeploymentError::JobContainerUnreadable {
                project_id,
                environment_id,
                container_id,
                source: temps_deployer::DeployerError::ContainerNotFound(_),
            } if *project_id == project.id
                && *environment_id == environment.id
                && *container_id == container.container_id
        ),
        "{error:?}"
    );
    let problem = temps_core::problemdetails::Problem::from(error);
    assert_eq!(
        problem.status_code,
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    let body = serde_json::to_string(&problem.body)?;
    assert!(body.contains(&container.container_id), "{body}");
    Ok(())
}

/// A worker agent on a free port: it answers a container's info the way the
/// real one does, with its labels and without its variables.
async fn agent_reporting_delivery(
    under_file: Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<(String, tokio::task::JoinHandle<()>)> {
    let agent = axum::Router::new().route(
        "/agent/containers/{id}/info",
        axum::routing::get(
            move |axum::extract::Path(id): axum::extract::Path<String>| async move {
                let mut labels = HashMap::from([("sh.temps.managed".into(), "true".into())]);
                if under_file.load(std::sync::atomic::Ordering::Relaxed) {
                    crate::services::credential_delivery::label_delivery(
                        &mut labels,
                        temps_workload_env::CredentialDelivery::File,
                    );
                }
                let info = temps_deployer::ContainerInfo {
                    container_id: id.clone(),
                    container_name: id,
                    labels,
                    ..Default::default()
                };
                axum::Json(serde_json::json!({ "success": true, "data": info, "error": null }))
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, agent).await;
    });
    Ok((address, server))
}

/// On a worker too the run follows the label of the container it runs beside,
/// read over the agent's API, and not a setting changed since; its values are
/// still recomputed, because the agent never returns them.
#[tokio::test]
async fn a_job_beside_a_worker_container_follows_the_label_its_agent_reports(
) -> Result<(), Box<dyn std::error::Error>> {
    use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
    use temps_entities::{env_var_environments, env_vars};

    const SEEDED: &str = "seeded-worker-label-value-3b7a";
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping the worker label job import test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;
    let var = env_vars::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(Some(environment.id)),
        key: Set("APP_SECRET".to_string()),
        value: Set(SEEDED.to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    env_var_environments::ActiveModel {
        env_var_id: Set(var.id),
        environment_id: Set(environment.id),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let created_under_file = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (address, agent) = agent_reporting_delivery(Arc::clone(&created_under_file)).await?;
    let node = nodes::ActiveModel {
        name: Set("worker-label".to_string()),
        token_hash: Set("unused".to_string()),
        token_encrypted: Set(Some(
            create_test_encryption_service().encrypt(b"agent-token")?,
        )),
        address: Set(address),
        private_address: Set("127.0.0.1".to_string()),
        role: Set("worker".to_string()),
        status: Set("active".to_string()),
        labels: Set(serde_json::json!({})),
        capacity: Set(serde_json::json!({})),
        dns_resolver_consecutive_failures: Set(0),
        build_limits: Set(None),
        public_ingress_enabled: Set(false),
        public_ingress_unsupported_reasons: Set(serde_json::json!([])),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let mut active: deployment_containers::ActiveModel = container.clone().into();
    active.node_id = Set(Some(node.id));
    active.update(db.as_ref()).await?;

    let service = create_deployment_service_for_test(db.clone());
    service.set_workflow_planner(Arc::new(planner_for_test(&db)?));

    // Created under `file`; the environment is on `env` (its default) now.
    let imported = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await?;
    assert!(imported
        .secret_files
        .iter()
        .any(|file| file.name == "APP_SECRET" && file.value == SEEDED));
    let vars: HashMap<String, String> = imported.vars.into_iter().collect();
    assert!(!vars.contains_key("APP_SECRET"), "{:?}", vars.keys());
    assert!(vars.values().all(|value| !value.contains(SEEDED)));

    // Created under `env`; the environment was switched to `file` since.
    created_under_file.store(false, std::sync::atomic::Ordering::Relaxed);
    let mut active: environments::ActiveModel = environment.clone().into();
    active.credential_delivery = Set(EnvironmentCredentialDelivery::File);
    active.update(db.as_ref()).await?;
    let imported = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await?;
    assert!(imported.secret_files.is_empty());
    let vars: HashMap<String, String> = imported.vars.into_iter().collect();
    assert_eq!(vars.get("APP_SECRET").map(String::as_str), Some(SEEDED));

    // A worker that stops answering: the setting decides.
    agent.abort();
    let _ = agent.await;
    let imported = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await?;
    assert!(imported
        .secret_files
        .iter()
        .any(|file| file.name == "APP_SECRET"));
    Ok(())
}

/// Insert a declared secret of `project` for every environment.
async fn insert_declared_secret(
    db: &Arc<temps_database::DbConnection>,
    project_id: i32,
    key: &str,
    value: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    temps_entities::secrets::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(None),
        key: Set(key.to_string()),
        value: Set(create_test_encryption_service().encrypt_string(value)?),
        include_in_preview: Set(false),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    Ok(())
}

fn planner_for_test(
    db: &Arc<temps_database::DbConnection>,
) -> Result<crate::services::workflow_planner::WorkflowPlanner, Box<dyn std::error::Error>> {
    let server_config = Arc::new(temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgresql://test".to_string(),
        None,
        Some("127.0.0.1:8000".to_string()),
    )?);
    Ok(crate::services::workflow_planner::WorkflowPlanner::new(
        db.clone(),
        Arc::new(temps_deployment_logs::LogService::new(std::env::temp_dir())),
        create_test_external_service_manager(db.clone()),
        Arc::new(temps_config::ConfigService::new(server_config, db.clone())),
        Arc::new(temps_error_tracking::DSNService::new(db.clone())),
        create_test_encryption_service(),
    ))
}

/// A declared secret that cannot be read under file delivery refuses the
/// container with a typed error that keeps its cause: which secret, of
/// which project, and the decryption failure itself, never its value. A
/// missing planner is its own variant, so a caller can tell a wiring fault
/// from an unreadable secret.
#[tokio::test]
async fn an_unreadable_declared_secret_under_file_delivery_keeps_its_cause(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::services::credential_delivery::GatherSecretsError;
    use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;

    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping the unreadable declared secret test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, _container) = setup_test_deployment(&db).await?;
    // Stored without the encryption service: it cannot be decrypted.
    let stored = temps_entities::secrets::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(None),
        key: Set("SIGNING_SECRET".to_string()),
        value: Set("not-a-ciphertext".to_string()),
        include_in_preview: Set(false),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let mut active: environments::ActiveModel = environment.clone().into();
    active.credential_delivery = Set(EnvironmentCredentialDelivery::File);
    let environment = active.update(db.as_ref()).await?;

    let service = create_deployment_service_for_test(db.clone());
    let missing = service
        .file_delivery_secrets(&project, &environment, "the test container")
        .await
        .expect_err("file delivery cannot read secrets without the planner");
    match missing {
        DeploymentError::DeclaredSecretsPlannerMissing {
            project_id,
            environment_id,
            ref what,
        } => {
            assert_eq!(project_id, project.id);
            assert_eq!(environment_id, environment.id);
            assert_eq!(what, "the test container");
        }
        other => panic!("expected DeclaredSecretsPlannerMissing, got {other:?}"),
    }

    service.set_workflow_planner(Arc::new(planner_for_test(&db)?));
    let unreadable = service
        .file_delivery_secrets(&project, &environment, "the test container")
        .await
        .expect_err("an undecryptable secret cannot be delivered");
    let message = unreadable.to_string();
    match unreadable {
        DeploymentError::DeclaredSecretsUnreadable {
            project_id,
            environment_id,
            source:
                GatherSecretsError::Decrypt {
                    project_id: secret_project,
                    secret_id,
                    ref key,
                    ..
                },
            ..
        } => {
            assert_eq!(project_id, project.id);
            assert_eq!(environment_id, environment.id);
            assert_eq!(secret_project, project.id);
            assert_eq!(secret_id, stored.id);
            assert_eq!(key, "SIGNING_SECRET");
        }
        ref other => panic!("expected DeclaredSecretsUnreadable from Decrypt, got {other:?}"),
    }
    assert!(message.contains("SIGNING_SECRET"), "{message}");
    assert!(!message.contains("not-a-ciphertext"), "{message}");

    // Under `env` nothing is read, so the same secret refuses nothing.
    let mut active: environments::ActiveModel = environment.clone().into();
    active.credential_delivery = Set(EnvironmentCredentialDelivery::Env);
    let environment = active.update(db.as_ref()).await?;
    assert!(service
        .file_delivery_secrets(&project, &environment, "the test container")
        .await?
        .is_empty());
    Ok(())
}

/// Under file delivery a variable with an ordinary name whose value
/// contains a declared secret is a file for the deployment's replicas, so
/// a job run beside them must not get it back in its configured
/// environment: the cron import gives the delivery rule the declared
/// secrets, as a replica's delivery does. Under `env` the run gets what it
/// always got, and no secret files.
#[tokio::test]
async fn a_job_run_under_file_delivery_keeps_a_variable_containing_a_declared_secret_out_of_its_environment(
) -> Result<(), Box<dyn std::error::Error>> {
    use temps_entities::{env_var_environments, env_vars};

    const DECLARED: &str = "declared-secret-value-41a7c9";
    let containing = format!("https://hooks.example.test/notify?sig={DECLARED}");
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping the declared secret job import test");
        return Ok(());
    }

    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;
    insert_declared_secret(&db, project.id, "SIGNING_SECRET", DECLARED).await?;
    // No credential marker in the name, no password in the URL: only its
    // value containing the declared secret makes it a credential.
    let var = env_vars::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(Some(environment.id)),
        key: Set("WEBHOOK_TARGET".to_string()),
        value: Set(containing.clone()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    env_var_environments::ActiveModel {
        env_var_id: Set(var.id),
        environment_id: Set(environment.id),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let mut service = create_deployment_service_for_test(db.clone());
    service.deployer = Arc::new(deployer_reporting_delivery(
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        &[],
    ));
    let mut active: environments::ActiveModel = environment.clone().into();
    active.credential_delivery =
        Set(temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery::File);
    active.update(db.as_ref()).await?;

    // Without the planner the declared secrets cannot be read: refused,
    // never imported without them.
    let refused = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await
        .expect_err("file delivery needs the planner");
    assert!(
        refused.to_string().contains("workflow planner"),
        "{refused}"
    );

    service.set_workflow_planner(Arc::new(planner_for_test(&db)?));
    let imported = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await?;
    let vars: HashMap<String, String> = imported.vars.into_iter().collect();
    assert!(
        vars.values().all(|value| !value.contains(DECLARED)),
        "a variable of the run still carries the declared secret: {:?}",
        vars.keys()
    );
    assert_eq!(
        vars.get("WEBHOOK_TARGET_FILE").map(String::as_str),
        Some("/run/secrets/WEBHOOK_TARGET")
    );
    let files: HashMap<&str, &str> = imported
        .secret_files
        .iter()
        .map(|file| (file.name.as_str(), file.value.as_str()))
        .collect();
    assert_eq!(
        files.get("WEBHOOK_TARGET").copied(),
        Some(containing.as_str())
    );
    assert_eq!(files.get("SIGNING_SECRET").copied(), Some(DECLARED));

    // Switched back to `env`: the run gets the variable in its environment,
    // as it did before file delivery existed, and no files.
    let mut active: environments::ActiveModel = environment.clone().into();
    active.credential_delivery =
        Set(temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery::Env);
    active.update(db.as_ref()).await?;
    let mut on_worker: deployment_containers::ActiveModel = container.clone().into();
    on_worker.node_id = Set(Some(insert_worker_node(&db).await?));
    on_worker.update(db.as_ref()).await?;
    let imported = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await?;
    assert!(imported.secret_files.is_empty());
    let vars: HashMap<String, String> = imported.vars.into_iter().collect();
    assert_eq!(vars.get("WEBHOOK_TARGET"), Some(&containing));
    Ok(())
}

/// A variable its owner marked secret is a file under file delivery although
/// neither its name nor its value says so: a planned deployment names it to
/// its deploy job, a job run beside a container gets it as a file, and a
/// promotion's or rollback's resolver marks it. One not marked stays a
/// variable on each.
#[tokio::test]
async fn a_variable_marked_secret_is_a_file_on_every_delivery_path(
) -> Result<(), Box<dyn std::error::Error>> {
    use temps_entities::{env_var_environments, env_vars};

    const MARKED: &str = "correct horse battery";
    const MARKED_HEADERS: &str = "Authorization=Bearer%20manual-token";
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping the marked secret delivery test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, deployment, container) = setup_test_deployment(&db).await?;
    for (key, value, is_secret) in [
        ("SMTP_PASS", MARKED, true),
        ("SMTP_HOST", "mail.example.test", false),
        // The platform adds the project's header to it.
        ("OTEL_EXPORTER_OTLP_HEADERS", MARKED_HEADERS, true),
    ] {
        let variable = env_vars::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            key: Set(key.to_string()),
            value: Set(value.to_string()),
            is_secret: Set(is_secret),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        env_var_environments::ActiveModel {
            env_var_id: Set(variable.id),
            environment_id: Set(environment.id),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
    }
    // Deactivated, so the exporter keeps the headers the project set.
    temps_entities::deployment_tokens::ActiveModel {
        project_id: Set(project.id),
        name: Set("injected".to_string()),
        token_hash: Set("withheld-token-hash".to_string()),
        token_prefix: Set("dt_with".to_string()),
        is_active: Set(false),
        auto_injected: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let marked_names = std::collections::BTreeSet::from([
        "OTEL_EXPORTER_OTLP_HEADERS".to_string(),
        "SMTP_PASS".to_string(),
    ]);
    let mut active: environments::ActiveModel = environment.clone().into();
    active.credential_delivery =
        Set(temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery::File);
    let environment = active.update(db.as_ref()).await?;

    // A planned deployment.
    let jobs = planner_for_test(&db)?
        .create_deployment_jobs(
            deployment.id,
            temps_core::docker_socket_grant::DeployCaller::Platform,
        )
        .await?;
    let config = jobs
        .iter()
        .find(|job| job.job_type == "DeployImageJob")
        .and_then(|job| job.job_config.as_ref())
        .ok_or("the deployment has a deploy job")?;
    assert_eq!(
        crate::services::credential_delivery::read_secret_variables(config),
        marked_names
    );
    assert!(!config.to_string().contains(MARKED), "names only");
    assert!(!config.to_string().contains("manual-token"), "names only");
    assert_eq!(
        temps_entities::deployment_tokens::Entity::find()
            .all(db.as_ref())
            .await?
            .len(),
        1,
        "no telemetry token is minted to replace the project's own headers"
    );

    // A job run beside the container.
    let mut service = create_deployment_service_for_test(db.clone());
    service.deployer = Arc::new(deployer_reporting_delivery(
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        &[],
    ));
    service.set_workflow_planner(Arc::new(planner_for_test(&db)?));
    let imported = service
        .job_import_env_variables(project.id, environment.id, container.container_id.clone())
        .await?;
    let vars: HashMap<String, String> = imported.vars.into_iter().collect();
    assert!(!vars.contains_key("SMTP_PASS"));
    assert!(!vars.values().any(|value| value.contains("manual-token")));
    assert!(imported
        .secret_files
        .iter()
        .any(|file| file.name == "OTEL_EXPORTER_OTLP_HEADERS"
            && file.value.starts_with(MARKED_HEADERS)));
    assert_eq!(
        vars.get("SMTP_HOST").map(String::as_str),
        Some("mail.example.test")
    );
    assert!(imported
        .secret_files
        .iter()
        .any(|file| file.name == "SMTP_PASS" && file.value == MARKED));

    // What a promotion or rollback resolves.
    let encryption_service = service.encryption_service.clone();
    let resolved = crate::services::env_resolver::DeploymentEnvResolver {
        db: db.clone(),
        encryption_service: encryption_service.clone(),
        config_service: service.config_service.clone(),
        external_service_manager: create_test_external_service_manager(db.clone()),
        dsn_service: Arc::new(temps_error_tracking::DSNService::new(db.clone())),
        deployment_token_service: Arc::new(
            crate::services::deployment_token_service::DeploymentTokenService::new(
                db.clone(),
                encryption_service,
            ),
        ),
        secrets_resolver: Arc::new(tokio::sync::RwLock::new(None)),
    }
    .resolve(&project, &environment, &deployment)
    .await?;
    assert_eq!(resolved.secrets.names_in(&resolved.values), marked_names);
    Ok(())
}

/// A promotion or rollback builds its deploy job without a fresh plan.
/// Under file delivery it is given the environment's declared secrets, as a
/// fresh deployment's job is, so its replicas' delivery moves a variable
/// that contains one into a file. Under `env` it gets none, as before.
#[tokio::test]
async fn a_reused_image_deploy_under_file_delivery_gets_the_declared_secrets(
) -> Result<(), Box<dyn std::error::Error>> {
    use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;

    const DECLARED: &str = "declared-secret-value-9e30b2";
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping the reused image declared secret test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _) = setup_test_data(&db).await?;
    insert_declared_secret(&db, project.id, "SIGNING_SECRET", DECLARED).await?;
    let service = create_deployment_service_for_test(db.clone());

    let configure = |environment: environments::Model| {
        let service = &service;
        let project = &project;
        async move {
            let builder = crate::jobs::DeployImageJobBuilder::new(
                project.slug.clone(),
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .job_id("deploy".to_string())
            .build_job_id("build".to_string())
            .target(crate::jobs::DeploymentTarget::Docker {
                registry_url: "local".to_string(),
                network: None,
            })
            .service_name(project.slug.clone());
            service
                .configure_reuse_deploy_builder(
                    builder,
                    project,
                    &environment,
                    "nginx:latest",
                    &crate::services::credential_delivery::RuntimeVariables {
                        values: HashMap::from([("SMTP_PASS".to_string(), "marked".to_string())]),
                        secret_names: ["SMTP_PASS".to_string()].into(),
                    },
                )
                .await
        }
    };
    let as_files = environments::Model {
        credential_delivery: EnvironmentCredentialDelivery::File,
        ..environment.clone()
    };

    // Without the planner the deploy is refused, not built without them.
    let Err(refused) = configure(as_files.clone()).await else {
        panic!("file delivery needs the planner");
    };
    assert!(
        refused.to_string().contains("reused image nginx:latest"),
        "{refused}"
    );

    service.set_workflow_planner(Arc::new(planner_for_test(&db)?));
    let job = configure(as_files)
        .await?
        .build(Arc::new(MockContainerDeployer::new()))?;
    assert_eq!(
        job.config()
            .secrets
            .get("SIGNING_SECRET")
            .map(String::as_str),
        Some(DECLARED)
    );
    assert!(
        job.config().secret_variables.contains("SMTP_PASS"),
        "a variable marked secret is named to the replicas' delivery"
    );

    let job = configure(environment)
        .await?
        .build(Arc::new(MockContainerDeployer::new()))?;
    assert!(job.config().secrets.is_empty(), "env delivery is unchanged");
    Ok(())
}

async fn insert_worker_node(
    db: &Arc<temps_database::DbConnection>,
) -> Result<i32, Box<dyn std::error::Error>> {
    let node = nodes::ActiveModel {
        name: Set("worker-declared".to_string()),
        token_hash: Set("unused".to_string()),
        token_encrypted: Set(None),
        address: Set("https://127.0.0.1:1".to_string()),
        private_address: Set("127.0.0.1".to_string()),
        role: Set("worker".to_string()),
        status: Set("active".to_string()),
        labels: Set(serde_json::json!({})),
        capacity: Set(serde_json::json!({})),
        dns_resolver_consecutive_failures: Set(0),
        build_limits: Set(None),
        public_ingress_enabled: Set(false),
        public_ingress_unsupported_reasons: Set(serde_json::json!([])),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    Ok(node.id)
}

// Helper function to setup a test deployment with a container
async fn setup_test_deployment(
    db: &Arc<temps_database::DbConnection>,
) -> Result<
    (
        projects::Model,
        environments::Model,
        deployments::Model,
        deployment_containers::Model,
    ),
    Box<dyn std::error::Error>,
> {
    let project = projects::ActiveModel {
        name: Set("Test Project".to_string()),
        slug: Set("test-project".to_string()),
        repo_name: Set("test-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        preset: Set(Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let project = project.insert(db.as_ref()).await?;
    // As a project from before the choice of API access: full access.
    temps_entities::project_deployment_api_access::Entity::delete_by_id(project.id)
        .exec(db.as_ref())
        .await?;

    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Production".to_string()),
        slug: Set("prod".to_string()),
        host: Set("prod.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("prod.example.com".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let environment = environment.insert(db.as_ref()).await?;

    let deployment = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        state: Set("deployed".to_string()),
        slug: Set("test-deployment".to_string()),
        metadata: Set(Some(Default::default())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let deployment = deployment.insert(db.as_ref()).await?;

    let now = Utc::now();
    let container = deployment_containers::ActiveModel {
        deployment_id: Set(deployment.id),
        container_id: Set("container-123".to_string()),
        container_name: Set("test-container-1".to_string()),
        container_port: Set(Some(8080)),
        image_name: Set(Some("nginx:latest".to_string())),
        status: Set(Some("running".to_string())),
        created_at: Set(now),
        deployed_at: Set(now),
        ..Default::default()
    };
    let container = container.insert(db.as_ref()).await?;

    Ok((project, environment, deployment, container))
}

/// Insert a captured-log metadata row and write its backing file under the
/// service's log base path so the service can read it back. Returns the row.
async fn seed_captured_log(
    db: &Arc<temps_database::DbConnection>,
    log_base: &std::path::Path,
    deployment: &deployments::Model,
    container_name: &str,
    content: &str,
) -> Result<deployment_container_logs::Model, Box<dyn std::error::Error>> {
    let row = deployment_container_logs::ActiveModel {
        deployment_id: Set(deployment.id),
        project_id: Set(deployment.project_id),
        environment_id: Set(deployment.environment_id),
        container_id: Set(format!("cid-{}", container_name)),
        container_name: Set(container_name.to_string()),
        service_name: Set(None),
        node_id: Set(None),
        log_path: Set(String::new()), // filled in after we know the row id
        size_bytes: Set(content.len() as i64),
        truncated: Set(false),
        ..Default::default()
    };
    let row = row.insert(db.as_ref()).await?;

    // The path scheme capture_container_logs uses, under a directory of this seed's
    // own: every test numbers its rows from 1 and shares the service's log directory.
    let log_path = format!(
        "deployment-container-logs/{}/{}/{}.log",
        uuid::Uuid::new_v4(),
        deployment.id,
        row.id
    );
    let full_path = log_base.join(&log_path);
    if let Some(parent) = full_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&full_path, content.as_bytes()).await?;

    let mut active: deployment_container_logs::ActiveModel = row.into();
    active.log_path = Set(log_path);
    let row = active.update(db.as_ref()).await?;
    Ok(row)
}

#[tokio::test]
async fn test_get_deployment_jobs_enforces_project_ownership(
) -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("TEMPS_TEST_DATABASE_URL").is_none()
        && !tokio::process::Command::new("docker")
            .arg("info")
            .output()
            .await
            .map(|output| output.status.success())
            .unwrap_or(false)
    {
        eprintln!("Docker unavailable; skipping deployment ownership test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;

    let job = temps_entities::deployment_jobs::ActiveModel {
        deployment_id: Set(deployment.id),
        job_id: Set("sensitive-build".to_string()),
        job_type: Set("BuildImageJob".to_string()),
        name: Set("Sensitive Build".to_string()),
        log_id: Set("sensitive-build-log".to_string()),
        status: Set(temps_entities::types::JobStatus::Success),
        job_config: Set(Some(serde_json::json!({
            "build_args": {"DATABASE_PASSWORD": "must-not-cross-projects"}
        }))),
        ..Default::default()
    };
    job.insert(db.as_ref()).await?;

    let service = create_deployment_service_for_test(db.clone());
    let own_jobs = service
        .get_deployment_jobs(deployment.project_id, deployment.id, None)
        .await?;
    assert_eq!(own_jobs.len(), 1);

    let foreign_result = service
        .get_deployment_jobs(deployment.project_id + 999, deployment.id, None)
        .await;
    assert!(matches!(foreign_result, Err(DeploymentError::NotFound(_))));

    Ok(())
}

#[tokio::test]
async fn test_failure_report_preview_stops_at_failed_job_and_redacts_secrets(
) -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("TEMPS_TEST_DATABASE_URL").is_none()
        && !tokio::process::Command::new("docker")
            .arg("info")
            .output()
            .await
            .map(|output| output.status.success())
            .unwrap_or(false)
    {
        eprintln!("Docker unavailable; skipping failure-report preview test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;

    let enc = create_test_encryption_service();
    let log_base = std::env::temp_dir();
    let log_service = Arc::new(temps_deployment_logs::LogService::new(log_base.clone()));

    let unique = uuid::Uuid::new_v4().simple().to_string();
    let mut secrets_config = serde_json::Map::new();
    let mut secret_map = std::collections::HashMap::new();
    secret_map.insert("DB_PASSWORD".to_string(), "super-secret-value".to_string());
    crate::services::sensitive_envelope::write_sealed(
        &mut secrets_config,
        enc.as_ref(),
        "secrets",
        &secret_map,
    )?;

    let jobs = [
        (
            "download_repo",
            "Download Repo",
            0,
            temps_entities::types::JobStatus::Success,
            None,
            None,
        ),
        (
            "build_image",
            "Build Image",
            1,
            temps_entities::types::JobStatus::Failure,
            Some("build failed: exit code 1".to_string()),
            Some(serde_json::Value::Object(secrets_config)),
        ),
        (
            "deploy_container",
            "Deploy Container",
            2,
            temps_entities::types::JobStatus::Skipped,
            None,
            None,
        ),
    ];

    for (job_id, name, order, status, error_message, job_config) in jobs {
        let log_id = format!("{unique}-{job_id}");
        // `download_repo` deliberately never writes its log file, to
        // exercise a job that finished too fast to log anything (e.g.
        // PrepareSourceBundleJob) -- the preview must still succeed.
        if job_id != "download_repo" {
            tokio::fs::write(
                log_base.join(format!("{log_id}.log")),
                format!("log output for {job_id}, secret is super-secret-value\n"),
            )
            .await?;
        }

        temps_entities::deployment_jobs::ActiveModel {
            deployment_id: Set(deployment.id),
            job_id: Set(job_id.to_string()),
            job_type: Set(format!("{job_id}Job")),
            name: Set(name.to_string()),
            log_id: Set(log_id),
            status: Set(status),
            error_message: Set(error_message),
            job_config: Set(job_config),
            execution_order: Set(Some(order)),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
    }

    let deployment_service = Arc::new(create_deployment_service_for_test(db.clone()));
    let failure_service =
        crate::services::FailureReportService::new(deployment_service, log_service, enc)?;

    let preview = failure_service
        .build_preview(deployment.project_id, deployment.id, "build_image")
        .await?;

    assert_eq!(
        preview.error_message.as_deref(),
        Some("build failed: exit code 1")
    );
    assert!(preview.redacted_log.contains("download_repo"));
    assert!(
        preview
            .redacted_log
            .contains("no log output for this stage"),
        "a job with no log file must degrade to a placeholder, not fail the whole preview"
    );
    assert!(preview.redacted_log.contains("build_image"));
    assert!(
        !preview.redacted_log.contains("deploy_container"),
        "trace must stop at the failed job, not include later jobs"
    );
    assert!(
        !preview.redacted_log.contains("super-secret-value"),
        "known secret value must be redacted from the trace"
    );

    Ok(())
}

/// A key rotated since the deployment ran leaves its envelope undecryptable.
/// The log, which still holds the secret value, must stay out of the preview
/// and of anything sent, not go out with only the pattern-based redaction.
#[tokio::test]
#[serial_test::serial(temps_telemetry_env)]
async fn test_failure_report_withholds_the_log_when_secrets_cannot_be_decrypted(
) -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("TEMPS_TEST_DATABASE_URL").is_none()
        && !tokio::process::Command::new("docker")
            .arg("info")
            .output()
            .await
            .map(|output| output.status.success())
            .unwrap_or(false)
    {
        eprintln!("Docker unavailable; skipping undecryptable failure-report test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;

    let secret = "super-secret-value";
    let rotated_away =
        EncryptionService::new("fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210")?;
    let mut job_config = serde_json::Map::new();
    crate::services::sensitive_envelope::write_sealed(
        &mut job_config,
        &rotated_away,
        "secrets",
        &std::collections::HashMap::from([("DB_PASSWORD".to_string(), secret.to_string())]),
    )?;

    let log_dir = tempfile::tempdir()?;
    let log_id = format!("{}-build_image", uuid::Uuid::new_v4().simple());
    tokio::fs::write(
        log_dir.path().join(format!("{log_id}.log")),
        format!("connecting with password {secret}\n"),
    )
    .await?;
    let job = temps_entities::deployment_jobs::ActiveModel {
        deployment_id: Set(deployment.id),
        job_id: Set("build_image".to_string()),
        job_type: Set("build_imageJob".to_string()),
        name: Set("Build Image".to_string()),
        log_id: Set(log_id),
        status: Set(temps_entities::types::JobStatus::Failure),
        error_message: Set(Some(format!("login failed for {secret}"))),
        job_config: Set(Some(serde_json::Value::Object(job_config))),
        execution_order: Set(Some(0)),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    // Reporting on, and pointed at a closed port: if the refusal below ever
    // regresses, the test fails on the send error instead of reaching a server.
    std::env::remove_var("TEMPS_TELEMETRY");
    std::env::set_var(
        "TEMPS_FAILURE_REPORT_ENDPOINT",
        "http://127.0.0.1:9/v1/deploy-failure-reports",
    );
    let failure_service = crate::services::FailureReportService::new(
        Arc::new(create_deployment_service_for_test(db.clone())),
        Arc::new(temps_deployment_logs::LogService::new(
            log_dir.path().to_path_buf(),
        )),
        create_test_encryption_service(),
    );
    std::env::remove_var("TEMPS_FAILURE_REPORT_ENDPOINT");
    let failure_service = failure_service?;

    let preview = failure_service
        .build_preview(deployment.project_id, deployment.id, &job.job_id)
        .await?;

    assert!(
        !preview.redacted_log.contains(secret),
        "the log must not be shown without exact-match redaction: {}",
        preview.redacted_log
    );
    assert!(
        preview.redacted_log.contains("Log withheld")
            && preview
                .redacted_log
                .contains(&format!("deployment {}", deployment.id)),
        "the preview must say why the log is missing: {}",
        preview.redacted_log
    );
    assert_eq!(preview.error_message, None);
    assert!(
        !preview.github_issue_title.contains(secret),
        "{}",
        preview.github_issue_title
    );
    assert!(
        !preview.github_issue_body.contains(secret),
        "{}",
        preview.github_issue_body
    );

    let refused = failure_service
        .send_report(
            deployment.project_id,
            deployment.id,
            &job.job_id,
            &format!("connecting with password {secret}\n"),
        )
        .await
        .expect_err("a report that cannot be checked for secrets must not be sent");
    assert!(
        matches!(
            &refused,
            crate::services::FailureReportError::SecretsUnavailable { deployment_id, .. }
                if *deployment_id == deployment.id
        ),
        "{refused:?}"
    );
    assert!(!refused.to_string().contains(secret), "{refused}");

    Ok(())
}

#[tokio::test]
async fn test_get_public_repo_reference_none_for_private_none_for_public(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    // setup_test_data's project doesn't set is_public_repo, so it defaults
    // to private -- must never leak repo_owner/repo_name into a public
    // GitHub issue template.
    let (project, _environment, deployment) = setup_test_data(&db).await?;
    let service = create_deployment_service_for_test(db.clone());

    let private_result = service
        .get_public_repo_reference(project.id, deployment.id)
        .await?;
    assert!(
        private_result.is_none(),
        "a private (or unlinked) repo must never be surfaced"
    );

    let mut project_update: projects::ActiveModel = project.clone().into();
    project_update.is_public_repo = Set(true);
    project_update.update(db.as_ref()).await?;

    let mut deployment_update: deployments::ActiveModel = deployment.clone().into();
    deployment_update.branch_ref = Set(Some("feat/some-branch".to_string()));
    deployment_update.update(db.as_ref()).await?;

    let public_result = service
        .get_public_repo_reference(project.id, deployment.id)
        .await?
        .expect("public repo must return a reference");
    assert_eq!(public_result.owner, "test-owner");
    assert_eq!(public_result.repo, "test-repo");
    assert_eq!(public_result.branch, "feat/some-branch");

    Ok(())
}

#[tokio::test]
async fn test_list_deployment_container_logs_returns_captured_rows(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;

    let log_base = std::env::temp_dir();
    seed_captured_log(&db, &log_base, &deployment, "web-1", "old logs").await?;
    seed_captured_log(&db, &log_base, &deployment, "web-2", "newer logs").await?;

    let service = create_deployment_service_for_test(db.clone());
    let logs = service
        .list_deployment_container_logs(deployment.project_id, deployment.id)
        .await?;

    assert_eq!(logs.len(), 2);
    // All captured logs belong to the requested deployment.
    assert!(logs.iter().all(|l| l.deployment_id == deployment.id));
    Ok(())
}

#[tokio::test]
async fn test_list_deployment_container_logs_wrong_project_not_found(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;

    let service = create_deployment_service_for_test(db.clone());
    // A different project id must not see this deployment's logs — IDOR guard.
    let result = service
        .list_deployment_container_logs(deployment.project_id + 999, deployment.id)
        .await;

    assert!(matches!(result, Err(DeploymentError::NotFound(_))));
    Ok(())
}

#[tokio::test]
async fn test_get_deployment_container_log_content_reads_file(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;

    let log_base = std::env::temp_dir();
    let row = seed_captured_log(&db, &log_base, &deployment, "web-2", "hello from web-2").await?;

    let service = create_deployment_service_for_test(db.clone());
    let (got_row, content) = service
        .get_deployment_container_log_content(deployment.project_id, deployment.id, row.id)
        .await?;

    assert_eq!(got_row.id, row.id);
    assert_eq!(content, "hello from web-2");
    Ok(())
}

#[tokio::test]
async fn test_get_deployment_container_log_content_wrong_project_not_found(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;

    let log_base = std::env::temp_dir();
    let row = seed_captured_log(&db, &log_base, &deployment, "web-2", "secret").await?;

    let service = create_deployment_service_for_test(db.clone());
    // Reading with a foreign project id must be denied even with the right log id.
    let result = service
        .get_deployment_container_log_content(deployment.project_id + 999, deployment.id, row.id)
        .await;

    assert!(matches!(result, Err(DeploymentError::NotFound(_))));
    Ok(())
}

#[test]
fn resolve_resource_usage_is_opt_in_with_env_over_project() {
    let cfg = |cpu: Option<i32>, mem: Option<i32>| DeploymentConfig {
        cpu_limit: cpu,
        memory_limit: mem,
        ..Default::default()
    };

    // 1. Nothing configured anywhere -> fully uncapped (the default).
    let none = DeploymentService::resolve_resource_usage(None, None);
    assert_eq!(none.cpu_limit, None);
    assert_eq!(none.memory_limit, None);

    // 2. Project sets a limit, env doesn't -> inherit project (microcores → `u`, MB → `Mi`).
    let proj = cfg(Some(2_000_000), Some(512));
    let inherited = DeploymentService::resolve_resource_usage(None, Some(&proj));
    assert_eq!(inherited.cpu_limit.as_deref(), Some("2000000u"));
    assert_eq!(inherited.memory_limit.as_deref(), Some("512Mi"));

    // 3. Env overrides project per-field (env cpu wins, project memory inherited).
    let env = cfg(Some(500_000), None);
    let overridden = DeploymentService::resolve_resource_usage(Some(&env), Some(&proj));
    assert_eq!(overridden.cpu_limit.as_deref(), Some("500000u"));
    assert_eq!(overridden.memory_limit.as_deref(), Some("512Mi"));

    // 4. Env config present but with all-None limits -> still uncapped
    //    (an environment existing must NOT imply a limit).
    let empty_env = cfg(None, None);
    let still_none =
        DeploymentService::resolve_resource_usage(Some(&empty_env), Some(&cfg(None, None)));
    assert_eq!(still_none.cpu_limit, None);
    assert_eq!(still_none.memory_limit, None);
}

#[tokio::test]
async fn test_trigger_image_deployment_rejects_empty_image_ref(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping image deployment integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _) = setup_test_data(&db).await?;
    let mut deployment_service = create_deployment_service_for_test(db);
    let mut queue = MockQueueService::new();
    queue.expect_send().times(0);
    deployment_service.queue_service = Arc::new(queue);

    let result = deployment_service
        .trigger_image_deployment(project.id, Some(environment.id), String::new(), None, None)
        .await;

    assert!(matches!(
        result,
        Err(DeploymentError::InvalidInput(message)) if message == "Image reference is missing"
    ));
    Ok(())
}

#[tokio::test]
async fn test_trigger_image_deployment_sends_deploy_image_requested_job(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping image deployment integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();

    let (project, environment, _) = setup_test_data(&db).await?;
    let deployment_service = create_deployment_service_for_test(db.clone());
    let mut receiver = deployment_service.queue_service.subscribe();

    deployment_service
        .trigger_image_deployment(
            project.id,
            Some(environment.id),
            "ghcr.io/org/app:latest".to_string(),
            Some("/healthz".to_string()),
            Some(vec!["serve".to_string()]),
        )
        .await?;

    // The auto-responder spawned in create_deployment_service_for_test also
    // listens on this queue (to keep RouteTableUpdated flowing) — drain past
    // whatever else it produces until our own job shows up.
    let job = loop {
        match receiver.recv().await {
            Ok(temps_core::Job::DeployImageRequested(job)) => break job,
            Ok(_) => continue,
            Err(e) => panic!("queue closed before DeployImageRequested arrived: {}", e),
        }
    };

    assert_eq!(job.project_id, project.id);
    assert_eq!(job.target_environment_id, Some(environment.id));
    assert_eq!(job.image_ref, "ghcr.io/org/app:latest");
    assert_eq!(job.health_check_path.as_deref(), Some("/healthz"));
    assert_eq!(job.command, Some(vec!["serve".to_string()]));
    assert_eq!(job.recovery_of_deployment_id, None);
    Ok(())
}

#[tokio::test]
async fn test_trigger_image_deployment_missing_project_returns_not_found_without_queueing(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping image deployment integration test");
        return Ok(());
    }

    // Arrange
    let test_db = TestDatabase::with_migrations().await?;
    let mut service = create_deployment_service_for_test(test_db.connection_arc());
    let mut queue = MockQueueService::new();
    queue.expect_send().times(0);
    service.queue_service = Arc::new(queue);
    let project_id = i32::MAX;

    // Act: project lookup must precede image validation.
    let result = service
        .trigger_image_deployment(project_id, None, String::new(), None, None)
        .await;

    // Assert
    assert!(matches!(
        result,
        Err(DeploymentError::NotFound(message))
            if message == format!("project {project_id} not found")
    ));
    Ok(())
}

#[tokio::test]
async fn test_trigger_image_deployment_external_project_returns_invalid_input_without_queueing(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping image deployment integration test");
        return Ok(());
    }

    // Arrange
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _) = setup_test_data(&db).await?;
    let mut active_project: projects::ActiveModel = project.clone().into();
    active_project.source_type = Set(temps_entities::source_type::SourceType::External);
    active_project.update(db.as_ref()).await?;
    let mut service = create_deployment_service_for_test(db);
    let mut queue = MockQueueService::new();
    queue.expect_send().times(0);
    service.queue_service = Arc::new(queue);

    // Act: the monitoring-only guard must also precede image validation.
    for image_ref in ["registry.example/app:latest", ""] {
        let result = service
            .trigger_image_deployment(
                project.id,
                Some(environment.id),
                image_ref.to_string(),
                None,
                None,
            )
            .await;

        // Assert
        assert!(matches!(
            result,
            Err(DeploymentError::InvalidInput(message))
                if message == format!(
                    "Project {} is for monitoring only. Configure hosting before deploying.",
                    project.id
                )
        ));
    }
    Ok(())
}

#[tokio::test]
async fn redeploy_environment_uses_affected_deployment_and_target_environment(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, affected, _) = setup_test_deployment(&db).await?;

    let mut affected_active: deployments::ActiveModel = affected.clone().into();
    affected_active.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
        external_image_ref: Some("registry.example/app:known-good".to_string()),
        ..Default::default()
    }));
    affected_active.update(db.as_ref()).await?;

    // A newer failed deployment must never supersede the workload whose
    // container is actually being migrated.
    deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        state: Set("failed".to_string()),
        slug: Set("failed-newer-deployment".to_string()),
        metadata: Set(Some(temps_entities::deployments::DeploymentMetadata {
            external_image_ref: Some("registry.example/app:failed".to_string()),
            ..Default::default()
        })),
        created_at: Set(Utc::now() + chrono::Duration::seconds(1)),
        updated_at: Set(Utc::now() + chrono::Duration::seconds(1)),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;

    let service = create_deployment_service_for_test(db);
    let mut receiver = service.queue_service.subscribe();
    service
        .redeploy_environment(project.id, environment.id, affected.id)
        .await?;

    let job = loop {
        match receiver.recv().await {
            Ok(temps_core::Job::DeployImageRequested(job)) => break job,
            Ok(_) => continue,
            Err(e) => panic!("queue closed before DeployImageRequested arrived: {}", e),
        }
    };
    assert_eq!(job.project_id, project.id);
    assert_eq!(job.target_environment_id, Some(environment.id));
    assert_eq!(job.image_ref, "registry.example/app:known-good");
    assert_eq!(job.recovery_of_deployment_id, None);
    // The queued job finds the digest this workload was running through this id.
    assert_eq!(job.continues_deployment_id, Some(affected.id));
    Ok(())
}

#[tokio::test]
async fn test_redeploy_environment_for_failover_marks_git_job_as_recovery(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping failover git queue marker integration test");
        return Ok(());
    }

    // Arrange
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, deployment, _) = setup_test_deployment(&db).await?;
    let service = create_deployment_service_for_test(db);
    let mut receiver = service.queue_service.subscribe();

    // Act
    service
        .redeploy_environment_for_failover(project.id, environment.id, deployment.id)
        .await?;

    let job = loop {
        match receiver.recv().await {
            Ok(temps_core::Job::GitPushEvent(job)) => break job,
            Ok(_) => continue,
            Err(e) => panic!("queue closed before GitPushEvent arrived: {e}"),
        }
    };

    // Assert
    assert_eq!(job.project_id, project.id);
    assert_eq!(job.target_environment_id, Some(environment.id));
    assert_eq!(job.recovery_of_deployment_id, Some(deployment.id));
    Ok(())
}

#[tokio::test]
async fn test_redeploy_environment_for_failover_marks_image_job_as_recovery(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping failover image queue marker integration test");
        return Ok(());
    }

    // Arrange
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, deployment, _) = setup_test_deployment(&db).await?;
    let mut active: deployments::ActiveModel = deployment.clone().into();
    active.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
        external_image_ref: Some("registry.example/app:known-good".to_string()),
        ..Default::default()
    }));
    active.update(db.as_ref()).await?;

    let service = create_deployment_service_for_test(db);
    let mut receiver = service.queue_service.subscribe();

    // Act
    service
        .redeploy_environment_for_failover(project.id, environment.id, deployment.id)
        .await?;

    let job = loop {
        match receiver.recv().await {
            Ok(temps_core::Job::DeployImageRequested(job)) => break job,
            Ok(_) => continue,
            Err(e) => panic!("queue closed before DeployImageRequested arrived: {e}"),
        }
    };

    // Assert
    assert_eq!(job.project_id, project.id);
    assert_eq!(job.target_environment_id, Some(environment.id));
    assert_eq!(job.image_ref, "registry.example/app:known-good");
    assert_eq!(job.recovery_of_deployment_id, Some(deployment.id));
    // The queued job finds the digest this workload was running through this id.
    assert_eq!(job.continues_deployment_id, Some(deployment.id));
    Ok(())
}

/// Point the service's data directory at `data_dir` so uploaded-source
/// archives can be staged without touching the real one.
fn with_test_data_dir(
    mut service: DeploymentService,
    db: Arc<temps_database::DbConnection>,
    data_dir: &std::path::Path,
) -> Result<DeploymentService, Box<dyn std::error::Error>> {
    let mut config = temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgresql://test_user:test_password@localhost:5432/test_db".to_string(),
        None,
        Some("127.0.0.1:3001".to_string()),
    )?;
    config.data_dir = data_dir.to_path_buf();
    service.config_service = Arc::new(temps_config::ConfigService::new(Arc::new(config), db));
    Ok(service)
}

/// Turn the fixture into an uploaded-source project (no repository) whose
/// deployment records `bundle_path` as its source.
async fn make_uploaded_source(
    db: &temps_database::DbConnection,
    project: &projects::Model,
    deployment: &deployments::Model,
    bundle_path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut active_project: projects::ActiveModel = project.clone().into();
    active_project.repo_owner = Set(String::new());
    active_project.repo_name = Set(String::new());
    active_project.source_type = Set(temps_entities::source_type::SourceType::UploadedSource);
    active_project.update(db).await?;
    let mut active: deployments::ActiveModel = deployment.clone().into();
    active.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
        source_bundle_id: Some(41),
        source_bundle_path: Some(bundle_path.to_string()),
        source_bundle_content_type: Some("application/zip".to_string()),
        deployment_source_type: Some(temps_entities::source_type::SourceType::UploadedSource),
        ..Default::default()
    }));
    active.update(db).await?;
    Ok(())
}

#[tokio::test]
async fn uploaded_source_redeploy_rebuilds_from_the_retained_bundle_not_git(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping uploaded-source redeploy integration test");
        return Ok(());
    }

    // Arrange: an uploaded-source project has no repository, which made
    // drain fail with "Project repo_owner is missing".
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, deployment, _) = setup_test_deployment(&db).await?;
    let bundle_path = "source-bundles/drain-fixture/source.zip";
    make_uploaded_source(db.as_ref(), &project, &deployment, bundle_path).await?;
    let data_dir = tempfile::tempdir()?;
    std::fs::create_dir_all(data_dir.path().join("source-bundles/drain-fixture"))?;
    std::fs::write(data_dir.path().join(bundle_path), b"PK\x05\x06")?;
    let service = with_test_data_dir(
        create_deployment_service_for_test(db.clone()),
        db,
        data_dir.path(),
    )?;
    let mut receiver = service.queue_service.subscribe();

    // Act
    service
        .check_redeployable(project.id, environment.id, deployment.id)
        .await?;
    service
        .redeploy_environment_for_failover(project.id, environment.id, deployment.id)
        .await?;

    // Assert: the bundle lineage is redeployed, not the Git pipeline.
    let job = loop {
        match receiver.recv().await {
            Ok(temps_core::Job::RedeploySourceBundleRequested(job)) => break job,
            Ok(temps_core::Job::GitPushEvent(job)) => {
                panic!("uploaded source was sent down the Git path: {job:?}")
            }
            Ok(_) => continue,
            Err(e) => panic!("queue closed before RedeploySourceBundleRequested arrived: {e}"),
        }
    };
    assert_eq!(job.project_id, project.id);
    assert_eq!(job.environment_id, environment.id);
    assert_eq!(job.source_deployment_id, deployment.id);
    assert_eq!(job.recovery_of_deployment_id, Some(deployment.id));
    Ok(())
}

#[tokio::test]
async fn uploaded_source_redeploy_without_its_archive_is_refused_before_queueing(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping uploaded-source redeploy integration test");
        return Ok(());
    }

    // Arrange: the deployment records a bundle the server no longer has.
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, deployment, _) = setup_test_deployment(&db).await?;
    make_uploaded_source(
        db.as_ref(),
        &project,
        &deployment,
        "source-bundles/drain-fixture/missing.zip",
    )
    .await?;
    let data_dir = tempfile::tempdir()?;
    let mut service = with_test_data_dir(
        create_deployment_service_for_test(db.clone()),
        db,
        data_dir.path(),
    )?;
    let mut queue = MockQueueService::new();
    queue.expect_send().times(0);
    service.queue_service = Arc::new(queue);

    // Act
    let checked = service
        .check_redeployable(project.id, environment.id, deployment.id)
        .await;
    let redeployed = service
        .redeploy_environment(project.id, environment.id, deployment.id)
        .await;

    // Assert: both name the deployment and the missing archive.
    for result in [checked, redeployed] {
        match result {
            Err(DeploymentError::InvalidDeploymentState(message)) => {
                assert!(
                    message.contains(&format!("Deployment {}", deployment.id)),
                    "{message}"
                );
                assert!(message.contains("missing.zip"), "{message}");
                assert!(message.contains("no longer retained"), "{message}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
    Ok(())
}

#[tokio::test]
async fn redeploy_with_no_source_lineage_is_refused_before_queueing(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping redeploy lineage integration test");
        return Ok(());
    }

    // Arrange: no repository, no image, no uploaded bundle.
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, deployment, _) = setup_test_deployment(&db).await?;
    let mut active_project: projects::ActiveModel = project.clone().into();
    active_project.repo_owner = Set(String::new());
    active_project.repo_name = Set(String::new());
    active_project.update(db.as_ref()).await?;
    let mut active: deployments::ActiveModel = deployment.clone().into();
    active.metadata = Set(Some(deployments::DeploymentMetadata::default()));
    active.update(db.as_ref()).await?;
    let mut service = create_deployment_service_for_test(db);
    let mut queue = MockQueueService::new();
    queue.expect_send().times(0);
    service.queue_service = Arc::new(queue);

    // Act
    let result = service
        .check_redeployable(project.id, environment.id, deployment.id)
        .await;

    // Assert
    match result {
        Err(DeploymentError::InvalidDeploymentState(message)) => {
            assert!(message.contains("records no Git repository"), "{message}");
            assert!(message.contains(&project.slug), "{message}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn redeploy_environment_rejects_deployment_from_another_environment(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, deployment, _) = setup_test_deployment(&db).await?;
    let service = create_deployment_service_for_test(db);

    let result = service
        .redeploy_environment(project.id, environment.id + 1, deployment.id)
        .await;

    assert!(matches!(result, Err(DeploymentError::NotFound(_))));
    Ok(())
}

async fn insert_build_outputs(
    db: &temps_database::DbConnection,
    deployment_id: i32,
    outputs: serde_json::Value,
) -> Result<(), Box<dyn std::error::Error>> {
    use temps_entities::{deployment_jobs, types::JobStatus};
    deployment_jobs::ActiveModel {
        deployment_id: Set(deployment_id),
        job_id: Set("build_image".to_string()),
        job_type: Set("BuildImageJob".to_string()),
        name: Set("Build Image".to_string()),
        status: Set(JobStatus::Success),
        log_id: Set(format!("build-{deployment_id}.log")),
        outputs: Set(Some(outputs)),
        ..Default::default()
    }
    .insert(db)
    .await?;
    Ok(())
}

/// A rollback or promotion of a mixed-architecture worker build reuses
/// each architecture's image from the worker that built it, so every
/// replica again runs the image of its own node's architecture. A
/// single-architecture worker build on a control plane that holds its own
/// copy keeps the existing single-tag path, and outputs of another tag are
/// never applied.
#[tokio::test]
async fn rollback_reuses_each_architecture_from_the_worker_that_built_it(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;
    insert_build_outputs(
        &db,
        deployment.id,
        serde_json::json!({
            "image_tag": "app-1:latest",
            "image_id": "sha256:amd",
            "builder_node_id": 4,
            "image_tags_by_platform": {
                "linux/amd64": "app-1:latest",
                "linux/arm64": "app-1:latest-arm64"
            },
            "builder_node_ids_by_platform": { "linux/amd64": 4, "linux/arm64": 5 },
            "image_ids_by_platform": { "linux/amd64": "sha256:amd", "linux/arm64": "sha256:arm" }
        }),
    )
    .await?;
    let service = create_deployment_service_for_test(db.clone());

    let reused = service
        .reused_worker_build(deployment.project_id, deployment.id, "app-1:latest")
        .await?
        .expect("a per-architecture build is always reused from its workers");
    assert_eq!(reused.builder_node_id, Some(4));
    assert_eq!(reused.image_id.as_deref(), Some("sha256:amd"));
    assert_eq!(
        reused.builder_node_ids_by_platform,
        HashMap::from([
            ("linux/amd64".to_string(), 4),
            ("linux/arm64".to_string(), 5)
        ])
    );
    assert_eq!(
        reused
            .image_tags_by_platform
            .get("linux/arm64")
            .map(String::as_str),
        Some("app-1:latest-arm64")
    );
    assert_eq!(
        reused
            .image_ids_by_platform
            .get("linux/arm64")
            .map(String::as_str),
        Some("sha256:arm")
    );
    assert!(service
        .reused_worker_build(deployment.project_id, deployment.id, "app-1:other")
        .await?
        .is_none());
    // Another project's deployment never lends its build to this one.
    assert!(service
        .reused_worker_build(deployment.project_id + 1000, deployment.id, "app-1:latest")
        .await?
        .is_none());
    Ok(())
}

#[tokio::test]
async fn rollback_of_a_single_worker_build_needs_the_workers_only_without_a_local_copy(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;
    insert_build_outputs(
        &db,
        deployment.id,
        serde_json::json!({
            "image_tag": "app-1:latest",
            "image_id": "sha256:arm",
            "builder_node_id": 5,
            "image_tags_by_platform": { "linux/arm64": "app-1:latest" }
        }),
    )
    .await?;

    // Full profile: the control plane copied the image when it was built.
    let full = create_deployment_service_for_test(db.clone());
    full.set_node_scheduler(Arc::new(crate::services::NodeScheduler::new(Arc::new(
        crate::services::NodeService::new(db.clone()),
    ))));
    assert!(full
        .reused_worker_build(deployment.project_id, deployment.id, "app-1:latest")
        .await?
        .is_none());

    // Control-plane profile: there is no local copy, so the worker is the source.
    let control_plane = create_deployment_service_for_test(db.clone());
    control_plane.set_node_scheduler(Arc::new(
        crate::services::NodeScheduler::new(Arc::new(crate::services::NodeService::new(
            db.clone(),
        )))
        .with_local_workloads_enabled(false),
    ));
    let reused = control_plane
        .reused_worker_build(deployment.project_id, deployment.id, "app-1:latest")
        .await?
        .expect("the worker is the only source of the image");
    assert_eq!(reused.builder_node_id, Some(5));
    assert!(!reused.is_per_architecture());
    Ok(())
}

/// A node that reported the image's configuration was not asked to send
/// the image back, so even a full-profile control plane has no copy: the
/// reuse must name the worker and carry the reported ports.
#[tokio::test]
async fn rollback_of_a_build_that_was_not_copied_back_uses_the_worker_and_its_ports(
) -> Result<(), Box<dyn std::error::Error>> {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment) = setup_test_data(&db).await?;
    insert_build_outputs(
        &db,
        deployment.id,
        serde_json::json!({
            "image_tag": "app-1:latest",
            "image_id": "sha256:arm",
            "builder_node_id": 5,
            "image_tags_by_platform": { "linux/arm64": "app-1:latest" },
            "image_config": { "exposed_ports": [8080], "working_dir": "/app" }
        }),
    )
    .await?;
    let full = create_deployment_service_for_test(db.clone());
    full.set_node_scheduler(Arc::new(crate::services::NodeScheduler::new(Arc::new(
        crate::services::NodeService::new(db.clone()),
    ))));

    let reused = full
        .reused_worker_build(deployment.project_id, deployment.id, "app-1:latest")
        .await?
        .expect("the worker is the only holder of an image that was not copied back");

    assert_eq!(reused.builder_node_id, Some(5));
    assert_eq!(
        reused.image_config.map(|config| config.exposed_ports),
        Some(vec![8080])
    );
    Ok(())
}

/// Promotion and rollback build their deploy jobs inline through
/// `configure_reuse_deploy_builder`, not the workflow registry: the
/// destination environment's recording opt-in still reaches the job, so
/// its replacement replicas are recorded (or, with no recorder serving,
/// the deploy says why) exactly as a fresh deployment's would be.
#[tokio::test]
async fn a_reused_image_deploy_keeps_its_environments_recording() {
    use crate::services::egress_recording::RecordedEgress;

    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return;
        }
        Err(error) => panic!("failed to prepare test database: {error}"),
    };
    let db = test_db.connection_arc();
    let (project, environment, _) = setup_test_data(&db).await.expect("test data");
    let service = create_deployment_service_for_test(db.clone());

    let planned = |environment: environments::Model| {
        let service = &service;
        let project = &project;
        async move {
            let builder = crate::jobs::DeployImageJobBuilder::new(
                project.slug.clone(),
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .job_id("deploy".to_string())
            .build_job_id("build".to_string())
            .target(crate::jobs::DeploymentTarget::Docker {
                registry_url: "local".to_string(),
                network: None,
            })
            .service_name(project.slug.clone());
            let job = service
                .configure_reuse_deploy_builder(
                    builder,
                    project,
                    &environment,
                    "nginx:latest",
                    &Default::default(),
                )
                .await
                .expect("an env environment needs no declared secrets")
                .build(Arc::new(MockContainerDeployer::new()))
                .expect("valid deploy job");
            job.config().recorded_egress
        }
    };

    assert_eq!(
        planned(environments::Model {
            egress_recording: false,
            ..environment.clone()
        })
        .await,
        RecordedEgress::Off
    );
    // Recording on, no recorder serving on this host: not silently off.
    assert_eq!(
        planned(environments::Model {
            egress_recording: true,
            ..environment
        })
        .await,
        RecordedEgress::NotServing
    );
}

/// A rollback or promotion that lands on a worker pulls with the login of the
/// project it belongs to.
#[tokio::test]
async fn a_reused_registry_image_is_pulled_with_the_projects_login() {
    use temps_registry_logins::{RegistryCredentialSource, RegistryCredentials};

    struct OneLogin(i32);

    #[async_trait::async_trait]
    impl RegistryCredentialSource for OneLogin {
        async fn credentials(&self, project_id: i32, image: &str) -> Option<RegistryCredentials> {
            (project_id == self.0 && image == "registry.example.com/app:1").then(|| {
                RegistryCredentials {
                    login_id: 1,
                    server_address: "registry.example.com".to_string(),
                    username: "robot".to_string(),
                    password: "s3cret-one".into(),
                }
            })
        }

        async fn credentials_for_builds(&self, _project_id: i32) -> Vec<RegistryCredentials> {
            Vec::new()
        }
    }

    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            return;
        }
        Err(error) => panic!("failed to prepare test database: {error}"),
    };
    let db = test_db.connection_arc();
    let (project, environment, _) = setup_test_data(&db).await.expect("test data");
    let service = DeploymentService {
        registry_logins: Arc::new(OneLogin(project.id)),
        ..create_deployment_service_for_test(db.clone())
    };
    for (image, expected) in [
        ("registry.example.com/app:1", Some("s3cret-one")),
        ("nginx:1", None),
    ] {
        let builder = crate::jobs::DeployImageJobBuilder::new(
            project.slug.clone(),
            temps_core::docker_socket_grant::DeployCaller::Platform,
        )
        .job_id("deploy".to_string())
        .build_job_id("build".to_string())
        .target(crate::jobs::DeploymentTarget::Docker {
            registry_url: "local".to_string(),
            network: None,
        })
        .service_name(project.slug.clone());
        let job = service
            .configure_reuse_deploy_builder(
                builder,
                &project,
                &environment,
                image,
                &Default::default(),
            )
            .await
            .expect("the reused image's job is configured")
            .build(Arc::new(MockContainerDeployer::new()))
            .expect("valid deploy job");
        assert_eq!(
            job.registry_credentials
                .and_then(|login| login.password)
                .as_deref(),
            expected,
            "{image}"
        );
    }
}

/// Set the stop timeout of `environment`, or of its project when
/// `on_project` is true.
async fn configure_stop_timeout(
    db: &Arc<temps_database::DbConnection>,
    environment: &environments::Model,
    seconds: i32,
    on_project: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = temps_entities::deployment_config::DeploymentConfig {
        stop_timeout_seconds: Some(seconds),
        ..Default::default()
    };
    if on_project {
        let project = projects::Entity::find_by_id(environment.project_id)
            .one(db.as_ref())
            .await?
            .ok_or("project row")?;
        let mut active: projects::ActiveModel = project.into();
        active.deployment_config = Set(Some(config));
        active.update(db.as_ref()).await?;
    } else {
        let mut active: environments::ActiveModel = environment.clone().into();
        active.deployment_config = Set(Some(config));
        active.update(db.as_ref()).await?;
    }
    Ok(())
}

/// A deployer that accepts exactly one graceful stop of `container_id`, with
/// `grace`, and nothing else that stops it.
fn deployer_expecting_grace(
    container_id: &str,
    grace: std::time::Duration,
) -> MockContainerDeployer {
    let expected = container_id.to_string();
    let mut deployer = MockContainerDeployer::new();
    deployer.expect_stop_container().never();
    deployer
        .expect_stop_container_with_grace()
        .withf(move |id, given| id == expected && *given == grace)
        .times(1)
        .returning(|_, _| Ok(()));
    deployer
}

/// Workers that drain a long job on SIGTERM: an operator's pause
/// gives them the environment's stop timeout, not Docker's 10 s.
#[tokio::test]
async fn pause_gives_replicas_the_environment_stop_timeout(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping pause stop-timeout integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, environment, deployment, container) = setup_test_deployment(&db).await?;
    configure_stop_timeout(&db, &environment, 600, false).await?;

    let deployer =
        deployer_expecting_grace(&container.container_id, std::time::Duration::from_secs(600));
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));
    service
        .pause_deployment(deployment.project_id, deployment.id)
        .await?;

    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert_eq!(row.status.as_deref(), Some("stopped"));
    Ok(())
}

/// Stopping a deployment drains it like a redeploy does: the project's stop
/// timeout applies when the environment sets none.
#[tokio::test]
async fn teardown_deployment_gives_replicas_the_project_stop_timeout(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping teardown stop-timeout integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, environment, deployment, container) = setup_test_deployment(&db).await?;
    configure_stop_timeout(&db, &environment, 120, true).await?;

    let deployer =
        deployer_expecting_grace(&container.container_id, std::time::Duration::from_secs(120));
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));
    service
        .teardown_deployment(deployment.project_id, deployment.id)
        .await?;

    let deployment = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("deployment row")?;
    assert_eq!(deployment.state, "stopped");
    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert!(row.deleted_at.is_some());
    Ok(())
}

/// A replica that cannot be stopped keeps its live row and fails the
/// teardown, and the deployment is not marked stopped; the other replicas
/// are still stopped and recorded.
#[tokio::test]
async fn teardown_deployment_stops_every_replica_and_reports_a_failed_one(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping teardown partial-failure integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment, container) = setup_test_deployment(&db).await?;
    let mut failing: deployment_containers::ActiveModel = container.clone().into();
    failing.id = sea_orm::ActiveValue::NotSet;
    failing.container_id = Set("container-failing".to_string());
    failing.container_name = Set("container-failing".to_string());
    let failing = failing.insert(db.as_ref()).await?;

    let mut deployer = MockContainerDeployer::new();
    let healthy = container.container_id.clone();
    deployer
        .expect_stop_container_with_grace()
        .withf(move |id, _| id == healthy)
        .times(1)
        .returning(|_, _| Ok(()));
    deployer
        .expect_stop_container_with_grace()
        .withf(|id, _| id == "container-failing")
        .times(1)
        .returning(|_, _| Err(temps_deployer::DeployerError::Other("daemon busy".into())));
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

    let error = service
        .teardown_deployment(deployment.project_id, deployment.id)
        .await
        .expect_err("one replica is still running");
    assert!(error.to_string().contains("container-failing"), "{error}");

    let stopped = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert!(stopped.deleted_at.is_some());
    let still_running = deployment_containers::Entity::find_by_id(failing.id)
        .one(db.as_ref())
        .await?
        .ok_or("failing container row")?;
    assert!(still_running.deleted_at.is_none());
    let deployment = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("deployment row")?;
    assert_ne!(deployment.state, "stopped");
    Ok(())
}

#[tokio::test]
async fn teardown_environment_gives_replicas_the_environment_stop_timeout(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping environment teardown stop-timeout test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, environment, deployment, container) = setup_test_deployment(&db).await?;
    configure_stop_timeout(&db, &environment, 900, false).await?;

    let deployer =
        deployer_expecting_grace(&container.container_id, std::time::Duration::from_secs(900));
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));
    service
        .teardown_environment(deployment.project_id, environment.id)
        .await?;

    let row = deployment_containers::Entity::find_by_id(container.id)
        .one(db.as_ref())
        .await?
        .ok_or("container row")?;
    assert!(row.deleted_at.is_some());
    Ok(())
}

/// Stopping or restarting one container drains it like a redeploy does.
#[tokio::test]
async fn stop_and_restart_container_give_it_the_environment_stop_timeout(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping container stop-timeout integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, _deployment, container) = setup_test_deployment(&db).await?;
    configure_stop_timeout(&db, &environment, 300, false).await?;
    let grace = std::time::Duration::from_secs(300);

    let deployer = deployer_expecting_grace(&container.container_id, grace);
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));
    service
        .stop_container(project.id, environment.id, container.container_id.clone())
        .await?;

    let mut deployer = deployer_expecting_grace(&container.container_id, grace);
    deployer
        .expect_start_container()
        .times(1)
        .returning(|_| Ok(()));
    let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));
    service
        .restart_container(project.id, environment.id, container.container_id.clone())
        .await?;
    Ok(())
}

/// A deployer whose stop of `slow` waits until `release` is notified, and
/// whose stop of anything else answers at once. Everything else is refused:
/// a teardown must not need it.
struct SlowStopDeployer {
    slow: String,
    release: Arc<tokio::sync::Notify>,
}

fn not_used(operation: &str) -> temps_deployer::DeployerError {
    temps_deployer::DeployerError::Other(format!("{operation} is not used by this test"))
}

#[async_trait::async_trait]
impl temps_deployer::ContainerDeployer for SlowStopDeployer {
    async fn exec_in_container(
        &self,
        _: &str,
        _: Vec<String>,
        _: std::time::Duration,
    ) -> Result<temps_deployer::ExecResult, temps_deployer::DeployerError> {
        Err(not_used("exec"))
    }
    async fn deploy_container(
        &self,
        _: temps_deployer::DeployRequest,
    ) -> Result<temps_deployer::DeployResult, temps_deployer::DeployerError> {
        Err(not_used("deploy"))
    }
    async fn start_container(&self, _: &str) -> Result<(), temps_deployer::DeployerError> {
        Err(not_used("start"))
    }
    async fn stop_container(&self, _: &str) -> Result<(), temps_deployer::DeployerError> {
        Err(not_used("a stop without a grace period"))
    }
    async fn stop_container_with_grace(
        &self,
        container_id: &str,
        _: std::time::Duration,
    ) -> Result<(), temps_deployer::DeployerError> {
        if container_id == self.slow {
            self.release.notified().await;
        }
        Ok(())
    }
    async fn pause_container(&self, _: &str) -> Result<(), temps_deployer::DeployerError> {
        Err(not_used("pause"))
    }
    async fn resume_container(&self, _: &str) -> Result<(), temps_deployer::DeployerError> {
        Err(not_used("resume"))
    }
    async fn remove_container(&self, _: &str) -> Result<(), temps_deployer::DeployerError> {
        Err(not_used("remove"))
    }
    async fn get_container_info(
        &self,
        _: &str,
    ) -> Result<temps_deployer::ContainerInfo, temps_deployer::DeployerError> {
        Err(not_used("info"))
    }
    async fn get_container_stats(
        &self,
        _: &str,
    ) -> Result<temps_deployer::ContainerStats, temps_deployer::DeployerError> {
        Err(not_used("stats"))
    }
    async fn list_containers(
        &self,
    ) -> Result<Vec<temps_deployer::ContainerInfo>, temps_deployer::DeployerError> {
        Err(not_used("list"))
    }
    async fn get_container_logs(&self, _: &str) -> Result<String, temps_deployer::DeployerError> {
        Err(not_used("logs"))
    }
    async fn stream_container_logs(
        &self,
        _: &str,
    ) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, temps_deployer::DeployerError>
    {
        Err(not_used("log stream"))
    }
    async fn image_exists(&self, _: &str) -> Result<bool, temps_deployer::DeployerError> {
        Err(not_used("image lookup"))
    }
}

/// While one replica drains for its whole stop timeout, a replica that has
/// already stopped is recorded as stopped, so the health monitor does not
/// read its exit as a crash.
#[tokio::test]
async fn teardown_records_each_replica_as_soon_as_it_stops(
) -> Result<(), Box<dyn std::error::Error>> {
    if !database_integration_tests_available().await {
        eprintln!("Docker unavailable; skipping incremental teardown integration test");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (_project, _environment, deployment, fast) = setup_test_deployment(&db).await?;
    let mut slow: deployment_containers::ActiveModel = fast.clone().into();
    slow.id = sea_orm::ActiveValue::NotSet;
    slow.container_id = Set("container-draining".to_string());
    slow.container_name = Set("container-draining".to_string());
    let slow = slow.insert(db.as_ref()).await?;

    let release = Arc::new(tokio::sync::Notify::new());
    let deployer = SlowStopDeployer {
        slow: slow.container_id.clone(),
        release: release.clone(),
    };
    let service = Arc::new(create_cleanup_service_for_test(
        db.clone(),
        Arc::new(deployer),
    ));
    let teardown = tokio::spawn({
        let service = service.clone();
        let (project_id, deployment_id) = (deployment.project_id, deployment.id);
        async move { service.teardown_deployment(project_id, deployment_id).await }
    });

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let row = deployment_containers::Entity::find_by_id(fast.id)
            .one(db.as_ref())
            .await?
            .ok_or("fast container row")?;
        if row.deleted_at.is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the replica that stopped was not recorded while the other one drained"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        !teardown.is_finished(),
        "the draining replica is still stopping"
    );
    let draining = deployment_containers::Entity::find_by_id(slow.id)
        .one(db.as_ref())
        .await?
        .ok_or("draining container row")?;
    assert!(draining.deleted_at.is_none());

    release.notify_one();
    teardown.await??;
    let deployment = deployments::Entity::find_by_id(deployment.id)
        .one(db.as_ref())
        .await?
        .ok_or("deployment row")?;
    assert_eq!(deployment.state, "stopped");
    Ok(())
}

/// ADR-135: the service is the execution site for `container_exec`. While
/// this server's host policy denies it, the exec operations are never handed
/// out, for the local Docker or for any worker; without the policy the same
/// call gets past it (and fails, or not, for its own reasons).
#[tokio::test]
async fn the_exec_operations_are_refused_by_the_service_while_the_host_policy_denies_them() {
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let mut service = create_deployment_service_for_test(db);
    service.host_policy = temps_host_policy::LocalHostPolicy::control_plane(Arc::new(
        temps_host_policy::HostPolicy::from_denials(
            [temps_host_policy::HostCapability::ContainerExec],
            temps_host_policy::ComposePins::default(),
        ),
    ));
    for node in [None, Some(4)] {
        let refusal = match service.container_exec_operations(node).await {
            Err(error) => error,
            Ok(_) => panic!("exec operations handed out on node {node:?}"),
        };
        assert!(
            matches!(
                &refusal,
                DeploymentError::HostPolicyDenied { source }
                    if source.capability == temps_host_policy::HostCapability::ContainerExec
                        && source.node == "control-plane"
            ),
            "{refusal}"
        );
    }

    service.host_policy = temps_host_policy::LocalHostPolicy::unrestricted();
    for node in [None, Some(4)] {
        if let Err(error) = service.container_exec_operations(node).await {
            assert!(
                !matches!(error, DeploymentError::HostPolicyDenied { .. }),
                "refused on node {node:?} without a host policy: {error}"
            );
        }
    }
}

mod reuse_failure_fallback;
