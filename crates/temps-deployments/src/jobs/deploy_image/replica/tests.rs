// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

mod image_admission;
mod readiness_polling;

use super::*;
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use temps_deployer::{ContainerInfo, ContainerStats, DeployerError, ExecResult};

const CONTAINER_ID: &str = "replica-container";

/// A local image store whose one image declares `env` (`None`: it does
/// not report its configuration).
struct ImageWithEnv(Option<Vec<String>>);

#[async_trait]
impl temps_deployer::ImageBuilder for ImageWithEnv {
    async fn build_image(
        &self,
        _request: temps_deployer::BuildRequest,
    ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
        unimplemented!("not used")
    }

    async fn build_image_with_callback(
        &self,
        _request: temps_deployer::BuildRequestWithCallback,
    ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
        unimplemented!("not used")
    }

    async fn import_image(
        &self,
        _image_path: std::path::PathBuf,
        _tag: &str,
    ) -> Result<String, temps_deployer::BuilderError> {
        unimplemented!("not used")
    }

    async fn save_image(
        &self,
        _image_name: &str,
        _output_path: &std::path::Path,
    ) -> Result<(), temps_deployer::BuilderError> {
        unimplemented!("not used")
    }

    async fn extract_from_image(
        &self,
        _image_name: &str,
        _source_path: &str,
        _destination_path: &std::path::Path,
    ) -> Result<(), temps_deployer::BuilderError> {
        unimplemented!("not used")
    }

    async fn list_images(&self) -> Result<Vec<String>, temps_deployer::BuilderError> {
        unimplemented!("not used")
    }

    async fn remove_image(&self, _image_name: &str) -> Result<(), temps_deployer::BuilderError> {
        unimplemented!("not used")
    }

    async fn inspect_image(
        &self,
        image_name: &str,
    ) -> Result<temps_deployer::ImageInfo, temps_deployer::BuilderError> {
        Ok(temps_deployer::ImageInfo {
            id: format!("sha256:{image_name}"),
            architecture: "amd64".to_string(),
            os: "linux".to_string(),
            platform: "linux/amd64".to_string(),
            size_bytes: 1,
            tags: vec![image_name.to_string()],
            created: None,
            working_dir: None,
            config: self.0.clone().map(|env| temps_deployer::ImageConfig {
                exposed_ports: Vec::new(),
                exposed_udp_ports: Vec::new(),
                user: None,
                user_omitted: false,
                env,
                entrypoint: Vec::new(),
            }),
            repo_digests: Vec::new(),
        })
    }

    async fn image_identity(
        &self,
        image_name: &str,
    ) -> Result<temps_deployer::LocalImageIdentity, temps_deployer::BuilderError> {
        Ok(temps_deployer::LocalImageIdentity {
            id: format!("sha256:{image_name}"),
            repo_digests: vec!["registry.example.test/app@sha256:abc".to_string()],
        })
    }

    fn get_native_platform(&self) -> String {
        "linux/amd64".to_string()
    }
}

/// Deployer whose create result and inspection sequence each test scripts.
/// The last scripted inspection repeats. `created` flips on the create
/// call, so a log writer can start failing at exactly that point.
#[derive(Default)]
struct ScriptedDeployer {
    create_error: Option<String>,
    /// Failures for the next create calls, before `create_error` applies.
    create_errors: Mutex<VecDeque<String>>,
    docker_socket_mounted: bool,
    /// Host port the agent reports it picked; the request's otherwise.
    reported_host_port: Option<u16>,
    inspections: Mutex<VecDeque<Result<ContainerInfo, String>>>,
    /// Once the scripted inspections are used up, never answer again
    /// (instead of repeating the last one).
    stall_after_inspections: bool,
    logs: Option<String>,
    /// What reading the entrypoint's file capabilities returns; `None`
    /// answers like a deployer that cannot read them.
    file_capabilities: Option<Result<Option<temps_workload::FileCapabilities>, String>>,
    /// Paths whose file capabilities were read.
    capability_reads: Mutex<Vec<String>>,
    created: Arc<AtomicBool>,
    inspected: std::sync::atomic::AtomicUsize,
    requests: Mutex<Vec<DeployRequest>>,
    removed: Mutex<Vec<String>>,
}

fn state(status: DeployerContainerStatus) -> Result<ContainerInfo, String> {
    Ok(ContainerInfo {
        status,
        restart_count: Some(0),
        ..Default::default()
    })
}

impl ScriptedDeployer {
    fn inspecting(inspections: impl IntoIterator<Item = Result<ContainerInfo, String>>) -> Self {
        Self {
            inspections: Mutex::new(inspections.into_iter().collect()),
            ..Default::default()
        }
    }

