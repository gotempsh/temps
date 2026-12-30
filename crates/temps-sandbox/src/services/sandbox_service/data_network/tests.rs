// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The sandbox data network: which containers join it, and the `NO_PROXY`
//! that lets a sandbox's clients dial them directly.

use super::*;
use crate::services::sandbox_service::tests::preview_test_service_with_db;
use sea_orm::{DatabaseBackend, MockDatabase};
use std::sync::Mutex;
use temps_agent_core::error::AgentError;
use temps_core::{SandboxRuntimeCredentialsError, SandboxScope};
use temps_entities::{external_services, service_members};
use temps_sandbox_providers::{
    KillSignal, SandboxBackend, SandboxCreateConfig, SandboxExecResult, SandboxHandle,
    SandboxProvider,
};

const SANDBOX: &str = "sbx_deadbeef01234567";
const PROJECT: i32 = 42;
const S3_SERVICE: i32 = 11;
const POSTGRES_SERVICE: i32 = 12;
/// A service no engine covers and nothing stored names: a `kv`, a MinIO-backed
/// S3 service without a stored container name.
const UNCOVERED_SERVICE: i32 = 13;
const DELETED_SERVICE: i32 = 14;
const BROKEN_SERVICE: i32 = 15;
/// A legacy MinIO service with its container name stored.
const MINIO_SERVICE: i32 = 16;
/// An S3 service whose name has a dot.
const DOTTED_SERVICE: i32 = 18;
/// A service on another node.
const REMOTE_SERVICE: i32 = 17;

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
            DOTTED_SERVICE => Ok(vec!["rustfs-files.prod".to_string()]),
            POSTGRES_SERVICE => Err(SandboxRuntimeCredentialsError::Provider {
                service_id,
                reason: "a service named from storage must not be asked".to_string(),
            }),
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
            DOTTED_SERVICE => Ok(HashMap::from([(
                "S3_ENDPOINT".to_string(),
                format!(
                    "http://{}:9000",
                    temps_core::sandbox_host_name("rustfs-files.prod")
                ),
            )])),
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
    /// Docker refuses every network change.
    fail_network: bool,
    /// No sandbox has a data network yet.
    no_network: bool,
    /// The containers on each data network.
    attached: Vec<String>,
    /// The compute is not running.
    down: bool,
    /// The liveness check fails.
    unknown: bool,
    stops: Arc<std::sync::atomic::AtomicUsize>,
    /// A start announces itself on the first and completes on the second.
    slow_start: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    /// A start that brings the compute up still reports an error.
    fail_start: bool,
    /// The provider cannot stop the compute.
    fail_stop: bool,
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

    async fn application_network_containers(
        &self,
        _handle: &SandboxHandle,
        _network_name: &str,
    ) -> Result<Option<Vec<String>>, AgentError> {
        Ok((!self.no_network).then(|| self.attached.clone()))
    }

    async fn configure_application_network(
        &self,
        _handle: &SandboxHandle,
        network_name: &str,
        service_containers: &[String],
    ) -> Result<(), AgentError> {
        if self.fail_network {
            return Err(AgentError::Validation {
                message: format!("network {network_name} could not be changed"),
            });
        }
        self.networks
            .lock()
            .expect("network log")
            .push((network_name.to_string(), service_containers.to_vec()));
        Ok(())
    }

    async fn is_alive(&self, _handle: &SandboxHandle) -> Result<bool, AgentError> {
        if self.unknown {
            return Err(AgentError::Validation {
                message: "liveness check failed".to_string(),
            });
        }
        Ok(!self.down)
    }

    async fn start(&self, handle: &SandboxHandle) -> Result<(), AgentError> {
        if let Some((started, finish)) = &self.slow_start {
            started.notify_one();
            finish.notified().await;
        }
        if self.fail_start {
            return Err(AgentError::SandboxExecFailed {
                run_id: 0,
                sandbox_id: handle.sandbox_id.clone(),
                reason: "connection lost while starting".to_string(),
            });
        }
        Ok(())
    }

    async fn stop(&self, _handle: &SandboxHandle) -> Result<(), AgentError> {
        self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail_stop {
            return Err(AgentError::Validation {
                message: "compute could not be stopped".to_string(),
            });
        }
        Ok(())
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
    service_with_provider(db, RecordingProvider::default())
}

fn service_with_provider(
    db: Arc<sea_orm::DatabaseConnection>,
    provider: RecordingProvider,
) -> (SandboxService, NetworkLog) {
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

fn service(id: i32, name: &str, service_type: &str) -> external_services::Model {
    let now = Utc::now();
    external_services::Model {
        id,
        name: name.to_string(),
        service_type: service_type.to_string(),
        version: None,
        status: "running".to_string(),
        created_at: now,
        updated_at: now,
        slug: None,
        config: None,
        node_id: None,
        topology: "standalone".to_string(),
        error_message: None,
        health_status: None,
        last_health_check_at: None,
        last_health_error: None,
        consecutive_health_failures: 0,
        health_metadata: None,
        metrics_enabled: false,
        default_backup_provisioned: false,
        container_name: None,
        created_by_user_id: None,
        continuous_archive_s3_source_id: None,
        continuous_archive_pinned_at: None,
        workload_mode: Default::default(),
        log_ingest_lines_per_sec: None,
        log_ingest_kib_per_sec: None,
        healthcheck_interval_secs: None,
        healthcheck_start_interval_secs: None,
        healthcheck_start_period_secs: None,
        healthcheck_timeout_secs: None,
        healthcheck_retries: None,
        claim_token: None,
        claim_heartbeat_at: None,
        requested_members: None,
    }
}

fn s3_service() -> external_services::Model {
    service(S3_SERVICE, "files", "s3")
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
        public_access: Default::default(),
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
        credential_delivery: Default::default(),
        workload_mode: Default::default(),
    }
}

#[tokio::test]
async fn a_project_s3_service_puts_its_storage_container_on_the_data_network() {
    let mut minio = service(MINIO_SERVICE, "legacy", "minio");
    minio.container_name = Some("minio-legacy".to_string());
    let mut remote = service(REMOTE_SERVICE, "far", "postgres");
    remote.node_id = Some(3);
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                link(1, PROJECT, S3_SERVICE),
                link(2, PROJECT, POSTGRES_SERVICE),
                link(3, PROJECT, UNCOVERED_SERVICE),
                link(4, PROJECT, MINIO_SERVICE),
                link(5, PROJECT, REMOTE_SERVICE),
                // The same service linked through a second project.
                link(6, PROJECT + 1, S3_SERVICE),
            ]])
            .append_query_results([vec![
                s3_service(),
                service(POSTGRES_SERVICE, "main", "postgres"),
                service(UNCOVERED_SERVICE, "cache", "kv"),
                minio,
                remote,
            ]])
            .append_query_results([Vec::<service_members::Model>::new()])
            .into_connection(),
    );
    let (service, _) = service_with(db);

    let containers = service
        .application_data_service_containers(&[PROJECT, PROJECT + 1])
        .await
        .expect("every linked service resolves");

    assert_eq!(
        containers,
        vec![
            "minio-legacy".to_string(),
            "postgres-main".to_string(),
            "rustfs-files".to_string(),
        ],
        "the S3 service's storage container joins next to the database, which is named \
         from storage without asking its engine; a legacy MinIO container stays; a type \
         nothing names and a service on another node contribute nothing"
    );
}

