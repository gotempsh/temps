// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deploy Compose Job
//!
//! Deploys a Docker Compose stack using the ComposeExecutor.
//! Outputs container IDs, names, ports, and service names for
//! MarkDeploymentCompleteJob to register in deployment_containers.

use crate::workflow::JobResult;
use crate::workflow::WorkflowCancellationProvider;
use crate::workflow::WorkflowContext;
use crate::workflow::WorkflowError;
use crate::workflow::WorkflowTask;
use async_trait::async_trait;
use sea_orm::{
    sea_query::Expr, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect, Set,
    TransactionTrait,
};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use temps_database::DbConnection;
use temps_deployer::compose::{
    ComposeCheckInput, ComposeDeployRequest, ComposeError, ComposeExecutor, ComposeOutputSink,
    ComposeRewrite, EnvFileSource, PreviousStack, ResolvedComposeConfiguration,
};
use temps_deployer::compose_translation::{
    self, ComposeTranslation, ComposeTranslationInput, EnvFileContent,
};
use temps_deployment_logs::{LogLevel, LogService};
use temps_entities::environment_workload_mode::EnvironmentWorkloadMode;
use temps_entities::{deployment_containers, deployments, preset::ComposePublicPort};

use super::compose_host::ComposeStackHost;
use tracing::debug;

fn route_binding_for_service<'a>(
    service_name: &str,
    bindings: &'a [temps_deployer::compose::ComposePortBinding],
    public_ports: &[ComposePublicPort],
) -> Option<&'a temps_deployer::compose::ComposePortBinding> {
    let configured_target = public_ports
        .iter()
        .find(|port| port.service == service_name)
        .map(|port| port.port);

    configured_target
        .and_then(|target| {
            bindings
                .iter()
                .find(|binding| binding.container_port == target)
        })
        .or_else(|| bindings.first())
}

/// Every published TCP port of a Compose service, one entry per container
/// port. Persisted so each public route can reach its own host mapping.
fn published_port_bindings(
    bindings: &[temps_deployer::compose::ComposePortBinding],
) -> deployment_containers::ContainerPortBindings {
    let mut published: Vec<deployment_containers::ContainerPortBinding> = Vec::new();
    for binding in bindings {
        let is_tcp = binding.protocol.is_empty() || binding.protocol.eq_ignore_ascii_case("tcp");
        let container_port = i32::from(binding.container_port);
        if is_tcp
            && !published
                .iter()
                .any(|existing| existing.container_port == container_port)
        {
            published.push(deployment_containers::ContainerPortBinding {
                container_port,
                host_port: i32::from(binding.host_port),
            });
        }
    }
    deployment_containers::ContainerPortBindings(published)
}

fn health_check_path_for_public_route(
    public_ports: &[ComposePublicPort],
    compose_services: &[temps_entities::preset::ComposeServiceSnapshot],
) -> Result<String, WorkflowError> {
    let Some(public_route) = public_ports.first() else {
        return Ok("/".to_string());
    };

    if let Some(explicit) = public_route.health_check_path.as_deref() {
        if !is_safe_health_check_path(explicit) {
            return Err(WorkflowError::JobValidationFailed(format!(
                "public route health check path for service '{}' must be a secret-free absolute path",
                public_route.service
            )));
        }
        return Ok(explicit.to_string());
    }

    let detected = compose_services
        .iter()
        .find(|service| service.name == public_route.service)
        .and_then(|service| service.health_check_path.as_deref());
    Ok(detected
        .filter(|path| is_safe_health_check_path(path))
        .unwrap_or("/")
        .to_string())
}