    fn creations(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// How often the container was inspected.
    fn inspected(&self) -> usize {
        self.inspected.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ContainerDeployer for ScriptedDeployer {
    async fn exec_in_container(
        &self,
        container_id: &str,
        _command: Vec<String>,
        _timeout: Duration,
    ) -> Result<ExecResult, DeployerError> {
        Err(DeployerError::ExecFailed {
            container_id: container_id.to_string(),
            reason: "probe command failed".to_string(),
        })
    }

    async fn deploy_container(
        &self,
        request: DeployRequest,
    ) -> Result<DeployResult, DeployerError> {
        self.requests.lock().unwrap().push(request.clone());
        if let Some(reason) = self.create_errors.lock().unwrap().pop_front() {
            return Err(DeployerError::Other(reason));
        }
        if let Some(reason) = &self.create_error {
            return Err(DeployerError::Other(reason.clone()));
        }
        self.created.store(true, Ordering::SeqCst);
        let mapping = request.port_mappings.first();
        Ok(DeployResult {
            container_id: CONTAINER_ID.to_string(),
            container_name: request.container_name.clone(),
            container_port: mapping.map(|p| p.container_port).unwrap_or(8080),
            host_port: self
                .reported_host_port
                .or(mapping.map(|p| p.host_port))
                .unwrap_or(8080),
            status: DeployerContainerStatus::Running,
            docker_socket_mounted: self.docker_socket_mounted,
        })
    }

    async fn start_container(&self, _: &str) -> Result<(), DeployerError> {
        Ok(())
    }

    async fn stop_container(&self, _: &str) -> Result<(), DeployerError> {
        Ok(())
    }

    async fn pause_container(&self, _: &str) -> Result<(), DeployerError> {
        Ok(())
    }

    async fn resume_container(&self, _: &str) -> Result<(), DeployerError> {
        Ok(())
    }

    async fn remove_container(&self, container_id: &str) -> Result<(), DeployerError> {
        self.removed.lock().unwrap().push(container_id.to_string());
        Ok(())
    }

    async fn get_container_info(&self, _: &str) -> Result<ContainerInfo, DeployerError> {
        self.inspected.fetch_add(1, Ordering::SeqCst);
        let next = {
            let mut inspections = self.inspections.lock().unwrap();
            if self.stall_after_inspections || inspections.len() > 1 {
                inspections.pop_front()
            } else {
                inspections.front().cloned()
            }
        };
        if next.is_none() && self.stall_after_inspections {
            std::future::pending::<()>().await;
        }
        match next {
            Some(Ok(info)) => Ok(info),
            Some(Err(reason)) => Err(DeployerError::Other(reason)),
            None => state(DeployerContainerStatus::Running).map_err(DeployerError::Other),
        }
    }

    async fn get_container_stats(&self, _: &str) -> Result<ContainerStats, DeployerError> {
        Err(DeployerError::Other("not scripted".to_string()))
    }

    async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DeployerError> {
        Ok(Vec::new())
    }

    async fn get_container_logs(&self, _: &str) -> Result<String, DeployerError> {
        self.logs
            .clone()
            .ok_or_else(|| DeployerError::Other("no logs scripted".to_string()))
    }

    async fn file_capabilities(
        &self,
        container_id: &str,
        path: &str,
    ) -> Result<Option<temps_workload::FileCapabilities>, DeployerError> {
        self.capability_reads.lock().unwrap().push(path.to_string());
        match &self.file_capabilities {
            Some(Ok(found)) => Ok(found.clone()),
            Some(Err(_)) | None => Err(DeployerError::file_capabilities(
                container_id,
                path,
                "scripted",
                reason_or_unsupported(self.file_capabilities.as_ref()),
            )),
        }
    }

    async fn stream_container_logs(
        &self,
        _: &str,
    ) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, DeployerError> {
        Err(DeployerError::Other("not scripted".to_string()))
    }
}

fn reason_or_unsupported(
    scripted: Option<&Result<Option<temps_workload::FileCapabilities>, String>>,
) -> String {
    match scripted {
        Some(Err(reason)) => reason.clone(),
        _ => "not supported".to_string(),
    }
}

/// Records deploy-log lines, and fails each write while `failing` is set.
#[derive(Default)]
struct RecordingLogWriter {
    lines: Mutex<Vec<String>>,
    failing: Arc<AtomicBool>,
}

#[async_trait]
impl crate::workflow::LogWriter for RecordingLogWriter {
    async fn write_log(&self, message: String) -> Result<(), WorkflowError> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(WorkflowError::Other("log store unavailable".to_string()));
        }
        self.lines.lock().unwrap().push(message);
        Ok(())
    }

    fn stage_id(&self) -> i32 {
        1
    }
}

fn builder() -> DeployImageJobBuilder {
    DeployImageJobBuilder::new(
        "test-project",
        temps_core::docker_socket_grant::DeployCaller::Platform,
    )
    .job_id("deploy".to_string())
    .build_job_id("build".to_string())
    .target(DeploymentTarget::Docker {
        registry_url: "local".to_string(),
        network: None,
    })
    .service_name("web".to_string())
    .configured_port(Some(3000))
    .health_check_path(None)
    .health_check_timeout_secs(1)
}

fn context_writing_to(writer: &Arc<RecordingLogWriter>) -> WorkflowContext {
    WorkflowContext::new("run-7".to_string(), 7, 2, 3, writer.clone())
}

fn remote_on(private_address: &str) -> NodeAssignment {
    NodeAssignment::Remote {
        node_id: 9,
        node_name: "worker-9".to_string(),
        address: "http://127.0.0.1:1".to_string(),
        private_address: private_address.to_string(),
        platform: None,
    }
}

async fn deploy(
    job: &DeployImageJob,
    context: &WorkflowContext,
    deployer: &Arc<ScriptedDeployer>,
    assignment: &NodeAssignment,
    docker_socket_required: bool,
) -> Result<(String, u16, Option<u16>), WorkflowError> {
    let target: Arc<dyn ContainerDeployer> = deployer.clone();
    job.deploy_single_replica(
        "app:1",
        context,
        0,
        None,
        &target,
        ReplicaTarget {
            assignment,
            docker_socket_required,
            image_store: None,
        },
    )
    .await
}

/// Nothing was created, so nothing may be tracked or retained.
fn assert_nothing_created(job: &DeployImageJob, deployer: &ScriptedDeployer) {
    assert_eq!(deployer.creations(), 0, "the create call must not run");
    assert_nothing_tracked(job);
}

fn assert_nothing_tracked(job: &DeployImageJob) {
    assert!(job.container_ids.lock().unwrap().is_empty());
    assert!(job.replica_deployers.lock().unwrap().is_empty());
    assert!(job.failed_candidates.lock().unwrap().is_empty());
}

/// The leak rule: a failure after the create must leave the container
/// tracked with its owning deployer, so cleanup can remove it from the
/// node it actually runs on.
async fn assert_tracked_and_removable(
    job: &DeployImageJob,
    context: &WorkflowContext,
    deployer: &ScriptedDeployer,
) {
    assert_eq!(
        job.container_ids.lock().unwrap().as_slice(),
        [CONTAINER_ID],
        "a created container must stay tracked"
    );
    assert!(job
        .replica_deployers
        .lock()
        .unwrap()
        .contains_key(CONTAINER_ID));
    job.cleanup_container(context)
        .await
        .expect("cleanup must succeed");
    assert_eq!(
        deployer.removed.lock().unwrap().as_slice(),
        [CONTAINER_ID],
        "cleanup must remove it through the deployer that created it"
    );
}

fn execution_message(error: WorkflowError) -> String {
    match error {
        WorkflowError::JobExecutionFailed(message) => message,
        other => panic!("expected JobExecutionFailed, got {other:?}"),
    }
}

/// An HTTP server answering every request with `status`.
async fn spawn_http_server(status: &'static str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).await;
            let response =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    port
}

/// A port nothing is listening on.
async fn closed_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

/// Inspection result proving a private-only bind for a remote replica.
fn privately_bound(host_port: u16) -> Result<ContainerInfo, String> {
    Ok(ContainerInfo {
        status: DeployerContainerStatus::Running,
        restart_count: Some(0),
        ports: vec![PortMapping {
            host_port,
            container_port: 3000,
            protocol: Protocol::Tcp,
            host_ip: Some("127.0.0.1".to_string()),
        }],
        ..Default::default()
    })
}

// Prepare phase: every failure happens before the create call.

const DATABASE_URL: &str = "postgres://app:db-password-41c7@db:5432/app";
const REMOTE_DATABASE_URL: &str = "postgres://app:db-password-41c7@db.temps.local:5432/app";
const DEPLOYMENT_TOKEN: &str = "dt_0123456789abcdef0123456789abcdef";
const TLS_KEY: &str = "declared-secret-value-9e2b";

/// A job whose replicas get linked-service, platform and user variables
/// and one declared secret, with the environment's credential delivery.
fn job_delivering(
    delivery: Option<
        temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery,
    >,
    deployer: &Arc<ScriptedDeployer>,
) -> DeployImageJob {
    let variables = |database_url: &str| {
        HashMap::from([
            ("DATABASE_URL".to_string(), database_url.to_string()),
            ("TEMPS_API_TOKEN".to_string(), DEPLOYMENT_TOKEN.to_string()),
            ("CRON_SECRET".to_string(), DEPLOYMENT_TOKEN.to_string()),
            (
                "OTEL_EXPORTER_OTLP_HEADERS".to_string(),
                format!("x-temps-project=web,authorization=Bearer {DEPLOYMENT_TOKEN}"),
            ),
            (
                "TEMPS_API_URL".to_string(),
                "https://temps.internal/api".to_string(),
            ),
            ("LOG_LEVEL".to_string(), "info".to_string()),
        ])
    };
    let mut builder = builder()
        .environment_variables(variables(DATABASE_URL))
        .remote_environment_variables(Some(variables(REMOTE_DATABASE_URL)))
        .secrets(HashMap::from([(
            "TLS_KEY".to_string(),
            TLS_KEY.to_string(),
        )]));
    if let Some(delivery) = delivery {
        builder = builder.credential_delivery(delivery);
    }
    builder.build(deployer.clone()).unwrap()
}

const CREDENTIAL_VALUES: [&str; 4] = [
    "db-password-41c7",
    DEPLOYMENT_TOKEN,
    TLS_KEY,
    "authorization=Bearer",
];

/// ADR-137: an environment on `env` delivery (every environment from
/// before the column, and the column default) creates its containers
/// from exactly the request it did before.
#[tokio::test]
async fn env_delivery_leaves_the_create_request_unchanged() {
    use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
    let deployer = Arc::new(ScriptedDeployer::default());
    let context = context_writing_to(&Arc::default());
    for assignment in [NodeAssignment::Local, remote_on("10.0.0.9")] {
        let untouched = job_delivering(None, &deployer)
            .prepare_replica("app:1", &context, 0, &assignment)
            .await
            .unwrap()
            .request;
        let explicit = job_delivering(Some(EnvironmentCredentialDelivery::Env), &deployer)
            .prepare_replica("app:1", &context, 0, &assignment)
            .await
            .unwrap()
            .request;
        assert_eq!(untouched.environment_vars, explicit.environment_vars);
        assert_eq!(untouched.secrets, explicit.secrets);

        let database_url = if assignment.is_local() {
            DATABASE_URL
        } else {
            REMOTE_DATABASE_URL
        };
        assert_eq!(untouched.environment_vars["DATABASE_URL"], database_url);
        assert_eq!(
            untouched.environment_vars["TEMPS_API_TOKEN"],
            DEPLOYMENT_TOKEN
        );
        assert_eq!(untouched.environment_vars["CRON_SECRET"], DEPLOYMENT_TOKEN);
        assert!(untouched.environment_vars["OTEL_EXPORTER_OTLP_HEADERS"].contains(DEPLOYMENT_TOKEN));
        assert!(
            !untouched
                .environment_vars
                .keys()
                .any(|name| name.ends_with("_FILE")),
            "no file pointer is added under env delivery"
        );
        assert_eq!(
            untouched.secrets,
            HashMap::from([("TLS_KEY".to_string(), TLS_KEY.to_string())]),
            "only the declared secret is a file"
        );
    }
}

/// A variable marked secret is a file on this host and on a worker,
/// although nothing about it looks like a credential. Under `env` it is
/// the variable it always was.
#[tokio::test]
async fn file_delivery_moves_a_variable_marked_secret_whatever_it_is_called() {
    use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
    let deployer = Arc::new(ScriptedDeployer::default());
    let variables = HashMap::from([
        ("SMTP_PASS".to_string(), "correct horse".to_string()),
        ("SMTP_HOST".to_string(), "mail.example.test".to_string()),
    ]);
    for assignment in [NodeAssignment::Local, remote_on("10.0.0.9")] {
        for (delivery, as_file) in [
            (EnvironmentCredentialDelivery::File, true),
            (EnvironmentCredentialDelivery::Env, false),
        ] {
            let request = builder()
                .environment_variables(variables.clone())
                .remote_environment_variables(Some(variables.clone()))
                .secret_variables(["SMTP_PASS".to_string()].into())
                .credential_delivery(delivery)
                .build(deployer.clone())
                .unwrap()
                .prepare_replica(
                    "app:1",
                    &context_writing_to(&Arc::default()),
                    0,
                    &assignment,
                )
                .await
                .unwrap()
                .request;
            assert_eq!(request.environment_vars.contains_key("SMTP_PASS"), !as_file);
            assert_eq!(request.secrets.contains_key("SMTP_PASS"), as_file);
            assert_eq!(request.environment_vars["SMTP_HOST"], "mail.example.test");
            // What a job run beside the container later reads.
            assert_eq!(
                crate::services::credential_delivery::delivered_as_files(&request.labels),
                as_file
            );
        }
    }
}

/// ADR-137: under `file` delivery the request a container is created
/// from, on this host or on a worker, carries no credential as a
/// variable. The deployment token follows the same path as every other
/// credential.
#[tokio::test]
async fn file_delivery_keeps_every_credential_out_of_the_create_request_environment() {
    use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
    let deployer = Arc::new(ScriptedDeployer::default());
    for assignment in [NodeAssignment::Local, remote_on("10.0.0.9")] {
        let writer = Arc::new(RecordingLogWriter::default());
        let context = context_writing_to(&writer);
        let before = job_delivering(None, &deployer)
            .prepare_replica("app:1", &context, 0, &assignment)
            .await
            .unwrap()
            .request;
        let request = job_delivering(Some(EnvironmentCredentialDelivery::File), &deployer)
            .prepare_replica("app:1", &context, 0, &assignment)
            .await
            .unwrap()
            .request;

        let moved = [
            "CRON_SECRET",
            "DATABASE_URL",
            "OTEL_EXPORTER_OTLP_HEADERS",
            "TEMPS_API_TOKEN",
        ];
        for name in moved {
            assert!(
                !request.environment_vars.contains_key(name),
                "{name} is still a variable"
            );
            assert_eq!(
                request.secrets.get(name),
                before.environment_vars.get(name),
                "{name}'s file holds the value the variable had"
            );
            assert_eq!(
                request.environment_vars[&format!("{name}_FILE")],
                format!("/run/secrets/{name}")
            );
        }
        for (name, value) in &request.environment_vars {
            for credential in CREDENTIAL_VALUES {
                assert!(
                    !value.contains(credential),
                    "{name} still carries a credential"
                );
            }
        }
        assert_eq!(request.secrets["TLS_KEY"], TLS_KEY, "declared secrets stay");
        assert_eq!(request.secrets.len(), moved.len() + 1);

        // Everything that is not a credential is delivered as before.
        for (name, value) in &before.environment_vars {
            if !moved.contains(&name.as_str()) {
                assert_eq!(request.environment_vars.get(name), Some(value), "{name}");
            }
        }
        assert_eq!(
            request.environment_vars["TEMPS_API_URL"],
            "https://temps.internal/api"
        );

        // The deployment log names what moved and never a value.
        let lines = writer.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains(
                "Delivering 4 credential variable(s) as files under /run/secrets instead \
                 of the container environment: CRON_SECRET, DATABASE_URL, \
                 OTEL_EXPORTER_OTLP_HEADERS, TEMPS_API_TOKEN"
            ),
            "{lines}"
        );
        for credential in CREDENTIAL_VALUES {
            assert!(!lines.contains(credential), "the log carries a credential");
        }
    }
}