#[tokio::test]
async fn a_service_deleted_while_it_is_resolved_is_left_off() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                link(1, PROJECT, S3_SERVICE),
                link(2, PROJECT, DELETED_SERVICE),
            ]])
            .append_query_results([vec![s3_service(), service(DELETED_SERVICE, "gone", "s3")]])
            .append_query_results([Vec::<service_members::Model>::new()])
            // The engine failed on it: the row is gone by now.
            .append_query_results([Vec::<external_services::Model>::new()])
            .into_connection(),
    );
    let (service, _) = service_with(db);

    let containers = service
        .application_data_service_containers(&[PROJECT])
        .await
        .expect("a deletion racing the lookup must not fail, and so quarantine, the workspace");

    assert_eq!(containers, vec!["rustfs-files".to_string()]);
}

#[tokio::test]
async fn a_failed_lookup_of_a_service_that_still_exists_fails_instead_of_detaching_it() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                link(1, PROJECT, S3_SERVICE),
                link(2, PROJECT, BROKEN_SERVICE),
            ]])
            .append_query_results([vec![s3_service(), service(BROKEN_SERVICE, "broken", "s3")]])
            .append_query_results([Vec::<service_members::Model>::new()])
            // The engine failed on it, but it is still there.
            .append_query_results([vec![service(BROKEN_SERVICE, "broken", "s3")]])
            .into_connection(),
    );
    let (service, _) = service_with(db);

    let error = service
        .application_data_service_count(&[PROJECT])
        .await
        .expect_err("a partial list would detach a container that is still linked");

    match &error {
        SandboxError::Unavailable { reason } => {
            assert!(reason.contains("service 15"), "{reason}");
            assert!(reason.contains("[42]"), "{reason}");
            assert!(reason.contains("decrypted"), "{reason}");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

#[tokio::test]
async fn runtime_environment_joins_the_s3_container_and_lets_clients_bypass_the_proxy() {
    let row = sandbox_row();
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            // `runtime_environment`, then `synchronize_data_network` before
            // and after taking the workspace lock.
            .append_query_results([vec![row.clone()]])
            .append_query_results([vec![row.clone()]])
            .append_query_results([vec![row]])
            // Not recorded as joined yet: recorded before it is attached.
            .append_query_results([Vec::<sandbox_events::Model>::new()])
            .append_query_results([vec![joined_event()]])
            // The project's topology for the data network.
            .append_query_results([vec![link(1, PROJECT, S3_SERVICE)]])
            .append_query_results([vec![s3_service()]])
            .append_query_results([Vec::<service_members::Model>::new()])
            // Nothing linked to the sandbox itself.
            .append_query_results([Vec::<sandbox_services::Model>::new()])
            .append_query_results([vec![production(PROJECT)]])
            // The same links for issuing the variables.
            .append_query_results([vec![link(1, PROJECT, S3_SERVICE)]])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    let variables = service
        .runtime_environment(1, SANDBOX, Some(PROJECT))
        .await
        .expect("the S3 service's variables are issued")
        .variables;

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
    let expected = "localhost,127.0.0.1,::1,temps-sandbox-egress-proxy,rustfs-files";
    assert_eq!(
        variables.get("NO_PROXY").map(String::as_str),
        Some(expected)
    );
    assert_eq!(
        variables.get("no_proxy").map(String::as_str),
        Some(expected)
    );
}

/// Keeps what was audited, then fails when `broken`.
#[derive(Default)]
struct RecordingAudit {
    records: Mutex<Vec<(String, String)>>,
    broken: bool,
}

#[async_trait::async_trait]
impl temps_core::AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.records
            .lock()
            .expect("audit log")
            .push((operation.operation_type(), operation.serialize()?));
        if self.broken {
            return Err(temps_core::AuditError::write(
                operation.operation_type(),
                "the audit store is down",
            ));
        }
        Ok(())
    }
}

struct AllowSensitiveActions;

#[async_trait::async_trait]
impl temps_core::SensitiveActionAuthorizer for AllowSensitiveActions {
    async fn authorize(
        &self,
        _action: &temps_core::SensitiveAction,
        _principal: &temps_core::SensitiveActionPrincipal,
    ) -> Result<temps_core::SensitiveActionDecision, temps_core::SensitiveActionAuthorizationError>
    {
        Ok(temps_core::SensitiveActionDecision::Allow)
    }
}

async fn request_runtime_environment(
    service: Arc<SandboxService>,
    audit: Arc<RecordingAudit>,
) -> axum::response::Response {
    use tower::ServiceExt;

    let state = Arc::new(crate::handlers::SandboxAppState {
        image_preparation: crate::services::sandbox_service::tests::image_preparation_for(&service),
        sandbox_service: service,
        snapshot_service: None,
        project_access_checker: None,
        audit_service: Some(audit),
        sensitive_action_authorizer: Arc::new(AllowSensitiveActions),
    });
    let now = Utc::now();
    let owner = temps_entities::users::Model {
        id: 1,
        name: "Sandbox Owner".to_string(),
        email: "owner@example.com".to_string(),
        password_hash: None,
        email_verified: true,
        email_verification_token: None,
        email_verification_expires: None,
        password_reset_token: None,
        password_reset_expires: None,
        must_change_password: false,
        deleted_at: None,
        mfa_secret: None,
        mfa_enabled: false,
        mfa_recovery_codes: None,
        oidc_subject: None,
        oidc_provider_id: None,
        created_at: now,
        updated_at: now,
    };
    crate::handlers::configure_routes()
        .with_state(state)
        .layer(axum::Extension(temps_core::RequestMetadata {
            ip_address: "198.51.100.4".to_string(),
            user_agent: "test".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        }))
        .layer(axum::Extension(
            temps_auth::AuthContext::new_persisted_session(owner, temps_auth::Role::Admin, 9),
        ))
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("/v1/sandboxes/{SANDBOX}/runtime-environment"))
                .body(axum::body::Body::empty())
                .expect("request"),
        )
        .await
        .expect("response")
}

/// The route hands out credentials, so it leaves a record of who got which
/// variables, without a value, whether or not the record can be written.
#[tokio::test]
async fn issuing_runtime_credentials_is_audited_by_variable_name() {
    for broken in [false, true] {
        let row = sandbox_row();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // The handler's own lookup, then what `runtime_environment` reads.
                .append_query_results([
                    vec![row.clone()],
                    vec![row.clone()],
                    vec![row.clone()],
                    vec![row],
                ])
                .append_query_results([Vec::<sandbox_events::Model>::new()])
                .append_query_results([vec![joined_event()]])
                .append_query_results([vec![link(1, PROJECT, S3_SERVICE)]])
                .append_query_results([vec![s3_service()]])
                .append_query_results([Vec::<service_members::Model>::new()])
                .append_query_results([Vec::<sandbox_services::Model>::new()])
                .append_query_results([vec![production(PROJECT)]])
                .append_query_results([vec![link(1, PROJECT, S3_SERVICE)]])
                .into_connection(),
        );
        let service = Arc::new(service_with(db).0);
        let audit = Arc::new(RecordingAudit {
            broken,
            ..Default::default()
        });
        let response = request_runtime_environment(service, audit.clone()).await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        let records = audit.records.lock().expect("audit log");
        let [(operation, body)] = records.as_slice() else {
            panic!("expected one record, got {records:?}");
        };
        assert_eq!(operation, "SANDBOX_RUNTIME_CREDENTIALS_ISSUED");
        assert!(!body.contains("placeholder"), "a value leaked: {body}");
        assert!(!body.contains("rustfs-files"), "a value leaked: {body}");
        let recorded: serde_json::Value = serde_json::from_str(body).expect("json");
        assert_eq!(recorded["context"]["user_id"], 1);
        assert_eq!(recorded["sandbox_id"], SANDBOX);
        assert_eq!(recorded["project_id"], PROJECT);
        assert_eq!(
            recorded["variable_names"],
            serde_json::json!(["NO_PROXY", "S3_ACCESS_KEY", "S3_ENDPOINT", "no_proxy"])
        );
    }
}