/// The detected health check path as stored in the service snapshot, which
/// is persisted on the project and returned to anyone who can read it.
/// Variables are substituted before detection, so a healthcheck such as
/// `curl localhost/ready/${TOKEN}` would otherwise persist the secret.
/// Only a path the public route could use is kept (no query, fragment,
/// userinfo or scheme), and only when it is written literally in the Compose
/// `sources`: any other path was produced by substitution, and its values may
/// come from the project, the repository `.env` or an include's env files, so
/// none can be ruled out. The route then falls back to `/`, as it does for
/// any unsafe path.
/// The service list saved on the project for the settings page, from the
/// resolved model so it shows what deploys. Readers of the project need not
/// be allowed to reveal environment values, so nothing substituted reaches
/// it: images pass through `redact`, and a health path is kept only when it
/// is written literally (see [`snapshot_health_check_path`]). Detection runs
/// on the resolved image first, so a masked image is still recognised.
/// Best-effort: a parse failure yields an empty list rather than failing the
/// deployment, since this only feeds a UI convenience.
fn compose_service_snapshots(
    resolved_content: &str,
    override_content: Option<&str>,
    health_path_sources: &[&str],
    redact: impl Fn(&str) -> String,
) -> Vec<temps_entities::preset::ComposeServiceSnapshot> {
    temps_presets::list_compose_services_with_override(resolved_content, override_content)
        .map(|services| {
            services
                .into_iter()
                .map(|s| temps_entities::preset::ComposeServiceSnapshot {
                    name: s.name,
                    image: s.image.as_deref().map(&redact),
                    looks_like_database: s.looks_like_database,
                    detected_service_type: s.detected_service_type,
                    ports: s.ports,
                    health_check_path: snapshot_health_check_path(
                        s.health_check_path,
                        health_path_sources,
                    ),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn snapshot_health_check_path(path: Option<String>, sources: &[&str]) -> Option<String> {
    let path = path?;
    (is_safe_health_check_path(&path)
        && sources.iter().any(|source| source.contains(path.as_str())))
    .then_some(path)
}

fn is_safe_health_check_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 2048
        && !path.contains('@')
        && !path.contains("://")
        && !path.contains('?')
        && !path.contains('#')
        && !path
            .chars()
            .any(|character| matches!(character, '\r' | '\n' | '\0' | '\t'))
}

fn secret_generation_for_attempt(deployment_id: i32, attempt_nonce: &str) -> String {
    format!("deployment-{deployment_id}-{attempt_nonce}")
}

impl std::fmt::Debug for DeployComposeJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeployComposeJob")
            .field("job_id", &self.job_id)
            .field("deployment_id", &self.deployment_id)
            .field("project_id", &self.project_id)
            .field("environment_id", &self.environment_id)
            .finish()
    }
}

/// Job that deploys a Docker Compose stack.
///
/// Reads the compose file from the repo checkout directory (set by DownloadRepoJob)
/// during execution, not at construction time.
pub struct DeployComposeJob {
    job_id: String,
    deployment_id: i32,
    project_id: i32,
    environment_id: i32,
    db: Arc<DbConnection>,
    compose_executor: Arc<ComposeExecutor>,
    /// Compose file path relative to project directory (e.g. "docker-compose.yml")
    compose_path: Option<String>,
    /// Project directory relative to repo root (e.g. "./", "apps/web")
    directory: String,
    /// Inline compose content (used when no git repo, e.g. manual project)
    compose_content: Option<String>,
    environment_vars: HashMap<String, String>,
    /// Decrypted project secrets, mounted as files under `/run/secrets/<KEY>`
    /// in every compose service. Never injected as environment variables, so
    /// they stay out of `docker inspect` and out of the generated env files.
    secrets: HashMap<String, String>,
    /// Which compose services may read each secret. A key that is absent goes
    /// to every service.
    secret_compose_services: HashMap<String, Vec<String>>,
    /// Platform-owned build arguments. These are passed only to
    /// `docker compose build`, never to service runtime environments.
    build_args: HashMap<String, String>,
    /// User-provided docker-compose override YAML
    compose_override: Option<String>,
    /// Compose service names to exclude from deployment entirely (e.g. an
    /// unmanaged `postgres`/`redis` service the user wants to skip in favor
    /// of a Temps-managed database with backup/restore support).
    excluded_services: Vec<String>,
    /// Compose service names granted back the minimal Linux capabilities
    /// official database images need to fix ownership on their data/socket
    /// directory at container start (see `ComposeExecutor::RELAXED_CAPABILITIES`).
    relaxed_capability_services: Vec<String>,
    /// Compose services explicitly exempted from Temps' runtime sandbox.
    unsandboxed_services: Vec<String>,
    /// Readiness budget for the stack; `None` keeps the executor default.
    ready_timeout_secs: Option<u64>,
    /// Explicit public service/target selections. These disambiguate services
    /// that publish multiple ports (for example GitLab HTTP and SSH).
    public_ports: Vec<ComposePublicPort>,
    /// Job ID of the download_repo job (to read repo_dir from context)
    download_job_id: String,
    log_id: Option<String>,
    log_service: Arc<LogService>,
    /// Set by `execute_with_cancellation`; the serialized executor checks it
    /// at safe phase boundaries instead of dropping in-flight filesystem or
    /// Docker futures that could outlive cleanup.
    cancellation_requested: AtomicBool,
    /// Whether the running stack was stopped, and is not known to be back or
    /// kept. Otherwise a failure must leave what there is alone: it serves, or
    /// can be started again, and [`Self::cleanup`] would take it down with its
    /// secrets, for a deployment that never got as far as replacing it. Stays
    /// set across attempts, because a stack that was replaced does not come back.
    replacing_running_stack: AtomicBool,
    /// The failed stack was stopped and recorded so its logs stay readable.
    /// [`WorkflowTask::cleanup`] leaves it in place; the next attempt removes it.
    retained_failed_stack: AtomicBool,
    /// Unique to this in-memory job construction, including a replay of the
    /// same durable deployment/workflow identifiers.
    secret_generation: String,
    /// The environment's ADR-055 mode. `legacy` never translates; `shadow`
    /// translates and logs how the result differs from the running stack;
    /// `enforce` refuses a project the plane cannot express before the
    /// running stack is touched.
    workload_mode: EnvironmentWorkloadMode,
    /// The environment's `credential_delivery` (ADR-137). A Compose stack
    /// cannot deliver credentials as files, so anything but `env` is
    /// refused before the running stack is touched.
    credential_delivery:
        temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery,
    /// Where the stack runs: its pinned home (see `services::compose_placement`).
    host: ComposeStackHost,
    /// The host a requested move leaves: the stack is stopped there (volumes
    /// kept) before it starts on `host`.
    vacate_host: Option<ComposeStackHost>,
    /// Pin `host` as the stack's home when this deployment reaches
    /// `docker compose up`, the first moment it can hold data there.
    pin_home: bool,
    /// Target Nodes / Label Selectors no longer describe the home.
    placement_drift: Option<String>,
}

pub struct DeployComposeJobBuilder {
    job_id: Option<String>,
    deployment_id: Option<i32>,
    project_id: Option<i32>,
    environment_id: Option<i32>,
    db: Option<Arc<DbConnection>>,
    compose_executor: Option<Arc<ComposeExecutor>>,
    compose_path: Option<String>,
    directory: Option<String>,
    compose_content: Option<String>,
    compose_override: Option<String>,
    excluded_services: Vec<String>,
    relaxed_capability_services: Vec<String>,
    unsandboxed_services: Vec<String>,
    ready_timeout_secs: Option<u64>,
    public_ports: Vec<ComposePublicPort>,
    environment_vars: HashMap<String, String>,
    secrets: HashMap<String, String>,
    secret_compose_services: HashMap<String, Vec<String>>,
    build_args: HashMap<String, String>,
    download_job_id: Option<String>,
    log_id: Option<String>,
    log_service: Option<Arc<LogService>>,
    workload_mode: EnvironmentWorkloadMode,
    credential_delivery:
        temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery,
    host: ComposeStackHost,
    vacate_host: Option<ComposeStackHost>,
    pin_home: bool,
    placement_drift: Option<String>,
}

impl Default for DeployComposeJobBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DeployComposeJobBuilder {
    pub fn new() -> Self {
        Self {
            job_id: None,
            deployment_id: None,
            project_id: None,
            environment_id: None,
            db: None,
            compose_executor: None,
            compose_path: None,
            directory: None,
            compose_content: None,
            compose_override: None,
            excluded_services: Vec::new(),
            relaxed_capability_services: Vec::new(),
            unsandboxed_services: Vec::new(),
            ready_timeout_secs: None,
            public_ports: Vec::new(),
            environment_vars: HashMap::new(),
            secrets: HashMap::new(),
            secret_compose_services: HashMap::new(),
            build_args: HashMap::new(),
            download_job_id: None,
            log_id: None,
            log_service: None,
            workload_mode: EnvironmentWorkloadMode::Legacy,
            credential_delivery: Default::default(),
            host: ComposeStackHost::ControlPlane,
            vacate_host: None,
            pin_home: false,
            placement_drift: None,
        }
    }

    /// The environment's credential delivery (default `env`).
    pub fn credential_delivery(
        mut self,
        delivery: temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery,
    ) -> Self {
        self.credential_delivery = delivery;
        self
    }

    /// The environment's ADR-055 workload mode (default `legacy`).
    pub fn workload_mode(mut self, mode: EnvironmentWorkloadMode) -> Self {
        self.workload_mode = mode;
        self
    }

    /// Where the stack runs. Defaults to the control plane.
    pub fn host(mut self, host: ComposeStackHost) -> Self {
        self.host = host;
        self
    }

    /// Stop the stack on `host` first: a requested move leaves it.
    pub fn vacate_host(mut self, host: Option<ComposeStackHost>) -> Self {
        self.vacate_host = host;
        self
    }

    /// Pin the host as the stack's home once it reaches `docker compose up`.
    pub fn pin_home(mut self, pin: bool) -> Self {
        self.pin_home = pin;
        self
    }

    pub fn placement_drift(mut self, drift: Option<String>) -> Self {
        self.placement_drift = drift;
        self
    }

    pub fn job_id(mut self, id: String) -> Self {
        self.job_id = Some(id);
        self
    }
    pub fn deployment_id(mut self, id: i32) -> Self {
        self.deployment_id = Some(id);
        self
    }
    pub fn project_id(mut self, id: i32) -> Self {
        self.project_id = Some(id);
        self
    }
    pub fn environment_id(mut self, id: i32) -> Self {
        self.environment_id = Some(id);
        self
    }
    pub fn db(mut self, db: Arc<DbConnection>) -> Self {
        self.db = Some(db);
        self
    }
    pub fn compose_executor(mut self, executor: Arc<ComposeExecutor>) -> Self {
        self.compose_executor = Some(executor);
        self
    }
    pub fn compose_path(mut self, path: Option<String>) -> Self {
        self.compose_path = path;
        self
    }
    pub fn directory(mut self, dir: String) -> Self {
        self.directory = Some(dir);
        self
    }
    pub fn compose_content(mut self, content: Option<String>) -> Self {
        self.compose_content = content;
        self
    }
    pub fn compose_override(mut self, content: Option<String>) -> Self {
        self.compose_override = content;
        self
    }
    pub fn excluded_services(mut self, services: Vec<String>) -> Self {
        self.excluded_services = services;
        self
    }
    pub fn relaxed_capability_services(mut self, services: Vec<String>) -> Self {
        self.relaxed_capability_services = services;
        self
    }
    /// Readiness budget for the whole stack, in seconds (the project's
    /// startup-timeout setting).
    pub fn ready_timeout_secs(mut self, secs: u64) -> Self {
        self.ready_timeout_secs = Some(secs);
        self
    }

    pub fn unsandboxed_services(mut self, services: Vec<String>) -> Self {
        self.unsandboxed_services = services;
        self
    }
    pub fn public_ports(mut self, ports: Vec<ComposePublicPort>) -> Self {
        self.public_ports = ports;
        self
    }
    pub fn download_job_id(mut self, id: String) -> Self {
        self.download_job_id = Some(id);
        self
    }
    pub fn environment_vars(mut self, vars: HashMap<String, String>) -> Self {
        self.environment_vars = vars;
        self
    }
    pub fn build_args(mut self, args: HashMap<String, String>) -> Self {
        self.build_args = args;
        self
    }
    /// Decrypted project secrets. Materialized as files under
    /// `/run/secrets/<KEY>` by the compose executor.
    pub fn secrets(mut self, secrets: HashMap<String, String>) -> Self {
        self.secrets = secrets;
        self
    }
    /// Per-secret compose-service scope. Absent key = every service.
    pub fn secret_compose_services(mut self, scopes: HashMap<String, Vec<String>>) -> Self {
        self.secret_compose_services = scopes;
        self
    }
    pub fn log_id(mut self, id: Option<String>) -> Self {
        self.log_id = id;
        self
    }
    pub fn log_service(mut self, service: Arc<LogService>) -> Self {
        self.log_service = Some(service);
        self
    }

    pub fn build(self) -> Result<DeployComposeJob, WorkflowError> {
        let deployment_id = self
            .deployment_id
            .ok_or_else(|| WorkflowError::JobValidationFailed("deployment_id required".into()))?;
        Ok(DeployComposeJob {
            job_id: self
                .job_id
                .ok_or_else(|| WorkflowError::JobValidationFailed("job_id required".into()))?,
            deployment_id,
            project_id: self
                .project_id
                .ok_or_else(|| WorkflowError::JobValidationFailed("project_id required".into()))?,
            environment_id: self.environment_id.ok_or_else(|| {
                WorkflowError::JobValidationFailed("environment_id required".into())
            })?,
            db: self
                .db
                .ok_or_else(|| WorkflowError::JobValidationFailed("db required".into()))?,
            compose_executor: self.compose_executor.ok_or_else(|| {
                WorkflowError::JobValidationFailed("compose_executor required".into())
            })?,
            compose_path: self.compose_path,
            directory: self.directory.unwrap_or_else(|| ".".to_string()),
            compose_content: self.compose_content,
            compose_override: self.compose_override,
            excluded_services: self.excluded_services,
            relaxed_capability_services: self.relaxed_capability_services,
            unsandboxed_services: self.unsandboxed_services,
            ready_timeout_secs: self.ready_timeout_secs,
            public_ports: self.public_ports,
            environment_vars: self.environment_vars,
            secrets: self.secrets,
            secret_compose_services: self.secret_compose_services,
            build_args: self.build_args,
            download_job_id: self
                .download_job_id
                .unwrap_or_else(|| "download_repo".to_string()),
            log_id: self.log_id,
            log_service: self
                .log_service
                .ok_or_else(|| WorkflowError::JobValidationFailed("log_service required".into()))?,
            cancellation_requested: AtomicBool::new(false),
            replacing_running_stack: AtomicBool::new(false),
            retained_failed_stack: AtomicBool::new(false),
            secret_generation: secret_generation_for_attempt(
                deployment_id,
                &uuid::Uuid::new_v4().simple().to_string(),
            ),
            workload_mode: self.workload_mode,
            credential_delivery: self.credential_delivery,
            host: self.host,
            vacate_host: self.vacate_host,
            pin_home: self.pin_home,
            placement_drift: self.placement_drift,
        })
    }
}

/// Log level for one line of `docker compose` output. BuildKit marks a
/// failing step `ERROR` and ends with `failed to solve`; Compose prefixes its
/// own failures with `Error`/`error`. Everything else is progress.
fn compose_output_level(line: &str) -> LogLevel {
    let trimmed = line.trim_start();
    if trimmed.contains("ERROR")
        || trimmed.starts_with("Error")
        || trimmed.starts_with("error")
        || trimmed.starts_with("failed to solve")
    {
        LogLevel::Error
    } else if trimmed.starts_with("WARN") || trimmed.contains(" WARN") {
        LogLevel::Warning
    } else {
        LogLevel::Info
    }
}

/// Split a batch of output lines into runs of consecutive lines sharing a
/// log level, preserving order, so an error line is never filed as info.
fn group_compose_output(batch: Vec<String>) -> Vec<(LogLevel, Vec<String>)> {
    let mut groups: Vec<(LogLevel, Vec<String>)> = Vec::new();
    for line in batch {
        let level = compose_output_level(&line);
        match groups.last_mut() {
            Some((last_level, lines)) if *last_level == level => lines.push(line),
            _ => groups.push((level, vec![line])),
        }
    }
    groups
}

impl DeployComposeJob {
    /// Stream `docker compose build`/`pull`/`up` output into this job's log
    /// as it happens, so a failing build shows the step that broke and its
    /// full error rather than only the tail attached to the job failure.
    /// Lines arrive already redacted, in batches from a single forwarder, so
    /// appends never race each other for a line number. Each run of
    /// consecutive same-level lines becomes one entry, which keeps a verbose
    /// build to a handful of log writes per batch instead of one per line.
    fn compose_output_sink(&self) -> Option<ComposeOutputSink> {
        let log_id = self.log_id.clone()?;
        let log_service = self.log_service.clone();
        Some(ComposeOutputSink(Arc::new(move |batch: Vec<String>| {
            let log_service = log_service.clone();
            let log_id = log_id.clone();
            Box::pin(async move {
                for (level, lines) in group_compose_output(batch) {
                    if let Err(error) = log_service
                        .append_structured_log(&log_id, level, lines.join("\n"))
                        .await
                    {
                        tracing::warn!(
                            log_id = %log_id,
                            "Failed to append docker compose output to deployment log: {error}"
                        );
                    }
                }
            })
        })))
    }

    /// Mark any prior Compose container rows for this environment as replaced.
    /// The live container records of this environment's Compose stack.
    async fn compose_container_records(
        &self,
    ) -> Result<Vec<deployment_containers::Model>, WorkflowError> {
        let deployment_ids = deployments::Entity::find()
            .filter(deployments::Column::ProjectId.eq(self.project_id))
            .filter(deployments::Column::EnvironmentId.eq(self.environment_id))
            .select_only()
            .column(deployments::Column::Id)
            .into_tuple::<i32>()
            .all(self.db.as_ref())
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to find previous Compose container records for project {} environment {} before deployment {}: {error}",
                    self.project_id, self.environment_id, self.deployment_id
                ))
            })?;

        if deployment_ids.is_empty() {
            return Ok(Vec::new());
        }

        deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.is_in(deployment_ids))
            .filter(deployment_containers::Column::ServiceName.is_not_null())
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to load previous Compose container records for project {} environment {} before deployment {}: {error}",
                    self.project_id, self.environment_id, self.deployment_id
                ))
            })
    }

    /// Route to the previous stack again: its containers were kept, and Docker
    /// may have given them other host ports when it started them.
    async fn reinstate_container_records(&self, records: &[deployment_containers::Model]) {
        if records.is_empty() {
            return;
        }
        let reinstated = async {
            for record in records {
                let mut row = deployment_containers::ActiveModel {
                    deleted_at: Set(record.deleted_at),
                    status: Set(record.status.clone()),
                    ..Default::default()
                };
                match self
                    .host
                    .published_ports(&self.compose_executor, &record.container_id)
                    .await
                {
                    Ok(ports) if !ports.is_empty() => {
                        let host_port = |container_port: i32| {
                            ports
                                .iter()
                                .find(|(port, _)| i32::from(*port) == container_port)
                                .map(|(_, host_port)| i32::from(*host_port))
                        };
                        if let Some(port) = record.container_port.and_then(host_port) {
                            row.host_port = Set(Some(port));
                        }
                        if let Some(bindings) = &record.port_bindings {
                            row.port_bindings =
                                Set(Some(deployment_containers::ContainerPortBindings(
                                    bindings
                                        .0
                                        .iter()
                                        .map(|binding| {
                                            deployment_containers::ContainerPortBinding {
                                                host_port: host_port(binding.container_port)
                                                    .unwrap_or(binding.host_port),
                                                ..*binding
                                            }
                                        })
                                        .collect(),
                                )));
                        }
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!(
                        container_id = %record.container_id,
                        environment_id = self.environment_id,
                        %error,
                        "Could not read the ports of a container that was started again"
                    ),
                }
                deployment_containers::Entity::update_many()
                    .set(row)
                    .filter(deployment_containers::Column::Id.eq(record.id))
                    .exec(self.db.as_ref())
                    .await?;
            }
            self.db
                .execute_unprepared("SELECT pg_notify('route_table_changes', '')")
                .await
        };
        let reinstated: Result<_, sea_orm::DbErr> = reinstated.await;
        if let Err(error) = reinstated {
            tracing::error!(
                deployment_id = self.deployment_id,
                project_id = self.project_id,
                environment_id = self.environment_id,
                %error,
                "The previous Compose stack was kept, but its container records could not be \
                 brought up to date; redeploy to route to it again"
            );
        }
    }

    /// This attempt ends before its stack is up. Start the previous one again
    /// if it was stopped for it, and route to it. Returns nothing when there is
    /// no previous stack any more.
    async fn give_back_previous_stack(
        &self,
        project_name: &str,
        records: &[deployment_containers::Model],
    ) -> Option<KeptStack> {
        let given_back = self
            .host
            .discard_generation(
                &self.compose_executor,
                project_name,
                &self.secret_generation,
            )
            .await;
        let kept = match given_back {
            Ok(PreviousStack::Replaced) => return None,
            Ok(previous) => KeptStack::from(&previous),
            // It may have been started again, so it is not to be removed.
            Err(error) => KeptStack {
                needs_attention: true,
                described: Some(format!(
                "Whether the previous stack runs again is not known: giving up candidate generation \
                 '{}' of {project_name} on {} failed: {error}",
                self.secret_generation,
                self.host.describe()
            )),
            },
        };
        self.keep_previous_stack(records).await;
        Some(kept)
    }

    async fn keep_previous_stack(&self, records: &[deployment_containers::Model]) {
        self.replacing_running_stack.store(false, Ordering::Release);
        self.reinstate_container_records(records).await;
    }

    /// Fail between stopping the previous stack and starting the new one.
    async fn fail_after_stopping(
        &self,
        project_name: &str,
        records: &[deployment_containers::Model],
        error: String,
    ) -> WorkflowError {
        let kept = self.give_back_previous_stack(project_name, records).await;
        let error = match kept {
            Some(kept) => kept.add_to(error),
            None => error,
        };
        self.log_line(LogLevel::Error, &error).await;
        WorkflowError::JobExecutionFailed(error)
    }

    /// The runtime stack uses one deterministic Compose project name per
    /// environment, so `docker compose up` cannot leave more than one candidate
    /// generation alive. Keeping the database in the same shape prevents a
    /// retained failure from appearing current after the next attempt removes
    /// it.
    async fn retire_previous_compose_container_records(
        &self,
        containers: &[deployment_containers::Model],
    ) -> Result<(), WorkflowError> {
        if containers.is_empty() {
            return Ok(());
        }

        let transaction = self.db.begin().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to begin Compose container retirement for project {} environment {} before deployment {}: {error}",
                self.project_id, self.environment_id, self.deployment_id
            ))
        })?;
        let container_ids: Vec<i32> = containers.iter().map(|container| container.id).collect();
        deployment_containers::Entity::update_many()
            .col_expr(
                deployment_containers::Column::DeletedAt,
                Expr::value(Some(chrono::Utc::now())),
            )
            .col_expr(
                deployment_containers::Column::Status,
                Expr::value(Some("replaced".to_string())),
            )
            .filter(deployment_containers::Column::Id.is_in(container_ids))
            .exec(&transaction)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to retire {} Compose container record(s) for project {} environment {} before deployment {}: {error}",
                    containers.len(), self.project_id, self.environment_id, self.deployment_id
                ))
            })?;
        transaction
            .execute_unprepared("SELECT pg_notify('route_table_changes', '')")
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to invalidate routes for {} retired Compose container record(s) in project {} environment {} before deployment {}: {error}",
                    containers.len(), self.project_id, self.environment_id, self.deployment_id
                ))
            })?;
        transaction.commit().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to commit Compose container retirement for project {} environment {} before deployment {}: {error}",
                self.project_id, self.environment_id, self.deployment_id
            ))
        })?;

        Ok(())
    }

    /// Register a failed candidate stack without marking it ready. Routes are
    /// promoted only by `MarkDeploymentCompleteJob`, which never runs after
    /// this job fails, while the ordinary container detail/log endpoints can
    /// now resolve these rows for debugging.
    async fn register_retained_containers(
        &self,
        services: &[temps_deployer::compose::ComposeServiceResult],
    ) -> Result<(), WorkflowError> {
        if services.is_empty() {
            return Err(WorkflowError::JobExecutionFailed(format!(
                "Cannot retain failed Compose deployment {} for project {} environment {} because Docker reported no candidate containers",
                self.deployment_id, self.project_id, self.environment_id
            )));
        }

        let transaction = self.db.begin().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to begin retained-container registration for Compose deployment {} in project {} environment {}: {error}",
                self.deployment_id, self.project_id, self.environment_id
            ))
        })?;
        let now = chrono::Utc::now();

        for service in services {
            let binding = route_binding_for_service(
                &service.service_name,
                &service.ports,
                &self.public_ports,
            );
            let row = deployment_containers::ActiveModel {
                deployment_id: Set(self.deployment_id),
                container_id: Set(service.container_id.clone()),
                container_name: Set(service.container_name.clone()),
                container_port: Set(Some(
                    binding
                        .map(|port| i32::from(port.container_port))
                        .unwrap_or(0),
                )),
                host_port: Set(binding.map(|port| i32::from(port.host_port))),
                port_bindings: Set(Some(published_port_bindings(&service.ports))),
                image_name: Set(Some(service.image_name.clone())),
                status: Set(Some("retained:stopped-after-failure".to_string())),
                service_name: Set(Some(service.service_name.clone())),
                created_at: Set(now),
                deployed_at: Set(now),
                ready_at: Set(None),
                deleted_at: Set(None),
                node_id: Set(self.host.node_id()),
                ..Default::default()
            };

            deployment_containers::Entity::insert(row)
                .exec_without_returning(&transaction)
                .await
                .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to register retained Compose container '{}' (service '{}') for deployment {} in project {} environment {}: {error}",
                    service.container_id,
                    service.service_name,
                    self.deployment_id,
                    self.project_id,
                    self.environment_id
                ))
            })?;
        }

        transaction.commit().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to commit {} retained Compose container record(s) for deployment {} in project {} environment {}: {error}",
                services.len(), self.deployment_id, self.project_id, self.environment_id
            ))
        })?;

        Ok(())
    }

    /// Remove a failed candidate through two independent ownership-scoped
    /// paths. Direct removal prevents a public host binding from surviving a
    /// broken Compose teardown; Compose teardown then removes networks,
    /// volumes, generated files, and materialized secrets.
    async fn cleanup_failed_candidate(
        &self,
        containers: &[temps_deployer::compose::ComposeServiceResult],
        expected_labels: &HashMap<String, String>,
        project_name: &str,
        repo_path: Option<&Path>,
        compose_file_name: &str,
    ) -> Result<(), WorkflowError> {
        let direct_error = if containers.is_empty() {
            None
        } else {
            self.host
                .remove_verified_containers(&self.compose_executor, containers, expected_labels)
                .await
                .err()
        };
        let compose_error = self
            .host
            .teardown(
                &self.compose_executor,
                project_name,
                repo_path,
                Some(compose_file_name),
                &self.environment_vars,
                true,
                None,
            )
            .await
            .err();

        match (direct_error, compose_error) {
            (None, None) => Ok(()),
            (direct_error, compose_error) => Err(WorkflowError::JobExecutionFailed(format!(
                "Failed to clean Compose candidate for deployment {} in project {} environment {} (direct container cleanup: {}; Compose teardown: {})",
                self.deployment_id,
                self.project_id,
                self.environment_id,
                direct_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "ok".to_string()),
                compose_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "ok".to_string())
            ))),
        }
    }

    /// Stop the running stack to make way for this attempt's. Its containers and
    /// volumes are kept. When this fails it was started again, as far as that
    /// was possible, so nothing of it may be removed.
    async fn stop_running_stack(
        &self,
        project_name: &str,
        repo_path: Option<&Path>,
        compose_file_name: &str,
        secret_generation: &str,
    ) -> Result<(), ComposeError> {
        self.host
            .teardown(
                &self.compose_executor,
                project_name,
                repo_path,
                Some(compose_file_name),
                &self.environment_vars,
                // Secrets must NOT be deleted here: prepare_and_pull() just
                // materialized them and deploy_prepared() is about to bind-mount
                // them into the new containers. Deleting them now would cause
                // the new containers to start with missing or empty secrets.
                false,
                Some(secret_generation),
            )
            .await?;
        self.replacing_running_stack.store(true, Ordering::Release);
        Ok(())
    }

    /// Pin the stack's home (first start only) and, when a move is pending,
    /// stop the stack on the host it leaves.
    ///
    /// Runs after the candidate is prepared and before the previous stack is
    /// touched. Pinning here — not when the deployment was planned — means a
    /// first deployment that fails to build leaves nothing pinned, while one
    /// that reaches `docker compose up` (and may create volumes) always does.
    /// The old host's `docker compose down` never removes volumes: that data
    /// stays where it is, which is what the operator acknowledged by moving.
    ///
    /// A pinned stack is only started while its placement is still the one
    /// this deployment planned against; a move requested since then fails
    /// the deployment rather than start the stack where nothing would ever
    /// stop it.
    async fn pin_and_vacate(
        &self,
        project_name: &str,
        compose_file_name: &str,
    ) -> Result<(), WorkflowError> {
        let placement =
            crate::services::compose_placement::ComposePlacementService::new(self.db.clone());
        let placement_error = |error: crate::services::compose_placement::ComposePlacementError| {
            WorkflowError::JobExecutionFailed(error.to_string())
        };
        if !self.pin_home {
            placement
                .expect_placement(
                    self.environment_id,
                    self.deployment_id,
                    self.host.node_id(),
                    self.vacate_host.as_ref().map(ComposeStackHost::node_id),
                )
                .await
                .map_err(placement_error)?;
        }
        if self.pin_home {
            placement
                .pin(self.environment_id, self.host.node_id())
                .await
                .map_err(placement_error)?;
            if let Some(ref log_id) = self.log_id {
                let _ = self
                    .log_service
                    .log_info(
                        log_id,
                        &format!(
                            "Pinned this Compose stack to {}: later deployments return there \
                             because its volumes live there",
                            self.host.describe()
                        ),
                    )
                    .await;
            }
        }
        let Some(vacate_host) = self.vacate_host.as_ref() else {
            return Ok(());
        };
        if let Some(ref log_id) = self.log_id {
            let _ = self
                .log_service
                .log_warning(
                    log_id,
                    &format!(
                        "Moving this Compose stack from {} to {}: stopping it on {} first. Its \
                         volumes there are kept, but the stack starts on {} without them",
                        vacate_host.describe(),
                        self.host.describe(),
                        vacate_host.describe(),
                        self.host.describe()
                    ),
                )
                .await;
        }
        vacate_host
            .teardown(
                &self.compose_executor,
                project_name,
                None,
                Some(compose_file_name),
                &self.environment_vars,
                true,
                None,
            )
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to stop Compose stack {project_name} on {} while moving it to {} for \
                     deployment {}: {error}. The stack keeps running on {}; retry the deployment \
                     once that host is reachable",
                    vacate_host.describe(),
                    self.host.describe(),
                    self.deployment_id,
                    vacate_host.describe()
                ))
            })?;
        // Conditional on the placement still being this move: a move requested
        // while the old host was stopping keeps its own pending vacate, and
        // this deployment fails (its candidate is discarded) instead of
        // starting the stack where the placement no longer points. The old
        // host is already stopped either way; a repeated `docker compose down`
        // there is idempotent.
        placement
            .complete_vacate(
                self.environment_id,
                self.deployment_id,
                self.host.node_id(),
                vacate_host.node_id(),
            )
            .await
            .map_err(placement_error)
    }

    async fn compensate_if_cancelled(
        &self,
        project_name: &str,
        repo_path: Option<&Path>,
        compose_file_name: &str,
        phase: &str,
    ) -> Result<(), WorkflowError> {
        if !self.cancellation_requested.load(Ordering::Acquire) {
            return Ok(());
        }
        self.host
            .teardown(
                &self.compose_executor,
                project_name,
                repo_path,
                Some(compose_file_name),
                &self.environment_vars,
                true,
                None,
            )
            .await
            .map_err(|error| WorkflowError::JobExecutionFailed(format!(
                "Compose deployment was cancelled {phase}, but compensation failed for {project_name} on {}: {error}",
                self.host.describe()
            )))?;
        Err(WorkflowError::WorkflowCancelled)
    }

    /// Keep the project's stored Compose check current, so the settings page
    /// stops (or starts) flagging it. Best-effort: the deployment outcome
    /// never depends on this write.
    async fn record_compose_check(
        &self,
        passed: bool,
        error_class: Option<temps_presets::compose_check::ComposeCheckErrorClass>,
        error: Option<String>,
    ) {
        if let Err(error) = crate::services::compose_check_service::store_validation_report(
            self.db.as_ref(),
            self.project_id,
            passed,
            error_class,
            error,
        )
        .await
        {
            tracing::warn!(
                project_id = self.project_id,
                deployment_id = self.deployment_id,
                "Failed to record the Compose configuration check: {error}"
            );
        }
    }

    /// Write a configuration-check failure to the deployment log: the error
    /// class, and for a `docker compose config` failure the exact command,
    /// its exit code and the sanitized Compose output.
    async fn log_compose_check_failure(&self, error: &ComposeError) {
        tracing::error!(
            project_id = self.project_id,
            environment_id = self.environment_id,
            deployment_id = self.deployment_id,
            error_class = %error.class(),
            error = %error,
            "Compose configuration check failed"
        );
        let Some(ref log_id) = self.log_id else {
            return;
        };
        let _ = self
            .log_service
            .log_error(
                log_id,
                &format!(
                    "Compose configuration check failed ({}): {error}",
                    error.class()
                ),
            )
            .await;
        if let ComposeError::ConfigResolutionFailed { diagnostics, .. } = error {
            let _ = self
                .log_service
                .log_error(
                    log_id,
                    &format!(
                        "Command: {}\nExit code: {}\nCompose output (sanitized):\n{}",
                        diagnostics.argv.join(" "),
                        diagnostics
                            .exit_code
                            .map(|code| code.to_string())
                            .unwrap_or_else(|| "none (terminated by signal)".to_string()),
                        if diagnostics.stderr.is_empty() {
                            "<empty>"
                        } else {
                            diagnostics.stderr.as_str()
                        }
                    ),
                )
                .await;
        }
    }

    /// Say what the configuration check did, so a stack that boots with an
    /// unexpected value can be traced back to a variable that was not set.
    async fn log_compose_resolution(&self, resolution: &ResolvedComposeConfiguration) {
        let Some(ref log_id) = self.log_id else {
            return;
        };
        if let Some(command) = &resolution.command {
            let _ = self
                .log_service
                .log_info(
                    log_id,
                    &format!(
                        "Resolved Compose configuration ({}) with: {}",
                        resolution.resolution_reasons.join(", "),
                        command.argv.join(" ")
                    ),
                )
                .await;
        }
        if !resolution.unset_variables.is_empty() {
            let names: Vec<&str> = resolution
                .unset_variables
                .iter()
                .map(String::as_str)
                .collect();
            let _ = self
                .log_service
                .log_warning(
                    log_id,
                    &format!(
                        "Compose variable(s) {} are not set in this environment or the repository .env and have no default; they were replaced with empty strings, as Docker Compose does.",
                        names.join(", ")
                    ),
                )
                .await;
        }
        for note in &resolution.notes {
            let _ = self.log_service.log_info(log_id, note).await;
        }
    }

    /// The host to prepare the stack on. A worker that merges files this
    /// server could not is not sent the exceptions through which those files
    /// could bring in what this server's host policy refuses.
    async fn prepare_host(&self, resolution: &ResolvedComposeConfiguration) -> ComposeStackHost {
        if self.host.is_control_plane() {
            return self.host.clone();
        }
        let withheld = self.compose_executor.exceptions_to_withhold(resolution);
        if withheld.is_empty() {
            return self.host.clone();
        }
        if let Some(ref log_id) = self.log_id {
            let message =
                ComposeExecutor::withheld_exceptions_message(&withheld, &self.host.describe());
            let _ = self.log_service.log_warning(log_id, &message).await;
        }
        self.host.withholding(&withheld)
    }

    /// Report every setting Temps narrowed so the file could deploy. A
    /// warning, not an info line: the stack runs, but it does not run exactly
    /// as the file asks — a fixed host port is gone, a container name is now
    /// an in-stack alias — and the person reading this log is the only one
    /// who can tell whether that matters.
    async fn log_compose_rewrites(&self, rewrites: &[ComposeRewrite]) {
        let Some(ref log_id) = self.log_id else {
            return;
        };
        for rewrite in rewrites {
            let _ = self
                .log_service
                .log_warning(log_id, &rewrite.message())
                .await;
        }
    }

    async fn log_line(&self, level: LogLevel, message: &str) {
        let Some(ref log_id) = self.log_id else {
            return;
        };
        let result = match level {
            LogLevel::Error => self.log_service.log_error(log_id, message).await,
            LogLevel::Warning => self.log_service.log_warning(log_id, message).await,
            _ => self.log_service.log_info(log_id, message).await,
        };
        if let Err(e) = result {
            tracing::warn!(
                deployment_id = self.deployment_id,
                "could not write the deployment log: {e}"
            );
        }
    }

    /// ADR-055 §14: translate the checked model into one workload per
    /// service. `legacy` does not translate. A refusal fails an `enforce`
    /// deployment here, before the running stack is touched; in `shadow` it
    /// is logged and the legacy deploy goes on.
    #[allow(clippy::too_many_arguments)]
    async fn plane_translation(
        &self,
        project_name: &str,
        compose_file: &str,
        content: &str,
        override_content: Option<&str>,
        repo_dir: Option<&Path>,
        repository_env: Option<&str>,
        labels: &HashMap<String, String>,
    ) -> Result<Option<ComposeTranslation>, WorkflowError> {
        if self.workload_mode == EnvironmentWorkloadMode::Legacy {
            return Ok(None);
        }
        let mut env_files = std::collections::BTreeMap::new();
        for plan in
            ComposeExecutor::plan_env_files_for_compose_file(content, compose_file, repo_dir)
        {
            let file = match plan.source {
                EnvFileSource::Repository(path) => match std::fs::read_to_string(&path) {
                    Ok(text) => EnvFileContent::Dotenv(text),
                    Err(e) => {
                        let message = format!(
                            "Compose translation could not read env file '{}' for project {}: {e}",
                            plan.path, self.project_id
                        );
                        return self.translation_refused(message).await;
                    }
                },
                EnvFileSource::ProjectEnvironment => EnvFileContent::ProjectEnvironment,
            };
            env_files.insert(plan.path, file);
        }
        let routed: Vec<String> = self
            .public_ports
            .iter()
            .map(|port| port.service.clone())
            .collect();
        let result = compose_translation::translate(&ComposeTranslationInput {
            project_name,
            compose_file,
            content,
            override_content,
            environment_vars: &self.environment_vars,
            repository_env,
            env_files: &env_files,
            labels,
            routed_services: &routed,
            owner: temps_workload::WorkloadRef::new(
                temps_workload::WorkloadKind::Deployment,
                i64::from(self.deployment_id),
            ),
            temps_network: temps_core::NETWORK_NAME.as_str(),
        });
        match result {
            Ok(translation) => {
                let message = match self.workload_mode {
                    EnvironmentWorkloadMode::Enforce => format!(
                        "Compose translation (workload_mode: enforce) admitted {} service(s): {}. \
                         The services run through the Docker Compose CLI.",
                        translation.services.len(),
                        translation.service_names().join(", ")
                    ),
                    _ => format!(
                        "Compose translation (workload_mode: shadow) expresses {} service(s); \
                         comparing with the running stack after deploy",
                        translation.services.len()
                    ),
                };
                self.log_line(LogLevel::Info, &message).await;
                Ok(Some(translation))
            }
            Err(error) => self.translation_refused(error.to_string()).await,
        }
    }

    async fn translation_refused(
        &self,
        reason: String,
    ) -> Result<Option<ComposeTranslation>, WorkflowError> {
        if self.workload_mode == EnvironmentWorkloadMode::Enforce {
            let message = format!(
                "The workload plane cannot run this Compose project (workload_mode: enforce): \
                 {reason}. The running stack was not touched. Change the Compose file, or set \
                 this environment's workload_mode back to legacy or shadow"
            );
            self.log_line(LogLevel::Error, &message).await;
            return Err(WorkflowError::JobExecutionFailed(message));
        }
        tracing::info!(
            deployment_id = self.deployment_id,
            project_id = self.project_id,
            environment_id = self.environment_id,
            reason = %reason,
            "compose shadow: the workload plane could not express this project"
        );
        self.log_line(
            LogLevel::Warning,
            &format!("Compose shadow: the workload plane could not express this project: {reason}"),
        )
        .await;
        Ok(None)
    }

    /// `shadow`: compare the translation with the containers the legacy
    /// path started and log every difference (variable names, never
    /// values). Never fails the deployment.
    async fn log_shadow_differences(
        &self,
        project_name: &str,
        translation: &ComposeTranslation,
        services: &[temps_deployer::compose::ComposeServiceResult],
    ) {
        let observed = match self
            .compose_executor
            .observe_services(project_name, services)
            .await
        {
            Ok(observed) => observed,
            Err(e) => {
                tracing::warn!(
                    deployment_id = self.deployment_id,
                    "compose shadow comparison skipped: {e}"
                );
                return;
            }
        };
        let differences = compose_translation::shadow_diff(translation, &observed);
        tracing::info!(
            deployment_id = self.deployment_id,
            project_id = self.project_id,
            environment_id = self.environment_id,
            services = translation.services.len(),
            differences = differences.len(),
            "compose shadow comparison"
        );
        if differences.is_empty() {
            self.log_line(
                LogLevel::Info,
                &format!(
                    "Compose shadow: the translation matches the running stack ({} service(s))",
                    translation.services.len()
                ),
            )
            .await;
            return;
        }
        for difference in &differences {
            tracing::info!(
                deployment_id = self.deployment_id,
                service = %difference.service,
                field = difference.field,
                "compose shadow difference: {difference}"
            );
            self.log_line(LogLevel::Info, &format!("Compose shadow: {difference}"))
                .await;
        }
    }

    /// Why this stack is not deployed under the environment's credential
    /// delivery, when it is not.
    fn credential_delivery_refusal(&self) -> Option<String> {
        use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
        match self.credential_delivery {
            EnvironmentCredentialDelivery::Env => None,
            EnvironmentCredentialDelivery::File => Some(format!(
                "Environment {} delivers credentials as files (credential_delivery: file), \
                 which a Docker Compose stack cannot do: {}. Set this environment's credential \
                 delivery back to env to deploy it",
                self.environment_id,
                crate::services::credential_delivery::CredentialDeliveryUnsupported::ComposeStack
                    .message()
            )),
        }
    }

    async fn execute_locked(
        &self,
        mut context: WorkflowContext,
    ) -> Result<JobResult, WorkflowError> {
        let project_name = format!("temps-{}-{}", self.project_id, self.environment_id);
        if self.cancellation_requested.load(Ordering::Acquire) {
            return Err(WorkflowError::WorkflowCancelled);
        }

        // The environment asks for credentials as files, which a Compose
        // stack cannot honour: its compose file decides which variable
        // reaches which service. Refused here, before the running stack is
        // touched, rather than deployed with the credentials in the
        // containers' environment after all.
        if let Some(message) = self.credential_delivery_refusal() {
            if let Some(ref log_id) = self.log_id {
                let _ = self
                    .log_service
                    .log_error(log_id, &format!("ERROR: {}", message))
                    .await;
            }
            return Err(WorkflowError::JobValidationFailed(message));
        }

        // Refuse before touching the repo checkout, the compose file, or the
        // executor at all: a control plane with no local Docker daemon can
        // never run a Compose stack, and reaching `ComposeExecutor` first
        // would surface a raw `ComposeError::DockerUnavailable` deep inside
        // `prepare_and_pull` instead of a job failure naming the actual
        // remedy up front. Mirrors `BuildImageJob::execute`'s
        // `local_workloads_enabled` guard.
        if self.host.is_control_plane() && !self.compose_executor.docker_available() {
            let message = "This control plane runs no local Compose deployments; pin the \
                environment to a worker node in its Node scheduling settings, or run the full \
                profile on a node with Docker"
                .to_string();
            if let Some(ref log_id) = self.log_id {
                let _ = self
                    .log_service
                    .log_error(log_id, &format!("ERROR: {}", message))
                    .await;
            }
            return Err(WorkflowError::LocalWorkloadsDisabled(message));
        }

        // Log start
        if let Some(ref log_id) = self.log_id {
            let _ = self
                .log_service
                .log_info(
                    log_id,
                    &format!(
                        "Deploying Docker Compose stack (project: {}) on {}",
                        project_name,
                        self.host.describe()
                    ),
                )
                .await;
            if let Some(drift) = self.placement_drift.as_deref() {
                let _ = self.log_service.log_warning(log_id, drift).await;
            }
        }

        // Build Temps labels for container discovery
        let mut labels = HashMap::new();
        labels.insert(
            "sh.temps.project_id".to_string(),
            self.project_id.to_string(),
        );
        labels.insert(
            "sh.temps.environment".to_string(),
            self.environment_id.to_string(),
        );
        labels.insert(
            "sh.temps.deploy_id".to_string(),
            self.deployment_id.to_string(),
        );
        labels.insert("sh.temps.managed".to_string(), "true".to_string());
        // Over anything the Compose file or an image says: these decide which
        // network policy the containers are under.
        labels.insert(
            temps_workload::labels::KIND.to_string(),
            temps_workload::WorkloadKind::Deployment
                .as_str()
                .to_string(),
        );
        labels.insert(
            temps_workload::labels::OWNER_ID.to_string(),
            self.deployment_id.to_string(),
        );

        // Confine user-supplied paths to the repo checkout / project directory
        // so a project writer cannot escape the intended work directory.
        if let Some(compose_path) = self.compose_path.as_deref() {
            validate_relative_path(compose_path, "compose_path")?;
        }
        validate_relative_path(&self.directory, "directory")?;

        // Resolve the selected repository subdirectory once and carry the
        // canonical path through reads and execution. A lexical `directory`
        // like `./app` can still be a committed symlink to `/`; accepting that
        // would move the entire Compose trust boundary outside the checkout.
        let repo_path = if self.compose_content.is_none() {
            let repo_dir: String = context
                .get_output(&self.download_job_id, "repo_dir")
                .map_err(|e| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Failed to get repo_dir from download job: {}",
                        e
                    ))
                })?
                .ok_or_else(|| {
                    WorkflowError::JobExecutionFailed(
                        "No repo_dir output from download job — is the repository configured?"
                            .to_string(),
                    )
                })?;
            Some(canonicalize_confined_repo_path(
                Path::new(&repo_dir),
                Path::new(&self.directory),
                "directory",
            )?)
        } else {
            None
        };

        // Read compose file from repo checkout or inline content. With no
        // configured path, use the first standard name the checkout has.
        let compose_file_name_owned =
            resolve_compose_file_name(self.compose_path.as_deref(), repo_path.as_deref());
        let compose_file_name = compose_file_name_owned.as_str();
        validate_relative_path(compose_file_name, "compose_path")?;
        if self.compose_path.is_none() {
            if let Some(ref log_id) = self.log_id {
                let _ = self
                    .log_service
                    .log_info(
                        log_id,
                        &format!(
                            "No compose file path configured; using '{compose_file_name}' (first of {} found)",
                            STANDARD_COMPOSE_FILE_NAMES.join(", ")
                        ),
                    )
                    .await;
            }
        }

        let compose_content = if let Some(ref inline) = self.compose_content {
            // Inline compose content (manual project, no git repo)
            inline.clone()
        } else {
            let selected_repo_dir = repo_path.as_deref().ok_or_else(|| {
                WorkflowError::JobExecutionFailed(
                    "Canonical repository directory was not available for compose read".to_string(),
                )
            })?;
            let compose_file_path = canonicalize_confined_repo_path(
                selected_repo_dir,
                Path::new(compose_file_name),
                "compose_path",
            )?;

            if let Some(ref log_id) = self.log_id {
                let _ = self
                    .log_service
                    .log_info(
                        log_id,
                        &format!("Reading compose file from {}", compose_file_path.display()),
                    )
                    .await;
            }

            match std::fs::read_to_string(&compose_file_path) {
                Ok(content) => content,
                Err(e) => {
                    let error_msg = format!(
                        "Failed to read compose file at {}: {}",
                        compose_file_path.display(),
                        e
                    );
                    if let Some(ref log_id) = self.log_id {
                        let _ = self.log_service.log_error(log_id, &error_msg).await;
                    }
                    return Err(WorkflowError::JobExecutionFailed(error_msg));
                }
            }
        };

        if !self.excluded_services.is_empty() {
            if let Some(ref log_id) = self.log_id {
                let _ = self
                    .log_service
                    .log_info(
                        log_id,
                        &format!(
                            "Excluding service(s) from deployment: {}",
                            self.excluded_services.join(", ")
                        ),
                    )
                    .await;
            }
        }

        // Every configuration check, before Docker or database mutations and
        // before the running stack is touched: variables are resolved first,
        // then the security policy judges the values that will deploy.
        // Rejecting after teardown would cause downtime on the running
        // deployment for what is purely a configuration problem. "Run compose
        // check" and the settings preview run this same function.
        let checked = match self
            .compose_executor
            .check_configuration(&ComposeCheckInput {
                project_name: &project_name,
                project_dir: repo_path.as_deref(),
                compose_file: compose_file_name,
                content: &compose_content,
                override_content: self.compose_override.as_deref(),
                excluded_services: &self.excluded_services,
                environment: &self.environment_vars,
                repository_env: None,
                filesystem_checks: repo_path.is_some(),
                // A worker resolves anything the control plane cannot
                // without a Docker CLI when it prepares the stack.
                allow_cli: self.host.is_control_plane() || self.compose_executor.docker_available(),
                defer_unknown_required: false,
            })
            .await
        {
            Ok(checked) => {
                self.record_compose_check(true, None, None).await;
                checked
            }
            Err(error) => {
                self.log_compose_check_failure(&error).await;
                self.record_compose_check(false, Some(error.class()), Some(error.to_string()))
                    .await;
                return Err(WorkflowError::JobExecutionFailed(format!(
                    "Compose configuration check failed for project {} ({}): {error}",
                    self.project_id,
                    error.class()
                )));
            }
        };
        self.log_compose_resolution(&checked.resolution).await;
        self.log_compose_rewrites(&checked.rewrites).await;
        let prepare_host = self.prepare_host(&checked.resolution).await;

        // Full service list, *before* exclusion stripping — so excluded
        // services still show up as re-includable options in the
        // settings-page checklist.
        // The files as written, before substitution (including those pulled
        // in by include/extends): a health path found there literally
        // carries no variable value.
        let health_path_sources: Vec<&str> = std::iter::once(compose_content.as_str())
            .chain(self.compose_override.as_deref())
            .chain(
                checked
                    .resolution
                    .referenced_sources
                    .iter()
                    .map(String::as_str),
            )
            .collect();
        let compose_services = compose_service_snapshots(
            &checked.resolved_content,
            checked.override_content.as_deref(),
            &health_path_sources,
            |text| checked.resolution.substituted_values.redact(text),
        );
        // Resolve and validate before Docker or database mutations. Explicit
        // route configuration is authoritative; unsafe auto-detected paths
        // fall back to the secret-free deployment root.
        let health_check_path =
            health_check_path_for_public_route(&self.public_ports, &compose_services)?;

        // Services whose image matches a well-known database/storage engine
        // are running unmanaged inside this compose stack — they won't get
        // Temps backup/restore, monitoring, or one-click upgrades the way a
        // Temps-managed external_services row would. Recommend the specific
        // managed equivalent up front. (Every sandboxed Compose service —
        // database-shaped or not — is granted the minimal capability set
        // its entrypoint needs by default now, so there's no longer a
        // capability caveat to add here; see
        // `ComposeExecutor::RELAXED_CAPABILITIES`.)
        for service in &compose_services {
            let Some(family) = service.detected_service_type else {
                continue;
            };
            let (display_name, type_param) = match family {
                temps_entities::preset::ComposeServiceFamily::Postgres => {
                    ("PostgreSQL", "postgres")
                }
                temps_entities::preset::ComposeServiceFamily::Mariadb => ("MariaDB", "mariadb"),
                temps_entities::preset::ComposeServiceFamily::Mongodb => ("MongoDB", "mongodb"),
                temps_entities::preset::ComposeServiceFamily::Redis => ("Redis", "redis"),
                temps_entities::preset::ComposeServiceFamily::S3 => ("S3 / RustFS", "s3"),
            };
            if let Some(ref log_id) = self.log_id {
                // Already masked; see `compose_service_snapshots`.
                let image_suffix = service
                    .image
                    .as_deref()
                    .map(|image| format!(" ({image})"))
                    .unwrap_or_default();
                let message = format!(
                    "Service '{}'{} looks like a {} container running unmanaged in this \
                     compose stack — it won't have Temps backup/restore, monitoring, or \
                     one-click upgrades. Consider deploying it as a Temps-managed {} \
                     service instead: Databases → Create → {} (type={}).",
                    service.name,
                    image_suffix,
                    display_name,
                    display_name,
                    display_name,
                    type_param
                );
                let _ = self.log_service.log_info(log_id, &message).await;
            }
        }

        // Excluded services (and references to them in other services'
        // `depends_on`) were removed by the check above, before env-file
        // planning and the actual `docker compose up` see the model.
        let compose_content = checked.content;
        let compose_override = checked.override_content;
        // Paths in the resolved model may embed substituted values
        // (`env_file: ${TOKEN}.env`); the job log is readable without
        // permission to see them.
        let substituted_values = checked.resolution.substituted_values;

        // Read .env from repo if it exists
        let env_content = if let Some(selected_repo_dir) = repo_path.as_deref() {
            let env_candidate = selected_repo_dir.join(".env");
            if std::fs::symlink_metadata(&env_candidate).is_ok() {
                let env_path =
                    canonicalize_confined_repo_path(selected_repo_dir, Path::new(".env"), ".env")?;
                Some(std::fs::read_to_string(&env_path).map_err(|e| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Failed to read repository env file at {}: {}",
                        env_path.display(),
                        e
                    ))
                })?)
            } else {
                None
            }
        } else {
            None
        };

        // Report every `env_file:` Temps is about to satisfy on the operator's
        // behalf. Synthesizing configuration silently is how a stack boots with
        // an empty DATABASE_URL and fails later with something unrelated — the
        // person debugging this has no support channel, so the deployment log
        // has to say what was created and where it came from.
        for plan in ComposeExecutor::plan_env_files_for_compose_file(
            &compose_content,
            compose_file_name,
            repo_path.as_deref(),
        ) {
            let message = match plan.source {
                EnvFileSource::Repository(_) => format!(
                    "Compose references env file '{}' — copied from the repository",
                    substituted_values.redact(&plan.path)
                ),
                EnvFileSource::ProjectEnvironment if self.environment_vars.is_empty() => format!(
                    "Compose references env file '{}', which is not in the repository — created it empty. \
                     If the stack needs values, set them in the environment's variables and redeploy.",
                    substituted_values.redact(&plan.path)
                ),
                EnvFileSource::ProjectEnvironment => format!(
                    "Compose references env file '{}', which is not in the repository — created it from \
                     this environment's {} variable(s)",
                    substituted_values.redact(&plan.path),
                    self.environment_vars.len()
                ),
            };
            if let Some(ref log_id) = self.log_id {
                let _ = self.log_service.log_info(log_id, &message).await;
            }
        }

        // Report secret delivery per service. A secret that exists in the
        // dashboard but never reaches the container is the worst failure mode
        // here -- silent, and indistinguishable from a wrong value -- so the
        // log states the delivery matrix rather than asserting success.
        if let Some(ref log_id) = self.log_id {
            if !self.secrets.is_empty() {
                let documents = [
                    compose_content.as_str(),
                    compose_override.as_deref().unwrap_or_default(),
                ];
                let services = self.compose_executor.all_service_names(&documents);
                let skipped = ComposeExecutor::services_managing_own_secrets(&documents);

                for service in &services {
                    if skipped.contains(service) {
                        continue;
                    }
                    let mut keys = ComposeExecutor::secret_names_for_service(
                        &self.secrets,
                        &self.secret_compose_services,
                        service,
                    );
                    keys.sort();
                    let message = if keys.is_empty() {
                        format!(
                            "Service '{service}' receives no secrets (every secret is scoped to other services)"
                        )
                    } else {
                        format!(
                            "Service '{}' receives {} secret(s) at /run/secrets: {}",
                            service,
                            keys.len(),
                            keys.join(", ")
                        )
                    };
                    let _ = self.log_service.log_info(log_id, &message).await;
                }

                let mut skipped: Vec<String> = skipped.into_iter().collect();
                skipped.sort();
                if !skipped.is_empty() {
                    let _ = self
                        .log_service
                        .log_warning(
                            log_id,
                            &format!(
                                "Service(s) {} already define their own /run/secrets mount or compose `secrets:` entry — Temps secrets are NOT mounted there. Remove that mount if you want Temps to deliver them.",
                                skipped.join(", ")
                            ),
                        )
                        .await;
                }

                // A compose service rename strands every secret scoped to the
                // old name. Without this the secret simply stops arriving and
                // nothing anywhere says why.
                for (key, missing) in ComposeExecutor::unmatched_secret_scopes(
                    &self.secret_compose_services,
                    &services,
                ) {
                    let _ = self
                        .log_service
                        .log_warning(
                            log_id,
                            &format!(
                                "Secret '{}' is scoped to compose service '{}', which does not exist in this stack (services: {}). It was not delivered to that service. Update the secret's scope or the compose file.",
                                key,
                                missing,
                                if services.is_empty() {
                                    "none".to_string()
                                } else {
                                    services.join(", ")
                                }
                            ),
                        )
                        .await;
                }
            }
        }

        let translation = self
            .plane_translation(
                &project_name,
                compose_file_name,
                &compose_content,
                compose_override.as_deref(),
                repo_path.as_deref(),
                env_content.as_deref(),
                &labels,
            )
            .await?;

        // Build the deploy request here so it is available to prepare_and_pull
        // BEFORE teardown. This is required for pull latency to fall outside the
        // downtime window (see below).
        let request = ComposeDeployRequest {
            project_name: project_name.clone(),
            compose_content,
            env_content,
            work_dir: PathBuf::from("/tmp"),
            compose_path: Some(compose_file_name.to_string()),
            environment_vars: self.environment_vars.clone(),
            secrets: self.secrets.clone(),
            secret_compose_services: self.secret_compose_services.clone(),
            build_args: self.build_args.clone(),
            labels,
            repo_dir: repo_path.clone(),
            compose_override: compose_override.clone(),
            relaxed_capability_services: self.relaxed_capability_services.clone(),
            unsandboxed_services: self.unsandboxed_services.clone(),
            ready_timeout: self.ready_timeout_secs.map(std::time::Duration::from_secs),
            routed_services: self
                .public_ports
                .iter()
                .map(|port| port.service.clone())
                .collect(),
            output_sink: self.compose_output_sink(),
        };

        // Prepare compose files, build (if needed), and pull images BEFORE
        // tearing down the old stack. This keeps image-fetch latency — which
        // can span minutes on large images or slow registries — outside the
        // downtime window: the old containers keep serving traffic while the
        // new images are fetched. If this step fails (bad image reference,
        // registry unreachable, build error), we return early WITHOUT calling
        // teardown_at, so the still-working old stack continues to run.
        // Rejecting after teardown would cause downtime for what is an
        // image/build configuration problem — the same logic already applied
        // above for security-policy validation.
        if let Some(ref log_id) = self.log_id {
            let _ = self
                .log_service
                .log_info(
                    log_id,
                    "Pulling images (old stack remains live during fetch)",
                )
                .await;
        }
        let secret_generation = self.secret_generation.clone();
        let prepared = match prepare_host
            .prepare(&self.compose_executor, &request, &secret_generation)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                if self.cancellation_requested.load(Ordering::Acquire) {
                    return Err(WorkflowError::WorkflowCancelled);
                }
                let error_msg = format!("Compose prepare/pull failed: {}", e);
                tracing::error!(error = %error_msg, "Docker Compose prepare_and_pull failed");
                if let Some(ref log_id) = self.log_id {
                    let _ = self.log_service.log_error(log_id, &error_msg).await;
                }
                return Err(WorkflowError::JobExecutionFailed(error_msg));
            }
        };

        // Tear down previous containers (preserve volumes for data persistence).
        // Images are already local at this point, so the actual downtime window
        // is now only: old-container-stop → new-container-healthy (no pull).
        if self.cancellation_requested.load(Ordering::Acquire) {
            self.host
                .discard_generation(&self.compose_executor, &project_name, &secret_generation)
                .await
                .map_err(|error| WorkflowError::JobExecutionFailed(format!(
                    "Compose deployment was cancelled before teardown, but candidate secret cleanup failed for {project_name}: {error}"
                )))?;
            return Err(WorkflowError::WorkflowCancelled);
        }
        if let Err(error) = self.pin_and_vacate(&project_name, compose_file_name).await {
            self.host
                .discard_generation(&self.compose_executor, &project_name, &secret_generation)
                .await
                .map_err(|cleanup_error| {
                    WorkflowError::JobExecutionFailed(format!(
                        "{error}; additionally failed to clean candidate generation '{}' on {}: {cleanup_error}",
                        secret_generation,
                        self.host.describe()
                    ))
                })?;
            return Err(error);
        }
        let previous_records = match self.compose_container_records().await {
            Ok(records) => records,
            Err(error) => {
                return Err(self
                    .fail_after_stopping(&project_name, &[], error.to_string())
                    .await)
            }
        };
        if let Some(ref log_id) = self.log_id {
            let _ = self
                .log_service
                .log_info(
                    log_id,
                    "Stopping previous compose stack (preserving volumes)",
                )
                .await;
        }
        if let Err(error) = self
            .stop_running_stack(
                &project_name,
                repo_path.as_deref(),
                compose_file_name,
                &secret_generation,
            )
            .await
        {
            let error_msg = if matches!(error, ComposeError::VolumesInCheckout { .. }) {
                format!("Compose deploy refused: {error}")
            } else {
                format!(
                    "Failed to stop the previous Compose stack for deployment {} in project {} environment {}: {error}",
                    self.deployment_id, self.project_id, self.environment_id
                )
            };
            // The host started it again. Asked once more, because its answer
            // may be what was lost.
            return Err(self
                .fail_after_stopping(&project_name, &previous_records, error_msg)
                .await);
        }

        // This environment has one deterministic Compose project name, so
        // `up --force-recreate` below replaces any prior candidate, including
        // a retained failed stack from the last attempt. Its ports may go to
        // other containers, so nothing is routed to it until it is back.
        if let Err(error) = self
            .retire_previous_compose_container_records(&previous_records)
            .await
        {
            return Err(self
                .fail_after_stopping(&project_name, &previous_records, error.to_string())
                .await);
        }

        if self.cancellation_requested.load(Ordering::Acquire) {
            if let Some(kept) = self
                .give_back_previous_stack(&project_name, &previous_records)
                .await
            {
                if !kept.needs_attention {
                    return Err(WorkflowError::WorkflowCancelled);
                }
                let error = kept.add_to("The deployment was cancelled".to_string());
                self.log_line(LogLevel::Error, &error).await;
                return Err(WorkflowError::JobExecutionFailed(error));
            }
        }
        self.compensate_if_cancelled(
            &project_name,
            repo_path.as_deref(),
            compose_file_name,
            "after teardown",
        )
        .await?;

        // Deploy (network + up + wait + discover + label). Images are already
        // local from prepare_and_pull so this is the live downtime window.
        let services = match self
            .host
            .deploy(
                &self.compose_executor,
                prepared,
                &request,
                &secret_generation,
            )
            .await
        {
            Ok(s) => s,
            Err(failure) => {
                let temps_deployer::compose::ComposeDeployFailure {
                    error,
                    containers,
                    cleanup_containers,
                    retention_error,
                    previous_stack,
                } = *failure;
                let mut error_msg = format!("Compose deploy failed: {error}");
                let mut kept = None;
                if previous_stack.kept() {
                    self.keep_previous_stack(&previous_records).await;
                    kept = Some(KeptStack::from(&previous_stack));
                } else if !self.host.is_control_plane()
                    && containers.is_empty()
                    && cleanup_containers.is_empty()
                {
                    // Nothing says that the worker got as far as starting
                    // anything, or that its answer was not lost.
                    kept = self
                        .give_back_previous_stack(&project_name, &previous_records)
                        .await;
                }
                if let Some(kept) = &kept {
                    error_msg = kept.add_to(error_msg);
                }
                tracing::error!(error = %error_msg, "Docker Compose deployment failed");
                if let Some(ref log_id) = self.log_id {
                    if let Err(log_err) = self.log_service.log_error(log_id, &error_msg).await {
                        tracing::error!("Failed to write error to log stream: {}", log_err);
                    }
                    // The embedded container-log tail already carries the raw
                    // entrypoint failure (e.g. "chmod: /var/run/postgresql:
                    // Operation not permitted") — an operator with no support
                    // channel shouldn't have to reverse-engineer that this is
                    // Temps's own cap_drop: ALL sandbox, not a broken image.
                    // Every sandboxed service is already granted
                    // `ComposeExecutor::RELAXED_CAPABILITIES` by default, so a
                    // denial matching this pattern means the image needs a
                    // capability outside that default set, not just "a
                    // well-known database image" — this can hit any image.
                    let lower = error_msg.to_lowercase();
                    let looks_like_capability_denial = lower.contains("operation not permitted")
                        && ["chown", "chmod", "setuid", "setgid"]
                            .iter()
                            .any(|needle| lower.contains(needle));
                    if looks_like_capability_denial {
                        let _ = self
                            .log_service
                            .log_error(
                                log_id,
                                "This looks like a Linux capability denial: Temps grants every \
                                 sandboxed Compose service CHOWN, DAC_OVERRIDE, FOWNER, SETUID, \
                                 SETGID and KILL by default — the capabilities official image \
                                 entrypoints commonly need to fix ownership on a data/socket \
                                 directory, drop from root to a service user and stop it. This \
                                 failing image needs a capability outside that default set, or \
                                 hit an unrelated permission problem (e.g. a read-only mount). \
                                 If it genuinely \
                                 needs broader permissions, use \"Disable sandbox\" for it in \
                                 Project Settings → Git → Compose services, then redeploy — or, \
                                 if this is a well-known database/storage image, deploy it as a \
                                 Temps-managed service instead via Databases → Create.",
                            )
                            .await;
                    }
                }
                if let Some(kept) = kept {
                    // It serves again, or can: nothing of it may be removed.
                    if !kept.needs_attention && self.cancellation_requested.load(Ordering::Acquire)
                    {
                        return Err(WorkflowError::WorkflowCancelled);
                    }
                    return Err(WorkflowError::JobExecutionFailed(error_msg));
                }
                // The previous stack is gone, and with it what needed its
                // credentials.
                let candidate_secrets =
                    (!request.secrets.is_empty()).then_some(secret_generation.as_str());
                if let Err(error) = self
                    .host
                    .prune_secret_generations(
                        &self.compose_executor,
                        &project_name,
                        candidate_secrets,
                    )
                    .await
                {
                    tracing::warn!(
                        deployment_id = self.deployment_id,
                        project_id = self.project_id,
                        environment_id = self.environment_id,
                        %error,
                        "Removing obsolete Compose secrets was deferred"
                    );
                }
                let cleanup_targets = if cleanup_containers.is_empty() {
                    containers.as_slice()
                } else {
                    cleanup_containers.as_slice()
                };
                if self.cancellation_requested.load(Ordering::Acquire) {
                    self.cleanup_failed_candidate(
                        cleanup_targets,
                        &request.labels,
                        &project_name,
                        repo_path.as_deref(),
                        compose_file_name,
                    )
                    .await?;
                    return Err(WorkflowError::WorkflowCancelled);
                }

                if let Some(retention_error) = retention_error {
                    tracing::warn!(
                        deployment_id = self.deployment_id,
                        project_id = self.project_id,
                        environment_id = self.environment_id,
                        error = %retention_error,
                        "Failed Compose candidate cannot be retained safely"
                    );
                    if let Some(ref log_id) = self.log_id {
                        let _ = self
                            .log_service
                            .log_warning(
                                log_id,
                                &format!(
                                    "The failed stack cannot be retained safely and will be removed: {retention_error}"
                                ),
                            )
                            .await;
                    }
                }

                let retained = if containers.is_empty() {
                    false
                } else {
                    match self
                        .host
                        .stop(
                            &self.compose_executor,
                            &project_name,
                            repo_path.as_deref(),
                            Some(compose_file_name),
                            Some(&secret_generation),
                        )
                        .await
                    {
                        Err(stop_error) => {
                            tracing::error!(
                                deployment_id = self.deployment_id,
                                project_id = self.project_id,
                                environment_id = self.environment_id,
                                error = %stop_error,
                                "Failed to stop failed Compose candidate before retention"
                            );
                            false
                        }
                        Ok(()) => match self.register_retained_containers(&containers).await {
                            Ok(()) => true,
                            Err(registration_error) => {
                                tracing::error!(
                                    deployment_id = self.deployment_id,
                                    project_id = self.project_id,
                                    environment_id = self.environment_id,
                                    error = %registration_error,
                                    "Failed to register retained Compose containers; tearing down untracked candidate"
                                );
                                if let Some(ref log_id) = self.log_id {
                                    let _ = self
                                    .log_service
                                    .log_error(
                                        log_id,
                                        &format!(
                                            "Failed to expose candidate containers for debugging; the failed stack will be removed: {registration_error}"
                                        ),
                                    )
                                    .await;
                                }
                                false
                            }
                        },
                    }
                };

                if retained {
                    self.retained_failed_stack.store(true, Ordering::Release);
                    if let Some(ref log_id) = self.log_id {
                        let _ = self
                            .log_service
                            .log_warning(
                                log_id,
                                &format!(
                                    "Stopped and retained {} failed Compose container(s) for authenticated log inspection. They are not routed publicly and will be removed by the next deployment or when the project/environment is deleted.",
                                    containers.len()
                                ),
                            )
                            .await;
                    }
                    tracing::warn!(
                        deployment_id = self.deployment_id,
                        project_id = self.project_id,
                        environment_id = self.environment_id,
                        containers = containers.len(),
                        "Retained failed Compose candidate for debugging"
                    );
                } else if let Err(cleanup_error) = self
                    .cleanup_failed_candidate(
                        cleanup_targets,
                        &request.labels,
                        &project_name,
                        repo_path.as_deref(),
                        compose_file_name,
                    )
                    .await
                {
                    tracing::error!(project = %project_name, error = %cleanup_error, "Compose fail-closed candidate cleanup failed");
                    if let Some(ref log_id) = self.log_id {
                        let _ = self
                            .log_service
                            .log_error(log_id, &cleanup_error.to_string())
                            .await;
                    }
                    return Err(cleanup_error);
                }

                return Err(WorkflowError::JobExecutionFailed(error_msg));
            }
        };

        self.compensate_if_cancelled(
            &project_name,
            repo_path.as_deref(),
            compose_file_name,
            "after startup",
        )
        .await?;

        if services.is_empty() {
            let _ = self
                .host
                .teardown(
                    &self.compose_executor,
                    &project_name,
                    repo_path.as_deref(),
                    Some(compose_file_name),
                    &self.environment_vars,
                    // Deploy attempt is over; remove secrets so plaintext
                    // credentials are not left on disk for a stack that
                    // is no longer running.
                    true,
                    None,
                )
                .await;
            let error_msg = "No containers found after docker compose up".to_string();
            tracing::error!(error = %error_msg, "Docker Compose deployment produced no containers");
            if let Some(ref log_id) = self.log_id {
                if let Err(log_err) = self.log_service.log_error(log_id, &error_msg).await {
                    tracing::error!("Failed to write error to log stream: {}", log_err);
                }
            }
            return Err(WorkflowError::JobExecutionFailed(error_msg));
        }

        // Log discovered services
        for svc in &services {
            let ports_str = svc
                .ports
                .iter()
                .map(|p| format!("{}:{}", p.host_port, p.container_port))
                .collect::<Vec<_>>()
                .join(", ");

            if let Some(ref log_id) = self.log_id {
                let _ = self
                    .log_service
                    .log_info(
                        log_id,
                        &format!(
                            "Service '{}': container={}, image={}, ports=[{}], status={}",
                            svc.service_name,
                            &svc.container_id[..12.min(svc.container_id.len())],
                            svc.image_name,
                            ports_str,
                            svc.status
                        ),
                    )
                    .await;
            }
        }

        // Set outputs compatible with MarkDeploymentCompleteJob
        // Uses job_id "deploy_container" for backward compatibility
        let container_ids: Vec<String> = services.iter().map(|s| s.container_id.clone()).collect();
        let container_names: Vec<String> =
            services.iter().map(|s| s.container_name.clone()).collect();
        let service_names: Vec<String> = services.iter().map(|s| s.service_name.clone()).collect();
        let route_bindings: Vec<_> = services
            .iter()
            .map(|service| {
                route_binding_for_service(&service.service_name, &service.ports, &self.public_ports)
            })
            .collect();
        let host_ports: Vec<u16> = route_bindings
            .iter()
            .map(|binding| binding.map(|port| port.host_port).unwrap_or(0))
            .collect();
        let container_ports: Vec<i32> = route_bindings
            .iter()
            .map(|binding| {
                binding
                    .map(|port| i32::from(port.container_port))
                    .unwrap_or(0)
            })
            .collect();

        // First service's port as the "main" container_port
        let main_port = container_ports.first().copied().unwrap_or(0);

        context.set_output("deploy_container", "container_ids", &container_ids)?;
        context.set_output("deploy_container", "container_id", &container_ids[0])?;
        context.set_output("deploy_container", "container_name", &container_names[0])?;
        context.set_output("deploy_container", "host_ports", &host_ports)?;
        context.set_output("deploy_container", "host_port", host_ports[0])?;
        context.set_output("deploy_container", "container_port", main_port)?;
        context.set_output(
            "deploy_container",
            "node_ids",
            vec![self.host.node_id(); services.len()],
        )?;

        // Compose-specific outputs for MarkDeploymentCompleteJob
        context.set_output("deploy_container", "service_names", &service_names)?;
        context.set_output("deploy_container", "container_names", &container_names)?;
        context.set_output("deploy_container", "container_ports", &container_ports)?;
        context.set_output(
            "deploy_container",
            "port_bindings",
            services
                .iter()
                .map(|service| published_port_bindings(&service.ports))
                .collect::<Vec<_>>(),
        )?;
        context.set_output(
            "deploy_container",
            "image_names",
            services
                .iter()
                .map(|s| s.image_name.clone())
                .collect::<Vec<_>>(),
        )?;
        context.set_output("deploy_container", "compose_services", &compose_services)?;
        context.set_output(&self.job_id, "health_check_path", &health_check_path)?;

        debug!(
            project = %project_name,
            services = services.len(),
            "Compose deployment complete"
        );

        if let Some(ref log_id) = self.log_id {
            let _ = self
                .log_service
                .log_success(
                    log_id,
                    &format!(
                        "Docker Compose stack deployed: {} services running",
                        services.len()
                    ),
                )
                .await;
        }

        if self.workload_mode == EnvironmentWorkloadMode::Shadow {
            if let Some(ref translation) = translation {
                self.log_shadow_differences(&project_name, translation, &services)
                    .await;
            }
        }

        // Cancellation may arrive while final service/log metadata is being
        // persisted after startup. This is the last await boundary before the
        // synchronous success return, so compensate here while the outer task
        // still owns the per-project lifecycle lock.
        self.compensate_if_cancelled(
            &project_name,
            repo_path.as_deref(),
            compose_file_name,
            "during finalization",
        )
        .await?;

        Ok(JobResult::success(context))
    }
}

