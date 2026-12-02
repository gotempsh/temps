// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The sandbox data network: which containers join it.

use super::*;
use crate::services::sandbox_service::tests::preview_test_service_with_db;
use sea_orm::{DatabaseBackend, MockDatabase};
use std::sync::Mutex;
use temps_agent_core::error::AgentError;
use temps_core::{SandboxRuntimeCredentialsError, SandboxScope};
use temps_sandbox_providers::{
    KillSignal, SandboxBackend, SandboxCreateConfig, SandboxExecResult, SandboxHandle,
    SandboxProvider,
};

const SANDBOX: &str = "sbx_deadbeef01234567";
const PROJECT: i32 = 42;
const S3_SERVICE: i32 = 11;
const POSTGRES_SERVICE: i32 = 12;
/// A service no engine covers: a MinIO-backed S3 service, a `kv`, a service
/// on another node.
const UNCOVERED_SERVICE: i32 = 13;
const DELETED_SERVICE: i32 = 14;
const BROKEN_SERVICE: i32 = 15;

/// Answers as `ExternalServiceManager` does for the services above, naming
/// containers the way each engine does. The values are placeholders, never
/// real credentials.
struct FakeCredentials;

#[async_trait::async_trait]
impl temps_core::SandboxRuntimeCredentialsProvider for FakeCredentials {
    async fn issue(
        &self,
        service_id: i32,
        _project_id: i32,
        _environment_id: i32,
    ) -> Result<HashMap<String, String>, SandboxRuntimeCredentialsError> {
        Err(SandboxRuntimeCredentialsError::ServiceNotFound { service_id })
    }

    async fn sandbox_access_containers(
        &self,
        service_id: i32,
    ) -> Result<Vec<String>, SandboxRuntimeCredentialsError> {
        match service_id {
            S3_SERVICE => Ok(vec!["rustfs-files".to_string()]),
            POSTGRES_SERVICE => Ok(vec!["postgres-main".to_string()]),
            UNCOVERED_SERVICE => Ok(Vec::new()),
            BROKEN_SERVICE => Err(SandboxRuntimeCredentialsError::Provider {
                service_id,
                reason: "parameters could not be decrypted".to_string(),
            }),
            _ => Err(SandboxRuntimeCredentialsError::ServiceNotFound { service_id }),
        }
    }

    async fn issue_for_sandbox(
        &self,
        service_id: i32,
        _scope: &SandboxScope,
    ) -> Result<HashMap<String, String>, SandboxRuntimeCredentialsError> {
        match service_id {
            S3_SERVICE => Ok(HashMap::from([
                (
                    "S3_ENDPOINT".to_string(),
                    "http://rustfs-files:9000".to_string(),
                ),
                ("S3_ACCESS_KEY".to_string(), "placeholder".to_string()),
            ])),
            _ => Err(SandboxRuntimeCredentialsError::ServiceNotFound { service_id }),
        }
    }
}

/// Each data network configured, with the containers it was given.
type NetworkLog = Arc<Mutex<Vec<(String, Vec<String>)>>>;

/// A provider that records the containers each data network is given.
#[derive(Default)]
struct RecordingProvider {
    networks: NetworkLog,
}

fn handle_for(name: &str) -> SandboxHandle {
    SandboxHandle {
        node_id: None,
        sandbox_id: format!("docker-id-{name}"),
        sandbox_name: name.to_string(),
        work_dir: PathBuf::from("/workspace"),
        backend: SandboxBackend::Docker,
        image: String::new(),
        conditions: Vec::new(),
    }
}

#[async_trait::async_trait]
impl SandboxProvider for RecordingProvider {
    async fn create(&self, _config: SandboxCreateConfig) -> Result<SandboxHandle, AgentError> {
        Err(AgentError::Validation {
            message: "not exercised: create".to_string(),
        })
    }

    async fn exec(
        &self,
        handle: &SandboxHandle,
        _command: Vec<String>,
        _environment: HashMap<String, String>,
        _on_output: Option<temps_agent_core::OnEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        Err(AgentError::Validation {
            message: format!("not exercised: exec in {}", handle.sandbox_name),
        })
    }

    async fn configure_application_network(
        &self,
        _handle: &SandboxHandle,
        network_name: &str,
        service_containers: &[String],
    ) -> Result<(), AgentError> {
        self.networks
            .lock()
            .expect("network log")
            .push((network_name.to_string(), service_containers.to_vec()));
        Ok(())
    }

    async fn is_alive(&self, _handle: &SandboxHandle) -> Result<bool, AgentError> {
        Ok(true)
    }