/// A credential whose name cannot be a file name is refused before a
/// container exists, instead of being left in the environment.
#[tokio::test]
async fn file_delivery_refuses_a_credential_it_cannot_name_before_anything_is_created() {
    use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder()
        .environment_variables(HashMap::from([(
            "API-TOKEN".to_string(),
            "tok-abcdef123456".to_string(),
        )]))
        .credential_delivery(EnvironmentCredentialDelivery::File)
        .build(deployer.clone())
        .unwrap();
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    match error {
        WorkflowError::JobValidationFailed(message) => {
            assert!(message.contains("Deployment 7"), "{message}");
            assert!(message.contains("'API-TOKEN'"), "{message}");
            assert!(!message.contains("tok-abcdef123456"), "{message}");
        }
        other => panic!("expected JobValidationFailed, got {other:?}"),
    }
    assert_nothing_created(&job, &deployer);
}

#[tokio::test]
async fn an_invalid_health_probe_fails_before_anything_is_created() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder()
        .health(Some(HealthCheckConfig {
            probe_type: Some("gopher".to_string()),
            ..Default::default()
        }))
        .build(deployer.clone())
        .unwrap();
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    match error {
        WorkflowError::JobValidationFailed(message) => {
            assert!(message.contains("deployment 7"), "{message}");
            assert!(message.contains("gopher"), "{message}");
        }
        other => panic!("expected JobValidationFailed, got {other:?}"),
    }
    assert_nothing_created(&job, &deployer);
}

#[tokio::test]
async fn an_unreadable_repository_health_config_fails_before_anything_is_created() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder().build(deployer.clone()).unwrap();
    let mut context = context_writing_to(&Arc::default());
    context
        .set_output("build", "health", "not a health config")
        .unwrap();

    deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    assert_nothing_created(&job, &deployer);
}

#[tokio::test]
async fn a_remote_port_lookup_failure_fails_before_anything_is_created() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder()
        .configured_port(None)
        .build(deployer.clone())
        .unwrap();
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &remote_on("10.0.0.9"), false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(message.contains("build node 9"), "{message}");
    assert_nothing_created(&job, &deployer);
}

#[tokio::test]
async fn a_public_worker_address_is_refused_before_anything_is_created() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &remote_on("8.8.8.8"), false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(message.contains("'8.8.8.8' is public"), "{message}");
    assert_nothing_created(&job, &deployer);
}

#[tokio::test]
async fn an_unreachable_linked_service_is_refused_before_anything_is_created() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder()
        .cross_node_service_blockers(vec![crate::services::CrossNodeServiceBlocker {
            service_id: 3,
            service_name: "db".to_string(),
            node_id: None,
            fqdn: None,
            detail: "cluster DNS is disabled".to_string(),
            remedy: "enable cluster DNS".to_string(),
            setup_path: "/settings".to_string(),
        }])
        .build(deployer.clone())
        .unwrap();
    let writer = Arc::new(RecordingLogWriter::default());
    let context = context_writing_to(&writer);

    let error = deploy(&job, &context, &deployer, &remote_on("10.0.0.9"), false)
        .await
        .unwrap_err();

    assert!(
        matches!(
            error,
            WorkflowError::CrossNodeServiceUnreachable { ref node_name, .. }
                if node_name == "worker-9"
        ),
        "{error:?}"
    );
    // The deploy log is where the operator sees this.
    assert!(writer
        .lines
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("worker-9")));
    assert_nothing_created(&job, &deployer);
}

/// A worker replica on the node that runs the blocked service shares its
/// app network, so the service's container name still resolves: the
/// guard must let it through with the remote env (which keeps that
/// name), instead of demanding an overlay DNS record it does not need.
#[tokio::test]
async fn a_replica_on_the_services_own_node_is_not_blocked() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let mut remote = HashMap::new();
    remote.insert(
        "DATABASE_URL".to_string(),
        "postgres://app:pw@postgres-db:5432/app".to_string(),
    );
    let job = builder()
        .remote_environment_variables(Some(remote))
        .cross_node_service_blockers(vec![crate::services::CrossNodeServiceBlocker {
            service_id: 3,
            service_name: "db".to_string(),
            node_id: Some(9),
            fqdn: None,
            detail: "no internal DNS record".to_string(),
            remedy: "restart the service".to_string(),
            setup_path: "/storage/3".to_string(),
        }])
        .build(deployer.clone())
        .unwrap();
    let context = context_writing_to(&Arc::default());

    // `remote_on` schedules on node 9, where the service runs. What
    // happens after the container is created is not under test here.
    let result = deploy(&job, &context, &deployer, &remote_on("10.0.0.9"), false).await;

    assert!(
        !matches!(
            result,
            Err(WorkflowError::CrossNodeServiceUnreachable { .. })
        ),
        "{result:?}"
    );
    let requests = deployer.requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "the replica must have been created");
    assert_eq!(
        requests[0].environment_vars["DATABASE_URL"],
        "postgres://app:pw@postgres-db:5432/app"
    );
}

/// A blocked service on the control plane is out of reach of workers
/// only: a replica on the control plane reaches it by container name.
#[tokio::test]
async fn a_local_replica_is_not_blocked_by_a_service_on_the_control_plane() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder()
        .cross_node_service_blockers(vec![crate::services::CrossNodeServiceBlocker {
            service_id: 3,
            service_name: "db".to_string(),
            node_id: None,
            fqdn: None,
            detail: "cluster DNS is disabled".to_string(),
            remedy: "enable cluster DNS".to_string(),
            setup_path: "/settings".to_string(),
        }])
        .build(deployer.clone())
        .unwrap();
    let context = context_writing_to(&Arc::default());

    deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .expect("a control-plane replica reaches services by name");

    let requests = deployer.requests.lock().unwrap();
    let env = &requests[0].environment_vars;
    assert_eq!(env["TEMPS_NODE_NAME"], "control-plane");
    assert_eq!(env["TEMPS_NODE_ID"], "0");
    assert_eq!(env["TEMPS_REPLICA"], "1");
}