#[async_trait]
impl WorkflowTask for DeployComposeJob {
    fn job_id(&self) -> &str {
        &self.job_id
    }

    fn name(&self) -> &str {
        "Deploy Compose Stack"
    }

    fn description(&self) -> &str {
        "Deploy a multi-container Docker Compose stack"
    }

    async fn execute(&self, context: WorkflowContext) -> Result<JobResult, WorkflowError> {
        self.cancellation_requested.store(false, Ordering::Release);
        self.retained_failed_stack.store(false, Ordering::Release);
        let project_name = format!("temps-{}-{}", self.project_id, self.environment_id);
        let _lifecycle_guard = self
            .compose_executor
            .acquire_project_lifecycle_lock(&project_name)
            .await;
        self.execute_locked(context).await
    }

    async fn execute_with_cancellation(
        &self,
        context: WorkflowContext,
        cancellation_provider: &dyn WorkflowCancellationProvider,
    ) -> Result<JobResult, WorkflowError> {
        self.cancellation_requested.store(false, Ordering::Release);
        let workflow_run_id = context.workflow_run_id.clone();
        let project_name = format!("temps-{}-{}", self.project_id, self.environment_id);
        let _lifecycle_guard = self
            .compose_executor
            .acquire_project_lifecycle_lock(&project_name)
            .await;
        match cancellation_provider.is_cancelled(&workflow_run_id).await {
            Ok(false) => {}
            Ok(true) | Err(_) => return Err(WorkflowError::WorkflowCancelled),
        }
        let cancellation_check = async {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                match cancellation_provider.is_cancelled(&workflow_run_id).await {
                    Ok(false) => continue,
                    Ok(true) | Err(_) => return,
                }
            }
        };