/// The sandbox moves to another project after the caller was authorized for the
/// first: nothing is issued, joined or recorded. It is seen when the service
/// reads the sandbox, or only once its lock is held.
#[tokio::test]
async fn runtime_credentials_are_not_issued_for_a_project_that_was_not_authorized() {
    for reads_before_the_move in [1, 3] {
        let mut moved = sandbox_row();
        moved.project_id = Some(PROJECT + 1);
        let mut reads = vec![vec![sandbox_row()]; reads_before_the_move];
        reads.push(vec![moved]);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(reads)
                .into_connection(),
        );
        let (service, networks) = service_with(db);
        let audit = Arc::new(RecordingAudit::default());
        let response = request_runtime_environment(Arc::new(service), audit.clone()).await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::CONFLICT,
            "moved after {reads_before_the_move} read(s)"
        );
        assert!(networks.lock().expect("network log").is_empty());
        assert!(audit.records.lock().expect("audit log").is_empty());
    }
}

#[test]
fn no_proxy_adds_the_joined_containers_to_the_sandbox_defaults() {
    let mut variables = HashMap::new();
    bypass_proxy_for_data_services(
        &mut variables,
        &["postgres-main".to_string(), "rustfs-files".to_string()],
    );
    let expected = format!("{SANDBOX_NO_PROXY},postgres-main,rustfs-files");
    assert_eq!(variables.get("NO_PROXY"), Some(&expected));
    assert_eq!(variables.get("no_proxy"), Some(&expected));
}

#[test]
fn no_proxy_is_left_alone_when_nothing_joined_the_network() {
    let mut variables = HashMap::from([("S3_BUCKET".to_string(), "bucket".to_string())]);
    bypass_proxy_for_data_services(&mut variables, &[]);
    assert!(!variables.contains_key("NO_PROXY"));
    assert!(!variables.contains_key("no_proxy"));
}

#[test]
fn no_proxy_keeps_entries_a_service_issued_without_duplicates() {
    let mut variables = HashMap::from([(
        "NO_PROXY".to_string(),
        "internal.example,localhost".to_string(),
    )]);
    bypass_proxy_for_data_services(&mut variables, &["rustfs-files".to_string()]);
    let expected = format!("{SANDBOX_NO_PROXY},internal.example,rustfs-files");
    assert_eq!(variables.get("NO_PROXY"), Some(&expected));
    assert_eq!(
        variables.get("no_proxy"),
        Some(&expected),
        "both spellings get the same list"
    );
}

#[test]
fn no_proxy_never_takes_a_name_that_would_widen_it() {
    let mut variables = HashMap::new();
    bypass_proxy_for_data_services(
        &mut variables,
        &[
            "*".to_string(),
            "a,b".to_string(),
            ".example".to_string(),
            String::new(),
        ],
    );
    assert!(
        !variables.contains_key("NO_PROXY"),
        "a wildcard, a list or a domain suffix would let other destinations skip the proxy"
    );
}

#[tokio::test]
async fn scoped_variables_of_an_s3_linked_sandbox_let_clients_bypass_the_proxy() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![sandbox_row()]])
            .append_query_results([vec![temps_entities::sandbox_services::Model {
                id: 1,
                sandbox_id: 7,
                service_id: S3_SERVICE,
                project_id: Some(PROJECT),
                created_by: Some(1),
                created_at: Utc::now(),
            }]])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    let runtime = service
        .scoped_runtime_variables(1, SANDBOX)
        .await
        .expect("the linked S3 service's variables are issued");

    assert_eq!(runtime.connected_service_ids, vec![S3_SERVICE]);
    assert!(
        networks.lock().expect("network log").is_empty(),
        "reading the variables does not touch the network"
    );
    let expected = format!("{SANDBOX_NO_PROXY},rustfs-files");
    assert_eq!(runtime.variables.get("NO_PROXY"), Some(&expected));
    assert_eq!(runtime.variables.get("no_proxy"), Some(&expected));
}

#[test]
fn no_proxy_keeps_a_standalone_wildcard_as_the_whole_value() {
    let mut variables = HashMap::from([("no_proxy".to_string(), "*".to_string())]);
    bypass_proxy_for_data_services(&mut variables, &["rustfs-files".to_string()]);
    assert_eq!(variables.get("NO_PROXY").map(String::as_str), Some("*"));
    assert_eq!(variables.get("no_proxy").map(String::as_str), Some("*"));
}

#[test]
fn no_proxy_does_not_promote_a_wildcard_inside_a_list() {
    let mut variables = HashMap::from([("no_proxy".to_string(), "localhost,*".to_string())]);
    bypass_proxy_for_data_services(&mut variables, &["rustfs-files".to_string()]);
    assert_ne!(variables.get("NO_PROXY").map(String::as_str), Some("*"));
    assert!(variables["NO_PROXY"].ends_with(",rustfs-files"));
}

#[test]
fn no_proxy_never_takes_a_container_name_that_matches_other_domains() {
    let mut variables = HashMap::new();
    bypass_proxy_for_data_services(
        &mut variables,
        &[
            // Each would also match unrelated hosts as a suffix.
            "dev".to_string(),
            "com".to_string(),
            "xn--p1ai".to_string(),
            "mydb".to_string(),
            "postgres-main".to_string(),
        ],
    );
    let expected = format!("{SANDBOX_NO_PROXY},postgres-main");
    assert_eq!(variables.get("NO_PROXY"), Some(&expected));
}

fn joined_event() -> sandbox_events::Model {
    sandbox_events::Model {
        id: 1,
        sandbox_id: 7,
        event_type: DATA_NETWORK_JOINED.to_string(),
        detail: None,
        created_at: Utc::now(),
    }
}

fn explicit_link(service_id: i32) -> sandbox_services::Model {
    sandbox_services::Model {
        id: 1,
        sandbox_id: 7,
        service_id,
        project_id: None,
        created_by: Some(1),
        created_at: Utc::now(),
    }
}

fn stopped_row() -> sandboxes::Model {
    sandboxes::Model {
        status: "stopped".to_string(),
        ..sandbox_row()
    }
}

/// A database error for the next query.
fn database_error() -> sea_orm::DbErr {
    sea_orm::DbErr::Custom("connection lost".to_string())
}

const NETWORK: &str = "temps-sandbox-data-deadbeef01234567";

/// What the reconciliation selects of `row`.
fn candidate(row: &sandboxes::Model) -> std::collections::BTreeMap<String, sea_orm::Value> {
    std::collections::BTreeMap::from([
        ("id".to_string(), row.id.into()),
        ("public_id".to_string(), row.public_id.clone().into()),
        ("name".to_string(), row.name.clone().into()),
    ])
}

fn project_link(service_id: i32) -> sandbox_services::Model {
    sandbox_services::Model {
        project_id: Some(PROJECT),
        ..explicit_link(service_id)
    }
}

fn second_sandbox() -> sandboxes::Model {
    sandboxes::Model {
        id: 9,
        public_id: "sbx_cafebabe01234567".to_string(),
        name: "sbx-9".to_string(),
        ..sandbox_row()
    }
}