    async fn write_file(
        &self,
        _handle: &SandboxHandle,
        _path: &str,
        _contents: &[u8],
        _mode: u32,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn read_file(&self, _handle: &SandboxHandle, _path: &str) -> Result<Vec<u8>, AgentError> {
        Ok(Vec::new())
    }

    async fn write_directory(
        &self,
        _handle: &SandboxHandle,
        _local_dir: &Path,
        _target_path: &str,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn kill_processes(
        &self,
        _handle: &SandboxHandle,
        _pattern: &str,
        _signal: KillSignal,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn destroy(&self, _handle: &SandboxHandle, _purge: bool) -> Result<(), AgentError> {
        Ok(())
    }

    async fn recover(&self, _run_id: i32) -> Result<Option<SandboxHandle>, AgentError> {
        Ok(None)
    }

    async fn recover_by_name(
        &self,
        container_name: &str,
    ) -> Result<Option<SandboxHandle>, AgentError> {
        Ok(Some(handle_for(container_name)))
    }

    fn name(&self) -> &str {
        "recording"
    }

    async fn is_available(&self) -> bool {
        true
    }

    async fn image_status(&self) -> Result<(bool, String), AgentError> {
        Ok((true, String::new()))
    }

    async fn rebuild_image(&self) -> Result<String, AgentError> {
        Ok(String::new())
    }
}

/// A sandbox service over `db` with the fake credentials and a provider
/// whose network log is returned.
fn service_with(db: Arc<sea_orm::DatabaseConnection>) -> (SandboxService, NetworkLog) {
    let provider = RecordingProvider::default();
    let networks = provider.networks.clone();
    let mut service =
        preview_test_service_with_db(db).with_runtime_credentials(Arc::new(FakeCredentials));
    service.registry = Arc::new(StandaloneSandboxRegistry::local_only(
        Arc::new(provider) as Arc<dyn SandboxProvider>
    ));
    (service, networks)
}

fn link(id: i32, project_id: i32, service_id: i32) -> project_services::Model {
    let now = Utc::now();
    project_services::Model {
        id,
        project_id,
        service_id,
        database_provisioning_mode: "shared".to_string(),
        custom_database_name: None,
        env_aliases: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    }
}

fn sandbox_row() -> sandboxes::Model {
    let now = Utc::now();
    sandboxes::Model {
        id: 7,
        node_id: None,
        public_id: SANDBOX.to_string(),
        user_id: Some(1),
        agent_run_id: None,
        name: "sbx-7".to_string(),
        status: "running".to_string(),
        image: None,
        work_dir: "/workspace".to_string(),
        timeout_secs: 3600,
        metadata: None,
        backend: None,
        created_at: now,
        last_activity_at: now,
        expires_at: now,
        preview_password_hash: None,
        preview_password_hint: None,
        preview_access: Default::default(),
        preview_allowed_cidrs: Vec::new(),
        egress_policy: Default::default(),
        egress_recording: false,
        lifecycle: "ephemeral".to_string(),
        project_id: Some(PROJECT),
        source_repo_url: None,
    }
}

fn production(project_id: i32) -> environments::Model {
    let now = Utc::now();
    environments::Model {
        id: 3,
        name: "production".to_string(),
        slug: "production".to_string(),
        subdomain: format!("production-{project_id}"),
        last_deployment: None,
        host: String::new(),
        upstreams: Default::default(),
        created_at: now,
        updated_at: now,
        project_id,
        current_deployment_id: None,
        branch: None,
        deleted_at: None,
        deployment_config: None,
        is_preview: false,
        protected: false,
        sleeping: false,
        attack_mode: None,
        shield_mode: None,
        shield_exempt_paths: Default::default(),
        force_https: None,
        last_activity_at: None,
        ingress_mode: Default::default(),
        egress_recording: false,
        workload_mode: Default::default(),
    }
}

#[tokio::test]
async fn a_project_s3_service_puts_its_storage_container_on_the_data_network() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                link(1, PROJECT, S3_SERVICE),
                link(2, PROJECT, POSTGRES_SERVICE),
                link(3, PROJECT, UNCOVERED_SERVICE),
                link(4, PROJECT, DELETED_SERVICE),
                // The same service linked through a second project.
                link(5, PROJECT + 1, S3_SERVICE),
            ]])
            .into_connection(),
    );
    let (service, _) = service_with(db);

    let containers = service
        .application_data_service_containers(&[PROJECT, PROJECT + 1])
        .await
        .expect("every linked service resolves");

    assert_eq!(
        containers,
        vec!["postgres-main".to_string(), "rustfs-files".to_string()],
        "the S3 service's storage container joins next to the database; a service no \
         engine covers and one deleted since contribute nothing"
    );
}

#[tokio::test]
async fn a_service_whose_containers_cannot_be_resolved_fails_closed_naming_it() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                link(1, PROJECT, S3_SERVICE),
                link(2, PROJECT, BROKEN_SERVICE),
            ]])
            .into_connection(),
    );
    let (service, _) = service_with(db);

    let error = service
        .application_data_service_count(&[PROJECT])
        .await
        .expect_err("an unresolved service must not be silently left off");

    match &error {
        SandboxError::DataNetworkServiceUnresolved {
            project_ids,
            service_id,
            reason,
        } => {
            assert_eq!(project_ids, &vec![PROJECT]);
            assert_eq!(*service_id, BROKEN_SERVICE);
            assert!(reason.contains("decrypted"), "{reason}");
        }
        other => panic!("expected DataNetworkServiceUnresolved, got {other:?}"),
    }
    assert!(error.to_string().contains("service 15"), "{error}");
}

#[tokio::test]
async fn runtime_environment_joins_the_s3_container_its_credentials_name() {
    let row = sandbox_row();
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            // `runtime_environment`, then `synchronize_data_network` before
            // and after taking the workspace lock.
            .append_query_results([vec![row.clone()]])
            .append_query_results([vec![row.clone()]])
            .append_query_results([vec![row]])
            // The project's topology for the data network.
            .append_query_results([vec![link(1, PROJECT, S3_SERVICE)]])
            .append_query_results([vec![production(PROJECT)]])
            // The same links for issuing the variables.
            .append_query_results([vec![link(1, PROJECT, S3_SERVICE)]])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    let variables = service
        .runtime_environment(1, SANDBOX)
        .await
        .expect("the S3 service's variables are issued");

    assert_eq!(
        *networks.lock().expect("network log"),
        vec![(
            "temps-sandbox-data-deadbeef01234567".to_string(),
            vec!["rustfs-files".to_string()],
        )],
        "the credentials' host must be on the sandbox's data network"
    );
    assert_eq!(
        variables.get("S3_ENDPOINT").map(String::as_str),
        Some("http://rustfs-files:9000")
    );
}