        let execution = self.execute_locked(context);
        tokio::pin!(execution);
        tokio::select! {
            biased;
            result = &mut execution => result,
            _ = cancellation_check => {
                self.cancellation_requested.store(true, Ordering::Release);
                // Keep the serialized execution future alive. It observes the
                // flag at the next safe phase boundary and compensates while
                // this method still owns the per-project lifecycle lock.
                execution.await
            }
        }
    }

    /// Tear down the compose stack when the workflow marks this job failed,
    /// once this job has begun replacing what was running. A failure before
    /// that point removes only this attempt's candidate files: the stack
    /// already running is still the one serving.
    ///
    /// Without this, a stack that deployed successfully but was failed by a
    /// later job (health check, readiness wait) keeps running under its
    /// `restart: unless-stopped`/`always` policy: the workflow gives up, but
    /// Docker keeps crash-looping the containers forever on the node.
    async fn cleanup(&self, context: &WorkflowContext) -> Result<(), WorkflowError> {
        let project_name = format!("temps-{}-{}", self.project_id, self.environment_id);
        if self.retained_failed_stack.load(Ordering::Acquire) {
            // Removing the stack now would undo the retention and leave its
            // container records pointing at nothing. Stopped containers do not
            // need the attempt's secret files, so those still go.
            return self
                .host
                .discard_generation(
                    &self.compose_executor,
                    &project_name,
                    &self.secret_generation,
                )
                .await
                .map(|_| ())
                .map_err(|error| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Failed to clean candidate generation '{}' of retained compose stack \
                         {project_name} on {} after job failure: {error}",
                        self.secret_generation,
                        self.host.describe()
                    ))
                });
        }
        if !self.replacing_running_stack.load(Ordering::Acquire) {
            // The deployment failed before touching the running stack (a bad
            // image, a refused request, a cancelled pull), or gave it back. It
            // keeps its secrets. Only this attempt's candidate files are ours.
            if let Some(ref log_id) = self.log_id {
                let _ = self
                    .log_service
                    .log_info(
                        log_id,
                        "This deployment failed before replacing the running compose stack, \
                         so nothing of that stack was removed",
                    )
                    .await;
            }
            let previous = self
                .host
                .discard_generation(
                    &self.compose_executor,
                    &project_name,
                    &self.secret_generation,
                )
                .await
                .map_err(|error| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Failed to clean candidate generation '{}' of compose stack \
                         {project_name} on {} after job failure: {error}",
                        self.secret_generation,
                        self.host.describe()
                    ))
                })?;
            if previous == PreviousStack::StartedAgain {
                // Perhaps only now.
                if let Ok(records) = self.compose_container_records().await {
                    self.reinstate_container_records(&records).await;
                }
            }
            return Ok(());
        }
        if let Some(compose_path) = self.compose_path.as_deref() {
            validate_relative_path(compose_path, "compose_path")?;
        }
        validate_relative_path(&self.directory, "directory")?;

        let cleanup_repo_path = if self.compose_content.is_none() {
            let repo_dir: Option<String> = context
                .get_output(&self.download_job_id, "repo_dir")
                .map_err(|error| WorkflowError::JobExecutionFailed(error.to_string()))?;
            repo_dir
                .map(|repo_dir| {
                    canonicalize_confined_repo_path(
                        Path::new(&repo_dir),
                        Path::new(&self.directory),
                        "directory",
                    )
                })
                .transpose()?
        } else {
            None
        };
        let compose_file_name_owned =
            resolve_compose_file_name(self.compose_path.as_deref(), cleanup_repo_path.as_deref());
        let compose_file_name = compose_file_name_owned.as_str();
        validate_relative_path(compose_file_name, "compose_path")?;

        if let Some(ref log_id) = self.log_id {
            let _ = self
                .log_service
                .log_info(
                    log_id,
                    &format!(
                        "Cleaning up failed compose stack (project: {})",
                        project_name
                    ),
                )
                .await;
        }

        let torn_down = self
            .host
            .teardown(
                &self.compose_executor,
                &project_name,
                cleanup_repo_path.as_deref(),
                Some(compose_file_name),
                &self.environment_vars,
                // The workflow has failed and no subsequent deploy will consume
                // the materialized secret files.
                true,
                None,
            )
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to clean up compose stack {project_name} on {} after job failure: {error}",
                    self.host.describe()
                ))
            });
        if let (Err(error), Some(log_id)) = (&torn_down, &self.log_id) {
            let _ = self.log_service.log_error(log_id, &error.to_string()).await;
        }
        torn_down
    }
}