#[tokio::test]
async fn an_unlinked_service_is_taken_off_a_project_sandbox_that_joined() {
    let workspace = sandboxes::Model {
        id: 8,
        public_id: "sbx_feedface01234567".to_string(),
        name: "ai-application:app_example".to_string(),
        ..sandbox_row()
    };
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            // The workspace among them is left to the workspace path, which
            // spans all its projects.
            .append_query_results([vec![candidate(&sandbox_row()), candidate(&workspace)]])
            .append_query_results([vec![sandbox_row()]])
            .append_query_results([vec![joined_event()]])
            // The project's topology after the unlink: nothing.
            .append_query_results([Vec::<project_services::Model>::new()])
            .append_query_results([Vec::<sandbox_services::Model>::new()])
            // No application workspace uses the project.
            .append_query_results([Vec::<ai_application_projects::Model>::new()])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    service
        .reconcile_application_networks_for_project(PROJECT)
        .await
        .expect("the narrower topology is applied");

    assert_eq!(
        *networks.lock().expect("network log"),
        vec![(NETWORK.to_string(), Vec::new())],
        "the storage container a sandbox joined must be taken off when it is unlinked"
    );
}

#[tokio::test]
async fn a_sandbox_attached_before_its_issuance_failed_is_reconciled_too() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![candidate(&sandbox_row())]])
            .append_query_results([vec![sandbox_row()]])
            // Nothing on its timeline says it joined, but the network exists.
            .append_query_results([Vec::<sandbox_events::Model>::new()])
            .append_query_results([Vec::<sandbox_services::Model>::new()])
            .append_query_results([Vec::<ai_application_projects::Model>::new()])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    service
        .reconcile_application_networks_for_project(PROJECT)
        .await
        .expect("reconciled");

    assert_eq!(
        *networks.lock().expect("network log"),
        vec![(NETWORK.to_string(), Vec::new())]
    );
}

#[tokio::test]
async fn a_sandbox_without_a_data_network_is_left_alone() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![candidate(&sandbox_row())]])
            .append_query_results([vec![sandbox_row()]])
            .append_query_results([Vec::<ai_application_projects::Model>::new()])
            .into_connection(),
    );
    let (service, networks) = service_with_provider(
        db,
        RecordingProvider {
            no_network: true,
            ..Default::default()
        },
    );

    service
        .reconcile_application_networks_for_project(PROJECT)
        .await
        .expect("nothing to reconcile");

    assert!(
        networks.lock().expect("network log").is_empty(),
        "a sandbox with no data network must not be given one"
    );
}

#[tokio::test]
async fn sandboxes_linked_through_the_project_are_reconciled_whatever_project_they_belong_to() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
            ])
            .append_query_results([Vec::<ai_application_projects::Model>::new()])
            .into_connection(),
    );
    let (service, _) = service_with(db.clone());

    service
        .reconcile_application_networks_for_project(PROJECT)
        .await
        .expect("nothing to reconcile");

    drop(service);
    let log = Arc::try_unwrap(db)
        .expect("the service is dropped")
        .into_transaction_log();
    let query = format!("{:?}", log[0]);
    assert!(query.contains("sandbox_services"), "{query}");
}

#[tokio::test]
async fn a_sandbox_that_cannot_be_recorded_as_joined_is_not_attached() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<sandbox_events::Model>::new()])
            .append_query_errors([database_error()])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    let error = service
        .configure_application_data_network_locked(&sandbox_row(), &[PROJECT])
        .await
        .expect_err("the next rebuild would take its project's services off");

    assert!(matches!(error, SandboxError::Database(_)), "{error:?}");
    assert!(networks.lock().expect("network log").is_empty());
}

#[tokio::test]
async fn a_service_linked_to_the_sandbox_itself_stays_when_the_project_changes() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![candidate(&sandbox_row())]])
            .append_query_results([vec![sandbox_row()]])
            .append_query_results([vec![joined_event()]])
            .append_query_results([vec![link(1, PROJECT, POSTGRES_SERVICE)]])
            .append_query_results([vec![service(POSTGRES_SERVICE, "main", "postgres")]])
            .append_query_results([Vec::<service_members::Model>::new()])
            .append_query_results([vec![explicit_link(S3_SERVICE)]])
            .append_query_results([Vec::<ai_application_projects::Model>::new()])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    service
        .reconcile_application_networks_for_project(PROJECT)
        .await
        .expect("both resolve");

    assert_eq!(
        *networks.lock().expect("network log"),
        vec![(
            NETWORK.to_string(),
            vec!["postgres-main".to_string(), "rustfs-files".to_string()],
        )]
    );
}

#[tokio::test]
async fn a_link_made_through_a_project_ends_with_the_projects_own_link() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![candidate(&sandbox_row())]])
            .append_query_results([vec![sandbox_row()]])
            .append_query_results([Vec::<sandbox_events::Model>::new()])
            // The sandbox's link outlives the project's.
            .append_query_results([vec![project_link(S3_SERVICE)]])
            .append_query_results([Vec::<project_services::Model>::new()])
            .append_query_results([Vec::<ai_application_projects::Model>::new()])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    service
        .reconcile_application_networks_for_project(PROJECT)
        .await
        .expect("reconciled");

    assert_eq!(
        *networks.lock().expect("network log"),
        vec![(NETWORK.to_string(), Vec::new())],
        "a credential issued before the unlink must not keep its route"
    );
}

#[tokio::test]
async fn changing_a_sandboxs_own_links_keeps_its_projects_services() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![joined_event()]])
            .append_query_results([vec![link(1, PROJECT, POSTGRES_SERVICE)]])
            .append_query_results([vec![service(POSTGRES_SERVICE, "main", "postgres")]])
            .append_query_results([Vec::<service_members::Model>::new()])
            .append_query_results([vec![project_link(S3_SERVICE)]])
            .append_query_results([vec![link(2, PROJECT, S3_SERVICE)]])
            .into_connection(),
    );
    let (service, _) = service_with(db);

    let containers = service
        .rebuild_network(&sandbox_row())
        .await
        .expect("both resolve");

    assert_eq!(containers, vec!["postgres-main", "rustfs-files"]);
}

#[tokio::test]
async fn a_sandbox_that_only_has_its_own_links_gets_no_other_project_service() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<sandbox_events::Model>::new()])
            .append_query_results([vec![explicit_link(S3_SERVICE)]])
            .into_connection(),
    );
    let (service, _) = service_with(db);

    let containers = service
        .rebuild_network(&sandbox_row())
        .await
        .expect("resolves");

    assert_eq!(containers, vec!["rustfs-files"]);
}

#[tokio::test]
async fn a_dotted_service_gets_its_alias_before_its_credentials_name_it() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![sandbox_row()]])
            .append_query_results([vec![explicit_link(DOTTED_SERVICE)]])
            // The rebuild: it did not join its project's services.
            .append_query_results([Vec::<sandbox_events::Model>::new()])
            .append_query_results([vec![explicit_link(DOTTED_SERVICE)]])
            .append_query_results([vec![joined_event()]])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    let runtime = service
        .scoped_runtime_variables(1, SANDBOX)
        .await
        .expect("issued");

    assert_eq!(runtime.connected_service_ids, vec![DOTTED_SERVICE]);
    let host = temps_core::sandbox_host_name("rustfs-files.prod");
    assert_eq!(
        runtime.variables.get("S3_ENDPOINT"),
        Some(&format!("http://{host}:9000"))
    );
    let no_proxy = format!("{SANDBOX_NO_PROXY},{host}");
    assert_eq!(runtime.variables.get("NO_PROXY"), Some(&no_proxy));
    assert_eq!(runtime.variables.get("no_proxy"), Some(&no_proxy));
    assert_eq!(
        *networks.lock().expect("network log"),
        vec![(NETWORK.to_string(), vec!["rustfs-files.prod".to_string()])],
        "a container attached by an earlier version has no alias yet"
    );
}