/// A replica on the control plane linked to a blocked service on a
/// worker would get a container name that only resolves on that worker:
/// it is refused with the reason, before any container is created.
#[tokio::test]
async fn a_local_replica_is_refused_when_a_worker_service_is_unreachable() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder()
        .cross_node_service_blockers(vec![crate::services::CrossNodeServiceBlocker {
            service_id: 3,
            service_name: "db".to_string(),
            node_id: Some(9),
            fqdn: None,
            detail: "cluster DNS is disabled".to_string(),
            remedy: "enable cluster DNS".to_string(),
            setup_path: "/settings".to_string(),
        }])
        .build(deployer.clone())
        .unwrap();
    let writer = Arc::new(RecordingLogWriter::default());
    let context = context_writing_to(&writer);

    let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    assert!(
        matches!(
            error,
            WorkflowError::CrossNodeServiceUnreachable { ref node_name, .. }
                if node_name == "control-plane"
        ),
        "{error:?}"
    );
    assert!(writer
        .lines
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("cluster DNS is disabled")));
    assert_nothing_created(&job, &deployer);
}

/// A replica on the control plane starts with the local map, which the
/// planner has already pointed at a worker service's internal DNS name;
/// the remote map is for workers only.
#[tokio::test]
async fn a_local_replica_starts_with_the_control_plane_map() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder()
        .environment_variables(HashMap::from([(
            "DATABASE_URL".to_string(),
            "postgres://app:pw@db.temps.local:5432/app".to_string(),
        )]))
        .remote_environment_variables(Some(HashMap::from([(
            "DATABASE_URL".to_string(),
            "postgres://app:pw@remote-only.example:5432/app".to_string(),
        )])))
        .build(deployer.clone())
        .unwrap();
    let context = context_writing_to(&Arc::default());

    deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .expect("the replica starts");

    let requests = deployer.requests.lock().unwrap();
    assert_eq!(
        requests[0].environment_vars["DATABASE_URL"],
        "postgres://app:pw@db.temps.local:5432/app"
    );
}

/// A replica on the control plane carries the control-plane names the
/// planner rewrote to, so this host refuses to create it if its cluster
/// resolver stopped answering after planning; a worker replica carries
/// the worker names, checked by that worker.
#[tokio::test]
async fn a_replica_carries_the_internal_names_of_its_placement() {
    let hosts = crate::services::workflow_planner::ClusterDnsHosts {
        worker: vec![
            "db.temps.local".to_string(),
            "cache.temps.local".to_string(),
        ],
        control_plane: vec!["db.temps.local".to_string()],
    };
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder()
        .environment_variables(HashMap::from([(
            "DATABASE_URL".to_string(),
            "postgres://app:pw@db.temps.local:5432/app".to_string(),
        )]))
        .cluster_dns_hosts(hosts.clone())
        .build(deployer.clone())
        .unwrap();
    let context = context_writing_to(&Arc::default());

    deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .expect("the replica starts");

    let requests = deployer.requests.lock().unwrap();
    assert_eq!(requests[0].cluster_dns_hosts, vec!["db.temps.local"]);
    assert_eq!(
        replica_cluster_dns_hosts(&hosts, &remote_on("10.0.0.9")),
        vec!["db.temps.local", "cache.temps.local"]
    );
}

/// A replica on this host of an environment that records starts with
/// the recorder as its proxy and the label that keeps it in the
/// recorder's table; one on a worker, or while the recorder does not
/// serve, starts as it always did, and the deployment log says so.
#[tokio::test]
async fn a_local_replica_of_a_recording_environment_starts_through_the_recorder() {
    use crate::services::egress_recording::RecordedEgress;
    use temps_workload_egress::steering::STEERED_LABEL;

    let recorder = "172.18.0.1:13128".parse().unwrap();
    let installation = temps_workload_egress::steering::InstallationId::from_bytes([7; 8]);
    let recorded_image =
        |recorded_egress, assignment: &NodeAssignment, isolation, image: ImageWithEnv| {
            let assignment = assignment.clone();
            async move {
                let deployer = Arc::new(ScriptedDeployer::default());
                let mut variables = HashMap::new();
                variables.insert(
                    "DATABASE_URL".to_string(),
                    "postgres://app:pw@postgres-main:5432/app".to_string(),
                );
                let job = builder()
                    .environment_variables(variables.clone())
                    .remote_environment_variables(Some(variables))
                    .recorded_egress(recorded_egress)
                    .workload_isolation(isolation)
                    .image_builder(Arc::new(image))
                    .build(deployer.clone())
                    .unwrap();
                let writer = Arc::new(RecordingLogWriter::default());
                let context = context_writing_to(&writer);
                // What the container is created with is what matters here,
                // not whether the scripted replica then becomes ready.
                let _ = deploy(&job, &context, &deployer, &assignment, false).await;
                let request = deployer
                    .requests
                    .lock()
                    .unwrap()
                    .first()
                    .cloned()
                    .expect("a container was created");
                let lines = writer.lines.lock().unwrap().join("\n");
                (request, lines)
            }
        };
    let plain_image = || ImageWithEnv(Some(vec!["PATH=/usr/bin".to_string()]));
    let recorded_with = |recorded_egress, assignment: &NodeAssignment, isolation| {
        recorded_image(recorded_egress, assignment, isolation, plain_image())
    };
    let recorded = |recorded_egress, assignment: &NodeAssignment| {
        recorded_with(
            recorded_egress,
            assignment,
            temps_workload::Isolation::Process,
        )
    };

    let (request, lines) = recorded(
        RecordedEgress::Proxy(recorder, installation),
        &NodeAssignment::Local,
    )
    .await;
    let env = &request.environment_vars;
    for name in ["HTTPS_PROXY", "https_proxy"] {
        assert_eq!(env[name], "http://172.18.0.1:13128", "{name}");
    }
    assert!(
        !env.contains_key("HTTP_PROXY") && !env.contains_key("http_proxy"),
        "plain HTTP stays direct"
    );
    assert!(
        !env.contains_key("PATH"),
        "nothing of the image's own ENV is copied"
    );
    // A database driver never goes through the HTTPS proxy: its linked
    // service's single-label name is not put in NO_PROXY, where clients
    // would also read it as a suffix.
    assert!(
        !env["NO_PROXY"]
            .split(',')
            .any(|host| host == "postgres-main"),
        "a single-label host only a database URL names is not a NO_PROXY entry: {}",
        env["NO_PROXY"]
    );
    assert!(
        env["NO_PROXY"].split(',').any(|host| host == "10.0.0.0/8"),
        "private ranges stay direct: {}",
        env["NO_PROXY"]
    );
    assert_eq!(
        request.labels[STEERED_LABEL], "0707070707070707@172.18.0.1:13128",
        "the label names the installation that steered it"
    );
    assert!(lines.contains("Recording outbound connections"), "{lines}");

    for (plan, assignment, said) in [
        (RecordedEgress::Off, NodeAssignment::Local, None),
        (
            RecordedEgress::NotServing,
            NodeAssignment::Local,
            Some("egress recorder is not serving on this node"),
        ),
        (
            RecordedEgress::Proxy(recorder, installation),
            remote_on("127.0.0.1"),
            Some("runs on a worker node, which does not record yet"),
        ),
    ] {
        let (request, lines) = recorded(plan, &assignment).await;
        assert!(
            !request.environment_vars.contains_key("HTTPS_PROXY")
                && !request.environment_vars.contains_key("NO_PROXY")
                && !request.labels.contains_key(STEERED_LABEL),
            "{plan:?} on {assignment:?} is not steered"
        );
        match said {
            Some(said) => assert!(lines.contains(said), "{plan:?}: {lines}"),
            None => assert!(!lines.contains("recording"), "{lines}"),
        }
    }

    // Only a container is known by its address: a microVM replica is
    // left with its own way out, and the log says why.
    let (request, lines) = recorded_with(
        RecordedEgress::Proxy(recorder, installation),
        &NodeAssignment::Local,
        temps_workload::Isolation::MicroVm,
    )
    .await;
    assert!(
        !request.environment_vars.contains_key("HTTPS_PROXY")
            && !request.labels.contains_key(STEERED_LABEL),
        "a microVM replica is not steered"
    );
    assert!(
        lines.contains("isolation, which does not record yet"),
        "{lines}"
    );

    // A proxy the image sets in its own ENV is the workload's route: it
    // is kept, not replaced, and the log says so. An image whose ENV
    // cannot be read is left alone too.
    for (image, said) in [
        (
            ImageWithEnv(Some(vec![
                "HTTPS_PROXY=http://image-proxy.example.com:8080".to_string(),
            ])),
            "goes through a proxy of its own (HTTPS_PROXY)",
        ),
        (
            ImageWithEnv(Some(vec![
                "ALL_PROXY=socks5://image-proxy.example.com:1080".to_string(),
            ])),
            "goes through a proxy of its own (ALL_PROXY)",
        ),
        (
            ImageWithEnv(None),
            "the image's own proxy settings could not be read",
        ),
    ] {
        let (request, lines) = recorded_image(
            RecordedEgress::Proxy(recorder, installation),
            &NodeAssignment::Local,
            temps_workload::Isolation::Process,
            image,
        )
        .await;
        assert!(
            !request.environment_vars.contains_key("HTTPS_PROXY")
                && !request.environment_vars.contains_key("NO_PROXY")
                && !request.labels.contains_key(STEERED_LABEL),
            "{said}: not steered"
        );
        assert!(lines.contains(said), "{said}: {lines}");
    }
}