/// Compose file names Docker Compose itself looks for, in its precedence order.
const STANDARD_COMPOSE_FILE_NAMES: [&str; 4] = [
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

/// The stack a failed deployment was to replace, which is still there.
struct KeptStack {
    described: Option<String>,
    /// Whether the operator has to do something for it to run.
    needs_attention: bool,
}

impl From<&PreviousStack> for KeptStack {
    fn from(previous: &PreviousStack) -> Self {
        Self {
            described: previous.describe(),
            needs_attention: matches!(previous, PreviousStack::Stopped { .. }),
        }
    }
}

impl KeptStack {
    /// Say so in a failure, unless it says so already.
    fn add_to(&self, error: String) -> String {
        match &self.described {
            Some(described) if !error.contains(described) => format!("{error}. {described}"),
            _ => error,
        }
    }
}

/// The compose file to deploy: the configured path, else the first standard
/// name present as a regular file in the selected repository directory, else
/// `docker-compose.yml` (inline compose content and projects that predate
/// auto-detection keep their historical default).
fn resolve_compose_file_name(configured: Option<&str>, repo_dir: Option<&Path>) -> String {
    if let Some(configured) = configured {
        return configured.to_string();
    }
    repo_dir
        .and_then(|dir| {
            STANDARD_COMPOSE_FILE_NAMES.iter().find(|name| {
                std::fs::symlink_metadata(dir.join(name)).is_ok_and(|metadata| metadata.is_file())
            })
        })
        .map_or_else(
            || "docker-compose.yml".to_string(),
            |name| (*name).to_string(),
        )
}

/// Confine a user-supplied path (`compose_path`, `directory`) to the repo
/// checkout / project directory: reject empty values, absolute paths, and any
/// `..` / root / prefix component that would escape the project tree.
fn validate_relative_path(path: &str, field: &str) -> Result<(), WorkflowError> {
    let candidate = Path::new(path);
    if candidate.as_os_str().is_empty() || candidate.is_absolute() {
        return Err(WorkflowError::JobValidationFailed(format!(
            "{field} must be a non-empty relative path (got '{path}')"
        )));
    }

    if candidate.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(WorkflowError::JobValidationFailed(format!(
            "{field} must not contain '..' or absolute/root path components (got '{path}')"
        )));
    }

    Ok(())
}