#[tokio::test]
async fn a_running_sandbox_that_cannot_be_reconciled_is_detached_stopped_and_reported() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![candidate(&sandbox_row())]])
            .append_query_results([vec![sandbox_row()]])
            .append_query_results([vec![joined_event()]])
            // A linked service that cannot be resolved.
            .append_query_results([vec![link(1, PROJECT, BROKEN_SERVICE)]])
            .append_query_results([vec![service(BROKEN_SERVICE, "broken", "s3")]])
            .append_query_results([Vec::<service_members::Model>::new()])
            .append_query_results([vec![service(BROKEN_SERVICE, "broken", "s3")]])
            // `pause_sandbox`: the row, the update, the event.
            .append_query_results([vec![sandbox_row()]])
            .append_query_results([vec![stopped_row()]])
            .append_query_results([vec![joined_event()]])
            .append_query_results([Vec::<ai_application_projects::Model>::new()])
            .into_connection(),
    );
    let provider = RecordingProvider::default();
    let stops = provider.stops.clone();
    let (service, networks) = service_with_provider(db, provider);

    let error = service
        .reconcile_application_networks_for_project(PROJECT)
        .await
        .expect_err("the caller must learn that the change was not applied");

    assert!(
        matches!(error, SandboxError::Unavailable { .. }),
        "{error:?}"
    );
    assert_eq!(
        *networks.lock().expect("network log"),
        vec![(NETWORK.to_string(), Vec::new())],
        "it keeps no data service it may no longer be allowed to use"
    );
    assert_eq!(
        stops.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "its compute is stopped"
    );
}

#[tokio::test]
async fn one_sandbox_that_cannot_be_read_does_not_keep_the_others_from_being_revoked() {
    let second = second_sandbox();
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![candidate(&sandbox_row()), candidate(&second)]])
            .append_query_errors([database_error()])
            .append_query_results([vec![second.clone()]])
            .append_query_results([vec![joined_event()]])
            .append_query_results([Vec::<project_services::Model>::new()])
            .append_query_results([Vec::<sandbox_services::Model>::new()])
            .append_query_results([Vec::<ai_application_projects::Model>::new()])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    service
        .reconcile_application_networks_for_project(PROJECT)
        .await
        .expect_err("the first one's failure is reported");

    assert_eq!(
        *networks.lock().expect("network log"),
        vec![
            (NETWORK.to_string(), Vec::new()),
            (
                "temps-sandbox-data-cafebabe01234567".to_string(),
                Vec::new()
            ),
        ],
        "the first is detached without its row, and the second is reconciled"
    );
}

#[tokio::test]
async fn a_stopped_sandbox_catches_up_with_its_links_before_it_starts() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![joined_event()]])
            // The service was unlinked while it was stopped.
            .append_query_results([Vec::<project_services::Model>::new()])
            .append_query_results([Vec::<sandbox_services::Model>::new()])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    let guard = service
        .reconcile_data_network_before_start(&stopped_row())
        .await
        .expect("it may start");

    assert!(guard.is_some(), "held until the row says running");
    assert_eq!(
        *networks.lock().expect("network log"),
        vec![(NETWORK.to_string(), Vec::new())]
    );
}

#[tokio::test]
async fn a_sandbox_whose_links_cannot_be_resolved_starts_without_data_services() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([database_error()])
            // Still stopped, now that the lock is held.
            .append_query_results([vec![stopped_row()]])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    service
        .reconcile_data_network_before_start(&stopped_row())
        .await
        .expect("a service that cannot be resolved must not keep it from starting");

    assert_eq!(
        *networks.lock().expect("network log"),
        vec![(NETWORK.to_string(), Vec::new())]
    );
}

/// What a wake that read `stopped_row()` does when reconciling fails and
/// `current` is the row once it holds the lock.
async fn failed_reconcile_before_start(
    current: sandboxes::Model,
    provider: RecordingProvider,
) -> (bool, Vec<(String, Vec<String>)>) {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([database_error()])
            .append_query_results([vec![current]])
            .into_connection(),
    );
    let (service, networks) = service_with_provider(db, provider);
    let started = service
        .reconcile_data_network_before_start(&stopped_row())
        .await
        .is_ok();
    let applied = networks.lock().expect("network log").clone();
    (started, applied)
}

#[tokio::test]
async fn a_second_wake_does_not_detach_a_workspace_the_first_one_started() {
    for provider in [
        RecordingProvider::default(),
        // A check that fails does not prove that the compute is down.
        RecordingProvider {
            unknown: true,
            ..Default::default()
        },
    ] {
        let (started, applied) = failed_reconcile_before_start(sandbox_row(), provider).await;
        assert!(!started, "its failure is reported");
        assert!(
            applied.is_empty(),
            "live compute keeps the services it was started with"
        );
    }
}

#[tokio::test]
async fn a_stale_running_row_over_dead_compute_may_still_be_detached() {
    let (started, applied) = failed_reconcile_before_start(
        sandbox_row(),
        RecordingProvider {
            down: true,
            ..Default::default()
        },
    )
    .await;
    assert!(started);
    assert_eq!(applied, vec![(NETWORK.to_string(), Vec::new())]);
}

#[tokio::test]
async fn a_sandbox_destroyed_while_waiting_for_the_lock_is_not_touched() {
    let (started, applied) = failed_reconcile_before_start(
        sandboxes::Model {
            status: "destroyed".to_string(),
            ..sandbox_row()
        },
        RecordingProvider::default(),
    )
    .await;
    assert!(!started);
    assert!(applied.is_empty());
}

/// How often compute is stopped when its start succeeds but writing `running`
/// does not, and the row read afterwards is `current` (an error for `None`).
async fn stops_after_a_failed_start(
    lifecycle: &str,
    down: bool,
    current: Option<sandboxes::Model>,
) -> usize {
    let row = sandboxes::Model {
        lifecycle: lifecycle.to_string(),
        ..stopped_row()
    };
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![row]])
        .append_query_errors([database_error()]);
    let db = match current {
        Some(current) => db.append_query_results([vec![current]]),
        None => db.append_query_errors([database_error()]),
    };
    let provider = RecordingProvider {
        no_network: true,
        down,
        ..Default::default()
    };
    let stops = provider.stops.clone();
    let (service, _) = service_with_provider(Arc::new(db.into_connection()), provider);
    let error = if lifecycle == "workspace" {
        service.resolve_id(SANDBOX, 1).await.err()
    } else {
        service.resume_sandbox(SANDBOX, 1).await.err()
    };
    let error = error.expect("the failed write is reported");
    assert!(error.to_string().contains("connection lost"), "{error}");
    stops.load(std::sync::atomic::Ordering::SeqCst)
}

#[tokio::test]
async fn compute_whose_start_cannot_be_recorded_is_stopped_again() {
    for lifecycle in ["ephemeral", "workspace"] {
        for (current, expected) in [
            (Some(stopped_row()), 1),
            // The database is still unreachable.
            (None, 1),
            // Started by another request, or only the answer was lost.
            (Some(sandbox_row()), 0),
        ] {
            assert_eq!(
                stops_after_a_failed_start(lifecycle, true, current.clone()).await,
                expected,
                "{lifecycle}: {current:?}"
            );
        }
        assert_eq!(
            stops_after_a_failed_start(lifecycle, false, Some(stopped_row())).await,
            0,
            "{lifecycle}: compute that was already up is not this start's to stop"
        );
    }
}

#[tokio::test]
async fn compute_is_stopped_when_its_start_reports_an_error() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![stopped_row()]])
        // Re-read before stopping.
        .append_query_results([vec![stopped_row()]])
        .into_connection();
    let provider = RecordingProvider {
        no_network: true,
        down: true,
        fail_start: true,
        ..Default::default()
    };
    let stops = provider.stops.clone();
    let (service, _) = service_with_provider(Arc::new(db), provider);

    service
        .resume_sandbox(SANDBOX, 1)
        .await
        .expect_err("the start failed");

    assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A wake whose caller gives up while the provider is starting `row`'s