// Create phase.

const PORT_TAKEN: &str = "failed to bind host port for 0.0.0.0:41000: address already in use";

#[tokio::test]
async fn a_local_replica_pins_a_host_port_so_a_restart_cannot_move_it() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .expect("a replica with no health path is ready once running");

    let requests = deployer.requests.lock().unwrap();
    assert_ne!(requests[0].port_mappings[0].host_port, 0);
}

#[tokio::test]
async fn a_local_replica_that_loses_its_port_retries_on_another() {
    let deployer = Arc::new(ScriptedDeployer {
        create_errors: Mutex::new(VecDeque::from([PORT_TAKEN.to_string()])),
        ..ScriptedDeployer::default()
    });
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    let (_, host_port, _) = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .expect("the second port is free");

    let requests = deployer.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let retried = requests[1].port_mappings[0].host_port;
    assert_ne!(retried, 0);
    assert_eq!(
        host_port, retried,
        "the port it ended up on is the one reported"
    );
}

#[tokio::test]
async fn a_local_replica_stops_retrying_when_ports_keep_being_taken() {
    let deployer = Arc::new(ScriptedDeployer {
        create_error: Some(PORT_TAKEN.to_string()),
        ..ScriptedDeployer::default()
    });
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    assert_eq!(deployer.creations(), LOCAL_HOST_PORT_ATTEMPTS as usize);
    assert!(
        error.to_string().contains("address already in use"),
        "{error}"
    );
}

#[tokio::test]
async fn only_a_lost_port_makes_a_local_replica_retry() {
    let deployer = Arc::new(ScriptedDeployer {
        create_error: Some("no space left on device".to_string()),
        ..ScriptedDeployer::default()
    });
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    assert_eq!(deployer.creations(), 1);
}

#[tokio::test]
async fn a_remote_replica_has_no_picked_port_to_retry() {
    let deployer = Arc::new(ScriptedDeployer {
        create_error: Some(PORT_TAKEN.to_string()),
        ..ScriptedDeployer::default()
    });
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
        .await
        .unwrap_err();

    assert_eq!(deployer.creations(), 1);
}

#[tokio::test]
async fn a_failed_create_leaves_nothing_tracked() {
    let deployer = Arc::new(ScriptedDeployer {
        create_error: Some("no space left".to_string()),
        ..Default::default()
    });
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(
        message.starts_with("Failed to deploy container:"),
        "{message}"
    );
    assert!(message.contains("no space left"), "{message}");
    assert_nothing_tracked(&job);
}

/// The rule the whole phase order exists for: the first fallible step after
/// the create is a log write, and it runs on an already tracked container.
/// The writer stays broken through cleanup too, as a full disk would: cleanup
/// has to remove the container without being able to log anything.
#[tokio::test]
async fn a_log_write_failure_right_after_create_cannot_leak_the_container() {
    for docker_socket_mounted in [false, true] {
        let deployer = Arc::new(ScriptedDeployer {
            docker_socket_mounted,
            ..Default::default()
        });
        let job = builder().build(deployer.clone()).unwrap();
        let writer = Arc::new(RecordingLogWriter {
            failing: deployer.created.clone(),
            ..Default::default()
        });
        let context = context_writing_to(&writer);

        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect_err("the failing log write must fail the replica");

        assert_eq!(deployer.creations(), 1);
        assert!(
            writer.failing.load(Ordering::SeqCst),
            "the writer must still be broken when cleanup runs"
        );
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }
}

// Verify phase.

#[tokio::test]
async fn a_gated_replica_without_the_socket_stays_tracked_but_is_not_a_candidate() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, true)
        .await
        .unwrap_err();

    assert!(
        matches!(error, WorkflowError::DockerSocketNotMounted { .. }),
        "{error:?}"
    );
    assert!(job.failed_candidates.lock().unwrap().is_empty());
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

/// An agent that ignores `host_ip`, or that cannot be inspected at all,
/// fails closed: the container is torn down, never retained.
#[tokio::test]
async fn an_unconfirmed_private_binding_forbids_retention_and_stays_tracked() {
    let published_on_all_interfaces = Ok(ContainerInfo {
        status: DeployerContainerStatus::Running,
        ports: vec![PortMapping {
            host_port: 49000,
            container_port: 3000,
            protocol: Protocol::Tcp,
            host_ip: Some("0.0.0.0".to_string()),
        }],
        ..Default::default()
    });
    for inspection in [
        published_on_all_interfaces,
        Err("agent unreachable".to_string()),
    ] {
        let deployer = Arc::new(ScriptedDeployer {
            reported_host_port: Some(49000),
            ..ScriptedDeployer::inspecting([inspection])
        });
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &remote_on("10.0.0.9"), false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(message.contains(CONTAINER_ID), "{message}");
        assert!(message.contains("10.0.0.9"), "{message}");
        assert!(job.retention_forbidden.load(Ordering::Acquire));
        assert!(job.failed_candidates.lock().unwrap().is_empty());
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }
}

#[tokio::test]
async fn a_confirmed_replica_is_recorded_as_a_retention_candidate_on_its_node() {
    let deployer = Arc::new(ScriptedDeployer {
        reported_host_port: Some(49000),
        ..ScriptedDeployer::inspecting([privately_bound(49000)])
    });
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    let (container_id, host_port, container_port) =
        deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
            .await
            .expect("a private bind with no health path is ready once running");

    assert_eq!(container_id, CONTAINER_ID);
    assert_eq!(host_port, 49000);
    assert_eq!(container_port, Some(3000));
    assert!(!job.retention_forbidden.load(Ordering::Acquire));
    let candidates = job.failed_candidates.lock().unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].container_id, CONTAINER_ID);
    assert_eq!(candidates[0].image_name, "app:1");
    assert_eq!(candidates[0].node_id, Some(9));
    assert_eq!(candidates[0].host_port, 49000);
}

// Wait-for-running phase. Each case is a candidate, so its logs stay
// reachable after the failure.

#[tokio::test]
async fn an_exit_during_startup_reports_why_and_stays_tracked() {
    let deployer = Arc::new(ScriptedDeployer {
        logs: Some("boom: missing module".to_string()),
        ..ScriptedDeployer::inspecting([Ok(ContainerInfo {
            status: DeployerContainerStatus::Exited,
            exit_code: Some(3),
            restart_count: Some(0),
            ..Default::default()
        })])
    });
    let job = builder().build(deployer.clone()).unwrap();
    let writer = Arc::new(RecordingLogWriter::default());
    let context = context_writing_to(&writer);

    let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(
        message.starts_with("Container exited during startup"),
        "{message}"
    );
    assert!(
        !message.contains("boom"),
        "runtime output stays out of the failure reason: {message}"
    );
    assert!(writer
        .lines
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("boom: missing module")));
    assert_eq!(job.failed_candidates.lock().unwrap().len(), 1);
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

const TINI_EPERM: &str = "[FATAL tini (7)] exec /app/server failed: Operation not permitted";

fn net_bind_service() -> temps_workload::FileCapabilities {
    temps_workload::FileCapabilities {
        permitted: vec!["NET_BIND_SERVICE".to_string()],
        effective: true,
    }
}

fn crash_looping(
    logs: &str,
    exit_code: i32,
    file_capabilities: Option<Result<Option<temps_workload::FileCapabilities>, String>>,
) -> Arc<ScriptedDeployer> {
    Arc::new(ScriptedDeployer {
        logs: Some(logs.to_string()),
        file_capabilities,
        ..ScriptedDeployer::inspecting([Ok(ContainerInfo {
            status: DeployerContainerStatus::Running,
            exit_code: Some(exit_code),
            restart_count: Some(CRASH_LOOP_RESTART_THRESHOLD),
            ..Default::default()
        })])
    })
}

#[tokio::test]
async fn an_entrypoint_needing_a_capability_is_annotated_and_explained() {
    let deployer = crash_looping(TINI_EPERM, 1, Some(Ok(Some(net_bind_service()))));
    let job = builder().build(deployer.clone()).unwrap();
    let writer = Arc::new(RecordingLogWriter::default());
    let context = context_writing_to(&writer);

    let message = execution_message(
        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err(),
    );
    assert!(
            message.starts_with(
                "Container keeps restarting during startup [entrypoint_needs_capability: NET_BIND_SERVICE verified] ("
            ),
            "{message}"
        );
    assert!(!message.contains("/app/server"), "{message}");
    assert_eq!(
        deployer.capability_reads.lock().unwrap().as_slice(),
        ["/app/server"]
    );
    let lines = writer.lines.lock().unwrap().clone();
    assert!(
            lines.iter().any(|line| line.contains(
                "The image's entrypoint /app/server needs the Linux capability NET_BIND_SERVICE (set with setcap), which Temps removes by default. Allow it for this project and redeploy, or remove it from the image (`setcap -r /app/server`) and listen on a port above 1024."
            )),
            "{lines:?}"
        );

    // The classifier reads the annotation from the persisted reason.
    let reason = format!(
        "Job execution failed: Required job 'deploy_container' failed: {:?}",
        Some(format!("Job execution failed: {message}"))
    );
    let info = crate::services::describe_failure(Some(&reason), Some(7)).unwrap();
    assert_eq!(
        info.code,
        crate::services::DeploymentFailureCode::EntrypointNeedsCapability
    );
    assert!(info.suggested_fix.is_some());
}