/// Canonicalize an existing repository path and prove it remains beneath the
/// supplied base directory. This is the filesystem half of
/// `validate_relative_path`: Git preserves symlinks, so lexical confinement is
/// not sufficient by itself.
pub(crate) fn canonicalize_confined_repo_path(
    base_dir: &Path,
    relative_path: &Path,
    field: &str,
) -> Result<PathBuf, WorkflowError> {
    let relative = relative_path.to_str().ok_or_else(|| {
        WorkflowError::JobValidationFailed(format!("{field} must be valid UTF-8"))
    })?;
    validate_relative_path(relative, field)?;

    let canonical_base = std::fs::canonicalize(base_dir).map_err(|e| {
        WorkflowError::JobValidationFailed(format!(
            "Failed to canonicalize repository base '{}' for {field}: {e}",
            base_dir.display()
        ))
    })?;
    let canonical_path =
        std::fs::canonicalize(canonical_base.join(relative_path)).map_err(|e| {
            WorkflowError::JobValidationFailed(format!(
                "Failed to canonicalize {field} '{}' beneath repository '{}': {e}",
                relative_path.display(),
                canonical_base.display()
            ))
        })?;
    if !canonical_path.starts_with(&canonical_base) {
        return Err(WorkflowError::JobValidationFailed(format!(
            "{field} '{}' resolves outside repository directory '{}'",
            relative_path.display(),
            canonical_base.display()
        )));
    }
    Ok(canonical_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn group_compose_output_keeps_order_and_separates_error_runs() {
        let groups = group_compose_output(vec![
            "#1 [internal] load build definition".to_string(),
            "#2 [build 1/3] FROM alpine".to_string(),
            "#3 ERROR: process did not complete successfully".to_string(),
            "failed to solve: exit code: 1".to_string(),
            "#4 DONE".to_string(),
        ]);
        let shape: Vec<(LogLevel, usize)> = groups
            .iter()
            .map(|(level, lines)| (*level, lines.len()))
            .collect();
        assert_eq!(
            shape,
            vec![
                (LogLevel::Info, 2),
                (LogLevel::Error, 2),
                (LogLevel::Info, 1)
            ]
        );
        assert_eq!(groups[1].1[1], "failed to solve: exit code: 1");
    }

    #[test]
    fn compose_output_level_marks_build_failures_as_errors() {
        for line in [
            "#9 ERROR: process \"/bin/sh -c npm run build\" did not complete successfully",
            "failed to solve: process \"/bin/sh -c npm run build\" did not complete successfully",
            "Error response from daemon: pull access denied",
        ] {
            assert!(
                matches!(compose_output_level(line), LogLevel::Error),
                "{line}"
            );
        }
        assert!(matches!(
            compose_output_level("#4 [build 1/6] FROM docker.io/library/node:22-alpine"),
            LogLevel::Info
        ));
    }

    fn test_db() -> Arc<DbConnection> {
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection())
    }

    fn test_job_with_db(db: Arc<DbConnection>) -> DeployComposeJob {
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .expect("constructing the Docker client should not contact the daemon"),
        );
        DeployComposeJobBuilder::new()
            .job_id("deploy_compose".to_string())
            .deployment_id(7)
            .project_id(2)
            .environment_id(3)
            .db(db)
            .compose_executor(Arc::new(ComposeExecutor::new(docker, std::env::temp_dir())))
            .public_ports(vec![ComposePublicPort {
                service: "web".to_string(),
                port: 8080,
                published: Some(18080),
                health_check_path: None,
            }])
            .log_service(Arc::new(LogService::new(std::env::temp_dir())))
            .build()
            .expect("complete builder should produce a deployment job")
    }

    /// A job whose `ComposeExecutor` was built from a `DockerHandle::disabled`
    /// -- the control-plane serve profile, which never constructs a Docker
    /// client at all. Never touches a real socket or daemon, so unlike
    /// `test_job_with_db()` this needs no Docker skip and is deterministic
    /// on every machine, CI included.
    fn test_job_with_disabled_docker(db: Arc<DbConnection>) -> DeployComposeJob {
        let handle = Arc::new(temps_core::DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            temps_core::CONTROL_PLANE_DOCKER_REASON,
        ));
        DeployComposeJobBuilder::new()
            .job_id("deploy_compose".to_string())
            .deployment_id(7)
            .project_id(2)
            .environment_id(3)
            .db(db)
            .compose_executor(Arc::new(ComposeExecutor::new_with_handle(
                handle,
                std::env::temp_dir(),
            )))
            .public_ports(vec![ComposePublicPort {
                service: "web".to_string(),
                port: 8080,
                published: Some(18080),
                health_check_path: None,
            }])
            .log_service(Arc::new(LogService::new(std::env::temp_dir())))
            .build()
            .expect("complete builder should produce a deployment job")
    }

    /// ADR-137: a Compose stack cannot deliver credentials as files, so an
    /// environment that asks for it is refused instead of being deployed
    /// with them in the containers' environment.
    #[tokio::test]
    async fn a_stack_is_refused_when_its_environment_delivers_credentials_as_files() {
        use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
        let mut job = test_job_with_disabled_docker(test_db());
        assert_eq!(job.credential_delivery, EnvironmentCredentialDelivery::Env);
        assert_eq!(job.credential_delivery_refusal(), None);

        job.credential_delivery = EnvironmentCredentialDelivery::File;
        let refusal = job.credential_delivery_refusal().expect("refused");
        assert!(refusal.contains("credential_delivery: file"), "{refusal}");
        assert!(refusal.contains("back to env"), "{refusal}");

        // The job stops on it before it reaches Docker or the checkout,
        // which this fixture would refuse with another error.
        let context = crate::test_utils::create_test_context("wf".to_string(), 7, 2, 3);
        let error = job.execute(context).await.unwrap_err();
        assert!(
            matches!(&error, WorkflowError::JobValidationFailed(message) if *message == refusal),
            "{error:?}"
        );
    }

    /// ADR-055 §14: `legacy` never translates; `shadow` translates and only
    /// logs a refusal; `enforce` fails on a refusal, naming the service and
    /// field, before anything touches the running stack.
    #[tokio::test]
    async fn the_compose_translation_gate_follows_the_workload_mode() {
        let translatable = "services:\n  web:\n    image: nginx:1.27\n";
        let refused = "services:\n  web:\n    image: nginx:1.27\n    pid: host\n";
        let labels = HashMap::new();
        let mut job = test_job_with_disabled_docker(test_db());

        // legacy: nothing is translated, even what the plane would refuse.
        job.workload_mode = EnvironmentWorkloadMode::Legacy;
        let result = job
            .plane_translation(
                "temps-2-3",
                "docker-compose.yml",
                refused,
                None,
                None,
                None,
                &labels,
            )
            .await;
        assert!(matches!(result, Ok(None)), "{result:?}");

        // shadow: translated when expressible, a refusal is only logged.
        job.workload_mode = EnvironmentWorkloadMode::Shadow;
        let translated = job
            .plane_translation(
                "temps-2-3",
                "docker-compose.yml",
                translatable,
                None,
                None,
                None,
                &labels,
            )
            .await
            .expect("shadow translates")
            .expect("a translation");
        assert_eq!(translated.service_names(), vec!["web"]);
        let result = job
            .plane_translation(
                "temps-2-3",
                "docker-compose.yml",
                refused,
                None,
                None,
                None,
                &labels,
            )
            .await;
        assert!(matches!(result, Ok(None)), "{result:?}");

        // enforce: a refusal fails the job and names the service and field.
        job.workload_mode = EnvironmentWorkloadMode::Enforce;
        let error = job
            .plane_translation(
                "temps-2-3",
                "docker-compose.yml",
                refused,
                None,
                None,
                None,
                &labels,
            )
            .await
            .expect_err("enforce refuses");
        let message = error.to_string();
        assert!(
            message.contains("'web'") && message.contains("'pid'"),
            "{message}"
        );
        assert!(message.contains("was not touched"), "{message}");
        let admitted = job
            .plane_translation(
                "temps-2-3",
                "docker-compose.yml",
                translatable,
                None,
                None,
                None,
                &labels,
            )
            .await
            .expect("enforce admits what it can express");
        assert!(admitted.is_some());
    }

    /// The control-plane profile (no Docker client constructed at all) must
    /// refuse a Compose deployment with a typed, actionable
    /// `LocalWorkloadsDisabled` error *before* reading the repo checkout,
    /// resolving the compose file, or touching `ComposeExecutor` for
    /// anything beyond the availability check -- reaching
    /// `prepare_and_pull()` first would surface a raw
    /// `ComposeError::DockerUnavailable` deep inside a deploy attempt
    /// instead of an upfront job failure naming the remedy. Mirrors
    /// `build_image.rs`'s `control_plane_profile_refuses_before_touching_the_image_builder`.
    #[tokio::test]
    async fn control_plane_profile_refuses_before_touching_the_compose_executor() {
        let job = test_job_with_disabled_docker(test_db());
        let context = crate::test_utils::create_test_context("wf".to_string(), 7, 2, 3);

        let error = job.execute(context).await.unwrap_err();
        match error {
            WorkflowError::LocalWorkloadsDisabled(message) => {
                assert!(message.contains("Compose"), "{message}");
                assert!(message.contains("full profile"), "{message}");
                assert!(message.contains("Docker"), "{message}");
            }
            other => panic!("expected LocalWorkloadsDisabled, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn failed_compose_containers_are_registered_without_becoming_ready() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_exec_results([
                    sea_orm::MockExecResult {
                        last_insert_id: 1,
                        rows_affected: 1,
                    },
                    sea_orm::MockExecResult {
                        last_insert_id: 2,
                        rows_affected: 1,
                    },
                ])
                .into_connection(),
        );
        let job = test_job_with_db(db.clone());
        let services = vec![
            temps_deployer::compose::ComposeServiceResult {
                container_id: "failed-web-id".to_string(),
                container_name: "temps-2-3-web-1".to_string(),
                service_name: "web".to_string(),
                image_name: "example/web:1".to_string(),
                ports: vec![temps_deployer::compose::ComposePortBinding {
                    host_port: 18080,
                    container_port: 8080,
                    protocol: "tcp".to_string(),
                }],
                status: "running".to_string(),
            },
            temps_deployer::compose::ComposeServiceResult {
                container_id: "failed-worker-id".to_string(),
                container_name: "temps-2-3-worker-1".to_string(),
                service_name: "worker".to_string(),
                image_name: "example/worker:1".to_string(),
                ports: Vec::new(),
                status: "exited".to_string(),
            },
        ];

        job.register_retained_containers(&services)
            .await
            .expect("failed candidate should be registered for log access");

        drop(job);
        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let transaction_log = db.into_transaction_log();
        let statements = transaction_log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .filter(|statement| {
                statement
                    .sql
                    .contains("INSERT INTO \"deployment_containers\"")
            })
            .map(|statement| format!("{statement:?}"))
            .collect::<Vec<_>>();
        let rendered = statements.join("\n");

        assert_eq!(statements.len(), 2, "one insert is required per service");
        assert!(rendered.contains("failed-web-id"));
        assert!(rendered.contains("failed-worker-id"));
        assert_eq!(
            rendered.matches("retained:stopped-after-failure").count(),
            2
        );
        assert!(rendered.contains("18080"));
        assert!(rendered.contains("8080"));
        assert!(
            !rendered.contains("ready_at\", Some"),
            "retained candidates must never be marked ready: {rendered}"
        );
    }

    #[tokio::test]
    async fn retained_container_registration_failure_is_contextual() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_exec_errors([sea_orm::DbErr::Custom(
                    "diagnostic rows unavailable".to_string(),
                )])
                .into_connection(),
        );
        let job = test_job_with_db(db);
        let service = temps_deployer::compose::ComposeServiceResult {
            container_id: "failed-web-id".to_string(),
            container_name: "temps-2-3-web-1".to_string(),
            service_name: "web".to_string(),
            image_name: "example/web:1".to_string(),
            ports: Vec::new(),
            status: "exited".to_string(),
        };

        let error = job
            .register_retained_containers(&[service])
            .await
            .expect_err("database failure must reject untracked retention");
        let message = error.to_string();

        assert!(message.contains("failed-web-id"));
        assert!(message.contains("service 'web'"));
        assert!(message.contains("deployment 7"));
        assert!(message.contains("project 2 environment 3"));
        assert!(
            message.contains("Failed to register retained Compose container"),
            "unexpected error: {message}"
        );
    }

    #[tokio::test]
    async fn next_compose_attempt_retires_previous_retained_rows() {
        let mut deployment_id_row = BTreeMap::new();
        deployment_id_row.insert("id".to_string(), sea_orm::Value::Int(Some(6)));
        let now = chrono::Utc::now();
        let retained = deployment_containers::Model {
            id: 11,
            deployment_id: 6,
            container_id: "old-retained-id".to_string(),
            container_name: "temps-2-3-web-1".to_string(),
            container_port: Some(8080),
            health_state: "unknown".to_string(),
            health_checked_at: None,
            health_detail: None,
            host_port: Some(18080),
            image_name: Some("example/web:old".to_string()),
            status: Some("retained:exited".to_string()),
            service_name: Some("web".to_string()),
            created_at: now,
            deployed_at: now,
            ready_at: None,
            deleted_at: None,
            node_id: None,
            exit_code: None,
            exit_reason: None,
            oom_killed: None,
            error_message: None,
            finished_at: None,
            started_at: None,
            cpu_limit_cores: None,
            port_bindings: None,
        };
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![deployment_id_row]])
                .append_query_results([vec![retained]])
                .append_exec_results([
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                ])
                .into_connection(),
        );
        let job = test_job_with_db(db.clone());

        let records = job.compose_container_records().await.unwrap();
        job.retire_previous_compose_container_records(&records)
            .await
            .expect("next attempt should fence the retained predecessor");

        drop(job);
        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let transaction_log = db.into_transaction_log();
        let sql = transaction_log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| statement.sql.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let rendered = transaction_log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| format!("{statement:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            sql.contains("UPDATE \"deployment_containers\""),
            "SQL was: {sql}"
        );
        assert!(rendered.contains("replaced"));
        assert!(rendered.contains("11"));
        assert!(sql.contains("pg_notify('route_table_changes', '')"));
    }

    #[test]
    fn builder_preserves_compose_runtime_and_route_configuration() {
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .expect("constructing the Docker client should not contact the daemon"),
        );
        let job = DeployComposeJobBuilder::new()
            .job_id("deploy_compose".to_string())
            .deployment_id(1)
            .project_id(2)
            .environment_id(3)
            .db(test_db())
            .compose_executor(Arc::new(ComposeExecutor::new(docker, std::env::temp_dir())))
            .unsandboxed_services(vec!["webserver".to_string()])
            .public_ports(vec![ComposePublicPort {
                service: "webserver".to_string(),
                port: 8000,
                published: Some(18005),
                health_check_path: None,
            }])
            .log_service(Arc::new(LogService::new(std::env::temp_dir())))
            .build()
            .expect("complete builder should produce a deployment job");

        assert_eq!(job.unsandboxed_services, ["webserver"]);
        assert_eq!(job.public_ports.len(), 1);
        assert_eq!(job.public_ports[0].service, "webserver");
        assert_eq!(job.public_ports[0].port, 8000);
        assert_eq!(job.public_ports[0].published, Some(18005));

        let replay = DeployComposeJobBuilder::new()
            .job_id("deploy_compose".to_string())
            .deployment_id(1)
            .project_id(2)
            .environment_id(3)
            .db(test_db())
            .compose_executor(job.compose_executor.clone())
            .log_service(job.log_service.clone())
            .build()
            .expect("reconstructed workflow job should build");
        assert_ne!(
            job.secret_generation, replay.secret_generation,
            "a replay of the same durable deployment needs a fresh candidate generation"
        );
    }

    #[test]
    fn route_binding_prefers_configured_target_for_multi_port_service() {
        let bindings = vec![
            temps_deployer::compose::ComposePortBinding {
                host_port: 2224,
                container_port: 22,
                protocol: "tcp".to_string(),
            },
            temps_deployer::compose::ComposePortBinding {
                host_port: 8929,
                container_port: 8929,
                protocol: "tcp".to_string(),
            },
        ];
        let public_ports = vec![ComposePublicPort {
            service: "gitlab".to_string(),
            port: 8929,
            published: Some(8929),
            health_check_path: None,
        }];

        let selected = route_binding_for_service("gitlab", &bindings, &public_ports).unwrap();

        assert_eq!(selected.container_port, 8929);
        assert_eq!(selected.host_port, 8929);
    }

    #[test]
    fn route_binding_keeps_first_binding_without_public_selection() {
        let bindings = vec![temps_deployer::compose::ComposePortBinding {
            host_port: 2224,
            container_port: 22,
            protocol: "tcp".to_string(),
        }];

        let selected = route_binding_for_service("gitlab", &bindings, &[]).unwrap();

        assert_eq!(selected.container_port, 22);
    }

    #[test]
    fn compose_health_path_prefers_explicit_public_route_configuration() {
        let public_ports = vec![ComposePublicPort {
            service: "web".to_string(),
            port: 8080,
            published: None,
            health_check_path: Some("/ready".to_string()),
        }];
        let services = vec![temps_entities::preset::ComposeServiceSnapshot {
            name: "web".to_string(),
            image: None,
            looks_like_database: false,
            detected_service_type: None,
            ports: Vec::new(),
            health_check_path: Some("/detected".to_string()),
        }];

        assert_eq!(
            health_check_path_for_public_route(&public_ports, &services)
                .expect("explicit path should be valid"),
            "/ready"
        );

        let root_route = vec![ComposePublicPort {
            health_check_path: Some("/".to_string()),
            ..public_ports[0].clone()
        }];
        assert_eq!(
            health_check_path_for_public_route(&root_route, &services)
                .expect("root path should be valid"),
            "/"
        );
    }

    #[test]
    fn compose_health_path_uses_detected_path_for_public_service() {
        let public_ports = vec![ComposePublicPort {
            service: "web".to_string(),
            port: 8080,
            published: None,
            health_check_path: None,
        }];
        let services = vec![
            temps_entities::preset::ComposeServiceSnapshot {
                name: "worker".to_string(),
                image: None,
                looks_like_database: false,
                detected_service_type: None,
                ports: Vec::new(),
                health_check_path: Some("/wrong".to_string()),
            },
            temps_entities::preset::ComposeServiceSnapshot {
                name: "web".to_string(),
                image: None,
                looks_like_database: false,
                detected_service_type: None,
                ports: Vec::new(),
                health_check_path: Some("/healthz".to_string()),
            },
        ];

        assert_eq!(
            health_check_path_for_public_route(&public_ports, &services)
                .expect("detected path should be valid"),
            "/healthz"
        );
    }

    #[test]
    fn compose_health_path_defaults_to_root() {
        assert_eq!(
            health_check_path_for_public_route(&[], &[]).expect("missing route should use root"),
            "/"
        );
    }

    #[test]
    fn snapshot_health_paths_never_carry_substituted_secrets() {
        // TOKEN may come from the repository .env or an include's env file,
        // which the project's variables never see; the path is dropped
        // because it is not written in any source.
        let source = "healthcheck: {test: [CMD, curl, 'http://localhost/ready/${TOKEN}']}";
        assert_eq!(
            snapshot_health_check_path(Some("/ready/private-token".to_string()), &[source]),
            None
        );
        // A query is never persisted, whatever it contains or wherever it
        // is written.
        assert_eq!(
            snapshot_health_check_path(
                Some("/ready?token=x".to_string()),
                &["test: curl localhost/ready?token=x"]
            ),
            None
        );
        // A path partly built from a variable is not in the sources either.
        assert_eq!(
            snapshot_health_check_path(
                Some("/v2/health".to_string()),
                &["test: curl localhost/${API_VERSION}/health"]
            ),
            None
        );
        assert_eq!(snapshot_health_check_path(None, &[source]), None);
    }

    #[test]
    fn literal_health_paths_are_kept_from_any_source() {
        let source = "services:\n  web:\n    healthcheck:\n      test: [CMD, curl, -f, 'http://localhost:8080/api/health']\n";
        assert_eq!(
            snapshot_health_check_path(Some("/api/health".to_string()), &[source]),
            Some("/api/health".to_string())
        );
        // The override and referenced files are sources too.
        assert_eq!(
            snapshot_health_check_path(
                Some("/health".to_string()),
                &[
                    "services: {}",
                    "services: {web: {healthcheck: {test: 'curl localhost/health'}}}"
                ]
            ),
            Some("/health".to_string())
        );
    }

    #[test]
    fn service_snapshots_mask_substituted_images() {
        let resolved = "services:\n  web:\n    image: registry.example.com/private-token/web:1\n  db:\n    image: postgres:16-private-tag\n";
        let redact = |text: &str| {
            text.replace("private-token", "***")
                .replace("private-tag", "***")
        };
        let services = compose_service_snapshots(resolved, None, &[resolved], redact);
        let image = |name: &str| {
            services
                .iter()
                .find(|service| service.name == name)
                .and_then(|service| service.image.clone())
        };
        assert_eq!(
            image("web").as_deref(),
            Some("registry.example.com/***/web:1")
        );
        assert_eq!(image("db").as_deref(), Some("postgres:16-***"));
        // Detection saw the resolved image.
        let db = services.iter().find(|service| service.name == "db");
        assert_eq!(
            db.and_then(|service| service.detected_service_type),
            Some(temps_entities::preset::ComposeServiceFamily::Postgres)
        );
        assert!(compose_service_snapshots("not: [valid", None, &[], redact).is_empty());
    }

    #[test]
    fn compose_health_path_never_persists_query_secrets() {
        let detected = vec![temps_entities::preset::ComposeServiceSnapshot {
            name: "web".to_string(),
            image: None,
            looks_like_database: false,
            detected_service_type: None,
            ports: Vec::new(),
            health_check_path: Some("/ready?token=do-not-persist".to_string()),
        }];
        let public_ports = vec![ComposePublicPort {
            service: "web".to_string(),
            port: 8080,
            published: None,
            health_check_path: None,
        }];
        assert_eq!(
            health_check_path_for_public_route(&public_ports, &detected)
                .expect("unsafe detected path should safely fall back"),
            "/"
        );

        let explicit = vec![ComposePublicPort {
            health_check_path: Some("/ready?token=do-not-persist".to_string()),
            ..public_ports[0].clone()
        }];
        let error = health_check_path_for_public_route(&explicit, &detected)
            .expect_err("unsafe explicit route paths must fail validation")
            .to_string();
        assert!(!error.contains("do-not-persist"));
    }

    #[test]
    fn secret_generation_is_unique_per_job_attempt_and_path_safe() {
        let first = secret_generation_for_attempt(42, "0123456789abcdef");
        let second = secret_generation_for_attempt(42, "fedcba9876543210");
        assert_ne!(first, second);
        assert_eq!(first, "deployment-42-0123456789abcdef");
        assert_eq!(second, "deployment-42-fedcba9876543210");
    }

    #[tokio::test]
    async fn final_cancellation_compensates_stack_secrets_before_returning() {
        let data_dir = tempfile::tempdir().unwrap();
        let logs_dir = tempfile::tempdir().unwrap();
        let project_name = "temps-2-3";
        let secret_path = data_dir
            .path()
            .join("compose-secrets")
            .join(project_name)
            .join("active")
            .join("web")
            .join("TOKEN");
        std::fs::create_dir_all(secret_path.parent().unwrap()).unwrap();
        std::fs::write(&secret_path, "must-be-removed").unwrap();

        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .expect("constructing the Docker client should not contact the daemon"),
        );
        let job = DeployComposeJobBuilder::new()
            .job_id("deploy_compose".to_string())
            .deployment_id(1)
            .project_id(2)
            .environment_id(3)
            .db(test_db())
            .compose_executor(Arc::new(ComposeExecutor::new(
                docker,
                data_dir.path().to_path_buf(),
            )))
            .log_service(Arc::new(LogService::new(logs_dir.path().to_path_buf())))
            .build()
            .expect("complete builder should produce a deployment job");
        job.cancellation_requested.store(true, Ordering::Release);

        let result = job
            .compensate_if_cancelled(
                project_name,
                None,
                "docker-compose.yml",
                "during finalization",
            )
            .await;

        assert!(matches!(result, Err(WorkflowError::WorkflowCancelled)));
        assert!(
            !data_dir
                .path()
                .join("compose-secrets")
                .join(project_name)
                .exists(),
            "final cancellation must remove plaintext stack secrets"
        );
    }

    #[test]
    fn test_validate_relative_path_accepts_confined_paths() {
        for ok in [".", "docker-compose.yml", "apps/web", "./compose.yml"] {
            assert!(
                validate_relative_path(ok, "compose_path").is_ok(),
                "expected '{ok}' to be accepted"
            );
        }
    }

    #[test]
    fn test_validate_relative_path_rejects_escape_paths() {
        for bad in [
            "",
            "/tmp/compose.yml",
            "/etc/passwd",
            "../compose.yml",
            "apps/../../compose.yml",
        ] {
            let err = validate_relative_path(bad, "compose_path").unwrap_err();
            assert!(
                matches!(err, WorkflowError::JobValidationFailed(_)),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_canonicalize_confined_repo_path_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;

        let repo = tempfile::tempdir().unwrap();
        symlink("/", repo.path().join("app")).unwrap();
        let err = canonicalize_confined_repo_path(repo.path(), Path::new("app"), "directory")
            .unwrap_err();
        assert!(matches!(&err, WorkflowError::JobValidationFailed(_)));
        assert!(err.to_string().contains("resolves outside"));
    }

    #[test]
    fn test_canonicalize_confined_repo_path_allows_nested_file() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("apps/web")).unwrap();
        std::fs::write(repo.path().join("apps/web/compose.yml"), "services: {}\n").unwrap();

        let project =
            canonicalize_confined_repo_path(repo.path(), Path::new("apps/web"), "directory")
                .unwrap();
        let compose =
            canonicalize_confined_repo_path(&project, Path::new("compose.yml"), "compose_path")
                .unwrap();
        let canonical_repo = repo.path().canonicalize().unwrap();
        assert!(compose.starts_with(canonical_repo));
    }

    /// Regression coverage for the settings editor's “effective deployment”
    /// promise. The deployment writer removes base ports for services whose
    /// override supplies ports before Docker Compose performs its normal merge;
    /// model that test-only file preparation, then compare the important
    /// semantics from `docker compose config` with the redacted preview.
    #[tokio::test]
    async fn effective_preview_matches_prepared_compose_deployment_semantics() {
        let probe = tokio::process::Command::new("docker")
            .args(["compose", "version"])
            .output()
            .await;
        if !probe.is_ok_and(|output| output.status.success()) {
            println!("Docker Compose is unavailable; skipping preview parity test");
            return;
        }

        let base = r#"
x-service-defaults: &service-defaults
  restart: unless-stopped
services:
  web:
    <<: *service-defaults
    image: example/web:latest
    command: ["serve", "--port", "3000"]
    entrypoint: ["/old-entrypoint"]
    depends_on:
      - db
    ports:
      - "3000:3000"
  worker:
    <<: *service-defaults
    image: example/worker:latest
    depends_on:
      db:
        condition: service_healthy
      web:
        condition: service_started
  db:
    image: postgres:17
"#;
        let override_yaml = r#"
services:
  web:
    command: ["serve", "--port", "80"]
    entrypoint: ["/new-entrypoint"]
    ports:
      - "15455:80"
  worker:
    depends_on:
      web:
        condition: service_completed_successfully
"#;
        let excluded = vec!["db".to_string()];

        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .expect("constructing the Docker client should not contact the daemon"),
        );
        let executor = temps_deployer::compose::ComposeExecutor::new(
            docker,
            tempfile::tempdir().unwrap().path().to_path_buf(),
        );
        let stripped = executor
            .strip_excluded_services(base, &excluded)
            .expect("deployment exclusion rewrite should succeed");

        // `ComposeExecutor::write_compose_files` performs this same rewrite
        // before layering an override that defines `ports`, preventing Compose
        // from retaining both the base and override port mappings.
        let mut prepared: yaml_serde::Value = yaml_serde::from_str(&stripped).unwrap();
        prepared["services"]["web"]
            .as_mapping_mut()
            .expect("web service should be a mapping")
            .remove("ports");
        let prepared = yaml_serde::to_string(&prepared).unwrap();

        let preview =
            temps_presets::render_effective_compose_preview(base, Some(override_yaml), &excluded)
                .expect("preview should render");
        let preview_value: yaml_serde::Value = yaml_serde::from_str(&preview.yaml).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let base_path = temp.path().join("compose.yml");
        let override_path = temp.path().join("compose.override.yml");
        std::fs::write(&base_path, prepared).unwrap();
        std::fs::write(&override_path, override_yaml).unwrap();
        let output = tokio::process::Command::new("docker")
            .args(["compose", "-f"])
            .arg(&base_path)
            .args(["-f"])
            .arg(&override_path)
            .args(["config", "--format", "json"])
            .output()
            .await
            .expect("Docker Compose config command should start");
        assert!(
            output.status.success(),
            "Docker Compose config failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let deployed: serde_json::Value = serde_json::from_slice(&output.stdout)
            .expect("Docker Compose config should return JSON");

        let preview_services = preview_value["services"].as_mapping().unwrap();
        let deployed_services = deployed["services"].as_object().unwrap();
        assert_eq!(preview.enabled_services, ["web", "worker"]);
        assert_eq!(preview.disabled_services, ["db"]);
        assert_eq!(preview_services.len(), deployed_services.len());
        assert!(!deployed_services.contains_key("db"));

        let preview_web = &preview_value["services"]["web"];
        let deployed_web = &deployed["services"]["web"];
        assert_eq!(preview_web["restart"].as_str(), Some("unless-stopped"));
        assert_eq!(deployed_web["restart"].as_str(), Some("unless-stopped"));
        // Commands are deliberately hidden in the browser preview because
        // repositories frequently embed credentials in them. Docker's final
        // config must still prove that the override replaced the base command.
        assert_eq!(preview_web["command"].as_str(), Some("<redacted>"));
        assert_eq!(deployed_web["command"][2].as_str(), Some("80"));
        assert_eq!(preview_web["entrypoint"].as_str(), Some("<redacted>"));
        assert_eq!(
            deployed_web["entrypoint"][0].as_str(),
            Some("/new-entrypoint")
        );
        assert_eq!(preview_web["ports"].as_sequence().unwrap().len(), 1);
        assert_eq!(deployed_web["ports"].as_array().unwrap().len(), 1);
        assert_eq!(deployed_web["ports"][0]["target"].as_u64(), Some(80));
        assert_eq!(
            deployed_web["ports"][0]["published"].as_str(),
            Some("15455")
        );

        let preview_dependencies = preview_value["services"]["worker"]["depends_on"]
            .as_mapping()
            .unwrap();
        let deployed_dependencies = deployed["services"]["worker"]["depends_on"]
            .as_object()
            .unwrap();
        assert_eq!(preview_dependencies.len(), 1);
        assert_eq!(deployed_dependencies.len(), 1);
        assert!(preview_dependencies.contains_key("web"));
        assert!(deployed_dependencies.contains_key("web"));
    }

    #[test]
    fn default_compose_file_follows_docker_compose_precedence() {
        let repo = tempfile::tempdir().unwrap();
        // Nothing present: keep the historical default.
        assert_eq!(
            resolve_compose_file_name(None, Some(repo.path())),
            "docker-compose.yml"
        );
        assert_eq!(resolve_compose_file_name(None, None), "docker-compose.yml");

        std::fs::write(repo.path().join("docker-compose.yml"), "services: {}\n").unwrap();
        assert_eq!(
            resolve_compose_file_name(None, Some(repo.path())),
            "docker-compose.yml"
        );
        std::fs::write(repo.path().join("compose.yml"), "services: {}\n").unwrap();
        assert_eq!(
            resolve_compose_file_name(None, Some(repo.path())),
            "compose.yml"
        );
        std::fs::write(repo.path().join("compose.yaml"), "services: {}\n").unwrap();
        assert_eq!(
            resolve_compose_file_name(None, Some(repo.path())),
            "compose.yaml"
        );
        // A configured path always wins, even when it does not exist yet.
        assert_eq!(
            resolve_compose_file_name(Some("deploy/stack.yml"), Some(repo.path())),
            "deploy/stack.yml"
        );
    }

    #[cfg(unix)]
    #[test]
    fn default_compose_file_ignores_directories_and_symlinks() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join("compose.yaml")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", repo.path().join("compose.yml")).unwrap();
        std::fs::write(repo.path().join("docker-compose.yaml"), "services: {}\n").unwrap();
        assert_eq!(
            resolve_compose_file_name(None, Some(repo.path())),
            "docker-compose.yaml"
        );
    }

    use temps_deployer::compose_protocol::{
        ComposeHostEvent, ComposeHostFailure, RemoteComposeError,
    };
    use temps_deployer::remote::RemoteNodeDeployer;

    /// A worker agent that answers the Compose routes and records, in order,
    /// which ones it was asked for.
    struct FakeComposeAgent {
        url: String,
        routes: Arc<std::sync::Mutex<Vec<String>>>,
        /// For each teardown, whether it named the candidate it makes way for.
        guarded_teardowns: Arc<std::sync::Mutex<Vec<bool>>>,
        /// What a discard answers about the stack that had made way.
        previous_stack: Arc<std::sync::Mutex<PreviousStack>>,
    }

    impl FakeComposeAgent {
        fn with_previous_stack(self, previous: PreviousStack) -> Self {
            *self.previous_stack.lock().unwrap() = previous;
            self
        }

        /// Whether the job asked for anything to be removed, or stopped for
        /// good, after it had the running stack make way.
        fn removed_something(&self) -> bool {
            let routes = self.routes();
            let removals = |route: &&String| *route == TEARDOWN || *route == STOP;
            routes.iter().filter(removals).count() != 1
        }

        fn guarded_teardowns(&self) -> Vec<bool> {
            self.guarded_teardowns.lock().unwrap().clone()
        }

        fn routes(&self) -> Vec<String> {
            self.routes.lock().unwrap().clone()
        }
    }

    const PREPARE: &str = "/agent/compose/prepare";
    const DISCARD: &str = "/agent/compose/discard";
    const TEARDOWN: &str = "/agent/compose/teardown";
    const DEPLOY: &str = "/agent/compose/deploy";
    const STOP: &str = "/agent/compose/stop";
    const PRUNE_SECRETS: &str = "/agent/compose/prune-secrets";

    /// `prepare_event` is the line the agent streams for a prepare, and
    /// `failing_route` answers 500.
    async fn fake_compose_agent(
        prepare_event: ComposeHostEvent,
        failing_route: Option<&'static str>,
    ) -> FakeComposeAgent {
        fake_compose_agent_with_deploy(prepare_event, failing_route, None).await
    }

    /// Like [`fake_compose_agent`], and the deploy route answers with this event.
    async fn fake_compose_agent_with_deploy(
        prepare_event: ComposeHostEvent,
        failing_route: Option<&'static str>,
        deploy_event: Option<ComposeHostEvent>,
    ) -> FakeComposeAgent {
        let failures = failing_route.map(internal_error).into_iter().collect();
        fake_compose_agent_failing(prepare_event, failures, deploy_event).await
    }

    type Failure = (&'static str, axum::http::StatusCode, String);

    fn internal_error(route: &'static str) -> Failure {
        (
            route,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            String::new(),
        )
    }

    /// A worker that will not stop the running stack for this deployment.
    async fn fake_compose_agent_refusing_teardown() -> FakeComposeAgent {
        let problem = serde_json::json!({
            "type": "about:blank",
            "title": "Volume data must be copied first",
            "status": 409,
            "detail": "volume './data' holds files",
        });
        fake_compose_agent_failing(
            ComposeHostEvent::Prepared,
            vec![(
                TEARDOWN,
                axum::http::StatusCode::CONFLICT,
                problem.to_string(),
            )],
            None,
        )
        .await
    }

    async fn fake_compose_agent_failing(
        prepare_event: ComposeHostEvent,
        failures: Vec<Failure>,
        deploy_event: Option<ComposeHostEvent>,
    ) -> FakeComposeAgent {
        let routes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = routes.clone();
        let guarded_teardowns = Arc::new(std::sync::Mutex::new(Vec::new()));
        let previous_stack = Arc::new(std::sync::Mutex::new(PreviousStack::Replaced));
        let answered = previous_stack.clone();
        let recorded_teardowns = guarded_teardowns.clone();
        let prepare_line = format!("{}\n", serde_json::to_string(&prepare_event).unwrap());
        let deploy_line =
            deploy_event.map(|event| format!("{}\n", serde_json::to_string(&event).unwrap()));
        let app =
            axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
                let recorded = recorded.clone();
                let recorded_teardowns = recorded_teardowns.clone();
                let failures = failures.clone();
                let previous_stack = answered.clone();
                let prepare_line = prepare_line.clone();
                let deploy_line = deploy_line.clone();
                async move {
                    let path = uri.path().to_string();
                    recorded.lock().unwrap().push(path.clone());
                    if path == TEARDOWN {
                        let request: temps_deployer::compose_protocol::ComposeStackRequest =
                            serde_json::from_slice(&body).unwrap();
                        recorded_teardowns
                            .lock()
                            .unwrap()
                            .push(request.generation.is_some());
                    }
                    if let Some((_, status, body)) =
                        failures.into_iter().find(|(route, ..)| *route == path)
                    {
                        return (status, body);
                    }
                    if path.ends_with("/info") {
                        let info = temps_deployer::ContainerInfo {
                            ports: vec![temps_deployer::PortMapping {
                                host_port: 40001,
                                container_port: 8080,
                                protocol: temps_deployer::Protocol::Tcp,
                                host_ip: None,
                            }],
                            ..Default::default()
                        };
                        let answer = serde_json::json!({
                            "success": true, "data": info, "error": null,
                        });
                        return (axum::http::StatusCode::OK, answer.to_string());
                    }
                    if path == DISCARD {
                        let previous_stack = previous_stack.lock().unwrap().clone();
                        let answer = serde_json::json!({
                            "success": true,
                            "data": {"project_name": "temps-2-3", "previous_stack": previous_stack},
                            "error": null,
                        });
                        return (axum::http::StatusCode::OK, answer.to_string());
                    }
                    if path == PREPARE {
                        return (axum::http::StatusCode::OK, prepare_line);
                    }
                    if let (DEPLOY, Some(deploy_line)) = (path.as_str(), deploy_line) {
                        return (axum::http::StatusCode::OK, deploy_line);
                    }
                    (
                        axum::http::StatusCode::OK,
                        r#"{"success":true,"data":{"project_name":"temps-2-3"},"error":null}"#
                            .to_string(),
                    )
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        FakeComposeAgent {
            url,
            routes,
            guarded_teardowns,
            previous_stack,
        }
    }

    /// A deployment of an inline stack to that worker, from a control plane
    /// with no Docker of its own.
    fn job_on_worker(
        db: Arc<DbConnection>,
        agent: &FakeComposeAgent,
        sealing: temps_core::sealed_request::NodeSealing,
    ) -> DeployComposeJob {
        let deployer = RemoteNodeDeployer::new(
            agent.url.clone(),
            "token".to_string(),
            "worker-a".to_string(),
        )
        .unwrap()
        .with_sealing(sealing);
        let handle = Arc::new(temps_core::DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            temps_core::CONTROL_PLANE_DOCKER_REASON,
        ));
        DeployComposeJobBuilder::new()
            .job_id("deploy_compose".to_string())
            .deployment_id(7)
            .project_id(2)
            .environment_id(3)
            .db(db)
            .compose_executor(Arc::new(ComposeExecutor::new_with_handle(
                handle,
                std::env::temp_dir(),
            )))
            .host(ComposeStackHost::Worker {
                node_id: 9,
                node_name: "worker-a".to_string(),
                deployer: Arc::new(deployer),
                policy: temps_entities::compose_security::ComposeSecurityPolicy::default(),
            })
            .compose_content(Some(
                "services:\n  web:\n    image: example/web:1\n".to_string(),
            ))
            .log_service(Arc::new(LogService::new(std::env::temp_dir())))
            .build()
            .expect("complete builder should produce a deployment job")
    }

    fn sealed_to_a_key() -> temps_core::sealed_request::NodeSealing {
        let (_, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        temps_core::sealed_request::NodeSealing::Key(public)
    }

    /// The placement a deployment expects on that worker, so it goes on to
    /// replace the running stack.
    fn db_with_placement_on_worker() -> Arc<DbConnection> {
        let now = chrono::Utc::now();
        Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![temps_entities::compose_placements::Model {
                    environment_id: 3,
                    node_id: Some(9),
                    pinned_at: now,
                    vacate_pending: false,
                    vacate_node_id: None,
                    updated_at: now,
                }]])
                // No earlier deployments whose container records need retiring.
                .append_query_results([Vec::<deployments::Model>::new()])
                .into_connection(),
        )
    }

    fn context() -> WorkflowContext {
        crate::test_utils::create_test_context("wf".to_string(), 7, 2, 3)
    }

    /// Run the job to its failure, then do what the workflow engine does next.
    async fn fail_and_clean_up(job: &DeployComposeJob) -> WorkflowError {
        let error = match job.execute(context()).await {
            Err(error) => error,
            Ok(_) => panic!("this deployment should fail"),
        };
        // Whether the cleanup itself succeeds depends on the case; the routes
        // it reached are what each test asserts.
        let _ = job.cleanup(&context()).await;
        error
    }

    #[tokio::test]
    async fn a_deployment_refused_for_a_node_with_no_key_leaves_the_running_stack_alone() {
        let agent = fake_compose_agent(ComposeHostEvent::Prepared, None).await;
        let job = job_on_worker(
            test_db(),
            &agent,
            temps_core::sealed_request::NodeSealing::NoKey,
        );

        let error = fail_and_clean_up(&job).await;

        assert!(error.to_string().contains("prepare/pull failed"), "{error}");
        assert_eq!(agent.routes(), [DISCARD]);
    }

    #[tokio::test]
    async fn an_image_that_cannot_be_pulled_leaves_the_running_stack_alone() {
        let agent = fake_compose_agent(
            ComposeHostEvent::Failed(ComposeHostFailure {
                error: RemoteComposeError::from(&ComposeError::CommandFailed {
                    project: "temps-2-3".to_string(),
                    reason: "docker compose pull failed: image not found".to_string(),
                }),
                containers: Vec::new(),
                cleanup_containers: Vec::new(),
                retention_error: None,
                previous_stack: PreviousStack::Replaced,
            }),
            None,
        )
        .await;
        let job = job_on_worker(test_db(), &agent, sealed_to_a_key());

        let error = fail_and_clean_up(&job).await;

        assert!(error.to_string().contains("prepare/pull failed"), "{error}");
        assert_eq!(agent.routes(), [PREPARE, DISCARD]);
    }

    /// The worker that merges files this server could not is sent the project's
    /// policy without the exceptions this server's pins need checked.
    #[tokio::test]
    async fn a_worker_that_merges_unread_files_is_not_sent_exceptions_that_could_break_a_pin() {
        use temps_entities::compose_security::{
            ComposeSecurityCheck as Check, ComposeSecurityPolicy,
        };
        use temps_host_policy::{ComposePins, HostPolicy};

        let agent = fake_compose_agent(ComposeHostEvent::Prepared, None).await;
        let mut job = job_on_worker(test_db(), &agent, sealed_to_a_key());
        let project = ComposeSecurityPolicy {
            disabled_checks: [Check::Include, Check::LifecycleHooks].into(),
        };
        let pins = ComposePins::Checks([Check::Privileged].into());
        job.compose_executor = Arc::new(
            ComposeExecutor::new_with_handle(
                Arc::new(temps_core::DockerHandle::disabled(
                    temps_core::PROFILE_CONTROL_PLANE,
                    temps_core::CONTROL_PLANE_DOCKER_REASON,
                )),
                std::env::temp_dir(),
            )
            .with_host_policy(
                Arc::new(HostPolicy::from_denials([], pins)),
                "control-plane",
            )
            .with_security_policy(project.clone()),
        );
        let ComposeStackHost::Worker { policy, .. } = &mut job.host else {
            panic!("the job runs on a worker");
        };
        *policy = project.clone();

        let web = "services:\n  web:\n    image: example/web:1\n";
        let sent = |content: String| {
            let job = &job;
            async move {
                let environment = HashMap::new();
                let checked = job
                    .compose_executor
                    .check_configuration(&ComposeCheckInput {
                        project_name: "temps-2-3",
                        project_dir: None,
                        compose_file: "compose.yaml",
                        content: &content,
                        override_content: None,
                        excluded_services: &[],
                        environment: &environment,
                        repository_env: None,
                        filesystem_checks: false,
                        allow_cli: false,
                        defer_unknown_required: false,
                    })
                    .await
                    .expect("the main file is allowed");
                match job.prepare_host(&checked.resolution).await {
                    ComposeStackHost::Worker { policy, .. } => policy,
                    ComposeStackHost::ControlPlane => panic!("the host changed"),
                }
            }
        };

        assert_eq!(
            sent(format!("include:\n  - other.yaml\n{web}"))
                .await
                .disabled_checks,
            [Check::Include].into()
        );
        // Read in full here, so nothing is kept back.
        assert_eq!(sent(web.to_string()).await, project);
    }

    /// Prepared, but the placement could not be confirmed: nothing was stopped.
    #[tokio::test]
    async fn a_failure_after_prepare_but_before_stopping_leaves_the_running_stack_alone() {
        let agent = fake_compose_agent(ComposeHostEvent::Prepared, None).await;
        let job = job_on_worker(test_db(), &agent, sealed_to_a_key());

        fail_and_clean_up(&job).await;

        let routes = agent.routes();
        assert_eq!(routes.first().map(String::as_str), Some(PREPARE));
        assert!(routes.iter().any(|route| route == DISCARD), "{routes:?}");
        assert!(!routes.iter().any(|route| route == TEARDOWN), "{routes:?}");
    }

    /// The worker started it again, so nothing may remove it.
    #[tokio::test]
    async fn a_stack_that_failed_to_stop_is_not_removed() {
        for previous in [
            PreviousStack::StartedAgain,
            // It says the same when the answer to the first request was lost.
            still_stopped(),
            // Nothing is known, as from a worker that could not record it.
            PreviousStack::Replaced,
        ] {
            let agent = fake_compose_agent(ComposeHostEvent::Prepared, Some(TEARDOWN))
                .await
                .with_previous_stack(previous.clone());
            let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

            let error = fail_and_clean_up(&job).await.to_string();

            assert!(error.contains("stop the previous Compose stack"), "{error}");
            if let Some(described) = previous.describe() {
                assert_eq!(error.matches(&described).count(), 1, "{error}");
            }
            assert!(!agent.removed_something(), "{:?}", agent.routes());
            assert_eq!(agent.guarded_teardowns(), [true]);
            assert_eq!(agent.routes().last().map(String::as_str), Some(DISCARD));
        }
    }

    fn still_stopped() -> PreviousStack {
        PreviousStack::Stopped {
            reason: "starting 'temps-2-3-web-1': no space left".to_string(),
            command: "docker start temps-2-3-web-1".to_string(),
        }
    }

    fn failed_deploy_that_kept(previous_stack: PreviousStack) -> ComposeHostEvent {
        ComposeHostEvent::Failed(ComposeHostFailure {
            error: RemoteComposeError {
                message: match previous_stack.describe() {
                    Some(described) => format!("cannot write volume './data'. {described}"),
                    None => "cannot write volume './data'".to_string(),
                },
                class: temps_presets::compose_check::ComposeCheckErrorClass::Internal,
            },
            containers: Vec::new(),
            cleanup_containers: Vec::new(),
            retention_error: None,
            previous_stack,
        })
    }

    /// It failed before it started anything: what it was to replace is there.
    #[tokio::test]
    async fn a_failed_start_removes_nothing_of_a_stack_that_was_kept() {
        for previous in [
            PreviousStack::StartedAgain,
            still_stopped(),
            PreviousStack::NotRunning,
        ] {
            let agent = fake_compose_agent_with_deploy(
                ComposeHostEvent::Prepared,
                None,
                Some(failed_deploy_that_kept(previous.clone())),
            )
            .await;
            let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

            let error = fail_and_clean_up(&job).await.to_string();

            assert!(error.contains("cannot write volume './data'"), "{error}");
            if let Some(described) = previous.describe() {
                assert_eq!(error.matches(&described).count(), 1, "{error}");
            }
            assert!(!agent.removed_something(), "{:?}", agent.routes());
            // Its containers use the secrets of its own generation.
            assert!(!agent.routes().contains(&PRUNE_SECRETS.to_string()));
        }
    }

    /// Whether the worker got as far as starting anything is not known.
    #[tokio::test]
    async fn a_lost_answer_to_a_start_is_asked_about_before_anything_is_removed() {
        for (previous, discard_fails, expected) in [
            (PreviousStack::StartedAgain, false, "was started again"),
            (still_stopped(), false, "docker start temps-2-3-web-1"),
            (PreviousStack::Replaced, true, "is not known"),
        ] {
            let mut failures = vec![internal_error(DEPLOY)];
            if discard_fails {
                failures.push(internal_error(DISCARD));
            }
            let agent = fake_compose_agent_failing(ComposeHostEvent::Prepared, failures, None)
                .await
                .with_previous_stack(previous);
            let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

            let error = fail_and_clean_up(&job).await.to_string();

            assert!(error.contains(expected), "{error}");
            assert!(!agent.removed_something(), "{:?}", agent.routes());
        }
    }

    /// Docker gives a container another host port when it is started again.
    #[tokio::test]
    async fn a_stack_that_was_started_again_is_routed_to_where_it_is_now() {
        let agent = fake_compose_agent_with_deploy(
            ComposeHostEvent::Prepared,
            None,
            Some(failed_deploy_that_kept(PreviousStack::StartedAgain)),
        )
        .await
        .with_previous_stack(PreviousStack::StartedAgain);
        let now = chrono::Utc::now();
        let row = deployment_containers::Model {
            id: 11,
            deployment_id: 6,
            container_id: "previous-web-id".to_string(),
            container_name: "temps-2-3-web-1".to_string(),
            container_port: Some(8080),
            health_state: "unknown".to_string(),
            health_checked_at: None,
            health_detail: None,
            host_port: Some(18080),
            image_name: None,
            status: Some("running".to_string()),
            service_name: Some("web".to_string()),
            created_at: now,
            deployed_at: now,
            ready_at: None,
            deleted_at: None,
            node_id: Some(9),
            exit_code: None,
            exit_reason: None,
            oom_killed: None,
            error_message: None,
            finished_at: None,
            started_at: None,
            cpu_limit_cores: None,
            port_bindings: Some(deployment_containers::ContainerPortBindings(vec![
                deployment_containers::ContainerPortBinding {
                    container_port: 8080,
                    host_port: 18080,
                },
            ])),
        };
        let deployment = std::collections::BTreeMap::from([("id", sea_orm::Value::Int(Some(6)))]);
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![temps_entities::compose_placements::Model {
                    environment_id: 3,
                    node_id: Some(9),
                    pinned_at: now,
                    vacate_pending: false,
                    vacate_node_id: None,
                    updated_at: now,
                }]])
                .append_query_results([vec![deployment]])
                .append_query_results([vec![row]])
                .append_exec_results(std::iter::repeat_n(
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    4,
                ))
                .into_connection(),
        );
        let job = job_on_worker(db.clone(), &agent, sealed_to_a_key());

        let error = job.execute(context()).await.err().unwrap().to_string();

        assert!(error.contains("was started again"), "{error}");
        drop(job);
        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let statements: Vec<String> = db
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements().to_vec())
            .map(|statement| format!("{statement:?}"))
            .filter(|statement| {
                statement.contains("sql: \"UPDATE") || statement.contains("pg_notify")
            })
            .collect();
        // Retired while it was stopped, and then back.
        let [retired, _, back, notified] = statements.as_slice() else {
            panic!("{statements:#?}");
        };
        assert!(retired.contains("replaced"), "{retired}");
        assert!(back.contains("40001") && !back.contains("18080"), "{back}");
        assert!(back.contains("running"), "{back}");
        assert!(back.contains("\\\"deleted_at\\\""), "{back}");
        assert!(notified.contains("route_table_changes"), "{notified}");
    }

    /// The worker found files the new stack would start without, and started
    /// the stack again: it must not be removed, and the reason says what to do.
    #[tokio::test]
    async fn a_stack_the_worker_will_not_stop_is_left_running() {
        let agent = fake_compose_agent_refusing_teardown().await;
        let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

        let error = fail_and_clean_up(&job).await.to_string();

        // What the failure reason is recognised by.
        assert!(
            error.contains(
                "Compose deploy refused: Compose volumes of project 'temps-2-3' must be copied \
                 first: volume './data' holds files"
            ),
            "{error}"
        );
        let routes = agent.routes();
        assert_eq!(agent.guarded_teardowns(), [true], "{routes:?}");
        assert_eq!(routes.last().map(String::as_str), Some(DISCARD));
    }

    /// A placement on that worker, and room to record the retained containers.
    fn db_that_can_record_a_retained_stack() -> Arc<DbConnection> {
        let now = chrono::Utc::now();
        Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![temps_entities::compose_placements::Model {
                    environment_id: 3,
                    node_id: Some(9),
                    pinned_at: now,
                    vacate_pending: false,
                    vacate_node_id: None,
                    updated_at: now,
                }]])
                .append_query_results([Vec::<deployments::Model>::new()])
                // The job writes status updates as well as the container record.
                .append_exec_results(std::iter::repeat_n(
                    sea_orm::MockExecResult {
                        last_insert_id: 1,
                        rows_affected: 1,
                    },
                    4,
                ))
                .into_connection(),
        )
    }

    fn failed_deploy_with_a_container() -> ComposeHostEvent {
        ComposeHostEvent::Failed(ComposeHostFailure {
            error: RemoteComposeError::from(&ComposeError::CommandFailed {
                project: "temps-2-3".to_string(),
                reason: "service web did not become healthy".to_string(),
            }),
            containers: vec![temps_deployer::compose::ComposeServiceResult {
                container_id: "failed-web-id".to_string(),
                container_name: "temps-2-3-web-1".to_string(),
                service_name: "web".to_string(),
                image_name: "example/web:1".to_string(),
                ports: Vec::new(),
                status: "exited".to_string(),
            }],
            cleanup_containers: Vec::new(),
            retention_error: None,
            previous_stack: PreviousStack::Replaced,
        })
    }

    /// Execute records the stack for log access, so cleanup must not remove it.
    #[tokio::test]
    async fn a_retained_failed_stack_survives_cleanup_and_loses_its_secret_files() {
        let agent = fake_compose_agent_with_deploy(
            ComposeHostEvent::Prepared,
            None,
            Some(failed_deploy_with_a_container()),
        )
        .await;
        let job = job_on_worker(
            db_that_can_record_a_retained_stack(),
            &agent,
            sealed_to_a_key(),
        );

        fail_and_clean_up(&job).await;

        let routes = agent.routes();
        let deployed = routes
            .iter()
            .position(|route| route == DEPLOY)
            .unwrap_or_else(|| panic!("the stack must start: {routes:?}"));
        let after_deploy = &routes[deployed + 1..];
        assert_eq!(
            after_deploy,
            [PRUNE_SECRETS, STOP, DISCARD],
            "the stack is stopped, its secret files go, and nothing removes it"
        );
        // Until then the previous stack could still have come back with its own.
        assert!(!routes[..deployed].contains(&PRUNE_SECRETS.to_string()));
    }

    /// A stack that could not be recorded has no log access to keep it for.
    #[tokio::test]
    async fn a_failed_stack_that_could_not_be_recorded_is_removed() {
        let agent = fake_compose_agent_with_deploy(
            ComposeHostEvent::Prepared,
            None,
            Some(failed_deploy_with_a_container()),
        )
        .await;
        // No exec result, so recording the containers fails.
        let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

        fail_and_clean_up(&job).await;

        let routes = agent.routes();
        assert!(routes.iter().any(|route| route == STOP), "{routes:?}");
        assert_eq!(
            routes.last().map(String::as_str),
            Some(TEARDOWN),
            "{routes:?}"
        );
    }

    /// Stopping also clears the restart policy. A stack where that failed could
    /// come back when Docker restarts, so it must not be kept.
    #[tokio::test]
    async fn a_failed_stack_that_could_not_be_stopped_is_removed() {
        let agent = fake_compose_agent_with_deploy(
            ComposeHostEvent::Prepared,
            Some(STOP),
            Some(failed_deploy_with_a_container()),
        )
        .await;
        let job = job_on_worker(
            db_that_can_record_a_retained_stack(),
            &agent,
            sealed_to_a_key(),
        );

        fail_and_clean_up(&job).await;

        let routes = agent.routes();
        assert!(routes.iter().any(|route| route == STOP), "{routes:?}");
        assert!(!job.retained_failed_stack.load(Ordering::Acquire));
        assert_eq!(
            routes.last().map(String::as_str),
            Some(TEARDOWN),
            "{routes:?}"
        );
    }

    /// The old stack is gone by now, and what started in its place failed.
    #[tokio::test]
    async fn a_deployment_that_fails_after_replacing_the_stack_is_cleaned_up() {
        let agent = fake_compose_agent(ComposeHostEvent::Prepared, Some(DEPLOY)).await;
        let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

        fail_and_clean_up(&job).await;

        let routes = agent.routes();
        assert!(routes.iter().any(|route| route == DEPLOY), "{routes:?}");
        assert_eq!(routes.last().map(String::as_str), Some(TEARDOWN));
        // What runs now is this attempt's own.
        let guarded = agent.guarded_teardowns();
        assert!(
            guarded[0] && guarded.len() > 1 && !guarded[1..].contains(&true),
            "{guarded:?}"
        );
    }
}