/// compute. Returns, once the start has ended, the statements it ran and how
/// often the compute was stopped.
async fn abandoned_wake(
    row: sandboxes::Model,
    after: Vec<sandboxes::Model>,
    unknown: bool,
) -> (String, usize) {
    let row = sandboxes::Model {
        lifecycle: "workspace".to_string(),
        ..row
    };
    let key = managed_application_id_from_name(&row.name)
        .unwrap_or(SANDBOX)
        .to_string();
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row.clone()]])
            .append_query_results([after])
            .append_query_results([vec![joined_event()]])
            .into_connection(),
    );
    let started = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let provider = RecordingProvider {
        no_network: true,
        down: true,
        unknown,
        slow_start: Some((started.clone(), finish.clone())),
        ..Default::default()
    };
    let stops = provider.stops.clone();
    let (service, _) = service_with_provider(db.clone(), provider);

    tokio::select! {
        _ = service.resolve_id(SANDBOX, 1) => panic!("the start has not finished"),
        () = started.notified() => {}
    }
    let locked = tokio::time::timeout(
        std::time::Duration::from_millis(20),
        service.lock_application_workspace(&key),
    )
    .await;
    assert!(
        locked.is_err(),
        "neither a topology change nor a retry may pass the start"
    );
    let retried = tokio::time::timeout(
        std::time::Duration::from_millis(20),
        service.lock_start(&key),
    )
    .await;
    assert!(
        retried.is_err(),
        "nor may a wake that takes no workspace lock"
    );
    finish.notify_one();
    drop(service);
    // The task holds the last other handle until the start has ended.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while Arc::strong_count(&db) > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the start ends without its caller");
    let log = Arc::try_unwrap(db)
        .expect("only handle")
        .into_transaction_log();
    let stops = stops.load(std::sync::atomic::Ordering::SeqCst);
    (format!("{log:?}"), stops)
}

#[tokio::test]
async fn a_start_outlives_the_wake_that_gave_up_on_it() {
    let (sql, stops) = abandoned_wake(stopped_row(), vec![sandbox_row()], false).await;
    assert!(sql.contains("UPDATE"), "its row says running: {sql}");
    assert!(sql.contains("woken"), "{sql}");
    assert_eq!(stops, 0, "the retry finds it up");
}

#[tokio::test]
async fn an_application_workspace_whose_wake_was_abandoned_is_stopped_again() {
    let workspace = sandboxes::Model {
        name: "ai-application:app_deadbeef01234567".to_string(),
        ..stopped_row()
    };
    assert!(managed_application_id_from_name(&workspace.name).is_some());
    let (sql, stops) = abandoned_wake(workspace.clone(), vec![workspace], false).await;
    assert!(!sql.contains("UPDATE"), "never marked running: {sql}");
    assert_eq!(stops, 1, "its network may be out of date");
}

#[tokio::test]
async fn an_abandoned_wake_of_compute_that_may_have_been_up_is_recorded() {
    let workspace = sandboxes::Model {
        name: "ai-application:app_deadbeef01234567".to_string(),
        ..stopped_row()
    };
    let (sql, stops) = abandoned_wake(workspace.clone(), vec![workspace], true).await;
    assert_eq!(stops, 0, "it may not be this start's to stop");
    assert!(
        sql.contains("UPDATE") && sql.contains("running"),
        "a row that says stopped would hide it: {sql}"
    );
}

#[tokio::test]
async fn compute_that_cannot_be_detached_is_stopped_whatever_its_row_says() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                candidate(&stopped_row()),
                candidate(&second_sandbox()),
            ]])
            .append_query_results([vec![stopped_row()]])
            .append_query_errors([database_error()])
            // The second one's row cannot even be read.
            .append_query_errors([database_error()])
            .append_query_results([Vec::<ai_application_projects::Model>::new()])
            .into_connection(),
    );
    let provider = RecordingProvider {
        fail_network: true,
        ..Default::default()
    };
    let stops = provider.stops.clone();
    let (service, _) = service_with_provider(db, provider);

    service
        .reconcile_application_networks_for_project(PROJECT)
        .await
        .expect_err("the one whose state is unknown is reported");

    assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_sandbox_that_cannot_be_detached_does_not_start() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![joined_event()]])
            .append_query_results([Vec::<project_services::Model>::new()])
            .append_query_results([Vec::<sandbox_services::Model>::new()])
            .append_query_results([vec![stopped_row()]])
            .into_connection(),
    );
    let (service, _) = service_with_provider(
        db,
        RecordingProvider {
            fail_network: true,
            ..Default::default()
        },
    );

    service
        .reconcile_data_network_before_start(&stopped_row())
        .await
        .expect_err("it would regain a service that was unlinked while it was stopped");
}

#[test]
fn no_proxy_takes_the_single_label_alias_of_a_dotted_name() {
    let mut variables = HashMap::new();
    bypass_proxy_for_data_services(
        &mut variables,
        &[
            // As a suffix this would also match `api.rustfs-files.com`.
            "rustfs-files.com".to_string(),
            "rustfs-files.prod".to_string(),
        ],
    );
    let expected = format!(
        "{SANDBOX_NO_PROXY},{},{}",
        temps_core::sandbox_host_name("rustfs-files.com"),
        temps_core::sandbox_host_name("rustfs-files.prod"),
    );
    assert_eq!(variables.get("NO_PROXY"), Some(&expected));
    assert!(!expected.contains("rustfs-files."), "{expected}");
}

#[tokio::test]
async fn a_stopped_project_sandbox_that_cannot_be_reconciled_does_not_block_the_change() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![candidate(&stopped_row())]])
            .append_query_results([vec![stopped_row()]])
            .append_query_results([vec![joined_event()]])
            .append_query_results([Vec::<project_services::Model>::new()])
            .append_query_results([Vec::<sandbox_services::Model>::new()])
            .append_query_results([Vec::<ai_application_projects::Model>::new()])
            .into_connection(),
    );
    let (service, networks) = service_with_provider(
        db,
        RecordingProvider {
            fail_network: true,
            ..Default::default()
        },
    );

    service
        .reconcile_application_networks_for_project(PROJECT)
        .await
        .expect("stopped compute cannot use the connection, so linking must not fail on it");

    assert!(networks.lock().expect("network log").is_empty());
}

/// Who may reach the sandbox's project.
enum Access {
    Allowed,
    Denied,
    Unknown,
}

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for Access {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        match self {
            Self::Allowed => Ok(true),
            Self::Denied => Ok(false),
            Self::Unknown => Err("access could not be read".into()),
        }
    }
}

/// How many roles the owner holds that make them an administrator.
fn admin_grants(count: i64) -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
    vec![std::collections::BTreeMap::from([(
        "num_items",
        sea_orm::Value::from(count),
    )])]
}

/// The containers a joined sandbox with a project link is given, when its
/// owner's access is `access`.
async fn containers_for_owner(access: Access, admin: bool) -> Result<Vec<String>, SandboxError> {
    let reachable = admin || matches!(access, Access::Allowed);
    let mut db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![joined_event()]])
        .append_query_results([admin_grants(admin.into())]);
    if reachable {
        db = db
            .append_query_results([vec![link(1, PROJECT, POSTGRES_SERVICE)]])
            .append_query_results([vec![service(POSTGRES_SERVICE, "main", "postgres")]])
            .append_query_results([Vec::<service_members::Model>::new()]);
    }
    let authorized = if reachable {
        vec![link(2, PROJECT, S3_SERVICE)]
    } else {
        Vec::new()
    };
    let db = db
        .append_query_results([vec![project_link(S3_SERVICE)]])
        .append_query_results([admin_grants(admin.into())])
        .append_query_results([authorized]);
    let (service, _) = service_with(Arc::new(db.into_connection()));
    service.set_project_access(Arc::new(access));
    service.rebuild_network(&sandbox_row()).await
}