#[tokio::test]
async fn an_image_that_has_to_start_as_root_is_annotated_and_explained() {
    let output = "ready for start up\nnginx: [emerg] chown(\"/var/cache/nginx/client_temp\", 101) failed (1: Operation not permitted)";
    let deployer = crash_looping(output, 1, None);
    let job = builder().build(deployer.clone()).unwrap();
    let writer = Arc::new(RecordingLogWriter::default());
    let context = context_writing_to(&writer);

    let message = execution_message(
        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err(),
    );
    assert!(
        message.starts_with("Container keeps restarting during startup [image_needs_root] ("),
        "{message}"
    );
    // The image's own words stay in the job log.
    assert!(!message.contains("client_temp"), "{message}");
    let lines = writer.lines.lock().unwrap().clone();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("nginxinc/nginx-unprivileged instead of nginx")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn unreadable_file_capabilities_infer_net_bind_service() {
    let deployer = crash_looping(TINI_EPERM, 1, Some(Err("archive refused".to_string())));
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());
    let message = execution_message(
        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err(),
    );
    assert!(
        message.contains("[entrypoint_needs_capability: NET_BIND_SERVICE inferred]"),
        "{message}"
    );
}

#[tokio::test]
async fn other_crash_loops_and_binaries_without_file_capabilities_are_not_annotated() {
    for (logs, exit_code, caps) in [
        // A 126 that is EACCES, not EPERM: never probes the binary.
        ("sh: /app/server: Permission denied", 126, None),
        // An ordinary crash loop.
        ("Error: Cannot find module '/app/server.js'", 1, None),
        // EPERM, but the binary has no file capabilities.
        (TINI_EPERM, 1, Some(Ok(None))),
    ] {
        let deployer = crash_looping(logs, exit_code, caps);
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());
        let message = execution_message(
            deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
                .await
                .unwrap_err(),
        );
        assert!(
            message.starts_with("Container keeps restarting during startup ("),
            "{logs}: {message}"
        );
    }
}

#[tokio::test]
async fn a_capability_the_project_already_allows_is_not_suggested_again() {
    let deployer = crash_looping(TINI_EPERM, 1, Some(Ok(Some(net_bind_service()))));
    let job = builder()
        .allowed_capabilities(vec![temps_workload::ContainerCapability::NetBindService])
        .build(deployer.clone())
        .unwrap();
    let writer = Arc::new(RecordingLogWriter::default());
    let context = context_writing_to(&writer);
    let message = execution_message(
        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err(),
    );
    assert!(
        !message.contains("entrypoint_needs_capability"),
        "{message}"
    );
    assert!(writer
        .lines
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("which this project already allows")));
}

#[tokio::test]
async fn a_crash_loop_during_startup_fails_and_stays_tracked() {
    let deployer = Arc::new(ScriptedDeployer::inspecting([Ok(ContainerInfo {
        status: DeployerContainerStatus::Running,
        restart_count: Some(CRASH_LOOP_RESTART_THRESHOLD),
        ..Default::default()
    })]));
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(message.contains("keeps restarting"), "{message}");
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

#[tokio::test]
async fn an_uninspectable_container_times_out_and_stays_tracked() {
    let deployer = Arc::new(ScriptedDeployer::inspecting([Err(
        "no such container".to_string()
    )]));
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(
        message.contains("could not be inspected within the startup timeout"),
        "{message}"
    );
    for detail in [
        format!("Deployment {}", context.deployment_id),
        job.job_id.clone(),
        "waiting for the container to run".to_string(),
        "control-plane".to_string(),
        "limit ".to_string(),
        "waited ".to_string(),
        "no such container".to_string(),
    ] {
        assert!(message.contains(&detail), "missing {detail}: {message}");
    }
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

#[tokio::test]
async fn a_stalled_inspection_keeps_the_earlier_inspection_error() {
    let deployer = Arc::new(ScriptedDeployer {
        stall_after_inspections: true,
        ..ScriptedDeployer::inspecting([Err("permission denied".to_string())])
    });
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(
        message.contains("could not be inspected within the startup timeout"),
        "{message}"
    );
    assert!(
        message.contains("Last inspection failed: ") && message.contains("permission denied"),
        "the earlier cause must survive the stalled retry: {message}"
    );
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

#[tokio::test]
async fn a_container_that_never_starts_names_its_state_and_stays_tracked() {
    for (status, expected) in [
        (DeployerContainerStatus::Created, "'created'"),
        (DeployerContainerStatus::Paused, "'Paused'"),
    ] {
        let deployer = Arc::new(ScriptedDeployer::inspecting([state(status)]));
        let job = builder().build(deployer.clone()).unwrap();
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err();

        let message = execution_message(error);
        assert!(
            message.starts_with("Container took too long to start"),
            "{message}"
        );
        assert!(message.contains(expected), "{message}");
        assert_tracked_and_removable(&job, &context, &deployer).await;
    }
}

#[tokio::test]
async fn a_process_probe_diagnoses_the_exit_it_saw_not_the_next_attempt() {
    // The probe sees the 126 exit; by the time the failure is diagnosed
    // the container has restarted and reports Running with exit code 0.
    let deployer = Arc::new(ScriptedDeployer {
        logs: Some("sh: /app/server: Operation not permitted".to_string()),
        file_capabilities: Some(Ok(Some(net_bind_service()))),
        ..ScriptedDeployer::inspecting([
            state(DeployerContainerStatus::Running),
            Ok(ContainerInfo {
                status: DeployerContainerStatus::Exited,
                exit_code: Some(126),
                restart_count: Some(1),
                ..Default::default()
            }),
            Ok(ContainerInfo {
                status: DeployerContainerStatus::Running,
                exit_code: Some(0),
                restart_count: Some(1),
                ..Default::default()
            }),
        ])
    });
    let job = builder()
        .health(Some(HealthCheckConfig {
            probe_type: Some("process".to_string()),
            ..Default::default()
        }))
        .build(deployer.clone())
        .unwrap();
    let context = context_writing_to(&Arc::default());

    let message = execution_message(
        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .unwrap_err(),
    );
    assert!(
        message.contains("[entrypoint_needs_capability: NET_BIND_SERVICE verified]"),
        "{message}"
    );
    assert_eq!(
        deployer.capability_reads.lock().unwrap().as_slice(),
        ["/app/server"]
    );
}

// Readiness phase.

#[tokio::test]
async fn a_port_probe_on_a_portless_worker_is_refused_and_stays_tracked() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder()
        .configured_port(None)
        .health(Some(HealthCheckConfig {
            probe_type: Some("tcp".to_string()),
            ..Default::default()
        }))
        .build(deployer.clone())
        .unwrap();
    let context = {
        let mut context = context_writing_to(&Arc::default());
        context
            .set_output(
                "build",
                "image_config",
                crate::jobs::build_image::BuiltImageConfig {
                    exposed_ports: Vec::new(),
                    working_dir: None,
                    user: None,
                    entrypoint: Vec::new(),
                },
            )
            .unwrap();
        context
    };

    let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .unwrap_err();

    match error {
        WorkflowError::JobValidationFailed(message) => {
            assert!(message.contains("health.type: tcp"), "{message}");
        }
        other => panic!("expected JobValidationFailed, got {other:?}"),
    }
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

/// A game server with no HTTP port: its only TCP port is a public one
/// (ADR-143), on the address of the server it runs on.
#[tokio::test]
async fn a_tcp_probe_knocks_on_a_port_that_is_only_public() {
    let health = HealthCheckConfig {
        probe_type: Some("tcp".to_string()),
        ..Default::default()
    };
    let job = builder()
        .configured_port(None)
        .build(Arc::new(ScriptedDeployer::default()));
    let job = job.unwrap();
    let context = context_writing_to(&Arc::default());
    let deployer: Arc<dyn ContainerDeployer> = Arc::new(ScriptedDeployer::inspecting([state(
        DeployerContainerStatus::Running,
    )]));
    let assignment = remote_on("10.0.0.9");
    let replica = |host_port| CreatedReplica {
        context: &context,
        deployer: &deployer,
        assignment: &assignment,
        result: DeployResult {
            container_id: CONTAINER_ID.to_string(),
            container_name: "web".to_string(),
            container_port: 0,
            host_port: 0,
            status: DeployerContainerStatus::Running,
            docker_socket_mounted: false,
        },
        container_port: None,
        public_tcp: Some(PortMapping {
            host_port,
            container_port: 25565,
            protocol: Protocol::Tcp,
            host_ip: Some("127.0.0.1".to_string()),
        }),
        closes_tcp: false,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let open = listener.local_addr().unwrap().port();
    let clock = StartupClock::start(Duration::from_secs(5));
    job.wait_for_replica_ready(&replica(open), &health, None, &clock)
        .await
        .unwrap();

    let clock = StartupClock::start(Duration::from_secs(1));
    let error = job
        .wait_for_replica_ready(&replica(closed_port().await), &health, None, &clock)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("health.type: tcp"), "{error}");
}

/// Removing the last public port: a deployment that failed here would bring
/// back the version that has it open.
#[tokio::test]
async fn a_tcp_probe_does_not_keep_the_port_it_used_open() {
    let health = HealthCheckConfig {
        probe_type: Some("tcp".to_string()),
        stable_for: 1,
        ..Default::default()
    };
    let job = builder()
        .configured_port(None)
        .build(Arc::new(ScriptedDeployer::default()))
        .unwrap();
    let writer = Arc::new(RecordingLogWriter::default());
    let context = context_writing_to(&writer);
    let assignment = NodeAssignment::Local;
    for (closes_tcp, status, ready) in [
        (true, DeployerContainerStatus::Running, true),
        (true, DeployerContainerStatus::Exited, false),
        (false, DeployerContainerStatus::Running, false),
    ] {
        let deployer: Arc<dyn ContainerDeployer> =
            Arc::new(ScriptedDeployer::inspecting([state(status.clone())]));
        let replica = CreatedReplica {
            context: &context,
            deployer: &deployer,
            assignment: &assignment,
            result: DeployResult {
                container_id: CONTAINER_ID.to_string(),
                container_name: "web".to_string(),
                container_port: 0,
                host_port: 0,
                status: status.clone(),
                docker_socket_mounted: false,
            },
            container_port: None,
            public_tcp: None,
            closes_tcp,
        };
        let clock = StartupClock::start(Duration::from_secs(5));
        let result = job
            .wait_for_replica_ready(&replica, &health, None, &clock)
            .await;
        assert_eq!(result.is_ok(), ready, "{closes_tcp} {status:?}: {result:?}");
    }
    let lines = writer.lines.lock().unwrap();
    assert!(
        lines.iter().any(|line| line.contains("no port left to")),
        "{lines:?}"
    );
}

/// After the port is gone: a rollback or a failover runs the same image with
/// the same setting, and nobody can edit it first. A worker that never had a
/// public port still fails, and so does a website that forgot to declare its
/// own: it would lose its route.
#[tokio::test]
async fn a_tcp_probe_without_a_port_passes_only_after_a_public_one_was_removed() {
    use std::collections::BTreeMap;
    for (was_public, last_port, ready) in [
        (true, None, true),
        (true, Some(3000), false),
        (false, None, false),
    ] {
        let now = chrono::Utc::now();
        let last: temps_entities::deployments::Model = serde_json::from_value(serde_json::json!({
            "id": 6, "project_id": 2, "environment_id": 3, "slug": "last", "state": "completed",
            "created_at": now, "updated_at": now, "docker_socket_mounted": false,
        }))
        .unwrap();
        let port = BTreeMap::from([("container_port", sea_orm::Value::Int(last_port))]);
        let public = BTreeMap::from([("port", sea_orm::Value::Int(Some(7777)))]);
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![last]])
                .append_query_results([if was_public { vec![public] } else { vec![] }])
                .append_query_results([vec![port]])
                .into_connection(),
        );
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://test:test@localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let (queue, _jobs) =
            temps_queue::BroadcastQueueService::create_job_queue_arc_with_receiver(1);
        let rollout = crate::services::public_ports::PublicPortRollout::new(
            db.clone(),
            Arc::new(temps_workload_ports::PublicPortService::new(
                db.clone(),
                Default::default(),
                temps_host_policy::LocalHostPolicy::unrestricted(),
            )),
            Arc::new(ScriptedDeployer::default()),
            Arc::new(temps_config::ConfigService::new(
                Arc::new(server_config),
                db,
            )),
            Arc::new(temps_core::EncryptionService::new(&"ab".repeat(32)).unwrap()),
            queue,
        );
        let job = builder()
            .configured_port(None)
            .public_ports(Some(Arc::new(rollout)))
            .build(Arc::new(ScriptedDeployer::default()))
            .unwrap();
        let deployer: Arc<dyn ContainerDeployer> = Arc::new(ScriptedDeployer::inspecting([state(
            DeployerContainerStatus::Running,
        )]));
        let context = context_writing_to(&Arc::default());
        let replica = CreatedReplica {
            context: &context,
            deployer: &deployer,
            assignment: &NodeAssignment::Local,
            result: DeployResult {
                container_id: CONTAINER_ID.to_string(),
                container_name: "web".to_string(),
                container_port: 0,
                host_port: 0,
                status: DeployerContainerStatus::Running,
                docker_socket_mounted: false,
            },
            container_port: None,
            public_tcp: None,
            closes_tcp: false,
        };
        let health = HealthCheckConfig {
            probe_type: Some("tcp".to_string()),
            stable_for: 1,
            ..Default::default()
        };
        let clock = StartupClock::start(Duration::from_secs(5));
        let result = job
            .wait_for_replica_ready(&replica, &health, None, &clock)
            .await;
        assert_eq!(
            result.is_ok(),
            ready,
            "{was_public} {last_port:?}: {result:?}"
        );
    }
}