#[tokio::test]
async fn a_sandbox_gets_no_project_service_once_its_owner_lost_the_project() {
    let both = vec!["postgres-main".to_string(), "rustfs-files".to_string()];
    assert_eq!(
        containers_for_owner(Access::Allowed, false).await.unwrap(),
        both
    );
    for access in [Access::Denied, Access::Unknown] {
        assert_eq!(
            containers_for_owner(access, true).await.unwrap(),
            both,
            "administrators are not restricted by membership, readable or not"
        );
    }
    assert_eq!(
        containers_for_owner(Access::Denied, false).await.unwrap(),
        Vec::<String>::new()
    );
    let error = containers_for_owner(Access::Unknown, false)
        .await
        .expect_err("an unknown answer grants nothing");
    assert!(
        matches!(error, SandboxError::Unavailable { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn disconnecting_a_sandbox_from_its_project_is_not_undone_by_the_rebuild() {
    let left = || sandbox_events::Model {
        id: 2,
        event_type: DATA_NETWORK_LEFT.to_string(),
        ..joined_event()
    };
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![sandbox_row()]])
            .append_query_results([vec![project_link(S3_SERVICE)]])
            // It had joined, and leaving is recorded.
            .append_query_results([vec![joined_event()]])
            .append_query_results([vec![left()]])
            // The rebuild: it left, and has no links.
            .append_query_results([vec![left()]])
            .append_query_results([Vec::<sandbox_services::Model>::new()])
            .append_query_results([Vec::<sandbox_services::Model>::new()])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let (service, networks) = service_with(db.clone());

    let (removed, _) = service
        .unlink_project(1, SANDBOX, PROJECT)
        .await
        .expect("disconnected");

    assert_eq!(removed, vec![S3_SERVICE]);
    assert_eq!(
        *networks.lock().expect("network log"),
        vec![(NETWORK.to_string(), Vec::new())],
        "the project's services must not come back through the sandbox's own project"
    );
    drop(service);
    let log = format!(
        "{:?}",
        Arc::try_unwrap(db)
            .expect("only handle")
            .into_transaction_log()
    );
    assert!(log.contains("INSERT") && log.contains(DATA_NETWORK_LEFT));
    assert!(
        log.replace('\\', "").contains(
            r#"ORDER BY "sandbox_events"."event_type" = $5 ASC, "sandbox_events"."id" DESC"#
        ),
        "an issuance that ends after the sandbox left must not outrank that: {log}"
    );
}

#[tokio::test]
async fn a_topology_change_is_applied_although_its_request_went_away() {
    use temps_core::ApplicationDataNetworkReconciler;

    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![candidate(&sandbox_row())]])
            .append_query_results([vec![sandbox_row()]])
            .append_query_results([vec![joined_event()]])
            .append_query_results([Vec::<project_services::Model>::new()])
            .append_query_results([Vec::<sandbox_services::Model>::new()])
            .append_query_results([Vec::<ai_application_projects::Model>::new()])
            .into_connection(),
    );
    let (service, networks) = service_with(db);

    let busy = service.lock_application_workspace(SANDBOX).await;
    let request = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        service.project_topology_changed(PROJECT),
    )
    .await;
    assert!(request.is_err(), "it waits for the busy sandbox");
    drop(busy);

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while networks.lock().expect("network log").is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the revocation ends without its request");
}

/// What reconciling the project does to a stopped application workspace.
async fn reconcile_stopped_workspace(
    provider: RecordingProvider,
    service_id: i32,
) -> (Result<(), SandboxError>, Vec<(String, Vec<String>)>, String) {
    reconcile_workspace(provider, service_id, stopped_row()).await
}

async fn reconcile_workspace(
    provider: RecordingProvider,
    service_id: i32,
    row: sandboxes::Model,
) -> (Result<(), SandboxError>, Vec<(String, Vec<String>)>, String) {
    let now = Utc::now();
    let application = ai_applications::Model {
        id: 5,
        public_id: "app_example".to_string(),
        name: "Example".to_string(),
        description: None,
        status: "active".to_string(),
        created_by: 1,
        created_at: now,
        updated_at: now,
    };
    let application_project = ai_application_projects::Model {
        id: 1,
        application_id: 5,
        project_id: PROJECT,
        is_primary: true,
        created_at: now,
    };
    let workspace = sandboxes::Model {
        name: "ai-application:app_example".to_string(),
        ..row
    };
    let mut db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new()])
        .append_query_results([vec![application_project.clone()]])
        .append_query_results([vec![application]])
        .append_query_results([vec![workspace.clone()]])
        // No desired state is recorded, so it is not quarantined.
        .append_query_results([Vec::<ai_application_workspaces::Model>::new()])
        .append_query_results([vec![application_project]])
        .append_query_results([vec![link(1, PROJECT, service_id)]])
        .append_query_results([vec![service(service_id, "files", "s3")]])
        .append_query_results([Vec::<service_members::Model>::new()]);
    if service_id == BROKEN_SERVICE {
        // Read again: it still exists, so it cannot just be left off.
        db = db.append_query_results([vec![service(service_id, "files", "s3")]]);
    }
    let db = Arc::new(
        // Pausing it: the row before, the row after, and the event.
        db.append_query_results([vec![workspace.clone()]])
            .append_query_results([vec![workspace]])
            .append_query_results([vec![joined_event()]])
            .append_exec_results(vec![
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                };
                2
            ])
            .into_connection(),
    );
    let (service, networks) = service_with_provider(db.clone(), provider);
    let result = service
        .reconcile_application_networks_for_project(PROJECT)
        .await;
    let applied = networks.lock().expect("network log").clone();
    drop(service);
    let log = Arc::try_unwrap(db)
        .expect("only handle")
        .into_transaction_log();
    (result, applied, format!("{log:?}"))
}

#[tokio::test]
async fn a_workspace_being_started_is_reconciled_although_its_row_says_stopped() {
    let (result, applied, _) =
        reconcile_stopped_workspace(RecordingProvider::default(), S3_SERVICE).await;
    result.expect("reconciled");
    assert_eq!(
        applied,
        vec![(NETWORK.to_string(), vec!["rustfs-files".to_string()])]
    );
}

#[tokio::test]
async fn a_stopped_workspace_without_a_data_network_is_left_alone() {
    let (result, applied, _) = reconcile_stopped_workspace(
        RecordingProvider {
            no_network: true,
            ..Default::default()
        },
        S3_SERVICE,
    )
    .await;
    result.expect("nothing to reconcile");
    assert!(applied.is_empty());
}

#[tokio::test]
async fn a_stopped_workspace_whose_topology_cannot_be_resolved_loses_its_services() {
    let (result, applied, log) =
        reconcile_stopped_workspace(RecordingProvider::default(), BROKEN_SERVICE).await;
    result.expect("a stopped workspace must not block the change");
    assert_eq!(applied, vec![(NETWORK.to_string(), Vec::new())]);
    assert!(!log.contains("quarantined"), "{log}");
}

#[tokio::test]
async fn a_stopped_workspace_that_cannot_be_detached_is_stopped_and_quarantined() {
    let provider = RecordingProvider {
        fail_network: true,
        ..Default::default()
    };
    let stops = provider.stops.clone();
    let (result, _, log) = reconcile_stopped_workspace(provider, S3_SERVICE).await;
    result.expect_err("it may still reach the service");
    assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(log.contains("quarantined"), "{log}");
    assert!(log.contains("workspace compute was stopped"), "{log}");
}

#[tokio::test]
async fn a_workspace_is_only_said_to_be_stopped_once_it_is() {
    for row in [stopped_row(), sandbox_row()] {
        for (fail_stop, stopped) in [(false, true), (true, false)] {
            let (result, _, log) = reconcile_workspace(
                RecordingProvider {
                    fail_network: true,
                    fail_stop,
                    ..Default::default()
                },
                S3_SERVICE,
                row.clone(),
            )
            .await;
            result.expect_err("it may still reach the service");
            assert!(log.contains("not confirmed stopped"), "{log}");
            assert_eq!(
                log.contains("workspace compute was stopped"),
                stopped,
                "{}: {log}",
                row.status
            );
        }
    }
}

/// A project removed while the workspace was busy must not be given back.
#[tokio::test]
async fn a_workspaces_projects_are_read_under_its_lock() {
    let now = Utc::now();
    let application = ai_applications::Model {
        id: 5,
        public_id: "app_example".to_string(),
        name: "Example".to_string(),
        description: None,
        status: "active".to_string(),
        created_by: 1,
        created_at: now,
        updated_at: now,
    };
    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let (service, _) = service_with(db.clone());

    let busy = service.lock_application_workspace("app_example").await;
    let waiting = tokio::time::timeout(
        std::time::Duration::from_millis(20),
        service.reconcile_workspace_network(&application),
    )
    .await;

    assert!(waiting.is_err(), "it waits for the workspace");
    drop(busy);
    drop(service);
    assert!(
        Arc::try_unwrap(db)
            .expect("only handle")
            .into_transaction_log()
            .is_empty(),
        "nothing is read before the lock is held"
    );
}

fn application() -> ai_applications::Model {
    let now = Utc::now();
    ai_applications::Model {
        id: 5,
        public_id: "app_example".to_string(),
        name: "Example".to_string(),
        description: None,
        status: "active".to_string(),
        created_by: 1,
        created_at: now,
        updated_at: now,
    }
}

fn application_project() -> ai_application_projects::Model {
    ai_application_projects::Model {
        id: 1,
        application_id: 5,
        project_id: PROJECT,
        is_primary: true,
        created_at: Utc::now(),
    }
}

fn workspace_row(row: sandboxes::Model) -> sandboxes::Model {
    sandboxes::Model {
        name: "ai-application:app_example".to_string(),
        ..row
    }
}

fn desired(state: &str) -> ai_application_workspaces::Model {
    let now = Utc::now();
    ai_application_workspaces::Model {
        id: 1,
        application_id: 5,
        sandbox_public_id: Some(SANDBOX.to_string()),
        desired_state: state.to_string(),
        runtime: "node".to_string(),
        image: None,
        cpu_limit_explicit: false,
        memory_limit_explicit: false,
        cpu_limit: 1.0,
        memory_limit_mb: 512,
        pids_limit: 128,
        disk_limit_mb: 1024,
        idle_timeout_secs: 600,
        last_error: None,
        created_at: now,
        updated_at: now,
    }
}

#[tokio::test]
async fn a_quarantined_workspace_is_kept_off_its_projects_services() {
    for row in [stopped_row(), sandbox_row()] {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![workspace_row(row)]])
                .append_query_results([vec![desired("quarantined")]])
                .into_connection(),
        );
        let (service, networks) = service_with(db);

        service
            .reconcile_workspace_network(&application())
            .await
            .expect("kept detached");

        assert_eq!(
            *networks.lock().expect("network log"),
            vec![(NETWORK.to_string(), Vec::new())]
        );
    }
}

#[tokio::test]
async fn a_workspace_gets_no_service_of_a_project_its_owner_lost() {
    for row in [stopped_row(), sandbox_row()] {
        for (access, expected) in [
            (Access::Allowed, vec!["rustfs-files".to_string()]),
            (Access::Denied, Vec::new()),
        ] {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![workspace_row(row.clone())]])
                    .append_query_results([vec![desired("running")]])
                    .append_query_results([vec![application_project()]])
                    .append_query_results([admin_grants(0)])
                    .append_query_results([vec![link(1, PROJECT, S3_SERVICE)]])
                    .append_query_results([vec![service(S3_SERVICE, "files", "s3")]])
                    .append_query_results([Vec::<service_members::Model>::new()])
                    .into_connection(),
            );
            let (service, networks) = service_with(db);
            service.set_project_access(Arc::new(access));

            service
                .reconcile_workspace_network(&application())
                .await
                .expect("reconciled");

            assert_eq!(
                *networks.lock().expect("network log"),
                vec![(NETWORK.to_string(), expected)]
            );
        }
    }
}

/// An unlink cannot be repeated, so reads that fail must not leave the
/// workspace on the service it revoked.
#[tokio::test]
async fn a_running_workspace_whose_reads_fail_is_stopped() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            // Finding the workspace fails once, and everything after it.
            .append_query_errors([database_error()])
            .append_query_results([vec![workspace_row(sandbox_row())]])
            .append_query_errors([database_error(), database_error()])
            .append_exec_results(vec![
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                };
                2
            ])
            .into_connection(),
    );
    let provider = RecordingProvider::default();
    let stops = provider.stops.clone();
    let (service, _) = service_with_provider(db.clone(), provider);

    service
        .reconcile_workspace_network(&application())
        .await
        .expect_err("reported");

    assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1);
    drop(service);
    let log = format!(
        "{:?}",
        Arc::try_unwrap(db)
            .expect("only handle")
            .into_transaction_log()
    );
    assert!(log.contains("workspace compute was stopped"), "{log}");
}

/// A sandbox that joined before joining was recorded may have been
/// disconnected since, which was not recorded either.
#[tokio::test]
async fn a_sandbox_that_joined_unrecorded_only_keeps_what_it_is_attached_to() {
    for attached in [Vec::new(), vec!["rustfs-files".to_string()]] {
        let issued = sandbox_events::Model {
            event_type: RUNTIME_CREDENTIALS_ISSUED.to_string(),
            ..joined_event()
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![issued]])
                .append_query_results([vec![
                    link(1, PROJECT, POSTGRES_SERVICE),
                    link(2, PROJECT, S3_SERVICE),
                ]])
                .append_query_results([vec![
                    service(POSTGRES_SERVICE, "main", "postgres"),
                    service(S3_SERVICE, "files", "s3"),
                ]])
                .append_query_results([Vec::<service_members::Model>::new()])
                .append_query_results([Vec::<sandbox_services::Model>::new()])
                .into_connection(),
        );
        let (service, _) = service_with_provider(
            db,
            RecordingProvider {
                attached: attached.clone(),
                ..Default::default()
            },
        );

        assert_eq!(
            service
                .rebuild_network(&sandbox_row())
                .await
                .expect("rebuilt"),
            attached
        );
    }
}

/// Asking for them again is what brings the project's services back.
#[tokio::test]
async fn a_sandbox_that_joined_unrecorded_is_recorded_when_it_joins_again() {
    let issued = sandbox_events::Model {
        event_type: RUNTIME_CREDENTIALS_ISSUED.to_string(),
        ..joined_event()
    };
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![issued]])
            .append_query_results([vec![joined_event()]])
            .into_connection(),
    );
    let (service, _) = service_with(db.clone());

    service
        .record_data_network_joined(&sandbox_row())
        .await
        .expect("recorded");

    drop(service);
    let log = format!(
        "{:?}",
        Arc::try_unwrap(db)
            .expect("only handle")
            .into_transaction_log()
    );
    assert!(log.contains("INSERT"), "{log}");
}