/// The image of a game has its port in `EXPOSE`, also after the public port
/// is removed. Taken for a web port, the game would be asked for HTTP and
/// fail, or get a route it cannot serve.
#[tokio::test]
async fn a_port_that_was_public_does_not_become_the_web_port() {
    let game = FormerPorts {
        public_tcp: vec![7777],
        had_web_port: false,
    };
    let website = FormerPorts {
        had_web_port: true,
        ..game.clone()
    };
    let job = |configured: Option<u16>| {
        builder()
            .configured_port(configured)
            .build(Arc::new(ScriptedDeployer::default()))
            .unwrap()
    };
    for (former, exposed, claimed, configured, expected) in [
        (&game, vec![7777], vec![], None, None),
        // Public again: it is the claim that says so.
        (&game, vec![7777], vec![7777], None, None),
        // It serves a website there after all, and its settings say so.
        (&game, vec![7777], vec![], Some(7777), Some(7777)),
        (&game, vec![7777, 8080], vec![], None, Some(8080)),
        // Whichever the image lists first.
        (&website, vec![7777, 3000], vec![], None, Some(3000)),
        // Losing its route is worse than guessing its port.
        (&website, vec![7777], vec![], None, Some(7777)),
        (&website, vec![7777], vec![7777], None, None),
        (
            &FormerPorts::default(),
            vec![7777],
            vec![],
            None,
            Some(7777),
        ),
    ] {
        let writer = Arc::new(RecordingLogWriter::default());
        let mut context = context_writing_to(&writer);
        context
            .set_output(
                "build",
                "image_config",
                crate::jobs::build_image::BuiltImageConfig {
                    exposed_ports: exposed.clone(),
                    working_dir: None,
                    user: None,
                    entrypoint: Vec::new(),
                },
            )
            .unwrap();
        let case = format!("{former:?} {exposed:?} {claimed:?} {configured:?}");
        let explained = expected.is_none() && claimed.is_empty();
        let port = job(configured)
            .resolve_web_port("app:1", &context, &NodeAssignment::Local, claimed, former)
            .await
            .unwrap();
        assert_eq!(port, expected, "{case}");
        let lines = writer.lines.lock().unwrap();
        assert_eq!(
            lines.iter().any(|line| line.contains("7777 was public")),
            explained,
            "{case}: {lines:?}"
        );
    }
}

#[tokio::test]
async fn a_failed_exec_probe_writes_the_startup_logs_and_stays_tracked() {
    let deployer = Arc::new(ScriptedDeployer {
        logs: Some("worker never came up".to_string()),
        ..Default::default()
    });
    let job = builder()
        .health(Some(HealthCheckConfig {
            probe_type: Some("exec".to_string()),
            command: vec!["check".to_string()],
            ..Default::default()
        }))
        .build(deployer.clone())
        .unwrap();
    let writer = Arc::new(RecordingLogWriter::default());
    let context = context_writing_to(&writer);

    deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .expect_err("a probe that never passes must fail the replica");

    assert!(writer
        .lines
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("worker never came up")));
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

/// Deployer and job for an HTTP-probed replica on `host_port`: the first
/// inspection proves the private bind, then `inspections` play in order.
fn http_probed(
    host_port: u16,
    inspections: Vec<Result<ContainerInfo, String>>,
) -> (Arc<ScriptedDeployer>, DeployImageJob) {
    let mut script = vec![privately_bound(host_port), privately_bound(host_port)];
    script.extend(inspections);
    let deployer = Arc::new(ScriptedDeployer {
        reported_host_port: Some(host_port),
        ..ScriptedDeployer::inspecting(script)
    });
    let job = builder()
        .health_check_path(Some("/ready".to_string()))
        .build(deployer.clone())
        .unwrap();
    (deployer, job)
}

#[tokio::test]
async fn an_app_that_never_listens_times_out_naming_the_port_and_stays_tracked() {
    let (deployer, job) = http_probed(closed_port().await, Vec::new());
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(
        message.contains("never accepted connections on port 3000"),
        "{message}"
    );
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

#[tokio::test]
async fn an_app_answering_5xx_times_out_as_unhealthy_and_stays_tracked() {
    let port = spawn_http_server("503 Service Unavailable").await;
    let (deployer, job) = http_probed(port, Vec::new());
    let writer = Arc::new(RecordingLogWriter::default());
    let context = context_writing_to(&writer);

    let error = deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(message.contains("health checks did not pass"), "{message}");
    assert!(writer
        .lines
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains(&format!("127.0.0.1:{port}/ready"))));
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

#[tokio::test]
async fn an_exit_while_probing_fails_at_once_and_stays_tracked() {
    let port = closed_port().await;
    let (deployer, job) = http_probed(
        port,
        vec![Ok(ContainerInfo {
            status: DeployerContainerStatus::Dead,
            exit_code: Some(137),
            restart_count: Some(0),
            ..Default::default()
        })],
    );
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(
        message.starts_with("Container exited during startup"),
        "{message}"
    );
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

#[tokio::test]
async fn a_crash_loop_while_probing_fails_at_once_and_stays_tracked() {
    let port = closed_port().await;
    let (deployer, job) = http_probed(
        port,
        vec![Ok(ContainerInfo {
            status: DeployerContainerStatus::Running,
            restart_count: Some(CRASH_LOOP_RESTART_THRESHOLD),
            ..Default::default()
        })],
    );
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(message.contains("keeps restarting"), "{message}");
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

#[tokio::test]
async fn losing_the_container_while_probing_fails_and_stays_tracked() {
    let port = closed_port().await;
    let (deployer, job) = http_probed(port, vec![Err("agent unreachable".to_string())]);
    let context = context_writing_to(&Arc::default());

    let error = deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
        .await
        .unwrap_err();

    let message = execution_message(error);
    assert!(
        message.contains("Cannot evaluate HTTP probe for container"),
        "{message}"
    );
    assert_tracked_and_removable(&job, &context, &deployer).await;
}

#[tokio::test]
async fn two_consecutive_healthy_probes_make_the_replica_ready() {
    let port = spawn_http_server("204 No Content").await;
    let (deployer, job) = http_probed(port, Vec::new());
    // Two probes with a pause between them must fit in the budget.
    let mut job = job;
    job.config.health_check_timeout_secs = 30;
    let writer = Arc::new(RecordingLogWriter::default());
    let context = context_writing_to(&writer);

    let (container_id, host_port, container_port) =
        deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false)
            .await
            .expect("a healthy app is ready");

    assert_eq!(container_id, CONTAINER_ID);
    assert_eq!(host_port, port);
    assert_eq!(container_port, Some(3000));
    let lines = writer.lines.lock().unwrap();
    assert!(lines.iter().any(|line| line.contains("(2/2)")));
    assert!(lines
        .iter()
        .any(|line| line.contains(&format!("ready at http://127.0.0.1:{port}"))));
}

#[test]
fn health_path_precedence_is_override_then_repository_then_config_then_default() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = |customize: fn(DeployImageJobBuilder) -> DeployImageJobBuilder| {
        customize(builder()).build(deployer.clone()).unwrap()
    };

    let everything = job(|b| {
        b.health_check_path_override(Some("/override".to_string()))
            .health(Some(HealthCheckConfig {
                path: "/config".to_string(),
                ..Default::default()
            }))
            .health_check_path(Some("/default".to_string()))
    });
    assert_eq!(
        everything.effective_replica_health_path(Some("/repo")),
        Some("/override".to_string())
    );

    let no_override = job(|b| {
        b.health(Some(HealthCheckConfig {
            path: "/config".to_string(),
            ..Default::default()
        }))
        .health_check_path(Some("/default".to_string()))
    });
    assert_eq!(
        no_override.effective_replica_health_path(Some("/repo")),
        Some("/repo".to_string())
    );
    assert_eq!(
        no_override.effective_replica_health_path(None),
        Some("/config".to_string())
    );

    let default_only = job(|b| b.health_check_path(Some("/default".to_string())));
    assert_eq!(
        default_only.effective_replica_health_path(None),
        Some("/default".to_string())
    );

    let cleared = job(|b| b);
    assert_eq!(cleared.effective_replica_health_path(None), None);
}

#[test]
fn remote_replica_urls_bracket_ipv6_exactly_once() {
    for address in ["fd00::9", "[fd00::9]"] {
        assert_eq!(
            replica_url(&remote_on(address), "web", 3000, 49000, Some("/ready")),
            "http://[fd00::9]:49000/ready"
        );
        assert_eq!(
            replica_url(&remote_on(address), "web", 3000, 49000, None),
            "http://[fd00::9]:49000"
        );
    }
}

#[test]
fn replica_url_uses_the_private_address_for_remote_nodes() {
    assert_eq!(
        replica_url(&remote_on("10.0.0.9"), "web", 3000, 49000, Some("/ready")),
        "http://10.0.0.9:49000/ready"
    );
    assert_eq!(
        replica_url(&remote_on("10.0.0.9"), "web", 3000, 49000, None),
        "http://10.0.0.9:49000"
    );
    assert_eq!(
        replica_url(&NodeAssignment::Local, "web", 3000, 49000, Some("/ready")),
        temps_core::DeploymentMode::build_container_url("web", 3000, 49000, Some("/ready"))
    );
}

#[test]
fn only_multi_replica_deployments_number_their_containers() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let single = builder().build(deployer.clone()).unwrap();
    assert_eq!(single.replica_container_name(0), "web");
    let many = builder().replicas(3).build(deployer).unwrap();
    assert_eq!(many.replica_container_name(0), "web-1");
    assert_eq!(many.replica_container_name(2), "web-3");
}

#[test]
fn labels_identify_the_deployment_for_log_collection_and_reconciliation() {
    let context = context_writing_to(&Arc::default());
    let labels = replica_labels(&context, "web");
    assert_eq!(labels["sh.temps.managed"], "true");
    assert_eq!(labels["sh.temps.service"], "web");
    assert_eq!(labels["sh.temps.deploy_id"], "7");
    assert_eq!(
        labels["sh.temps.project_id"],
        context.project_id.to_string()
    );
    assert_eq!(
        labels["sh.temps.environment"],
        context.environment_id.to_string()
    );
    // Set here so the image's own cannot stand in for them.
    assert_eq!(labels[temps_workload::labels::KIND], "deployment");
    assert_eq!(labels[temps_workload::labels::OWNER_ID], "7");
}

/// #2462: a replica Temps stops (one kept for a failed deployment's
/// logs) must stay stopped when Docker or the host restarts. `always`
/// started it again; `unless-stopped` still restarts it after a crash.
#[tokio::test]
async fn a_replica_restarts_unless_temps_stopped_it() {
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder().build(deployer.clone()).unwrap();
    let context = context_writing_to(&Arc::default());

    deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .expect("a replica with no health path is ready once running");

    let requests = deployer.requests.lock().unwrap();
    assert!(
        matches!(requests[0].restart_policy, RestartPolicy::UnlessStopped),
        "{:?}",
        requests[0].restart_policy
    );
    // Without a database there is no owner ID: the replica still starts,
    // and the cleanup of interrupted deployments never matches it.
    assert!(!requests[0]
        .labels
        .contains_key(crate::services::container_ownership::CONTAINER_INSTANCE_LABEL));
}

/// #2446: a replica carries this install's owner ID and the name it was
/// created with, which is what lets a later cleanup prove it is this
/// install's when its deployment is interrupted before recording it.
#[tokio::test]
async fn a_replica_carries_the_proof_that_this_install_created_it() {
    use crate::services::container_ownership::{CONTAINER_INSTANCE_LABEL, CONTAINER_NAME_LABEL};
    if !temps_test_utils::docker_available().await {
        eprintln!("SKIPPED replica ownership label test: Docker unavailable");
        return;
    }
    let test_db = temps_test_utils::TestDatabase::with_migrations()
        .await
        .expect("test database");
    let db = test_db.connection_arc();
    let data_dir = tempfile::tempdir().expect("data directory");
    let mut server_config = temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgres://test:test@localhost/test".to_string(),
        None,
        None,
    )
    .expect("server config");
    server_config.data_dir = data_dir.path().to_path_buf();
    let config_service = Arc::new(temps_config::ConfigService::new(
        Arc::new(server_config),
        db.clone(),
    ));
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder()
        .failed_container_retention(db.clone(), 7)
        .config_service(config_service)
        .build(deployer.clone())
        .unwrap();
    let context = context_writing_to(&Arc::default());

    deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
        .await
        .expect("a replica with no health path is ready once running");

    let owner = temps_docker_housekeeping::services::image_ownership::load_image_owner_id(
        db.as_ref(),
        data_dir.path(),
    )
    .await
    .expect("owner ID readable")
    .expect("creating the replica created the owner ID");
    let requests = deployer.requests.lock().unwrap();
    assert_eq!(requests[0].labels[CONTAINER_INSTANCE_LABEL], owner);
    assert_eq!(
        requests[0].labels[CONTAINER_NAME_LABEL],
        requests[0].container_name
    );
    assert_eq!(requests[0].labels["sh.temps.deploy_id"], "7");
}
