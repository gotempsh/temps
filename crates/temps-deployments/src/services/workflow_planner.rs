// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Workflow Planner
//!
//! Determines which jobs to create for a deployment based on project configuration

use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};
use serde_json;
use std::sync::Arc;
use temps_core::{EncryptionService, SecretsManagerResolver};
use temps_deployment_logs::LogService;
use temps_entities::{deployment_jobs, deployments, environments, projects, types::JobStatus};
use temps_presets::templates::canonical_managed_service_type;
use temps_providers::ExternalServiceError;
use thiserror::Error;
use tracing::{debug, info, warn};

use super::credential_delivery::{
    insert_secret_variables, GatherSecretsError, GatheredSecrets, RuntimeVariables, SecretVariables,
};
use super::env_resolver::merge_managed_service_environment;
use super::linked_service_addresses::{plan_linked_service_addresses, LinkedServiceAddressPlan};
use super::managed_environment_variables::{public_sentry_dsn_var, public_sentry_tunnel_var};

#[derive(Debug, Error)]
pub enum WorkflowPlanningError {
    #[error(
        "Failed to seal workflow field '{field}' for deployment {deployment_id} \
         (project {project_id}): {source}"
    )]
    SealSensitiveField {
        deployment_id: i32,
        project_id: i32,
        field: &'static str,
        #[source]
        source: crate::services::sensitive_envelope::SensitiveEnvelopeError,
    },

    /// A linked service runs on a node that is lost: the operator has to
    /// bring the node back or replace the service, so the deploy is refused
    /// (409) instead of failing as an internal error.
    #[error(
        "Failed to gather environment variables from {failed} external service(s), at least \
         one of them on a lost node. The deployment cannot proceed without all required \
         external services:\n{details}"
    )]
    LinkedServiceNodeLost { failed: usize, details: String },

    #[error("Failed to serialize {count} cross-node service blocker(s) into the deploy job config: {source}")]
    SerializeCrossNodeBlockers {
        count: usize,
        #[source]
        source: serde_json::Error,
    },

    #[error("Failed to serialize {count} rewritten cluster DNS host name(s) into the deploy job config: {source}")]
    SerializeClusterDnsHosts {
        count: usize,
        #[source]
        source: serde_json::Error,
    },
}

/// One linked external service that a replica scheduled onto another node
/// would not be able to reach, and what to do about it.
///
/// Travels in the deploy job's config (it carries no credentials — service
/// name, DNS name, and operator guidance only) so the failure is raised by
/// the replica that would actually have been broken, not by every
/// deployment of a project that merely *has* a linked service.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CrossNodeServiceBlocker {
    pub service_id: i32,
    pub service_name: String,
    /// Node the service container runs on; `None` = the control plane.
    /// A replica scheduled on this same node reaches the service by its
    /// container name on the node's app network, so the blocker does not
    /// apply to it. Defaults to `None` for job configs written before this
    /// field existed, which keeps their old behaviour (block every worker).
    #[serde(default)]
    pub node_id: Option<i32>,
    /// Name that would have to resolve. `None` when the service name yields
    /// no legal DNS label at all.
    pub fqdn: Option<String>,
    /// What is wrong, naming the concrete setting or missing state.
    pub detail: String,
    /// The next action that fixes it.
    pub remedy: String,
    /// Console path that configures the missing piece.
    pub setup_path: String,
}

impl CrossNodeServiceBlocker {
    pub(crate) fn new(
        link: &temps_providers::ServiceCrossNodeLink,
        reason: temps_providers::CrossNodeBlockReason,
    ) -> Self {
        Self {
            service_id: link.service_id,
            service_name: link.service_name.clone(),
            node_id: link.node_id,
            fqdn: link.fqdn.clone(),
            detail: reason.detail(&link.service_name),
            remedy: reason.remedy().to_string(),
            setup_path: reason.setup_path(link.service_id),
        }
    }

    /// Whether a replica on worker node `replica_node_id` is cut off from
    /// this service. Only a replica on another node is: on the service's own
    /// node the replica shares the app network with the service container,
    /// and its connection strings keep the container name, which resolves
    /// there.
    pub fn blocks_replica_on(&self, replica_node_id: i32) -> bool {
        self.node_id != Some(replica_node_id)
    }

    /// Whether a replica on the control plane is cut off from this service:
    /// only when the service runs on a worker. A service on the control
    /// plane shares its app network with the replica there, which keeps the
    /// container name.
    pub fn blocks_control_plane_replica(&self) -> bool {
        self.node_id.is_some()
    }

    /// Single-line, self-contained explanation for logs and job failures.
    pub fn describe(&self) -> String {
        format!(
            "linked service '{}' (id {}): {} {}",
            self.service_name, self.service_id, self.detail, self.remedy
        )
    }
}

/// Result of planning the connection strings for a remotely-scheduled
/// replica: the rewritten variables, plus anything that could not be made
/// to work.
#[derive(Debug, Default, Clone)]
pub struct RemoteEnvironmentPlan {
    /// Variables for a replica on a worker. `None` in single-node mode /
    /// when there is nothing remote to plan for.
    pub variables: Option<std::collections::HashMap<String, String>>,
    /// Variables for a replica on the control plane: the local map with the
    /// container name of every linked service that runs on a worker
    /// rewritten to its internal DNS name, since that container name only
    /// resolves on the worker's own app network. `None` exactly when
    /// `variables` is: the local map is then correct as it is.
    pub control_plane_variables: Option<std::collections::HashMap<String, String>>,
    /// Non-empty when at least one linked service has no working cross-node
    /// address. Those variables are deliberately left pointing at the
    /// same-host container name rather than at a plausible-looking address
    /// that can never connect.
    pub blockers: Vec<CrossNodeServiceBlocker>,
    /// The internal DNS names the variables above were rewritten to, per
    /// placement.
    pub cluster_dns_hosts: ClusterDnsHosts,
}

/// The `*.temps.local` names a linked service's host was rewritten to, for
/// each place a replica can run.
///
/// A container started with those names resolves them only through its
/// node's cluster DNS resolver, which Docker applies to a container only
/// when it is answering at creation. The planner checks the resolver when it
/// plans; it can stop answering before the container is created, so the
/// deploy request carries the names and the host creating the container
/// refuses it if its resolver is not answering then
/// ([`temps_deployer::DeployRequest::cluster_dns_hosts`]).
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClusterDnsHosts {
    /// Names in the variables of a replica on a worker.
    #[serde(default)]
    pub worker: Vec<String>,
    /// Names in the variables of a replica on the control plane: only
    /// services that run on a worker.
    #[serde(default)]
    pub control_plane: Vec<String>,
}

impl ClusterDnsHosts {
    pub(crate) fn add_worker(&mut self, host: &str) {
        if !self.worker.iter().any(|known| known == host) {
            self.worker.push(host.to_string());
        }
    }

    pub(crate) fn add_control_plane(&mut self, host: &str) {
        if !self.control_plane.iter().any(|known| known == host) {
            self.control_plane.push(host.to_string());
        }
    }

    pub fn is_empty(&self) -> bool {
        self.worker.is_empty() && self.control_plane.is_empty()
    }
}

/// Job-config key holding the [`ClusterDnsHosts`]. Read back by
/// `WorkflowExecutionService` when it builds the deploy job.
pub const CLUSTER_DNS_HOSTS_KEY: &str = "cluster_dns_hosts";

/// Write the rewritten names into a deploy job's config. Omitted when there
/// are none, so job configs without a rewrite are byte-identical to before.
fn insert_cluster_dns_hosts(
    config: &mut serde_json::Map<String, serde_json::Value>,
    hosts: &ClusterDnsHosts,
) -> Result<(), WorkflowPlanningError> {
    if hosts.is_empty() {
        return Ok(());
    }
    let value = serde_json::to_value(hosts).map_err(|source| {
        WorkflowPlanningError::SerializeClusterDnsHosts {
            count: hosts.worker.len() + hosts.control_plane.len(),
            source,
        }
    })?;
    config.insert(CLUSTER_DNS_HOSTS_KEY.to_string(), value);
    Ok(())
}

/// Read the rewritten names back out of a deploy job's config. A job planned
/// before this key existed (or a malformed value) reads as none: such a job
/// is created as it was before, without the creation-time check.
pub fn read_cluster_dns_hosts(config: &serde_json::Value) -> ClusterDnsHosts {
    config
        .get(CLUSTER_DNS_HOSTS_KEY)
        .and_then(|v| serde_json::from_value::<ClusterDnsHosts>(v.clone()).ok())
        .unwrap_or_default()
}

/// Job-config key holding the [`CrossNodeServiceBlocker`] list. Read back by
/// `WorkflowExecutionService` when it builds the deploy job.
pub const CROSS_NODE_BLOCKERS_KEY: &str = "cross_node_service_blockers";

/// Write the blocker list into a deploy job's config. Omitted entirely when
/// empty so existing job configs are byte-identical to before.
fn insert_cross_node_blockers(
    config: &mut serde_json::Map<String, serde_json::Value>,
    blockers: &[CrossNodeServiceBlocker],
) -> Result<(), WorkflowPlanningError> {
    if blockers.is_empty() {
        return Ok(());
    }
    let value = serde_json::to_value(blockers).map_err(|source| {
        WorkflowPlanningError::SerializeCrossNodeBlockers {
            count: blockers.len(),
            source,
        }
    })?;
    config.insert(CROSS_NODE_BLOCKERS_KEY.to_string(), value);
    Ok(())
}

/// Read the blocker list back out of a deploy job's config. Unknown or
/// malformed values degrade to "no blockers" rather than failing the
/// deployment: a stale job config must not become an outage.
pub fn read_cross_node_blockers(config: &serde_json::Value) -> Vec<CrossNodeServiceBlocker> {
    config
        .get(CROSS_NODE_BLOCKERS_KEY)
        .and_then(|v| serde_json::from_value::<Vec<CrossNodeServiceBlocker>>(v.clone()).ok())
        .unwrap_or_default()
}

/// Key under which the planner records, on every job it creates, whether the
/// principal that asked for this deployment was allowed to deploy a project
/// holding host Docker access (ADR 045).
///
/// Underscore-prefixed like `_required_for_completion`: planner-injected
/// metadata, not part of any job's own schema. Never derived from request
/// input — only [`WorkflowPlanner::create_deployment_jobs`] writes it, from
/// the `DeployCaller` its caller had to supply.
pub const DOCKER_SOCKET_AUTHORIZED_KEY: &str = "_docker_socket_authorized";

/// Recover the deploy authority recorded at planning time.
///
/// The executor runs from the queue, long after the request that asked for the
/// deployment is gone, so it cannot re-derive the caller from an `AuthContext`.
/// It reads the planner's recorded answer instead, and **fails closed**: a job
/// config that does not say it was authorized is treated as an ordinary
/// project writer, which `DeployImageJobBuilder::build` then refuses for a
/// declared project. A future writer of job rows that forgets this key
/// therefore cannot start a host-root container by omission.
pub fn planned_deploy_caller(
    config: &serde_json::Value,
) -> temps_core::docker_socket_grant::DeployCaller {
    if config
        .get(DOCKER_SOCKET_AUTHORIZED_KEY)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        temps_core::docker_socket_grant::DeployCaller::InstanceAdmin
    } else {
        temps_core::docker_socket_grant::DeployCaller::ProjectWriter
    }
}

/// The variables a replica on the control plane starts with.
///
/// The plan's control-plane map is a snapshot of `env_vars` taken before the
/// source-specific planner adds its own variables (a Git deployment adds
/// `SENTRY_RELEASE` and the Sentry upload settings). Every name `env_vars`
/// has and the snapshot lacks was added after it, so it is carried over; a
/// name the snapshot has keeps its value, which may hold a linked service's
/// rewritten host. Without a control-plane map (single node) `env_vars` is
/// used as it is.
fn control_plane_deploy_variables(
    plan: &RemoteEnvironmentPlan,
    env_vars: &std::collections::HashMap<String, String>,
) -> std::collections::HashMap<String, String> {
    let Some(control_plane) = plan.control_plane_variables.as_ref() else {
        return env_vars.clone();
    };
    let mut variables = control_plane.clone();
    for (name, value) in env_vars {
        variables
            .entry(name.clone())
            .or_insert_with(|| value.clone());
    }
    variables
}

mod variables;
mod worker_addresses;
use variables::{DeploymentTokenAccess, DeploymentVariables, GatheredVariables, PublicBuildValues};
use worker_addresses::rewrite_control_plane_addresses_for_worker;
#[cfg(test)]
use worker_addresses::with_private_host;

/// Shared slot type for the optional [`temps_core::SecretsManagerResolver`].
///
/// Mirrors the two-phase wiring pattern of
/// [`super::job_processor::DeploymentGateSlot`]: the slot is captured from
/// `WorkflowPlanner` inside `DeploymentsPlugin::register_services` (before the
/// planner is moved into the background task) and written into from
/// `DeploymentsPlugin::initialize_plugin_services` (which runs only after every
/// plugin has registered its services).
pub type SecretsResolverSlot = Arc<tokio::sync::RwLock<Option<Arc<dyn SecretsManagerResolver>>>>;
#[derive(Debug, Clone)]
pub struct JobDefinition {
    pub job_id: String,
    pub job_type: String,
    pub name: String,
    pub description: Option<String>,
    pub dependencies: Vec<String>,
    pub job_config: Option<serde_json::Value>,
    /// If false, this job doesn't need to succeed for deployment to be marked as complete
    pub required_for_completion: bool,
}

use super::deployment_token_service::DeploymentTokenService;

const BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG: &str = "BUILDKIT_CACHE_MOUNT_NS";

/// Plaintext job-config field listing the build arguments whose values may
/// be sent to a worker build. Names only, like `build_args_keys`.
pub(crate) const WORKER_BUILD_ARG_KEYS_FIELD: &str = "worker_build_arg_keys";

/// Derive an opaque, stable namespace for BuildKit cache mounts.
///
/// Cache mounts are writable and live on a shared builder. A public namespace
/// would allow an unrelated project to mount or poison another project's
/// cache. The HMAC-derived value is stable for warm builds of the same ref but
/// cannot be derived by tenants that do not hold the Temps master key.
fn buildkit_cache_mount_namespace(
    encryption_service: &EncryptionService,
    project_id: i32,
    environment_id: i32,
    cache_ref: &str,
) -> String {
    let domain = format!(
        "temps-buildkit-cache-v1:project={project_id}:environment={environment_id}:ref={cache_ref}"
    );
    hex::encode(encryption_service.derive_subkey(&domain))
}

/// Plans and creates workflow jobs based on project configuration
pub struct WorkflowPlanner {
    db: Arc<DatabaseConnection>,
    log_service: Arc<LogService>,
    external_service_manager: Arc<temps_providers::ExternalServiceManager>,
    config_service: Arc<temps_config::ConfigService>,
    dsn_service: Arc<temps_error_tracking::DSNService>,
    deployment_token_service: Arc<DeploymentTokenService>,
    encryption_service: Arc<EncryptionService>,
    /// Optional EE-provided resolver for secrets-manager bindings.
    ///
    /// Held behind a shared lock — identical to the `deployment_gate` slot in
    /// [`super::job_processor::JobProcessorService`] — so it can be wired in
    /// by `DeploymentsPlugin::initialize_plugin_services` after this struct
    /// has already been moved into a background task by `register_services`.
    ///
    /// `None` on OSS-only builds (strict no-op). When `Some`, any error from
    /// [`SecretsManagerResolver::resolve_secrets_for_deployment`] aborts the
    /// entire deployment (fail-closed).
    secrets_resolver: SecretsResolverSlot,
    /// Asked where a workload comes from before it is used.
    workload_sources: temps_core::WorkloadSources,
}

impl WorkflowPlanner {
    /// Ask about where workloads come from through `sources`. Without this
    /// nothing is asked.
    pub fn with_workload_sources(mut self, sources: temps_core::WorkloadSources) -> Self {
        self.workload_sources = sources;
        self
    }

    fn seal_sensitive_field(
        &self,
        job_config: &mut serde_json::Map<String, serde_json::Value>,
        deployment: &deployments::Model,
        field: &'static str,
        values: &std::collections::HashMap<String, String>,
    ) -> Result<(), WorkflowPlanningError> {
        crate::services::sensitive_envelope::write_sealed(
            job_config,
            self.encryption_service.as_ref(),
            field,
            values,
        )
        .map_err(|source| WorkflowPlanningError::SealSensitiveField {
            deployment_id: deployment.id,
            project_id: deployment.project_id,
            field,
            source,
        })
    }

    fn buildkit_cache_namespace_for(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
        deployment: &deployments::Model,
    ) -> String {
        // Tags take precedence during checkout, followed by branches and
        // direct commit deployments. Branch deployments retain a stable cache
        // namespace across commits, while detached commits remain isolated.
        let cache_ref = deployment
            .tag_ref
            .as_deref()
            .or(deployment.branch_ref.as_deref())
            .or(deployment.commit_sha.as_deref())
            .unwrap_or(&project.main_branch);
        buildkit_cache_mount_namespace(
            self.encryption_service.as_ref(),
            project.id,
            environment.id,
            cache_ref,
        )
    }

    pub fn new(
        db: Arc<DatabaseConnection>,
        log_service: Arc<LogService>,
        external_service_manager: Arc<temps_providers::ExternalServiceManager>,
        config_service: Arc<temps_config::ConfigService>,
        dsn_service: Arc<temps_error_tracking::DSNService>,
        encryption_service: Arc<EncryptionService>,
    ) -> Self {
        let deployment_token_service = Arc::new(DeploymentTokenService::new(
            db.clone(),
            encryption_service.clone(),
        ));
        Self {
            db,
            log_service,
            external_service_manager,
            config_service,
            dsn_service,
            deployment_token_service,
            encryption_service,
            secrets_resolver: Arc::new(tokio::sync::RwLock::new(None)),
            workload_sources: temps_core::WorkloadSources::default(),
        }
    }

    /// Returns a clone of the shared secrets-resolver slot.
    ///
    /// Call this **before** moving `self` into a spawned task so that
    /// `DeploymentsPlugin::initialize_plugin_services` can write the EE
    /// resolver into it after every plugin has registered. The background
    /// task re-reads the slot on every deployment, so a resolver wired in
    /// after startup still protects every subsequent deployment.
    pub fn secrets_resolver_handle(&self) -> SecretsResolverSlot {
        self.secrets_resolver.clone()
    }

    /// Gather all environment variables for a deployment
    /// This includes:
    /// 1. The project's variables for this environment: its own ones and the project-wide ones
    /// 2. Runtime environment variables from external services linked to the project
    /// 3. Sentry DSN environment variables - auto-generated per project/environment:
    ///    - `SENTRY_DSN` and `SENTRY_TUNNEL` are always added (server-side / generic).
    ///    - A framework-specific public-DSN var is added so client bundlers expose it.
    ///      The exact name follows each framework's public-prefix convention so
    ///      `import.meta.env.<VAR>` / `process.env.<VAR>` resolves at build time:
    ///      Next.js                                       → `NEXT_PUBLIC_SENTRY_DSN`
    ///      Nuxt                                          → `NUXT_PUBLIC_SENTRY_DSN`
    ///      Vite, React, Vue, SolidStart, Remix           → `VITE_SENTRY_DSN`
    ///      SvelteKit, Astro, Rsbuild                     → `PUBLIC_SENTRY_DSN`
    ///      Docusaurus                                    → `REACT_APP_SENTRY_DSN`
    ///      Angular and all backend / generic presets     → no extra var (use `SENTRY_DSN`)
    /// 4. Deployment token environment variables (TEMPS_API_URL and TEMPS_API_TOKEN) - for API access from deployed apps
    /// 5. Cron secret (`CRON_SECRET`) - a per-deployment secret derived from the instance key,
    ///    not the deployment token, used to authenticate cron job HTTP requests via the
    ///    `Authorization: Bearer <CRON_SECRET>` header
    /// 6. OpenTelemetry environment variables for automatic instrumentation:
    ///    - `OTEL_EXPORTER_OTLP_ENDPOINT` - OTLP endpoint URL
    ///    - `OTEL_EXPORTER_OTLP_PROTOCOL` - always `http/protobuf`
    ///    - `OTEL_EXPORTER_OTLP_HEADERS` - auth header with deployment token
    ///    - `OTEL_SERVICE_NAME` - project name
    ///    - `OTEL_SERVICE_VERSION` - commit SHA (when available)
    ///
    /// IMPORTANT: If any external service fails to provide env vars, the entire deployment will fail
    /// with a meaningful error message. This prevents silent failures where containers would be
    /// missing critical configuration (e.g., database connection strings).
    async fn gather_environment_variables(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
        deployment: &deployments::Model,
        token_access: DeploymentTokenAccess,
    ) -> anyhow::Result<GatheredVariables> {
        use std::collections::{BTreeMap, HashMap};
        use temps_entities::project_services;

        let mut env_vars_map = HashMap::new();
        let mut explicit_project_vars = HashMap::new();
        let mut public_values = PublicBuildValues::default();
        let mut secrets = SecretVariables::default();

        // Add default HOST environment variable
        // This ensures containers bind to all network interfaces (0.0.0.0)
        // which is required for external access via port mapping
        // Can be overridden by user-defined environment variables
        env_vars_map.insert("HOST".to_string(), "0.0.0.0".to_string());
        public_values.record("HOST", "0.0.0.0");

        // 1. The project's own variables for this environment, selected as a
        // promotion and a rollback select them.
        let project_variables = super::env_resolver::load_effective_environment_variables(
            self.db.as_ref(),
            project.id,
            environment,
        )
        .await?;
        for env_var in project_variables.into_values() {
            let value = if env_var.is_encrypted {
                self.encryption_service
                    .decrypt_string(&env_var.value)
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to decrypt environment variable '{}' (id={}): {}",
                            env_var.key,
                            env_var.id,
                            e
                        )
                    })?
            } else {
                env_var.value
            };
            if env_var.is_secret {
                secrets.mark(env_var.key.clone(), value.clone());
            } else {
                public_values.record(env_var.key.clone(), value.clone());
            }
            explicit_project_vars.insert(env_var.key, value);
        }

        debug!(
            "📦 Loaded {} effective project environment variables",
            explicit_project_vars.len()
        );

        // 1b. Variables inherited from the project's group sit beneath the
        // project's own values (which win) and above linked-service defaults.
        // A failure is a `GroupEnvError`, which names the project,
        // environment, group and variable key.
        let inherited = crate::services::group_env::inherited_group_env_vars(
            self.db.as_ref(),
            self.encryption_service.as_ref(),
            project.id,
            environment,
        )
        .await?;
        secrets.mark_inherited(&explicit_project_vars, &inherited);
        // The winning non-secret inherited values are public build values,
        // exactly as the project's own non-secret variables are above: a
        // remote builder may receive them. A value the project overrode, a
        // secret, and a variable scoped to another environment (never
        // selected) are not recorded.
        for (key, value) in crate::services::group_env::merge_inherited_beneath(
            &mut explicit_project_vars,
            inherited,
        ) {
            public_values.record(key, value);
        }

        // 2. Get runtime environment variables from external services
        // First, get all services linked to this project
        let project_services_list = project_services::Entity::find()
            .filter(project_services::Column::ProjectId.eq(project.id))
            .all(self.db.as_ref())
            .await?;

        debug!(
            "🔌 Found {} external services linked to project {}",
            project_services_list.len(),
            project.id
        );

        // Track failed services to provide detailed error messages
        let mut failed_services: Vec<(i32, String)> = Vec::new();
        // Whether one failed because its node is lost (see
        // [`WorkflowPlanningError::LinkedServiceNodeLost`]).
        let mut node_lost = false;
        let mut linked_service_vars: BTreeMap<String, Vec<HashMap<String, String>>> =
            BTreeMap::new();

        // Get runtime environment variables from each external service
        for project_service in project_services_list {
            debug!(
                "Fetching runtime env vars for service ID {} (project: {}, environment: {})",
                project_service.service_id, project.id, environment.id
            );

            let service = match self
                .external_service_manager
                .get_service(project_service.service_id)
                .await
            {
                Ok(service) => service,
                Err(error) => {
                    failed_services.push((project_service.service_id, error.to_string()));
                    continue;
                }
            };
            let service_type = canonical_managed_service_type(&service.service_type);
            match self
                .external_service_manager
                .get_runtime_env_vars(project_service.service_id, project.id, environment.id)
                .await
            {
                Ok(service_env_vars) => {
                    debug!(
                        "Got {} env vars from service {}: {}",
                        service_env_vars.len(),
                        project_service.service_id,
                        service_env_vars
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    linked_service_vars
                        .entry(service_type)
                        .or_default()
                        .push(service_env_vars);
                }
                Err(e) => {
                    // Collect the error - we'll fail the entire deployment if any service fails
                    node_lost |= matches!(e, ExternalServiceError::ServiceNodeLost { .. });
                    let error_msg = format!("{}", e);
                    failed_services.push((project_service.service_id, error_msg));
                    tracing::error!(
                        "Failed to get runtime env vars for service {}: {}",
                        project_service.service_id,
                        e
                    );
                }
            }
        }

        // CRITICAL: If any external service failed, fail the entire deployment
        // This prevents silent failures where containers would be missing critical environment variables
        if !failed_services.is_empty() {
            let failure_details = failed_services
                .iter()
                .map(|(service_id, error)| format!("  • Service ID {}: {}", service_id, error))
                .collect::<Vec<_>>()
                .join("\n");

            if node_lost {
                return Err(WorkflowPlanningError::LinkedServiceNodeLost {
                    failed: failed_services.len(),
                    details: failure_details,
                }
                .into());
            }
            let error_message = format!(
                "Failed to gather environment variables from {} external service(s). \
                The deployment cannot proceed without all required external services configured:\n{}",
                failed_services.len(),
                failure_details
            );

            return Err(anyhow::anyhow!(error_message));
        }

        // Apply reviewed native-template aliases (for example Keycloak's
        // KC_DB_* contract) before explicit project values take precedence.
        // This is the normal deployment path; rollback and promotion use the
        // same shared merge in DeploymentEnvResolver.
        merge_managed_service_environment(
            &mut env_vars_map,
            linked_service_vars,
            explicit_project_vars,
            project.service_template.as_ref(),
            project.id,
            environment.id,
        )?;

        // 2b. Secrets-manager bindings (EE only — strict no-op when resolver is absent).
        //
        // Placed between the external-service env vars (step 2, fail-closed) and the
        // system-generated vars (Sentry DSN, deployment token, OTel — steps 3-5).
        // Secrets-manager bindings are operator-controlled and may shadow manual env
        // vars (step 1) or integration env vars (step 2). They can never shadow
        // system-generated vars because those are injected in later steps, after
        // this block completes.
        {
            // Clone the Arc and drop the read guard before awaiting, so the lock is
            // not held across an await point.
            let maybe_resolver = {
                let guard = self.secrets_resolver.read().await;
                guard.as_ref().cloned()
            };

            if let Some(resolver) = maybe_resolver {
                match resolver
                    .resolve_secrets_for_deployment(project.id, environment.id)
                    .await
                {
                    Ok(secrets_map) => {
                        // Log resolved keys only — never log values (S2 of ADR 0009).
                        info!(
                            "Resolved {} secret(s) for project {} environment {}: [{}]",
                            secrets_map.len(),
                            project.id,
                            environment.id,
                            secrets_map.keys().cloned().collect::<Vec<_>>().join(", ")
                        );
                        // Warn when a secrets-manager binding overwrites a value
                        // that was already set by a manual or integration env var so
                        // operators can detect unintended shadowing. System-generated
                        // vars (Sentry, OTel, deployment token) are added in later
                        // steps and are therefore never shadowed here.
                        for key in secrets_map.keys() {
                            if env_vars_map.contains_key(key.as_str()) {
                                tracing::warn!(
                                    "Secrets binding overwrites existing env var '{}' for \
                                     project {} environment {}",
                                    key,
                                    project.id,
                                    environment.id,
                                );
                            }
                        }
                        for (key, value) in secrets_map {
                            secrets.mark(key.clone(), value.clone());
                            env_vars_map.insert(key, value);
                        }
                    }
                    Err(e) => {
                        // Fail-closed: abort the entire deployment. This is the same
                        // treatment applied to a failed external service in the block
                        // above — no partial success, no silent empty-string fallback.
                        return Err(anyhow::anyhow!(
                            "Secrets-manager resolution failed for project {} environment {}: {}. \
                             The deployment cannot proceed. \
                             Verify provider connectivity and credentials.",
                            project.id,
                            environment.id,
                            e,
                        ));
                    }
                }
            }
        }

        // 3. Get or create Sentry DSN for error tracking
        // Generate/fetch DSN for this project/environment combination
        // This ensures each environment has its own DSN for proper error isolation
        debug!(
            "🔑 Fetching or generating Sentry DSN for project {} environment {}",
            project.id, environment.id
        );

        // The DSN is reported to by the application and by browser SDKs it
        // ships, so it is built from the public ingress URL (ADR-051), which
        // defaults to the external URL.
        match self.config_service.get_public_ingress_url().await {
            Ok(base_url) => {
                match self
                    .dsn_service
                    .get_or_create_project_dsn(
                        project.id,
                        Some(environment.id),
                        None, // deployment_id is None - DSN is per environment, not per deployment
                        &base_url,
                    )
                    .await
                {
                    Ok(project_dsn) => {
                        debug!(
                            "Got DSN for project {} environment {}: {}",
                            project.id, environment.id, project_dsn.dsn
                        );
                        // Always add SENTRY_DSN for server-side usage. The app's
                        // server reports from inside its container: when the
                        // public URL would point it at itself, it reports to the
                        // internal URL. The browser variable below keeps the
                        // public one.
                        let server_dsn =
                            match self.config_service.workload_reporting_base_url().await {
                                Ok(server_base) if server_base != base_url => {
                                    temps_error_tracking::sentry::build_dsn(
                                        &server_base,
                                        &project_dsn.public_key,
                                        project.id,
                                    )
                                }
                                _ => project_dsn.dsn.clone(),
                            };
                        env_vars_map.insert("SENTRY_DSN".to_string(), server_dsn);

                        let sentry_tunnel =
                            format!("/api{}", temps_error_tracking::SENTRY_TUNNEL_ROUTE_PATH);
                        env_vars_map.insert("SENTRY_TUNNEL".to_string(), sentry_tunnel.clone());

                        // Add framework-specific public DSN env var based on preset.
                        // Each client bundler only exposes vars matching its own prefix
                        // convention to the browser bundle, so we mirror that mapping.
                        if let Some(public_var) = public_sentry_dsn_var(project.preset) {
                            env_vars_map.insert(public_var.to_string(), project_dsn.dsn);
                        }

                        // Add the same-origin tunnel path browser SDKs should pass as
                        // `Sentry.init({ tunnel })`. The value is a constant (not
                        // project-specific), but injecting it as an env var — rather
                        // than hardcoding it in every framework's setup snippet — means
                        // the path can change in one place (here) without touching
                        // deployed apps' source or docs.
                        if let Some(tunnel_var) = public_sentry_tunnel_var(project.preset) {
                            env_vars_map.insert(tunnel_var.to_string(), sentry_tunnel);
                        }

                        // A DSN carries only a public key -- browser bundles
                        // embed it -- and the tunnel is a path, so a worker
                        // build may receive all four.
                        let mut sentry_vars = vec!["SENTRY_DSN", "SENTRY_TUNNEL"];
                        sentry_vars.extend(public_sentry_dsn_var(project.preset));
                        sentry_vars.extend(public_sentry_tunnel_var(project.preset));
                        public_values.record_present(&env_vars_map, &sentry_vars);
                    }
                    Err(e) => {
                        // Warn about Sentry DSN failure but don't fail the deployment
                        // Sentry is optional for monitoring, not required for app functionality
                        tracing::error!(
                            "Failed to get or create DSN for project {} environment {}: {}. \
                            Sentry DSN environment variables will NOT be included.",
                            project.id,
                            environment.id,
                            e
                        );
                    }
                }
            }
            Err(e) => {
                // Warn about external URL failure but don't fail the deployment
                // Sentry is optional for monitoring, not required for app functionality
                tracing::error!(
                    "Failed to get external URL from config: {}. \
                    Sentry DSN environment variables will NOT be included.",
                    e
                );
            }
        }

        super::env_resolver::apply_plugin_secret(
            &mut env_vars_map,
            &self.encryption_service,
            deployment.id,
        );
        super::env_resolver::apply_cron_secret(
            &mut env_vars_map,
            &self.encryption_service,
            deployment.id,
        );

        // 4. Get or create deployment token for API access
        // This provides TEMPS_API_URL and TEMPS_API_TOKEN environment variables
        // allowing deployed applications to access Temps APIs for:
        // - Enriching visitor data
        // - Sending emails
        // - Other platform features
        debug!(
            "🔑 Getting or creating deployment token for project {} environment {}",
            project.id, environment.id
        );

        // The external URL, or the internal URL when the external one is unset
        // or names the machine itself and would point the container at itself.
        let otel_token;
        let mut token_uploads_source_maps = false;
        let mut token_notice = None;
        match self.config_service.workload_api_base_url().await {
            Ok(base_url) => {
                // Set the API URL - this is always available
                env_vars_map.insert("TEMPS_API_URL".to_string(), format!("{}/api", base_url));
                public_values.record_present(&env_vars_map, &["TEMPS_API_URL"]);

                let injected = match token_access {
                    DeploymentTokenAccess::MintIfMissing => {
                        let outcome = self
                            .deployment_token_service
                            .get_or_create_deployment_token(
                                project.id,
                                Some(environment.id),
                                Some(deployment.id),
                            )
                            .await;
                        super::env_resolver::insert_deployment_token(
                            &mut env_vars_map,
                            outcome,
                            project.id,
                            environment.id,
                        )
                    }
                    DeploymentTokenAccess::ExistingOnly => match self
                        .deployment_token_service
                        .find_token_to_inject(project.id, Some(environment.id))
                        .await
                        .transpose()
                    {
                        Some(outcome) => super::env_resolver::insert_deployment_token(
                            &mut env_vars_map,
                            outcome,
                            project.id,
                            environment.id,
                        ),
                        None => {
                            info!(
                                project_id = project.id,
                                environment_id = environment.id,
                                deployment_id = deployment.id,
                                "The environment has no usable injected deployment token, and \
                                 none is minted outside a deploy; TEMPS_API_TOKEN is left as the \
                                 project set it"
                            );
                            super::env_resolver::without_deployment_token(&env_vars_map)
                        }
                    },
                };
                let telemetry = token_access
                    .telemetry_credential(
                        &self.deployment_token_service,
                        &injected,
                        project.id,
                        environment.id,
                    )
                    .await;
                token_uploads_source_maps = injected.uploads_source_maps;
                token_notice = injected.notice.or(telemetry.notice);
                otel_token = telemetry.token;
            }
            Err(e) => {
                // Warn about external URL failure but don't fail the deployment
                tracing::warn!(
                    "Failed to get external URL from config: {}. \
                    TEMPS_API_URL and TEMPS_API_TOKEN environment variables will NOT be included.",
                    e
                );
                otel_token =
                    super::env_resolver::without_deployment_token(&env_vars_map).otel_token;
            }
        }

        // 5. OpenTelemetry environment variables for automatic instrumentation
        // Standard OTel SDK env vars so deployed apps can send traces/metrics/logs
        // without any manual configuration. Authenticates with the environment's
        // telemetry token, which can do nothing else.
        // See: https://opentelemetry.io/docs/specs/otel/configuration/sdk-environment-variables/
        if let Some(api_url) = env_vars_map.get("TEMPS_API_URL").cloned() {
            env_vars_map.insert(
                "OTEL_EXPORTER_OTLP_ENDPOINT".to_string(),
                super::env_resolver::otlp_endpoint(&self.config_service, &api_url).await,
            );
            env_vars_map.insert(
                "OTEL_EXPORTER_OTLP_PROTOCOL".to_string(),
                "http/protobuf".to_string(),
            );

            // Always include the project slug so authentication failures retain
            // project context. Authorization is added when there is a
            // credential that may write telemetry.
            super::env_resolver::apply_otel_exporter_headers(
                &mut env_vars_map,
                &mut secrets,
                otel_token.as_deref(),
                &project.slug,
            );

            env_vars_map.insert("OTEL_SERVICE_NAME".to_string(), project.name.clone());

            // Use commit SHA as service version when available. A value the
            // project set wins, and keeps whatever classification it had.
            if let Some(ref commit_sha) = deployment.commit_sha {
                if !env_vars_map.contains_key("OTEL_SERVICE_VERSION") {
                    env_vars_map.insert("OTEL_SERVICE_VERSION".to_string(), commit_sha.clone());
                    public_values.record("OTEL_SERVICE_VERSION", commit_sha.clone());
                }
            }

            // Only the three the platform set unconditionally above. The
            // headers carry the deployment token and stay unrecorded.
            public_values.record_present(
                &env_vars_map,
                &[
                    "OTEL_EXPORTER_OTLP_ENDPOINT",
                    "OTEL_EXPORTER_OTLP_PROTOCOL",
                    "OTEL_SERVICE_NAME",
                ],
            );

            debug!(
                "Set OTEL_EXPORTER_OTLP_ENDPOINT for project {} environment {}",
                project.id, environment.id
            );
        }

        info!(
            "Gathered {} total environment variables for deployment: {}",
            env_vars_map.len(),
            env_vars_map.keys().cloned().collect::<Vec<_>>().join(", ")
        );
        Ok(GatheredVariables {
            values: env_vars_map,
            public: public_values,
            secrets,
            token_uploads_source_maps,
            token_notice,
        })
    }

    /// Gathers secrets visible to this deployment, decrypted and keyed by name.
    /// Returns a HashMap ready to be serialized into the job config under the
    /// `secrets` field; the deployer mounts each entry as a file under
    /// `/run/secrets/<KEY>`.
    ///
    /// Scoping matches the `gather_environment_variables` model:
    ///   - Secrets with junction rows to this environment are included.
    ///   - Secrets with no junction rows are treated as project-wide.
    ///
    /// Also read by paths that create a container without a fresh plan (a
    /// job cron run, a promotion, a rollback) when the environment delivers
    /// credentials as files (ADR-137), through
    /// `DeploymentService::file_delivery_secrets`. Carries secret values;
    /// never log them.
    pub(crate) async fn gather_secrets(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
    ) -> Result<GatheredSecrets, GatherSecretsError> {
        use std::collections::{HashMap, HashSet};
        use temps_entities::{secret_compose_services, secret_environments, secrets};

        let mut out = GatheredSecrets::default();
        let database = |source| GatherSecretsError::Database {
            project_id: project.id,
            environment_id: environment.id,
            source,
        };

        // 1. All secrets for this project.
        let all_secrets = secrets::Entity::find()
            .filter(secrets::Column::ProjectId.eq(project.id))
            .all(self.db.as_ref())
            .await
            .map_err(database)?;

        if all_secrets.is_empty() {
            return Ok(out);
        }

        // 2. Junction rows — which secrets are environment-scoped.
        let secret_ids: Vec<i32> = all_secrets.iter().map(|s| s.id).collect();
        let junctions = secret_environments::Entity::find()
            .filter(secret_environments::Column::SecretId.is_in(secret_ids.clone()))
            .all(self.db.as_ref())
            .await
            .map_err(database)?;

        // 3. Compose-service scoping. A secret with no rows here goes to every
        //    service, which is how every secret behaved before scoping existed.
        let service_rows = secret_compose_services::Entity::find()
            .filter(secret_compose_services::Column::SecretId.is_in(secret_ids))
            .all(self.db.as_ref())
            .await
            .map_err(database)?;
        let mut service_bindings: HashMap<i32, Vec<String>> = HashMap::new();
        for row in service_rows {
            service_bindings
                .entry(row.secret_id)
                .or_default()
                .push(row.service_name);
        }

        let mut bindings: HashMap<i32, HashSet<i32>> = HashMap::new();
        for j in junctions {
            bindings
                .entry(j.secret_id)
                .or_default()
                .insert(j.environment_id);
        }

        for secret in all_secrets {
            let applies = match bindings.get(&secret.id) {
                // No explicit bindings -> project-wide secret.
                None => true,
                // Environment-bound -> only if this environment is listed.
                Some(envs) => envs.contains(&environment.id),
            };
            if !applies {
                continue;
            }

            let plaintext = self
                .encryption_service
                .decrypt_string(&secret.value)
                .map_err(|source| GatherSecretsError::Decrypt {
                    project_id: project.id,
                    secret_id: secret.id,
                    key: secret.key.clone(),
                    source,
                })?;
            if let Some(services) = service_bindings.remove(&secret.id) {
                out.compose_services.insert(secret.key.clone(), services);
            }
            out.values.insert(secret.key, plaintext);
        }

        info!(
            "Gathered {} secret file(s) ({} compose-scoped) for deployment to env {}",
            out.values.len(),
            out.compose_services.len(),
            environment.id
        );
        Ok(out)
    }

    /// Build the environment variables a replica receives when it is
    /// scheduled onto a node **other than** the control plane.
    ///
    /// ## Why the address has to be a DNS name
    ///
    /// A managed service container publishes its port to `127.0.0.1` on its
    /// own host and nowhere else — enforced by
    /// `temps_providers::utils::local_port_binding`, which is a deliberate
    /// security property. So `<node private address>:<host port>`, the form
    /// this method used to emit, is unreachable from every other node: the
    /// port is simply not bound on that interface. Apps linked to a database
    /// that happened to land on a different node were handed a connection
    /// string that could never connect, and nothing anywhere said so.
    ///
    /// The address that does work across nodes is the container's IP on the
    /// multi-host overlay, reached by name through the internal
    /// `*.temps.local` zone (ADR-011) — the same mechanism cluster members
    /// already use. So the rewrite is now purely `container name -> FQDN`,
    /// leaving the port untouched (the container port is the same on every
    /// node, and services that expose several ports keep working).
    ///
    /// ## When it can't work
    ///
    /// Cross-node resolution needs `AppSettings.cluster_dns.enabled` **and**
    /// a published A record. When either is missing there is no address that
    /// can work, so this method emits a [`CrossNodeServiceBlocker`] instead
    /// of a plausible-looking broken one. The deploy job fails loudly with
    /// that blocker if — and only if — a replica really is scheduled where
    /// the service is out of reach: on another worker, or on the control
    /// plane when the service runs on a worker.
    ///
    /// ## Replicas on the control plane
    ///
    /// The local map assumes every linked service runs on the control
    /// plane's Docker. A service on a worker is not on the control plane's
    /// app network, so its container name does not resolve there either:
    /// [`RemoteEnvironmentPlan::control_plane_variables`] carries the same
    /// FQDN rewrite for those services only.
    ///
    /// Returns an empty plan (no variables, no blockers) in single-node mode
    /// or when the project has no cross-node exposure at all.
    pub(crate) async fn build_remote_environment_variables(
        &self,
        project: &projects::Model,
        local_env_vars: &std::collections::HashMap<String, String>,
    ) -> RemoteEnvironmentPlan {
        use temps_entities::project_services;

        let settings = match self.config_service.get_settings().await {
            Ok(settings) => settings,
            Err(e) => {
                warn!(
                    project_id = project.id,
                    error = %e,
                    "Could not read settings while planning cross-node env vars; \
                     falling back to single-node behaviour"
                );
                return RemoteEnvironmentPlan::default();
            }
        };
        let cluster_dns_enabled = settings.cluster_dns.enabled;

        // Only build remote env vars when there is somewhere remote to
        // schedule to. Single-node installs never use them.
        use temps_entities::nodes;
        let has_active_nodes = matches!(
            nodes::Entity::find()
                .filter(nodes::Column::Status.eq("active"))
                .one(self.db.as_ref())
                .await,
            Ok(Some(_))
        );
        if !has_active_nodes {
            return RemoteEnvironmentPlan::default();
        }

        // Private address is only used to rewrite the control-plane API URL
        // (which *is* bound on that interface). It is deliberately no longer
        // used for managed services — see the doc comment.
        let private_address = self.resolve_control_plane_private_address(&settings).await;

        let project_services_list = match project_services::Entity::find()
            .filter(project_services::Column::ProjectId.eq(project.id))
            .all(self.db.as_ref())
            .await
        {
            Ok(services) => services,
            Err(e) => {
                warn!(
                    project_id = project.id,
                    error = %e,
                    "Failed to query linked services for cross-node env vars"
                );
                return RemoteEnvironmentPlan::default();
            }
        };

        info!(
            "Planning cross-node env vars for project {}: {} linked service(s), cluster_dns_enabled={}",
            project.id,
            project_services_list.len(),
            cluster_dns_enabled
        );

        let mut links = Vec::with_capacity(project_services_list.len());
        for project_service in &project_services_list {
            match self
                .external_service_manager
                .get_service_cross_node_link(project_service.service_id)
                .await
            {
                Ok(link) => links.push(link),
                Err(e) => {
                    warn!(
                        service_id = project_service.service_id,
                        error = %e,
                        "Failed to resolve cross-node link for linked service"
                    );
                }
            }
        }

        let LinkedServiceAddressPlan {
            worker: mut remote_vars,
            control_plane: control_plane_vars,
            blockers,
            cluster_dns_hosts,
        } = plan_linked_service_addresses(local_env_vars, &links, cluster_dns_enabled);

        // The control-plane API listens on a real interface, so the private
        // address is the right substitution here (unlike managed services).
        if let Some(private_address) = private_address.as_deref() {
            rewrite_control_plane_addresses_for_worker(&mut remote_vars, private_address);
        } else {
            debug!(
                project_id = project.id,
                "No control-plane private address configured; leaving TEMPS_API_URL as-is"
            );
        }

        RemoteEnvironmentPlan {
            variables: Some(remote_vars),
            control_plane_variables: Some(control_plane_vars),
            blockers,
            cluster_dns_hosts,
        }
    }

    /// Address a worker node uses to reach the control-plane API.
    ///
    /// `multi_node.private_address` when set, else the host of the external
    /// URL when that host is not a loopback alias. `None` when neither is
    /// usable — callers then leave API URLs untouched rather than
    /// substituting something that cannot be right.
    async fn resolve_control_plane_private_address(
        &self,
        settings: &temps_config::AppSettings,
    ) -> Option<String> {
        if let Some(addr) = settings.multi_node.private_address.as_deref() {
            return Some(addr.to_string());
        }

        let url = self
            .config_service
            .get_external_url_or_default()
            .await
            .ok()?;
        let parsed = url::Url::parse(&url).ok()?;
        let host = parsed.host_str()?;
        if host == "localhost" || host == "127.0.0.1" || host == "localho.st" {
            return None;
        }
        info!(
            "No private_address configured, falling back to external URL host: {}",
            host
        );
        Some(host.to_string())
    }

    /// Create all jobs for a deployment based on project configuration.
    ///
    /// `caller` is required, and is the ADR-045 gate for every deployment that
    /// goes through the queue — which is every one except rollback and
    /// promotion, which build their deploy job directly and are gated in
    /// `DeployImageJobBuilder` instead. It is a constructor-style argument for
    /// the same reason `project_slug` is one on that builder: three
    /// remote-deployment handlers reach a running container through this
    /// function and nothing else, so a new one must be unable to compile
    /// without saying on whose authority it is deploying.
    pub async fn create_deployment_jobs(
        &self,
        deployment_id: i32,
        caller: temps_core::docker_socket_grant::DeployCaller,
    ) -> anyhow::Result<Vec<deployment_jobs::Model>> {
        self.create_cleared_deployment_jobs(
            deployment_id,
            caller,
            &temps_core::QueuedClearance::Settled,
        )
        .await
    }

    /// [`Self::create_deployment_jobs`] for a deployment that waited in the
    /// queue with a second person's approval: refused when the project it is
    /// planned from is no longer the one that was approved (ADR-136). The
    /// jobs carry what they clone and build, so nothing reads it again.
    pub async fn create_cleared_deployment_jobs(
        &self,
        deployment_id: i32,
        caller: temps_core::docker_socket_grant::DeployCaller,
        clearance: &temps_core::QueuedClearance,
    ) -> anyhow::Result<Vec<deployment_jobs::Model>> {
        // Get deployment, project, and environment info
        let mut deployment = deployments::Entity::find_by_id(deployment_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                sea_orm::DbErr::RecordNotFound(format!("Deployment {deployment_id} not found"))
            })?;

        let project = projects::Entity::find_by_id(deployment.project_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                sea_orm::DbErr::RecordNotFound(format!(
                    "Project {} not found",
                    deployment.project_id
                ))
            })?;
        clearance.ensure_built_from(|| project.built_from())?;

        let environment = environments::Entity::find_by_id(deployment.environment_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                sea_orm::DbErr::RecordNotFound(format!(
                    "Environment {} not found",
                    deployment.environment_id
                ))
            })?;

        // ADR 045, before a single job row exists: this project's containers
        // receive `/var/run/docker.sock` and run the planned image and command
        // as host root, so planning the deployment at all is admin-only.
        // Refused here rather than only in the handlers because the handlers
        // are exactly what was missed the first time.
        if temps_core::docker_socket_grant::deploy_requires_instance_admin(
            temps_core::docker_socket_grant::process_grant(),
            &project.slug,
            caller,
        ) {
            warn!(
                deployment_id,
                project_id = project.id,
                slug = %project.slug,
                caller = ?caller,
                env = temps_core::docker_socket_grant::DOCKER_SOCKET_PROJECTS_ENV,
                "Refused to plan a deployment for a project that holds host Docker access \
                 (ADR 045)"
            );
            return Err(anyhow::anyhow!(
                "{}",
                temps_core::docker_socket_grant::granted_project_deploy_reason(&project.slug)
            ));
        }
        let docker_socket_authorized = caller.may_deploy_granted_project();

        // Every deploy path (API, push webhook, rollback, redeploy) is
        // planned here, so this is where a project whose app runs elsewhere
        // is refused.
        if let Some(reason) = project.hosting.deploy_refusal(&project.name) {
            warn!(
                deployment_id,
                project_id = project.id,
                "Refused to plan a deployment for a project hosted outside Temps"
            );
            return Err(anyhow::anyhow!("{reason}"));
        }

        info!(
            "Planning workflow for deployment {} (project: {}, env: {})",
            deployment_id, project.name, environment.name
        );

        // Freeze startup settings before creating jobs. Retries, rollback and
        // promotion must not pick up a later edit to the project's command.
        let mut metadata = deployment.metadata.clone().unwrap_or_default();
        if metadata.runtime_overrides.is_none() {
            metadata.runtime_overrides = Some(match project.preset_config.as_ref() {
                Some(temps_entities::preset::PresetConfig::Dockerfile(config)) => {
                    config.runtime.clone()
                }
                _ => Default::default(),
            });
            deployment = deployments::ActiveModel {
                id: Set(deployment.id),
                metadata: Set(Some(metadata)),
                ..Default::default()
            }
            .update(self.db.as_ref())
            .await?;
        }

        // Determine jobs based on project configuration and deployment
        let mut notices = Vec::new();
        let job_definitions = self
            .plan_jobs_for_project(&project, &environment, &deployment, &mut notices)
            .await?;

        // Every way of deploying ends here, so a source that is not accepted
        // is refused whoever asked, before a job exists.
        let sources = super::deployment_sources::sources_of_jobs(
            job_definitions
                .iter()
                .map(|job| (job.job_type.as_str(), job.job_config.as_ref())),
        );
        super::deployment_sources::check_deployment(
            &self.workload_sources,
            self.db.as_ref(),
            &deployment,
            &sources,
        )
        .await?;

        debug!(
            "🔧 Creating {} jobs for deployment {}",
            job_definitions.len(),
            deployment_id
        );

        // Create job records in database
        let mut created_jobs = Vec::new();
        for (order, job_def) in job_definitions.into_iter().enumerate() {
            // Create hierarchical log path: logs/{project_slug}/{env_slug}/{year}/{month}/{day}/{hour}/{minute}/deployment-{id}-job-{job_id}.log
            let now = chrono::Utc::now();
            let log_path = format!(
                "{}/{}/{}/{:02}/{:02}/{:02}/{:02}/deployment-{}-job-{}.log",
                project.slug,
                environment.slug,
                now.format("%Y"),
                now.format("%m"),
                now.format("%d"),
                now.format("%H"),
                now.format("%M"),
                deployment_id,
                job_def.job_id
            );
            let log_id = log_path.clone();
            self.log_service.create_log_path(&log_id).await?;

            // Merge required_for_completion into job_config
            let mut job_config = job_def.job_config.unwrap_or_else(|| serde_json::json!({}));
            if let Some(config_obj) = job_config.as_object_mut() {
                config_obj.insert(
                    "_required_for_completion".to_string(),
                    serde_json::Value::Bool(job_def.required_for_completion),
                );
                // ADR 045: carried to the executor, which has no request to
                // re-derive it from. See `planned_deploy_caller`.
                config_obj.insert(
                    DOCKER_SOCKET_AUTHORIZED_KEY.to_string(),
                    serde_json::Value::Bool(docker_socket_authorized),
                );
            }

            let job_record = deployment_jobs::ActiveModel {
                deployment_id: Set(deployment_id),
                job_id: Set(job_def.job_id.clone()),
                job_type: Set(job_def.job_type.clone()),
                name: Set(job_def.name.clone()),
                description: Set(job_def.description.clone()),
                status: Set(JobStatus::Pending),
                log_id: Set(log_id),
                job_config: Set(Some(job_config)),
                dependencies: Set(if job_def.dependencies.is_empty() {
                    None
                } else {
                    Some(serde_json::to_value(job_def.dependencies)?)
                }),
                execution_order: Set(Some(order as i32)),
                ..Default::default()
            };

            let created_job = job_record.insert(self.db.as_ref()).await?;
            debug!("Created job: {} ({})", created_job.name, created_job.job_id);
            created_jobs.push(created_job);
        }

        if let Some(first) = created_jobs.first() {
            super::env_resolver::log_notices(&self.log_service, &first.log_id, notices).await;
        }

        info!(
            "Successfully created {} jobs for deployment {}",
            created_jobs.len(),
            deployment_id
        );
        Ok(created_jobs)
    }

    /// Determine the fallback port configuration for the container
    ///
    /// This method resolves manual port overrides during job planning.
    /// The actual port used at deployment time is determined by
    /// `DeployImageJob.resolve_container_port()` with this priority:
    ///
    /// 1. Environment-level exposed_port override
    /// 2. Project-level exposed_port setting
    /// 3. Image EXPOSE directive (inspected after build)
    /// 4. Default: 3000
    ///
    /// Note: Image inspection happens in the deploy job (after build completes),
    /// not during planning, since the image doesn't exist yet at planning time.
    /// This method only returns the value used as fallback/default (steps 1, 2
    /// and 4); callers must separately consult `super::port_resolver::configured_port_override()`
    /// to pass the "was this explicit" distinction through to the deploy job.
    ///
    /// # Arguments
    /// * `environment` - Environment model with optional exposed_port
    /// * `project` - Project model with optional exposed_port
    /// * `image_name` - Unused (kept for API compatibility, inspection happens in deploy job)
    async fn resolve_exposed_port(
        &self,
        environment: &environments::Model,
        project: &projects::Model,
        _image_name: Option<&str>, // Unused - inspection happens in deploy job after build
    ) -> u16 {
        if let Some(port) = super::port_resolver::configured_port_override(environment, project) {
            return port;
        }

        // Note: Image EXPOSE directive will be checked in DeployImageJob after build completes
        debug!(
            "Using default port: 3000 (may be overridden by image EXPOSE detection since neither environment nor project configures a port)"
        );
        3000
    }

    /// Determine the effective deployment source type for this deployment
    ///
    /// Checks deployment metadata first (for all project types), then falls back
    /// to the project's configured source type:
    /// 1. Explicit `deployment_source_type` in metadata (set by remote deployment handlers)
    /// 2. Presence of `external_image_ref` in metadata -> DockerImage
    /// 3. Presence of `static_bundle_path` in metadata -> StaticFiles
    /// 4. Project's own source type (for non-flexible projects)
    /// 5. Has git info (repo_owner, repo_name) -> Git (for flexible/Manual projects)
    /// 6. Fallback to Manual (will fail at job planning time)
    fn determine_deployment_source_type(
        &self,
        project: &projects::Model,
        deployment: &deployments::Model,
    ) -> temps_entities::source_type::SourceType {
        use temps_entities::source_type::SourceType;

        // Check deployment metadata first (applies to ALL project types)
        // This allows any project to deploy via Docker image or static bundle
        // through the remote deployment API, regardless of its configured source type
        if let Some(metadata) = &deployment.metadata {
            // 1. Explicit deployment_source_type (set by remote deployment handlers)
            if let Some(dtype) = &metadata.deployment_source_type {
                debug!(
                    "Using explicit deployment_source_type from metadata: {:?}",
                    dtype
                );
                return *dtype;
            }

            // 2. Infer from external image reference
            if metadata.external_image_ref.is_some() {
                debug!("Inferred DockerImage deployment from external_image_ref in metadata");
                return SourceType::DockerImage;
            }

            // 3. Infer from static bundle path
            if metadata.static_bundle_path.is_some() {
                debug!("Inferred StaticFiles deployment from static_bundle_path in metadata");
                return SourceType::StaticFiles;
            }

            if metadata.source_bundle_path.is_some() {
                debug!("Inferred UploadedSource deployment from source_bundle_path in metadata");
                return SourceType::UploadedSource;
            }
        }

        // 4. Non-flexible projects: use project source type
        if !project.source_type.is_flexible() {
            return project.source_type;
        }

        // 5. Flexible/Manual projects: check if project has git info
        if !project.repo_owner.is_empty() && !project.repo_name.is_empty() {
            debug!("Using Git deployment for Manual project with git info");
            return SourceType::Git;
        }

        // 6. No deployment method could be determined
        // Keep as Manual - will cause a meaningful error in plan_jobs_for_project
        debug!("Could not determine deployment method for Manual project");
        SourceType::Manual
    }

    /// The runtime variables `deployment`'s containers get, recomputed the
    /// way planning computes them, except that the deployment token is only
    /// looked up, never minted: a deleted or withheld one gives no
    /// `TEMPS_API_TOKEN`. Otherwise: the gathered variables without the
    /// reserved BuildKit namespace, plus the deployment-owned ones, and on a
    /// worker the cross-node rewrite of linked-service addresses.
    ///
    /// A worker's `/agent/*` API never returns a container's variables, so
    /// a job cron run beside a container on a worker takes them from here
    /// rather than from `docker inspect`. Carries secret values: never log
    /// the result.
    pub(crate) async fn runtime_environment_variables(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
        deployment: &deployments::Model,
        on_worker: bool,
    ) -> anyhow::Result<RuntimeVariables> {
        let GatheredVariables {
            values: mut env_vars,
            secrets,
            ..
        } = self
            // Not a deploy: a scheduled job's import must never mint a token.
            .gather_environment_variables(
                project,
                environment,
                deployment,
                DeploymentTokenAccess::ExistingOnly,
            )
            .await?;
        env_vars.remove(BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG);
        let default_port = if project.preset == temps_entities::preset::Preset::DockerCompose {
            None
        } else {
            Some(
                self.resolve_exposed_port(environment, project, None)
                    .await
                    .into(),
            )
        };
        super::env_resolver::apply_deployment_owned_variables(
            &mut env_vars,
            project.preset,
            &deployment.slug,
            default_port,
        );
        let plan = self
            .build_remote_environment_variables(project, &env_vars)
            .await;
        let placed = if on_worker {
            plan.variables
        } else {
            plan.control_plane_variables
        };
        // Named before the rewrite, which may change a marked value.
        let secret_names = secrets.names_in(&env_vars);
        Ok(RuntimeVariables {
            values: placed.unwrap_or(env_vars),
            secret_names,
        })
    }

    /// Plan jobs based on project configuration and source type
    ///
    /// Job workflows by source type:
    /// - Git: DownloadRepoJob -> BuildImageJob -> DeployImageJob (or DeployStaticJob)
    /// - DockerImage: PullExternalImageJob -> DeployImageJob
    /// - StaticFiles: DeployStaticBundleJob
    /// - Manual: Determined at runtime based on deployment metadata
    ///
    /// `notices` gets what the deployment's log has to say about the plan.
    async fn plan_jobs_for_project(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
        deployment: &deployments::Model,
        notices: &mut Vec<&'static str>,
    ) -> anyhow::Result<Vec<JobDefinition>> {
        use temps_entities::source_type::SourceType;

        // Determine the effective source type for this deployment
        // For Manual projects, this inspects the deployment metadata
        if project.source_type == SourceType::External {
            return Err(crate::services::DeploymentError::InvalidInput(format!(
                "Project {} is for monitoring only. Configure hosting before deploying.",
                project.id
            ))
            .into());
        }
        let effective_source_type = self.determine_deployment_source_type(project, deployment);

        debug!(
            "Planning jobs for project: {} (project_source_type: {:?}, effective_source_type: {:?})",
            project.name, project.source_type, effective_source_type
        );

        // Gather environment variables for the deployment
        let GatheredVariables {
            values: mut env_vars,
            public: mut public_values,
            secrets: secret_variables,
            token_uploads_source_maps,
            token_notice,
        } = self
            .gather_environment_variables(
                project,
                environment,
                deployment,
                DeploymentTokenAccess::MintIfMissing,
            )
            .await?;
        notices.extend(token_notice);

        // This is a platform-owned build argument, not a tenant runtime
        // variable. Drop any user-controlled value before planning so it
        // cannot override the HMAC namespace or leak into deployed containers.
        if env_vars
            .remove(BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG)
            .is_some()
        {
            warn!(
                project_id = project.id,
                environment_id = environment.id,
                "Ignoring tenant-provided reserved BuildKit cache namespace"
            );
        }

        // Inject deployment-owned runtime variables for stale-chunk prevention
        // and a deterministic default port. Source-specific planners may
        // replace PORT later after inspecting an external image.
        // Frameworks can use this to namespace static assets per deployment:
        //   Next.js: assetPrefix: process.env.NEXT_PUBLIC_TEMPS_ASSET_PREFIX || ''
        //   Vite:    base: process.env.TEMPS_ASSET_PREFIX || '/'
        // The value is the deployment slug, which is unique and URL-safe.
        let default_port = if project.preset == temps_entities::preset::Preset::DockerCompose {
            None
        } else {
            Some(
                self.resolve_exposed_port(environment, project, None)
                    .await
                    .into(),
            )
        };
        super::env_resolver::apply_deployment_owned_variables(
            &mut env_vars,
            project.preset,
            &deployment.slug,
            default_port,
        );
        // Record exactly what `apply_deployment_owned_variables` just set: a
        // name it left alone may still hold a project's secret value.
        let mut deployment_owned = vec!["TEMPS_ASSET_PREFIX"];
        if default_port.is_some() {
            deployment_owned.push("PORT");
        }
        if project.preset == temps_entities::preset::Preset::NextJs {
            deployment_owned.push("NEXT_PUBLIC_TEMPS_ASSET_PREFIX");
        }
        public_values.record_present(&env_vars, &deployment_owned);
        // Named before the cross-node rewrite, which may change a marked value.
        let secret_names = secret_variables.names_in(&env_vars);

        debug!(
            "📦 Gathered {} environment variables for deployment",
            env_vars.len()
        );

        // Build remote environment variables (connection strings rewritten
        // to the linked services' internal DNS names for worker nodes).
        let remote_env_plan = self
            .build_remote_environment_variables(project, &env_vars)
            .await;
        if remote_env_plan.variables.is_some() {
            debug!("📦 Built remote environment variables for cross-node deployments");
        }
        for blocker in &remote_env_plan.blockers {
            warn!(
                project_id = project.id,
                environment_id = environment.id,
                "Cross-node deployment blocked: {}",
                blocker.describe()
            );
        }

        // Gather secrets — decrypted plaintext values, mounted as files at
        // /run/secrets/<KEY> by the deployer. Intentionally NOT merged into
        // env_vars so they don't appear in `docker inspect` or build args.
        let secrets = self.gather_secrets(project, environment).await?;

        // Docker Compose preset uses its own deployment path
        if project.preset == temps_entities::preset::Preset::DockerCompose {
            let buildkit_cache_namespace =
                self.buildkit_cache_namespace_for(project, environment, deployment);
            return self
                .plan_compose_deployment(
                    project,
                    environment,
                    deployment,
                    env_vars,
                    secrets,
                    buildkit_cache_namespace,
                )
                .await;
        }
        // Single-container presets deploy one container, which receives every
        // secret in scope for the environment; compose-service scoping does
        // not apply to them.
        let secrets = secrets.values;

        // Route to appropriate job planning based on effective source type
        match effective_source_type {
            SourceType::External => Err(crate::services::DeploymentError::InvalidInput(format!(
                "Project {} is for monitoring only. Configure hosting before deploying.",
                project.id
            ))
            .into()),
            SourceType::DockerImage => {
                self.plan_docker_image_deployment(
                    project,
                    environment,
                    deployment,
                    DeploymentVariables {
                        values: env_vars,
                        public: public_values,
                        secret_names,
                        token_uploads_source_maps,
                    },
                    remote_env_plan,
                    secrets,
                )
                .await
            }
            SourceType::StaticFiles => {
                self.plan_static_bundle_deployment(project, environment, deployment, env_vars)
                    .await
            }
            SourceType::Git | SourceType::UploadedSource => {
                self.plan_git_deployment(
                    project,
                    environment,
                    deployment,
                    DeploymentVariables {
                        values: env_vars,
                        public: public_values,
                        secret_names,
                        token_uploads_source_maps,
                    },
                    remote_env_plan,
                    secrets,
                )
                .await
            }
            SourceType::Manual => {
                // Manual projects without explicit deployment method
                // This happens when someone tries to deploy a Manual project without specifying
                // how to deploy (no image, no bundle, no git info)
                Err(anyhow::anyhow!(
                    "Cannot determine deployment method for Manual project '{}'. \
                    Please deploy using one of the following methods:\n\
                    - Docker image: POST /projects/{}/environments/{}/deploy/image\n\
                    - Static files: POST /projects/{}/environments/{}/deploy/static\n\
                    - Configure git repository in project settings for git-based deployments",
                    project.name,
                    project.id,
                    deployment.environment_id,
                    project.id,
                    deployment.environment_id
                ))
            }
        }
    }

    /// Plan jobs for Git-based deployment (traditional workflow)
    /// DownloadRepoJob -> BuildImageJob -> DeployImageJob (or DeployStaticJob)
    async fn plan_git_deployment(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
        deployment: &deployments::Model,
        variables: DeploymentVariables,
        remote_env_plan: RemoteEnvironmentPlan,
        secrets: std::collections::HashMap<String, String>,
    ) -> anyhow::Result<Vec<JobDefinition>> {
        let DeploymentVariables {
            values: mut env_vars,
            public: mut public_values,
            secret_names,
            token_uploads_source_maps,
        } = variables;
        let mut jobs = Vec::new();

        let source_bundle_path = deployment
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.source_bundle_path.clone());
        let source_job_id = if source_bundle_path.is_some() {
            "prepare_source_bundle"
        } else {
            "download_repo"
        };

        // BuildKit's predefined BUILDKIT_CACHE_MOUNT_NS argument is applied to
        // every RUN --mount=type=cache ID. Scope it by project, environment,
        // and checked-out ref so unrelated tenants and preview branches cannot
        // read or poison each other's writable compiler/package caches.
        let buildkit_cache_namespace =
            self.buildkit_cache_namespace_for(project, environment, deployment);

        // Inject SENTRY_RELEASE so the SDK tags events with the correct release version.
        // This must match the release used for source map uploads.
        if let Some(ref commit_sha) = deployment.commit_sha {
            if !env_vars.contains_key("SENTRY_RELEASE") {
                env_vars.insert("SENTRY_RELEASE".to_string(), commit_sha.clone());
                public_values.record("SENTRY_RELEASE", commit_sha.clone());
            }
        }

        // Inject Sentry source map upload env vars so `@sentry/nextjs` (and other Sentry
        // build plugins) automatically upload source maps to Temps during the build.
        // This makes migration from Sentry zero-config — users don't need to change anything.
        //
        // Docker builds use networkmode "host" (BuildKit) so the container can reach the
        // Temps server. Auth uses deployment tokens (dt_*) validated via the Sentry-compat API.
        //
        // The URL, organization and project are public; a value a project
        // variable already set keeps whatever classification it had.
        // SENTRY_AUTH_TOKEN is the deployment token and stays unrecorded.
        if let Some(api_url) = env_vars.get("TEMPS_API_URL").cloned() {
            let sentry_url = api_url.trim_end_matches("/api").to_string();
            if !env_vars.contains_key("SENTRY_URL") {
                public_values.record("SENTRY_URL", sentry_url.clone());
                env_vars.insert("SENTRY_URL".to_string(), sentry_url);
            }
        }
        // Only a token with `source_maps:write` can upload source maps; another
        // would be refused, so it is not offered (a SENTRY_AUTH_TOKEN the
        // project set is kept either way).
        if token_uploads_source_maps {
            if let Some(api_token) = env_vars.get("TEMPS_API_TOKEN").cloned() {
                env_vars
                    .entry("SENTRY_AUTH_TOKEN".to_string())
                    .or_insert(api_token);
            }
        }
        for (name, value) in [
            ("SENTRY_ORG", "default".to_string()),
            ("SENTRY_PROJECT", project.slug.clone()),
        ] {
            if !env_vars.contains_key(name) {
                public_values.record(name, value.clone());
                env_vars.insert(name.to_string(), value);
            }
        }

        // Check if git info is available
        let has_git_info = !project.repo_owner.is_empty() && !project.repo_name.is_empty();
        let is_uploaded_source = source_job_id == "prepare_source_bundle";

        // Job 1: Download repository (only if git info is available)
        if let Some(archive_path) = source_bundle_path {
            jobs.push(JobDefinition {
                job_id: source_job_id.to_string(),
                job_type: "PrepareSourceBundleJob".to_string(),
                name: "Prepare Uploaded Source".to_string(),
                description: Some("Securely extract uploaded source code".to_string()),
                dependencies: vec![],
                job_config: Some(serde_json::json!({ "archive_path": archive_path })),
                required_for_completion: true,
            });
        } else if has_git_info {
            // Determine which branch/commit to use for this deployment
            // Priority: deployment.branch_ref > deployment.commit_sha > project.main_branch
            let branch_or_commit = deployment
                .branch_ref
                .as_ref()
                .or(deployment.commit_sha.as_ref())
                .unwrap_or(&project.main_branch);

            debug!(
                "📌 Using branch/commit for deployment: {}",
                branch_or_commit
            );

            jobs.push(JobDefinition {
                job_id: "download_repo".to_string(),
                job_type: "DownloadRepoJob".to_string(),
                name: "Download Repository".to_string(),
                description: Some("Download source code from git repository".to_string()),
                dependencies: vec![],
                job_config: Some(serde_json::json!({
                    "branch_ref": branch_or_commit,
                    "tag_ref": deployment.tag_ref,
                    "commit_sha": deployment.commit_sha,
                    "repo_owner": project.repo_owner,
                    "repo_name": project.repo_name,
                    "git_provider_connection_id": project.git_provider_connection_id,
                    "git_url": project.git_url,
                    "is_public_repo": project.is_public_repo,
                    "directory": project.directory,
                    "pull_only_root_directory": project.pull_only_root_directory
                })),
                required_for_completion: true, // Core deployment job
            });
        } else {
            debug!("Skipping download_repo job - no git info available");
        }

        // Check if this preset supports static deployment using temps-presets
        // Get the preset instance and check if it has a static output directory
        let runtime_slug =
            temps_presets::runtime_slug(project.preset, project.preset_config.as_ref());
        let preset_instance =
            temps_presets::get_preset_for_storage(project.preset, project.preset_config.as_ref())?;
        let static_output_dir = preset_instance.as_ref().and_then(|p| p.static_output_dir());

        debug!(
            "Preset {} static output directory: {:?}",
            runtime_slug, static_output_dir
        );

        // Job 2: Build container image (skip for static deployments)
        // The BuildImageJob will generate Dockerfile from preset if it doesn't exist
        // Depends on download_repo only if git info is available
        let build_dependencies = if has_git_info || source_job_id == "prepare_source_bundle" {
            vec![source_job_id.to_string()]
        } else {
            vec![]
        };

        // Presets that have nothing to build (a plain static site: no
        // package.json, no build tool) skip Docker/autopack entirely — a
        // single job deploys straight from the downloaded checkout. Building
        // an image just to immediately discard it (or, worse, run it as a
        // long-lived container purely to serve files) is pure overhead for
        // content with zero compile step.
        let needs_container_build = preset_instance
            .as_ref()
            .map(|preset| preset.needs_container_build())
            .unwrap_or(true);

        // Determine deployment strategy: source-only, static (build + extract), or Container
        let deploy_job_id = if !needs_container_build {
            debug!(
                "📄 Using source-only static deployment for preset {} (no build step)",
                project.preset
            );

            jobs.push(JobDefinition {
                job_id: "deploy_static".to_string(),
                job_type: "DeployStaticFromSourceJob".to_string(),
                name: "Deploy Static Files".to_string(),
                description: Some(
                    "Deploy static files directly from the repository — no build, no container"
                        .to_string(),
                ),
                dependencies: build_dependencies.clone(),
                job_config: Some(serde_json::json!({
                    "directory": project.directory,
                    "project_slug": project.slug,
                    "environment_slug": environment.slug,
                    "deployment_slug": deployment.slug
                })),
                required_for_completion: true,
            });

            "deploy_static".to_string()
        } else if let Some(output_dir) = static_output_dir {
            // Static deployment path: BuildImageJob + DeployStaticJob
            debug!("📦 Using static deployment for preset {}", project.preset);
            debug!("📂 Static output directory: {}", output_dir);

            // Build args contain every resolved environment value, including
            // secrets. Keep the static-deployment path aligned with container
            // deployments: store only an encrypted envelope plus a plaintext
            // key index for diagnostics.
            let mut build_args_map: std::collections::HashMap<String, String> = env_vars
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            build_args_map.insert(
                BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG.to_string(),
                buildkit_cache_namespace.clone(),
            );

            // Parse preset_config if present (for Dockerfile preset)
            let mut dockerfile_path = "Dockerfile".to_string();
            let mut build_context = project.directory.clone();

            if let Some(temps_entities::preset::PresetConfig::Dockerfile(dockerfile_config)) =
                &project.preset_config
            {
                if let Some(custom_dockerfile) = &dockerfile_config.dockerfile_path {
                    dockerfile_path = custom_dockerfile.clone();
                }
                if let Some(custom_context) = &dockerfile_config.build_context {
                    build_context = custom_context.clone();
                }
            }

            let mut build_job_config = serde_json::json!({
                "dockerfile_path": dockerfile_path,
                "build_context": build_context,
            });
            if let Some(obj) = build_job_config.as_object_mut() {
                self.seal_sensitive_field(obj, deployment, "build_args", &build_args_map)?;
                obj.insert(
                    WORKER_BUILD_ARG_KEYS_FIELD.to_string(),
                    serde_json::json!(public_values.worker_build_arg_keys(&build_args_map)),
                );
            }

            // Job 2: Build image (for static deployments, this builds the static files inside container)
            jobs.push(JobDefinition {
                job_id: "build_image".to_string(),
                job_type: "BuildImageJob".to_string(),
                name: "Build Container Image".to_string(),
                description: Some("Build Docker image and compile static files".to_string()),
                dependencies: build_dependencies.clone(),
                job_config: Some(build_job_config),
                required_for_completion: true,
            });

            // Job 3: Deploy static files (extracts from built image and deploys to filesystem)
            jobs.push(JobDefinition {
                job_id: "deploy_static".to_string(),
                job_type: "DeployStaticJob".to_string(),
                name: "Deploy Static Files".to_string(),
                description: Some("Extract and deploy static files from container".to_string()),
                dependencies: vec!["build_image".to_string()],
                job_config: Some(serde_json::json!({
                    "static_output_dir": output_dir,  // Path inside container (e.g., "/app/dist")
                    "project_slug": project.slug,
                    "environment_slug": environment.slug,
                    "deployment_slug": deployment.slug
                })),
                required_for_completion: true,
            });

            // Persist static assets to CAS for stale-chunk fallback
            let search_paths_for_static_chunks: Vec<String> = match project.preset {
                temps_entities::preset::Preset::Vite => vec!["dist/assets".to_string()],
                _ => vec!["dist".to_string(), "build/static".to_string()],
            };

            let path_rewrites_for_static_chunks: Vec<(String, String)> = match project.preset {
                temps_entities::preset::Preset::Vite => {
                    vec![("dist/".to_string(), String::new())]
                }
                _ => vec![
                    ("dist/".to_string(), String::new()),
                    ("build/".to_string(), String::new()),
                ],
            };

            jobs.push(JobDefinition {
                job_id: "persist_static_assets".to_string(),
                job_type: "PersistStaticAssetsJob".to_string(),
                name: "Persist Static Assets".to_string(),
                description: Some(
                    "Extract and deduplicate static assets for stale-chunk fallback".to_string(),
                ),
                dependencies: vec!["build_image".to_string()],
                job_config: Some(serde_json::json!({
                    "deployment_id": deployment.id,
                    "deployment_slug": deployment.slug,
                    "project_id": project.id,
                    "environment_id": deployment.environment_id,
                    "search_paths": search_paths_for_static_chunks,
                    "path_rewrites": path_rewrites_for_static_chunks,
                })),
                required_for_completion: false,
            });

            "deploy_static".to_string()
        } else {
            // Container deployment path: BuildImageJob + DeployImageJob
            debug!(
                "🐳 Using container deployment for preset {}",
                project.preset
            );

            // Build args are derived from env vars and would otherwise be
            // stored in plaintext under `build_args` in job_config. Seal the
            // whole map under `build_args_encrypted` instead so an operator
            // dumping `deployment_jobs.job_config` for debugging never sees
            // an env-var value they shouldn't.
            let mut build_args_map: std::collections::HashMap<String, String> = env_vars
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            build_args_map.insert(
                BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG.to_string(),
                buildkit_cache_namespace,
            );

            // Parse preset_config if present (for Dockerfile preset)
            let mut dockerfile_path = "Dockerfile".to_string();
            let mut build_context = project.directory.clone();

            if let Some(temps_entities::preset::PresetConfig::Dockerfile(dockerfile_config)) =
                &project.preset_config
            {
                if let Some(custom_dockerfile) = &dockerfile_config.dockerfile_path {
                    dockerfile_path = custom_dockerfile.clone();
                }
                if let Some(custom_context) = &dockerfile_config.build_context {
                    build_context = custom_context.clone();
                }
            }

            let mut build_job_config = serde_json::json!({
                "dockerfile_path": dockerfile_path,
                "build_context": build_context,
            });
            if let Some(obj) = build_job_config.as_object_mut() {
                self.seal_sensitive_field(obj, deployment, "build_args", &build_args_map)?;
                obj.insert(
                    WORKER_BUILD_ARG_KEYS_FIELD.to_string(),
                    serde_json::json!(public_values.worker_build_arg_keys(&build_args_map)),
                );
            }

            jobs.push(JobDefinition {
                job_id: "build_image".to_string(),
                job_type: "BuildImageJob".to_string(),
                name: "Build Container Image".to_string(),
                description: Some("Build Docker image from source code".to_string()),
                dependencies: build_dependencies.clone(),
                job_config: Some(build_job_config),
                required_for_completion: true,
            });

            // Deploy container
            let image_name = format!("temps-{}:{}", project.slug, deployment.id);
            let exposed_port = self
                .resolve_exposed_port(environment, project, Some(&image_name))
                .await;
            let configured_port =
                super::port_resolver::configured_port_override(environment, project);

            debug!(
                "📡 Container will expose port {} (image: {})",
                exposed_port, image_name
            );

            // A replica on the control plane reaches a linked service on a
            // worker by its internal DNS name, not its container name.
            let mut deploy_env_vars = control_plane_deploy_variables(&remote_env_plan, &env_vars);
            deploy_env_vars.insert("PORT".to_string(), exposed_port.to_string());

            let remote_deploy_env_vars = remote_env_plan.variables.as_ref().map(|rv| {
                let mut remote = rv.clone();
                remote.insert("PORT".to_string(), exposed_port.to_string());
                remote
            });

            // The same count the deploy job and a node drain resolve.
            let replicas = crate::services::placement_settings::PlacementSettings::resolve(
                environment.deployment_config.as_ref(),
                project.deployment_config.as_ref(),
            )
            .replicas
            .unwrap_or(1);

            debug!("🔢 Planning deployment with {} replicas", replicas);

            let mut job_config = serde_json::json!({
                "port": exposed_port,
                "configured_port": configured_port,
                "replicas": replicas,
                "image_name": image_name
            });
            if let Some(obj) = job_config.as_object_mut() {
                // Seal env vars, remote env vars, and secret-file contents.
                // None of these end up in `job_config` in plaintext anymore;
                // the executor pulls them back through `read_sealed`.
                self.seal_sensitive_field(
                    obj,
                    deployment,
                    "environment_variables",
                    &deploy_env_vars,
                )?;

                if let Some(ref remote_vars) = remote_deploy_env_vars {
                    info!(
                        "Sealing remote_environment_variables in job config ({} keys)",
                        remote_vars.len()
                    );
                    self.seal_sensitive_field(
                        obj,
                        deployment,
                        "remote_environment_variables",
                        remote_vars,
                    )?;
                } else {
                    info!("No remote_environment_variables to store (single-node mode or no active nodes)");
                }

                if !secrets.is_empty() {
                    info!(
                        "Sealing {} secret file(s) in deploy job config",
                        secrets.len()
                    );
                    self.seal_sensitive_field(obj, deployment, "secrets", &secrets)?;
                }

                // Carries no credentials — service names and operator
                // guidance only — so it rides in plaintext. The deploy job
                // raises it as a hard failure iff a replica really lands on
                // a node that cannot reach these services.
                insert_cross_node_blockers(obj, &remote_env_plan.blockers)?;
                // Host names only, no credentials.
                insert_cluster_dns_hosts(obj, &remote_env_plan.cluster_dns_hosts)?;
                insert_secret_variables(obj, &secret_names);
            }

            jobs.push(JobDefinition {
                job_id: "deploy_container".to_string(),
                job_type: "DeployImageJob".to_string(),
                name: "Deploy Container".to_string(),
                description: Some("Deploy the built container image".to_string()),
                dependencies: vec!["build_image".to_string()],
                job_config: Some(job_config),
                required_for_completion: true,
            });

            // Persist static assets to CAS for stale-chunk fallback.
            // Only for frontend presets that produce hashed static assets.
            #[allow(clippy::type_complexity)]
            let static_asset_config: Option<(Vec<String>, Vec<(String, String)>)> =
                match project.preset {
                    temps_entities::preset::Preset::NextJs => Some((
                        vec![".next/static".to_string()],
                        vec![(".next".to_string(), "_next".to_string())],
                    )),
                    temps_entities::preset::Preset::Vite
                    | temps_entities::preset::Preset::Rsbuild => Some((
                        vec!["dist/assets".to_string()],
                        vec![("dist/".to_string(), String::new())],
                    )),
                    temps_entities::preset::Preset::Nuxt => Some((
                        vec![".output/public/_nuxt".to_string()],
                        vec![(".output/public/".to_string(), String::new())],
                    )),
                    temps_entities::preset::Preset::Remix
                    | temps_entities::preset::Preset::Astro
                    | temps_entities::preset::Preset::SvelteKit
                    | temps_entities::preset::Preset::SolidStart => Some((
                        vec!["build/static".to_string(), "dist/assets".to_string()],
                        vec![
                            ("build/".to_string(), String::new()),
                            ("dist/".to_string(), String::new()),
                        ],
                    )),
                    // Dockerfile and backend presets don't produce predictable static assets.
                    // Users who want stale-chunk fallback should pick a frontend preset.
                    _ => None,
                };

            if let Some((search_paths, path_rewrites)) = static_asset_config {
                jobs.push(JobDefinition {
                    job_id: "persist_static_assets".to_string(),
                    job_type: "PersistStaticAssetsJob".to_string(),
                    name: "Persist Static Assets".to_string(),
                    description: Some(
                        "Extract and deduplicate static assets for stale-chunk fallback"
                            .to_string(),
                    ),
                    dependencies: vec!["build_image".to_string()],
                    job_config: Some(serde_json::json!({
                        "deployment_id": deployment.id,
                        "deployment_slug": deployment.slug,
                        "project_id": project.id,
                        "environment_id": deployment.environment_id,
                        "search_paths": search_paths,
                        "path_rewrites": path_rewrites,
                    })),
                    required_for_completion: false,
                });
            }

            "deploy_container".to_string()
        };

        // mark_deployment_complete depends only on the deploy job
        let complete_dependencies = vec![deploy_job_id];

        // Mark deployment as complete
        jobs.push(JobDefinition {
            job_id: "mark_deployment_complete".to_string(),
            job_type: "MarkDeploymentCompleteJob".to_string(),
            name: "Mark Deployment Complete".to_string(),
            description: Some(
                "Mark deployment as complete and update environment routing".to_string(),
            ),
            dependencies: complete_dependencies,
            job_config: Some(serde_json::json!({
                "deployment_id": deployment.id
            })),
            required_for_completion: true, // Critical job - ensures deployment is marked complete
        });
        debug!("Added mark_deployment_complete job as barrier between core and optional jobs");

        // Job 5: Configure cron jobs and metric alert rules from .temps.yaml.
        // Both read the file from the source tree the source job produced
        // (a git checkout, or the extracted upload for a Drop deployment), so
        // they are planned whenever there is a source tree to read.
        // They run AFTER deployment is marked complete (via mark_deployment_complete job)
        // NOT required for deployment completion - if they fail, deployment still succeeds
        if has_git_info || is_uploaded_source {
            jobs.push(JobDefinition {
                job_id: "deployment_workflows".into(),
                job_type: "DeploymentWorkflowsJob".into(),
                name: "Start Deployment Workflows".into(),
                description: Some(
                    "Start deploymentWorkflows from .temps.yaml; retries reuse run IDs".into(),
                ),
                dependencies: vec!["mark_deployment_complete".into()],
                job_config: Some(serde_json::json!({"download_job_id":source_job_id})),
                required_for_completion: false,
            });
            jobs.push(JobDefinition {
                job_id: "configure_crons".to_string(),
                job_type: "ConfigureCronsJob".to_string(),
                name: "Configure Cron Jobs".to_string(),
                description: Some("Configure scheduled cron jobs from .temps.yaml".to_string()),
                // Depends on mark_deployment_complete - ensures deployment is live before configuring crons
                dependencies: vec!["mark_deployment_complete".to_string()],
                job_config: Some(serde_json::json!({
                    "project_id": project.id,
                    "environment_id": deployment.environment_id,
                    "download_job_id": source_job_id
                })),
                required_for_completion: false, // Post-deployment job - not required for deployment success
            });
            debug!(
                "Added configure_crons job to workflow (runs after deployment is marked complete)"
            );

            // Job: Reconcile metric alert rules from .temps.yaml alerts: section.
            // Runs in parallel with configure_crons, after deployment is complete.
            // NOT required for deployment completion.
            jobs.push(JobDefinition {
                job_id: "configure_metric_alerts".to_string(),
                job_type: "ConfigureMetricAlertsJob".to_string(),
                name: "Configure Metric Alerts".to_string(),
                description: Some(
                    "Reconcile metric alert rules from .temps.yaml with the database".to_string(),
                ),
                dependencies: vec!["mark_deployment_complete".to_string()],
                job_config: Some(serde_json::json!({
                    "project_id": project.id,
                    "environment_id": deployment.environment_id,
                    "download_job_id": source_job_id
                })),
                required_for_completion: false,
            });
            debug!(
                "Added configure_metric_alerts job to workflow (runs after deployment is marked complete)"
            );
        } else {
            debug!("Skipping configure_crons job - no source tree to read .temps.yaml from");
        }

        // Agent definitions come from `.temps/agents/*.yaml` of a git
        // repository; uploaded sources do not sync them.
        if has_git_info {
            // Job: Sync agent definitions from .temps/agents/*.yaml
            // Runs in parallel with configure_crons, after deployment is complete
            jobs.push(JobDefinition {
                job_id: "configure_agents".to_string(),
                job_type: "ConfigureAgentsJob".to_string(),
                name: "Configure Agents".to_string(),
                description: Some("Sync agent definitions from .temps/agents/*.yaml".to_string()),
                dependencies: vec!["mark_deployment_complete".to_string()],
                job_config: Some(serde_json::json!({
                    "project_id": project.id,
                    "download_job_id": source_job_id
                })),
                required_for_completion: false,
            });
            debug!(
                "Added configure_agents job to workflow (runs after deployment is marked complete)"
            );
        }

        // Job 6: Take screenshot (only if screenshots are enabled in config)
        // This runs in parallel with configure_crons AFTER deployment is marked complete
        // NOT required for deployment completion - if it fails, deployment still succeeds
        let screenshots_enabled = self.config_service.is_screenshots_enabled().await;
        if screenshots_enabled {
            jobs.push(JobDefinition {
                job_id: "take_screenshot".to_string(),
                job_type: "TakeScreenshotJob".to_string(),
                name: "Take Screenshot".to_string(),
                description: Some("Capture screenshot of deployed application".to_string()),
                // Depends on mark_deployment_complete - ensures deployment is LIVE before taking screenshot
                dependencies: vec!["mark_deployment_complete".to_string()],
                job_config: Some(serde_json::json!({
                    "deployment_id": deployment.id
                })),
                required_for_completion: false, // Post-deployment job - not required for deployment success
            });
            debug!("Added take_screenshot job to workflow (screenshot service will be injected by plugin system)");
        } else {
            debug!("Skipping screenshot job - screenshots are disabled in config");
        }

        // Job 7: Scan for vulnerabilities (only if git info is available AND a
        // container image was actually built — a source-only static deployment
        // has no image to scan)
        // This runs in parallel with other post-deployment jobs AFTER deployment is marked complete
        // NOT required for deployment completion - if it fails, deployment still succeeds
        if has_git_info && needs_container_build && project.vulnerability_scanning_enabled {
            jobs.push(JobDefinition {
                job_id: "scan_vulnerabilities".to_string(),
                job_type: "ScanVulnerabilitiesJob".to_string(),
                name: "Scan Vulnerabilities".to_string(),
                description: Some("Scan Docker image for security vulnerabilities".to_string()),
                // Depends on mark_deployment_complete - ensures deployment is LIVE before scanning
                // The image is available from build_image (stored in registry) but we scan after deployment
                dependencies: vec!["mark_deployment_complete".to_string()],
                job_config: Some(serde_json::json!({
                    "deployment_id": deployment.id,
                    "project_id": project.id,
                    "environment_id": deployment.environment_id,
                    "branch": deployment.branch_ref,
                    "commit_hash": deployment.commit_sha,
                    "download_job_id": source_job_id,
                    "build_job_id": "build_image"
                })),
                required_for_completion: false, // Post-deployment job - not required for deployment success
            });
            debug!(
                "Added scan_vulnerabilities job to workflow (runs after deployment is marked complete)"
            );
        } else if !project.vulnerability_scanning_enabled {
            debug!(
                "Skipping vulnerability scan job - vulnerability scanning is disabled for project {}",
                project.id
            );
        } else {
            debug!("Skipping vulnerability scan job - no git info available");
        }

        // Job 8: Capture source maps (only for JS-based presets with git info)
        // Extracts .map files from the built image for error symbolication —
        // a source-only static deployment has no build output to extract from
        if has_git_info && needs_container_build {
            // Search paths are relative to the image's WORKDIR (detected at runtime).
            // The CaptureSourceMapsJob inspects the image to find the WORKDIR and
            // prepends it to these relative paths.
            let search_paths = match project.preset {
                temps_entities::preset::Preset::NextJs => {
                    vec![".next/static".to_string(), ".next/server".to_string()]
                }
                temps_entities::preset::Preset::Vite => vec!["dist/assets".to_string()],
                _ => vec!["dist".to_string(), "build/static".to_string()],
            };

            // Path rewrites: map container paths to browser-visible paths.
            // Next.js serves .next/static as /_next/static in the browser,
            // so we rewrite .next -> _next to match stack trace filenames.
            let path_rewrites: Vec<(String, String)> = match project.preset {
                temps_entities::preset::Preset::NextJs => {
                    vec![(".next".to_string(), "_next".to_string())]
                }
                _ => vec![],
            };

            // Use commit SHA as release version (matches SENTRY_RELEASE env var)
            let release = deployment
                .commit_sha
                .clone()
                .unwrap_or_else(|| format!("deploy-{}", deployment.id));

            jobs.push(JobDefinition {
                job_id: "capture_source_maps".to_string(),
                job_type: "CaptureSourceMapsJob".to_string(),
                name: "Capture Source Maps".to_string(),
                description: Some(
                    "Extract source maps from build output for error symbolication".to_string(),
                ),
                dependencies: vec!["mark_deployment_complete".to_string()],
                job_config: Some(serde_json::json!({
                    "deployment_id": deployment.id,
                    "project_id": project.id,
                    "release": release,
                    "build_job_id": "build_image",
                    "search_paths": search_paths,
                    "path_rewrites": path_rewrites,
                })),
                required_for_completion: false,
            });
            debug!(
                "Added capture_source_maps job to workflow (release: {})",
                release
            );
        }

        // Job 9: Capture source files (native symbolication — Go/Rust/etc.).
        // Uploads raw source from the git checkout so native stack frames show
        // source code. Opt-in per project, so it is only scheduled when the
        // project has enabled source context (no overhead for anyone else).
        if has_git_info && project.error_source_context_enabled {
            let release = deployment
                .commit_sha
                .clone()
                .unwrap_or_else(|| format!("deploy-{}", deployment.id));

            jobs.push(JobDefinition {
                job_id: "capture_source_files".to_string(),
                job_type: "CaptureSourceFilesJob".to_string(),
                name: "Capture Source Files".to_string(),
                description: Some(
                    "Upload application source from the checkout for native error symbolication"
                        .to_string(),
                ),
                dependencies: vec!["mark_deployment_complete".to_string()],
                job_config: Some(serde_json::json!({
                    "project_id": project.id,
                    "release": release,
                    "download_job_id": source_job_id,
                    "build_job_id": "build_image",
                    // None = default to the Docker build context; a set value
                    // (or .temps.yaml sourceContext.root) overrides it.
                    "error_source_root": project.error_source_root,
                    "extensions": [
                        "go", "rs", "py", "rb", "js", "jsx", "ts", "tsx", "java", "kt",
                        "c", "h", "cpp", "cc", "hpp", "cs", "php", "swift", "scala", "ex", "exs",
                    ],
                })),
                required_for_completion: false,
            });
            debug!(
                "Added capture_source_files job to workflow (release: {})",
                release
            );
        }

        info!(
            "Planned {} jobs for Git-based project {}",
            jobs.len(),
            project.name
        );
        Ok(jobs)
    }

    /// Plan jobs for Docker Compose deployment
    /// DownloadRepoJob (if git) -> DeployComposeJob -> MarkDeploymentCompleteJob
    async fn plan_compose_deployment(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
        deployment: &deployments::Model,
        env_vars: std::collections::HashMap<String, String>,
        secrets: GatheredSecrets,
        buildkit_cache_namespace: String,
    ) -> anyhow::Result<Vec<JobDefinition>> {
        let mut jobs = Vec::new();

        let source_bundle_path = deployment
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.source_bundle_path.clone());

        // Check if git info is available
        let has_git_info = !project.repo_owner.is_empty() && !project.repo_name.is_empty();
        // Job 1: prepare either the uploaded archive or the Git checkout.
        if let Some(archive_path) = source_bundle_path {
            jobs.push(JobDefinition {
                job_id: "prepare_source_bundle".to_string(),
                job_type: "PrepareSourceBundleJob".to_string(),
                name: "Prepare Uploaded Source".to_string(),
                description: Some("Securely extract uploaded source code".to_string()),
                dependencies: vec![],
                job_config: Some(serde_json::json!({ "archive_path": archive_path })),
                required_for_completion: true,
            });
        } else if has_git_info {
            let branch_or_commit = deployment
                .branch_ref
                .as_ref()
                .or(deployment.commit_sha.as_ref())
                .unwrap_or(&project.main_branch);

            jobs.push(JobDefinition {
                job_id: "download_repo".to_string(),
                job_type: "DownloadRepoJob".to_string(),
                name: "Download Repository".to_string(),
                description: Some("Download source code from git repository".to_string()),
                dependencies: vec![],
                job_config: Some(serde_json::json!({
                    "branch_ref": branch_or_commit,
                    "tag_ref": deployment.tag_ref,
                    "commit_sha": deployment.commit_sha,
                    "repo_owner": project.repo_owner,
                    "repo_name": project.repo_name,
                    "git_provider_connection_id": project.git_provider_connection_id,
                    "git_url": project.git_url,
                    "is_public_repo": project.is_public_repo,
                    "directory": project.directory,
                    "pull_only_root_directory": project.pull_only_root_directory
                })),
                required_for_completion: true,
            });
        }

        // Get compose path from preset config
        let current_compose_path = project
            .preset_config
            .as_ref()
            .and_then(|pc| {
                if let temps_entities::preset::PresetConfig::DockerCompose(cfg) = pc {
                    cfg.compose_path.clone()
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "docker-compose.yml".to_string());
        // Job 2: Deploy Compose Stack (no build step)
        let deploy_dependencies = if deployment
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.source_bundle_path.as_ref())
            .is_some()
        {
            vec!["prepare_source_bundle".to_string()]
        } else if has_git_info {
            vec!["download_repo".to_string()]
        } else {
            vec![]
        };

        let mut compose_job_config = serde_json::json!({
            "compose_path": current_compose_path,
            "project_id": project.id,
            "environment_id": environment.id,
            "directory": project.directory,
        });
        if let Some(obj) = compose_job_config.as_object_mut() {
            self.seal_sensitive_field(obj, deployment, "environment_vars", &env_vars)?;
            // Sealed under its own field, never merged into `environment_vars`:
            // the compose executor mounts these as files so they stay out of
            // `docker inspect` and out of the generated env files.
            self.seal_sensitive_field(obj, deployment, "secrets", &secrets.values)?;
            // Service names are not sensitive, so they stay plaintext: an
            // operator dumping job_config can see which service was entitled
            // to which key without being able to read any value.
            obj.insert(
                "secret_compose_services".to_string(),
                serde_json::to_value(&secrets.compose_services)?,
            );
            let build_args = std::collections::HashMap::from([(
                BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG.to_string(),
                buildkit_cache_namespace,
            )]);
            self.seal_sensitive_field(obj, deployment, "build_args", &build_args)?;
        }

        jobs.push(JobDefinition {
            job_id: "deploy_compose".to_string(),
            job_type: "DeployComposeJob".to_string(),
            name: "Deploy Compose Stack".to_string(),
            description: Some("Pull images and start Docker Compose services".to_string()),
            dependencies: deploy_dependencies,
            job_config: Some(compose_job_config),
            required_for_completion: true,
        });

        // Job 3: Mark deployment complete
        jobs.push(JobDefinition {
            job_id: "mark_complete".to_string(),
            job_type: "MarkDeploymentCompleteJob".to_string(),
            name: "Finalize Deployment".to_string(),
            description: Some("Register containers and update routes".to_string()),
            dependencies: vec!["deploy_compose".to_string()],
            job_config: Some(serde_json::json!({
                "deployment_id": deployment.id
            })),
            required_for_completion: true,
        });

        // Job 4: Take screenshot (optional, runs after deployment is live)
        let screenshots_enabled = self.config_service.is_screenshots_enabled().await;
        if screenshots_enabled {
            jobs.push(JobDefinition {
                job_id: "take_screenshot".to_string(),
                job_type: "TakeScreenshotJob".to_string(),
                name: "Take Screenshot".to_string(),
                description: Some("Capture screenshot of deployed application".to_string()),
                dependencies: vec!["mark_complete".to_string()],
                job_config: Some(serde_json::json!({
                    "deployment_id": deployment.id
                })),
                required_for_completion: false,
            });
        }

        debug!(
            "Planned {} jobs for compose deployment of project '{}'",
            jobs.len(),
            project.name
        );

        Ok(jobs)
    }

    /// Plan jobs for external Docker image deployment
    /// For registry images: PullExternalImageJob -> DeployImageJob -> MarkDeploymentCompleteJob
    /// For uploaded images: VerifyLocalImageJob -> DeployImageJob -> MarkDeploymentCompleteJob
    async fn plan_docker_image_deployment(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
        deployment: &deployments::Model,
        variables: DeploymentVariables,
        remote_env_plan: RemoteEnvironmentPlan,
        secrets: std::collections::HashMap<String, String>,
    ) -> anyhow::Result<Vec<JobDefinition>> {
        // No build runs, so what only a build uses is of no use here.
        let DeploymentVariables {
            values: env_vars,
            secret_names,
            public: _,
            token_uploads_source_maps: _,
        } = variables;
        let mut jobs = Vec::new();

        // Get external image reference from deployment metadata
        let external_image_ref = deployment
            .metadata
            .as_ref()
            .and_then(|m| m.external_image_ref.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Docker image deployment requires external_image_ref in deployment metadata"
                )
            })?;

        // Check if this is a locally uploaded image (via docker save/load)
        let is_uploaded_locally = deployment
            .metadata
            .as_ref()
            .map(|m| m.image_uploaded_locally)
            .unwrap_or(false);

        let uploaded_image_id = deployment
            .metadata
            .as_ref()
            .and_then(|m| m.uploaded_image_id.clone());

        // The digest an earlier deployment of the same image resolved, when
        // this one repeats it on another node.
        let recorded_image = deployment
            .resolved_image
            .as_deref()
            .filter(|_| !is_uploaded_locally);

        info!(
            "📦 Planning Docker image deployment for project {} with image: {} (uploaded_locally: {})",
            project.name, external_image_ref, is_uploaded_locally
        );

        // Job 1: Either verify local image or pull from registry
        if is_uploaded_locally {
            // Image was uploaded via docker save/load - just verify it exists locally
            debug!(
                "Image was uploaded locally, using VerifyLocalImageJob instead of PullExternalImageJob"
            );
            jobs.push(JobDefinition {
                job_id: "verify_local_image".to_string(),
                job_type: "VerifyLocalImageJob".to_string(),
                name: "Verify Local Image".to_string(),
                description: Some(format!(
                    "Verify uploaded image exists locally: {}",
                    external_image_ref
                )),
                dependencies: vec![],
                job_config: Some(serde_json::json!({
                    "image_ref": external_image_ref,
                    "expected_image_id": uploaded_image_id,
                })),
                required_for_completion: true,
            });
        } else {
            // Image needs to be pulled from registry
            jobs.push(JobDefinition {
                job_id: "pull_external_image".to_string(),
                job_type: "PullExternalImageJob".to_string(),
                name: "Pull External Image".to_string(),
                description: Some(format!(
                    "Pull and verify external image: {}",
                    external_image_ref
                )),
                dependencies: vec![],
                job_config: Some(serde_json::json!({
                    "image_ref": external_image_ref,
                    "recorded_image": recorded_image,
                    "external_image_id": deployment.metadata.as_ref().and_then(|m| m.external_image_id),
                })),
                required_for_completion: true,
            });
        }

        // Job 2: Deploy container
        // Dependency is based on whether image was uploaded locally or needs to be pulled
        let image_job_dependency = if is_uploaded_locally {
            "verify_local_image".to_string()
        } else {
            "pull_external_image".to_string()
        };

        let exposed_port = self
            .resolve_exposed_port(environment, project, Some(&external_image_ref))
            .await;
        let configured_port = super::port_resolver::configured_port_override(environment, project);

        // Release identity for image deploys. Unlike git builds (which have a
        // commit SHA), an image deploy is pinned to an image tag/digest — that
        // IS the deployed artifact's identity. Inject it as SENTRY_RELEASE /
        // OTEL_SERVICE_VERSION so error events and traces are attributable to
        // the exact image, and so it can be used as the join key for source-map
        // / source-file uploads. Prefer an explicit commit SHA when present,
        // then the image tag, falling back to the full ref (e.g. a digest).
        // `or_insert` so a user-provided value always wins.
        let release_id = deployment
            .commit_sha
            .clone()
            .or_else(|| image_ref_release(&external_image_ref))
            .unwrap_or_else(|| external_image_ref.clone());

        // A replica on the control plane reaches a linked service on a
        // worker by its internal DNS name, not its container name.
        let mut deploy_env_vars = control_plane_deploy_variables(&remote_env_plan, &env_vars);
        deploy_env_vars.insert("PORT".to_string(), exposed_port.to_string());
        deploy_env_vars
            .entry("SENTRY_RELEASE".to_string())
            .or_insert_with(|| release_id.clone());
        deploy_env_vars
            .entry("OTEL_SERVICE_VERSION".to_string())
            .or_insert_with(|| release_id.clone());

        let remote_deploy_env_vars = remote_env_plan.variables.as_ref().map(|rv| {
            let mut remote = rv.clone();
            remote.insert("PORT".to_string(), exposed_port.to_string());
            remote
                .entry("SENTRY_RELEASE".to_string())
                .or_insert_with(|| release_id.clone());
            remote
                .entry("OTEL_SERVICE_VERSION".to_string())
                .or_insert_with(|| release_id.clone());
            remote
        });

        // The same count the deploy job and a node drain resolve.
        let replicas = crate::services::placement_settings::PlacementSettings::resolve(
            environment.deployment_config.as_ref(),
            project.deployment_config.as_ref(),
        )
        .replicas
        .unwrap_or(1);

        // `use_external_image` only means "deploy this tag, there is no build
        // job". Whether a remote worker can pull it is a separate question: an
        // uploaded image exists only in this control plane's Docker and must be
        // streamed to the worker, never pulled (see `DeployImageSource`).
        let image_source = if is_uploaded_locally {
            crate::jobs::DeployImageSource::ControlPlaneLocal
        } else {
            crate::jobs::DeployImageSource::Registry
        };
        let mut job_config = serde_json::json!({
            "port": exposed_port,
            "configured_port": configured_port,
            "replicas": replicas,
            "image_name": external_image_ref,
            "use_external_image": true,
            (crate::jobs::IMAGE_SOURCE_CONFIG_KEY): image_source.as_str(),
        });
        if let Some(obj) = job_config.as_object_mut() {
            self.seal_sensitive_field(obj, deployment, "environment_variables", &deploy_env_vars)?;

            if let Some(ref remote_vars) = remote_deploy_env_vars {
                info!(
                    "Sealing remote_environment_variables in docker image job config ({} keys)",
                    remote_vars.len()
                );
                self.seal_sensitive_field(
                    obj,
                    deployment,
                    "remote_environment_variables",
                    remote_vars,
                )?;
            } else {
                info!("No remote_environment_variables for docker image deployment");
            }

            if !secrets.is_empty() {
                info!(
                    "Sealing {} secret file(s) in docker image deploy job config",
                    secrets.len()
                );
                self.seal_sensitive_field(obj, deployment, "secrets", &secrets)?;
            }

            // See the git-deploy path: plaintext by design, enforced by the
            // deploy job only when the replica is actually scheduled remotely.
            insert_cross_node_blockers(obj, &remote_env_plan.blockers)?;
            insert_cluster_dns_hosts(obj, &remote_env_plan.cluster_dns_hosts)?;
            insert_secret_variables(obj, &secret_names);
        }

        jobs.push(JobDefinition {
            job_id: "deploy_container".to_string(),
            job_type: "DeployImageJob".to_string(),
            name: "Deploy Container".to_string(),
            description: Some("Deploy the external Docker image".to_string()),
            dependencies: vec![image_job_dependency],
            job_config: Some(job_config),
            required_for_completion: true,
        });

        // Job 3: Mark deployment complete
        jobs.push(JobDefinition {
            job_id: "mark_deployment_complete".to_string(),
            job_type: "MarkDeploymentCompleteJob".to_string(),
            name: "Mark Deployment Complete".to_string(),
            description: Some(
                "Mark deployment as complete and update environment routing".to_string(),
            ),
            dependencies: vec!["deploy_container".to_string()],
            job_config: Some(serde_json::json!({
                "deployment_id": deployment.id
            })),
            required_for_completion: true,
        });

        // Job 4: Take screenshot (optional)
        let screenshots_enabled = self.config_service.is_screenshots_enabled().await;
        if screenshots_enabled {
            jobs.push(JobDefinition {
                job_id: "take_screenshot".to_string(),
                job_type: "TakeScreenshotJob".to_string(),
                name: "Take Screenshot".to_string(),
                description: Some("Capture screenshot of deployed application".to_string()),
                dependencies: vec!["mark_deployment_complete".to_string()],
                job_config: Some(serde_json::json!({
                    "deployment_id": deployment.id
                })),
                required_for_completion: false,
            });
        }

        info!(
            "Planned {} jobs for Docker image deployment of project {}",
            jobs.len(),
            project.name
        );
        Ok(jobs)
    }

    /// Plan jobs for static bundle deployment
    /// DeployStaticBundleJob -> MarkDeploymentCompleteJob
    async fn plan_static_bundle_deployment(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
        deployment: &deployments::Model,
        _env_vars: std::collections::HashMap<String, String>,
    ) -> anyhow::Result<Vec<JobDefinition>> {
        let mut jobs = Vec::new();

        // Get static bundle path from deployment metadata
        let static_bundle_path = deployment
            .metadata
            .as_ref()
            .and_then(|m| m.static_bundle_path.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Static files deployment requires static_bundle_path in deployment metadata"
                )
            })?;

        info!(
            "📦 Planning static bundle deployment for project {} with bundle: {}",
            project.name, static_bundle_path
        );

        // Get content type from deployment metadata (for proper extraction)
        let content_type = deployment
            .metadata
            .as_ref()
            .and_then(|m| m.static_bundle_content_type.clone())
            .unwrap_or_default();

        // Job 1: Deploy static bundle (extract and deploy to filesystem)
        jobs.push(JobDefinition {
            job_id: "deploy_static_bundle".to_string(),
            job_type: "DeployStaticBundleJob".to_string(),
            name: "Deploy Static Bundle".to_string(),
            description: Some(format!(
                "Extract and deploy static files from bundle: {}",
                static_bundle_path
            )),
            dependencies: vec![],
            job_config: Some(serde_json::json!({
                "bundle_path": static_bundle_path,
                "content_type": content_type,
                "static_bundle_id": deployment.metadata.as_ref().and_then(|m| m.static_bundle_id),
                "project_slug": project.slug,
                "environment_slug": environment.slug,
                "deployment_slug": deployment.slug,
                "source_directory": project.directory,
            })),
            required_for_completion: true,
        });

        // Job 2: Mark deployment complete
        jobs.push(JobDefinition {
            job_id: "mark_deployment_complete".to_string(),
            job_type: "MarkDeploymentCompleteJob".to_string(),
            name: "Mark Deployment Complete".to_string(),
            description: Some(
                "Mark deployment as complete and update environment routing".to_string(),
            ),
            dependencies: vec!["deploy_static_bundle".to_string()],
            job_config: Some(serde_json::json!({
                "deployment_id": deployment.id
            })),
            required_for_completion: true,
        });

        // Job 3: Take screenshot (optional)
        let screenshots_enabled = self.config_service.is_screenshots_enabled().await;
        if screenshots_enabled {
            jobs.push(JobDefinition {
                job_id: "take_screenshot".to_string(),
                job_type: "TakeScreenshotJob".to_string(),
                name: "Take Screenshot".to_string(),
                description: Some("Capture screenshot of deployed application".to_string()),
                dependencies: vec!["mark_deployment_complete".to_string()],
                job_config: Some(serde_json::json!({
                    "deployment_id": deployment.id
                })),
                required_for_completion: false,
            });
        }

        info!(
            "Planned {} jobs for static bundle deployment of project {}",
            jobs.len(),
            project.name
        );
        Ok(jobs)
    }
}

/// Extract a release identifier (tag or digest) from a container image
/// reference. This is the deployed artifact's identity for image deploys —
/// used as SENTRY_RELEASE / OTEL_SERVICE_VERSION.
///
/// Handles the registry-port ambiguity: the tag separator is the LAST `:` and
/// only counts if it comes after the last `/` (so `registry:5000/app` has no
/// tag, but `registry:5000/app:v1` → `v1`). A `@sha256:...` digest is returned
/// whole. Returns `None` when the ref carries no explicit tag or digest.
fn image_ref_release(image_ref: &str) -> Option<String> {
    // Digest form: name@sha256:abcdef... — the digest is the identity.
    if let Some((_, digest)) = image_ref.split_once('@') {
        if !digest.is_empty() {
            return Some(digest.to_string());
        }
    }

    // Tag form: the tag is after the last ':', but only if that ':' is in the
    // final path segment (otherwise it's a registry host:port).
    let last_segment_start = image_ref.rfind('/').map(|i| i + 1).unwrap_or(0);
    let last_segment = &image_ref[last_segment_start..];
    if let Some((_, tag)) = last_segment.rsplit_once(':') {
        if !tag.is_empty() {
            return Some(tag.to_string());
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::linked_service_addresses::tests::{env_with_db_and_cache, link};

    /// A replica on a worker reaches the control plane through its private
    /// address, also when the deployment got the container-host name because
    /// no external URL is reachable; a reachable public URL is left alone.
    #[test]
    fn worker_replicas_reach_the_control_plane_through_its_private_address() {
        let mut variables = std::collections::HashMap::from([
            (
                "TEMPS_API_URL".to_string(),
                "http://host.docker.internal:8080/api".to_string(),
            ),
            (
                "OTEL_EXPORTER_OTLP_ENDPOINT".to_string(),
                "http://host.docker.internal:8080/api/otel".to_string(),
            ),
            (
                "SENTRY_DSN".to_string(),
                "http://key@host.docker.internal:8080/7".to_string(),
            ),
        ]);
        rewrite_control_plane_addresses_for_worker(&mut variables, "10.0.0.2");
        assert_eq!(variables["TEMPS_API_URL"], "http://10.0.0.2:8080/api");
        assert_eq!(
            variables["OTEL_EXPORTER_OTLP_ENDPOINT"],
            "http://10.0.0.2:8080/api/otel"
        );
        assert_eq!(variables["SENTRY_DSN"], "http://key@10.0.0.2:8080/7");

        let mut loopback = std::collections::HashMap::from([(
            "TEMPS_API_URL".to_string(),
            "http://localhost:8080/api".to_string(),
        )]);
        rewrite_control_plane_addresses_for_worker(&mut loopback, "10.0.0.2");
        assert_eq!(loopback["TEMPS_API_URL"], "http://10.0.0.2:8080/api");

        let mut public = std::collections::HashMap::from([
            (
                "TEMPS_API_URL".to_string(),
                "https://temps.example.test/api".to_string(),
            ),
            (
                "SENTRY_DSN".to_string(),
                "https://key@temps.example.test/7".to_string(),
            ),
        ]);
        let before = public.clone();
        rewrite_control_plane_addresses_for_worker(&mut public, "10.0.0.2");
        assert_eq!(public, before);
    }

    /// Only a host that is exactly a local-only name is rewritten: a public
    /// name that contains one is not, and a loopback server DSN goes to the
    /// control plane like the API URL does.
    #[test]
    fn worker_rewrites_match_the_whole_host_only() {
        let mut lookalikes = std::collections::HashMap::from([
            (
                "TEMPS_API_URL".to_string(),
                "https://localhost.example.com/api".to_string(),
            ),
            (
                "OTEL_EXPORTER_OTLP_ENDPOINT".to_string(),
                "https://host.docker.internal.example.test/api/otel".to_string(),
            ),
            (
                "SENTRY_DSN".to_string(),
                "https://localhost@errors.example.test/localhost/7".to_string(),
            ),
        ]);
        let before = lookalikes.clone();
        rewrite_control_plane_addresses_for_worker(&mut lookalikes, "10.0.0.2");
        assert_eq!(lookalikes, before);

        let mut local = std::collections::HashMap::from([
            (
                "TEMPS_API_URL".to_string(),
                "http://localhost:8080".to_string(),
            ),
            (
                "SENTRY_DSN".to_string(),
                "http://key@127.0.0.1:8080/7?x=localhost".to_string(),
            ),
        ]);
        rewrite_control_plane_addresses_for_worker(&mut local, "10.0.0.2");
        assert_eq!(local["TEMPS_API_URL"], "http://10.0.0.2:8080");
        assert_eq!(
            local["SENTRY_DSN"],
            "http://key@10.0.0.2:8080/7?x=localhost"
        );

        assert_eq!(with_private_host("not a url", "10.0.0.2"), None);
        // An IPv6 private address is bracketed, so the port stays a port.
        assert_eq!(
            with_private_host("http://localhost:8080/api", "fd00::2").as_deref(),
            Some("http://[fd00::2]:8080/api")
        );
        assert_eq!(
            with_private_host("http://key@localhost:8080/7", "[fd00::2]").as_deref(),
            Some("http://key@[fd00::2]:8080/7")
        );
        assert_eq!(
            with_private_host("http://LOCALHOST/", "10.0.0.2").as_deref(),
            Some("http://10.0.0.2/")
        );
    }
    use chrono::Utc;
    use sea_orm::Set;

    use temps_config::{ConfigService, ServerConfig};
    use temps_core::EncryptionService;
    use temps_entities::{preset::Preset, upstream_config::UpstreamList};
    use temps_test_utils::TestDatabase;

    /// A Git deployment adds `SENTRY_RELEASE` and the Sentry upload settings
    /// after the plan's snapshot: a control-plane replica must still get
    /// them, along with the linked service's rewritten host.
    #[test]
    fn control_plane_deploy_variables_keep_values_added_after_the_plan() {
        let local = env_with_db_and_cache();
        let addresses = plan_linked_service_addresses(
            &local,
            &[link(Some("orders-db.temps.local"), true)],
            true,
        );
        let plan = RemoteEnvironmentPlan {
            variables: Some(addresses.worker),
            control_plane_variables: Some(addresses.control_plane),
            blockers: addresses.blockers,
            cluster_dns_hosts: addresses.cluster_dns_hosts,
        };
        let mut env_vars = local;
        env_vars.insert("SENTRY_RELEASE".to_string(), "abc123".to_string());
        env_vars.insert("SENTRY_PROJECT".to_string(), "orders".to_string());

        let deploy = control_plane_deploy_variables(&plan, &env_vars);

        assert_eq!(deploy["SENTRY_RELEASE"], "abc123");
        assert_eq!(deploy["SENTRY_PROJECT"], "orders");
        assert_eq!(
            deploy["POSTGRES_URL"],
            "postgresql://app:pw@orders-db.temps.local:5432/orders"
        );
        assert_eq!(deploy.len(), env_vars.len());

        // Single node: no control-plane map, the variables are used as-is.
        assert_eq!(
            control_plane_deploy_variables(&RemoteEnvironmentPlan::default(), &env_vars),
            env_vars
        );
    }

    #[test]
    fn blocker_names_the_service_the_setting_and_the_fix() {
        let blocker = CrossNodeServiceBlocker::new(
            &link(Some("orders-db.temps.local"), true),
            temps_providers::CrossNodeBlockReason::ClusterDnsDisabled,
        );

        assert_eq!(blocker.service_id, 7);
        assert_eq!(blocker.fqdn.as_deref(), Some("orders-db.temps.local"));

        let described = blocker.describe();
        assert!(described.contains("orders-db"), "{described}");
        assert!(described.contains("id 7"), "{described}");
        assert!(described.contains("Cluster DNS is disabled"), "{described}");
        assert!(described.contains("Enable cluster DNS"), "{described}");
        assert_eq!(blocker.setup_path, "/settings/nodes#cluster-dns");
    }

    #[test]
    fn a_blocker_records_the_node_the_service_runs_on() {
        let mut on_worker = link(Some("orders-db.temps.local"), false);
        on_worker.node_id = Some(3);
        let blocker = CrossNodeServiceBlocker::new(
            &on_worker,
            temps_providers::CrossNodeBlockReason::DnsRecordMissing,
        );

        assert_eq!(blocker.node_id, Some(3));
        assert!(!blocker.blocks_replica_on(3));
        assert!(blocker.blocks_replica_on(4));
    }

    #[test]
    fn a_blocker_from_an_older_job_config_blocks_every_worker() {
        let value = serde_json::json!({
            "service_id": 7,
            "service_name": "orders-db",
            "fqdn": null,
            "detail": "d",
            "remedy": "r",
            "setup_path": "/storage/7"
        });
        let blocker: CrossNodeServiceBlocker =
            serde_json::from_value(value).expect("old configs still parse");

        assert_eq!(blocker.node_id, None);
        assert!(blocker.blocks_replica_on(1));
    }

    #[test]
    fn blockers_round_trip_through_the_job_config() {
        let blockers = vec![CrossNodeServiceBlocker::new(
            &link(Some("orders-db.temps.local"), false),
            temps_providers::CrossNodeBlockReason::DnsRecordMissing,
        )];

        let mut config = serde_json::Map::new();
        insert_cross_node_blockers(&mut config, &blockers).expect("serialize");

        let value = serde_json::Value::Object(config);
        assert_eq!(read_cross_node_blockers(&value), blockers);
    }

    #[test]
    fn no_blockers_means_no_job_config_key() {
        let mut config = serde_json::Map::new();
        insert_cross_node_blockers(&mut config, &[]).expect("serialize");

        assert!(
            !config.contains_key(CROSS_NODE_BLOCKERS_KEY),
            "an unblocked deployment's job config must be unchanged"
        );
        assert!(read_cross_node_blockers(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn malformed_blocker_config_degrades_to_no_blockers() {
        // A stale or hand-edited job config must not become an outage.
        let value = serde_json::json!({ CROSS_NODE_BLOCKERS_KEY: "not-a-list" });
        assert!(read_cross_node_blockers(&value).is_empty());
    }

    #[test]
    fn buildkit_cache_namespace_is_stable_and_opaque() {
        let encryption_service = create_test_encryption_service();

        let first =
            buildkit_cache_mount_namespace(encryption_service.as_ref(), 42, 7, "refs/heads/main");
        let second =
            buildkit_cache_mount_namespace(encryption_service.as_ref(), 42, 7, "refs/heads/main");

        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        assert!(first.chars().all(|character| character.is_ascii_hexdigit()));
        assert!(!first.contains("main"));
        assert!(!first.contains("42"));
    }

    #[test]
    fn buildkit_cache_namespace_isolates_tenants_and_refs() {
        let encryption_service = create_test_encryption_service();
        let namespace = |project_id, environment_id, cache_ref| {
            buildkit_cache_mount_namespace(
                encryption_service.as_ref(),
                project_id,
                environment_id,
                cache_ref,
            )
        };

        let baseline = namespace(42, 7, "refs/heads/main");
        assert_ne!(baseline, namespace(43, 7, "refs/heads/main"));
        assert_ne!(baseline, namespace(42, 8, "refs/heads/main"));
        assert_ne!(baseline, namespace(42, 7, "refs/heads/feature"));
    }

    #[test]
    fn image_ref_release_extracts_tag_digest_and_handles_registry_port() {
        // Simple tag.
        assert_eq!(
            image_ref_release("registry.gitlab.com/group/app:prod-7c3a1ac9"),
            Some("prod-7c3a1ac9".to_string())
        );
        // Registry with a port must NOT be mistaken for a tag.
        assert_eq!(image_ref_release("localhost:5000/app"), None);
        // Registry port AND a tag.
        assert_eq!(
            image_ref_release("localhost:5000/app:v1.2.3"),
            Some("v1.2.3".to_string())
        );
        // Digest form wins and is returned whole.
        assert_eq!(
            image_ref_release("registry.io/app@sha256:abc123"),
            Some("sha256:abc123".to_string())
        );
        // No tag / no digest.
        assert_eq!(image_ref_release("registry.io/app"), None);
        // Bare name with tag.
        assert_eq!(image_ref_release("app:latest"), Some("latest".to_string()));
    }

    fn create_test_config_service(db: Arc<DatabaseConnection>) -> Arc<ConfigService> {
        let server_config = Arc::new(
            ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgresql://test".to_string(),
                None,
                Some("127.0.0.1:8000".to_string()),
            )
            .unwrap(),
        );
        Arc::new(ConfigService::new(server_config, db))
    }

    fn create_test_dsn_service(
        db: Arc<DatabaseConnection>,
    ) -> Arc<temps_error_tracking::DSNService> {
        Arc::new(temps_error_tracking::DSNService::new(db))
    }

    fn create_test_external_service_manager(
        db: Arc<DatabaseConnection>,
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
            EncryptionService::new(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )
            .unwrap(),
        )
    }

    async fn create_test_project(
        db: &DatabaseConnection,
        preset: Preset,
    ) -> Result<
        (projects::Model, environments::Model, deployments::Model),
        Box<dyn std::error::Error>,
    > {
        // Create project
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            main_branch: Set("main".to_string()),
            git_provider_connection_id: Set(Some(1)),
            preset: Set(preset),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let project = project.insert(db).await?;
        // As a project from before the choice of API access: full access.
        temps_entities::project_deployment_api_access::Entity::delete_by_id(project.id)
            .exec(db)
            .await?;

        // Create environment
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("test.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("test.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let environment = environment.insert(db).await?;

        // Create deployment
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("test-deployment".to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let deployment = deployment.insert(db).await?;

        Ok((project, environment, deployment))
    }

    #[tokio::test]
    async fn dockerfile_planning_persists_startup_settings_across_replanning(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use sea_orm::PaginatorTrait;
        use temps_entities::preset::{ContainerRuntimeOverrides, DockerfileConfig, PresetConfig};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping startup snapshot test: {error}");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let db = test_db.connection_arc();
        let logs = tempfile::tempdir()?;
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(logs.path().to_path_buf())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            create_test_encryption_service(),
        );
        let (project, _, deployment) = create_test_project(db.as_ref(), Preset::Dockerfile).await?;
        let project_id = project.id;
        let approved_as = project.built_from();
        let startup = ContainerRuntimeOverrides {
            command: Some(vec!["python".into(), "-m".into(), "worker".into()]),
            entrypoint: Some(vec![]),
        };
        let mut update: projects::ActiveModel = project.into();
        update.preset_config = Set(Some(PresetConfig::Dockerfile(DockerfileConfig {
            runtime: startup.clone(),
            ..Default::default()
        })));
        update.update(db.as_ref()).await?;
        let caller = temps_core::docker_socket_grant::DeployCaller::Platform;
        // ADR-136: approved as the project was before that edit, it is not
        // planned at all. The jobs carry what they build, so this is the
        // last read that can tell.
        let refused = planner
            .create_cleared_deployment_jobs(
                deployment.id,
                caller,
                &temps_core::QueuedClearance::Approved {
                    request_id: 41,
                    built_from: approved_as,
                },
            )
            .await
            .expect_err("the project changed since it was approved");
        assert!(refused.to_string().contains("Approval request 41"));
        assert_eq!(
            deployment_jobs::Entity::find()
                .filter(deployment_jobs::Column::DeploymentId.eq(deployment.id))
                .count(db.as_ref())
                .await?,
            0
        );
        planner
            .create_deployment_jobs(deployment.id, caller)
            .await?;
        let stored = deployments::Entity::find_by_id(deployment.id)
            .one(db.as_ref())
            .await?
            .unwrap();
        assert_eq!(
            stored.metadata.as_ref().unwrap().runtime_overrides,
            Some(startup.clone())
        );

        // A later settings edit must not change the process a retry deploys.
        projects::ActiveModel {
            id: Set(project_id),
            preset_config: Set(Some(PresetConfig::Dockerfile(DockerfileConfig::default()))),
            ..Default::default()
        }
        .update(db.as_ref())
        .await?;
        deployment_jobs::Entity::delete_many()
            .filter(deployment_jobs::Column::DeploymentId.eq(deployment.id))
            .exec(db.as_ref())
            .await?;
        planner
            .create_deployment_jobs(deployment.id, caller)
            .await?;
        let retried = deployments::Entity::find_by_id(deployment.id)
            .one(db.as_ref())
            .await?
            .unwrap();
        assert_eq!(retried.metadata.unwrap().container_runtime(), startup);
        Ok(())
    }

    #[tokio::test]
    async fn test_generic_job_planning() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let log_service = Arc::new(LogService::new(std::env::temp_dir()));
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());
        let external_service_manager = create_test_external_service_manager(db.clone());
        let planner = WorkflowPlanner::new(
            db.clone(),
            log_service,
            external_service_manager,
            config_service,
            dsn_service,
            create_test_encryption_service(),
        );

        let (_project, _environment, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;

        // Should create 5 jobs: download_repo, build_image, deploy_container, mark_deployment_complete, configure_crons
        // Screenshots may or may not be included depending on config
        assert!(
            jobs.len() >= 5,
            "Expected at least 5 jobs, got {}",
            jobs.len()
        );

        let job_ids: Vec<String> = jobs.iter().map(|j| j.job_id.clone()).collect();
        assert!(job_ids.contains(&"download_repo".to_string()));
        assert!(job_ids.contains(&"build_image".to_string()));
        assert!(job_ids.contains(&"deploy_container".to_string()));
        assert!(job_ids.contains(&"mark_deployment_complete".to_string()));
        assert!(job_ids.contains(&"configure_crons".to_string()));

        // Check that all jobs are in pending state
        for job in &jobs {
            assert_eq!(job.status, JobStatus::Pending);
            assert!(job
                .log_id
                .contains(&format!("deployment-{}", deployment.id)));
        }

        Ok(())
    }

    /// Without a token the app cannot reach the API: its deployment's log says so,
    /// and none is stored that the right key could not read.
    #[tokio::test]
    async fn a_deployment_says_that_it_gets_no_token_while_the_key_does_not_fit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping deployment token log test: {error}");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let db = test_db.connection_arc();
        let logs = tempfile::tempdir()?;
        let log_service = Arc::new(LogService::new(logs.path().to_path_buf()));
        let encryption = create_test_encryption_service();
        let planner = WorkflowPlanner::new(
            db.clone(),
            log_service.clone(),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            encryption.clone(),
        );
        let (_project, _environment, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;
        let caller = temps_core::docker_socket_grant::DeployCaller::Platform;
        encryption.set_saves(temps_core::saves::Saves::OnlyMadeByTemps);

        let jobs = planner
            .create_deployment_jobs(deployment.id, caller)
            .await?;

        let said = log_service.get_structured_logs(&jobs[0].log_id).await?;
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(
            said[0].message,
            super::super::env_resolver::REFUSED_TOKEN_NOTICE
        );
        let tokens = temps_entities::deployment_tokens::Entity::find();
        assert!(tokens.one(db.as_ref()).await?.is_none());

        // Once the key fits, the next deployment has its token and says nothing.
        encryption.set_saves(temps_core::saves::Saves::OnRecord);
        deployment_jobs::Entity::delete_many()
            .exec(db.as_ref())
            .await?;
        std::fs::remove_file(logs.path().join(&jobs[0].log_id))?;
        let jobs = planner
            .create_deployment_jobs(deployment.id, caller)
            .await?;
        let said = log_service.get_structured_logs(&jobs[0].log_id).await?;
        assert!(said.is_empty(), "{said:?}");
        let tokens = temps_entities::deployment_tokens::Entity::find();
        assert!(tokens.one(db.as_ref()).await?.is_some());
        Ok(())
    }

    /// Project-wide variables reach a deployment whatever becomes of its token:
    /// refused, replaced, or set by the project itself for every environment.
    #[tokio::test]
    async fn project_wide_variables_reach_a_deployment_whatever_its_token_is(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_core::saves::Saves;
        use temps_entities::{deployment_tokens, env_vars};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping variables and token test: {error}");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let db = test_db.connection_arc();
        let encryption = create_test_encryption_service();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            encryption.clone(),
        );
        let (project, environment, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;
        let add_project_wide = |key: &str, value: &str| {
            let sealed = encryption.encrypt_string(value).unwrap();
            env_vars::ActiveModel {
                project_id: Set(project.id),
                key: Set(key.to_string()),
                value: Set(sealed),
                is_encrypted: Set(true),
                is_secret: Set(true),
                ..Default::default()
            }
            .insert(db.as_ref())
        };
        let gather = || {
            planner.gather_environment_variables(
                &project,
                &environment,
                &deployment,
                DeploymentTokenAccess::MintIfMissing,
            )
        };
        let wide = |gathered: &GatheredVariables| gathered.values.get("WIDE").cloned();
        let token = |gathered: &GatheredVariables| gathered.values.get("TEMPS_API_TOKEN").cloned();
        add_project_wide("WIDE", "wide").await?;

        // No token can be made: the variable is there, and the reason is said.
        encryption.set_saves(Saves::OnlyMadeByTemps);
        let refused = gather().await?;
        assert_eq!(wide(&refused).as_deref(), Some("wide"));
        assert_eq!(token(&refused), None);
        assert_eq!(
            refused.token_notice,
            Some(super::super::env_resolver::REFUSED_TOKEN_NOTICE)
        );

        // A token this key does not read is kept while another may, and replaced
        // once this one is on record. The variable is there both times.
        encryption.set_saves(Saves::Open);
        let first = token(&gather().await?).expect("the project gets a token");
        let stored = deployment_tokens::Entity::find()
            .one(db.as_ref())
            .await?
            .expect("the token is stored");
        let another_key = EncryptionService::new(&"ab".repeat(32))?;
        let mut unreadable: deployment_tokens::ActiveModel = stored.into();
        unreadable.encrypted_token = Set(Some(another_key.encrypt_string(&first)?));
        unreadable.update(db.as_ref()).await?;
        let kept = gather().await?;
        assert_eq!(wide(&kept).as_deref(), Some("wide"));
        assert_eq!(token(&kept), None);
        assert_eq!(
            kept.token_notice,
            Some(super::super::env_resolver::UNREADABLE_TOKEN_NOTICE)
        );
        let provider = Arc::new(encryption.local_key_provider());
        temps_config::data_keys::DataKeys::new(db.clone(), encryption.clone(), provider)
            .ensure_derivation_key()
            .await?;
        let replaced = gather().await?;
        let second = token(&replaced).expect("the token is replaced");
        assert_ne!(second, first);
        assert_eq!(wide(&replaced).as_deref(), Some("wide"));
        assert_eq!(replaced.token_notice, None);

        // A project-wide token of the project's own fills the gap, so there is
        // nothing to say.
        deployment_tokens::Entity::delete_many()
            .exec(db.as_ref())
            .await?;
        add_project_wide("TEMPS_API_TOKEN", "the project's own").await?;
        encryption.set_saves(Saves::OnlyMadeByTemps);
        let own = gather().await?;
        assert_eq!(token(&own).as_deref(), Some("the project's own"));
        assert_eq!(wide(&own).as_deref(), Some("wide"));
        assert_eq!(own.token_notice, None);
        Ok(())
    }

    #[tokio::test]
    async fn test_project_without_git_info() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let log_service = Arc::new(LogService::new(std::env::temp_dir()));
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());
        let external_service_manager = create_test_external_service_manager(db.clone());
        let planner = WorkflowPlanner::new(
            db.clone(),
            log_service,
            external_service_manager,
            config_service,
            dsn_service,
            create_test_encryption_service(),
        );

        // Create project without git info
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_owner: Set("".to_string()), // No git info
            repo_name: Set("".to_string()),
            main_branch: Set("main".to_string()),
            git_provider_connection_id: Set(None),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await?;

        // Create environment
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("test.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("test.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let environment = environment.insert(db.as_ref()).await?;

        // Create deployment
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("test-deployment".to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let deployment = deployment.insert(db.as_ref()).await?;

        // Should succeed and create only build_image, deploy_container, and mark_deployment_complete jobs
        // (no download_repo or configure_crons since git info is missing)
        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;
        assert!(
            jobs.len() >= 3,
            "Expected at least 3 jobs, got {}",
            jobs.len()
        );

        let job_ids: Vec<String> = jobs.iter().map(|j| j.job_id.clone()).collect();
        assert!(job_ids.contains(&"build_image".to_string()));
        assert!(job_ids.contains(&"deploy_container".to_string()));
        assert!(job_ids.contains(&"mark_deployment_complete".to_string()));
        // download_repo and configure_crons should NOT be present
        assert!(!job_ids.contains(&"download_repo".to_string()));
        assert!(!job_ids.contains(&"configure_crons".to_string()));

        Ok(())
    }

    #[tokio::test]
    async fn test_job_execution_order() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let log_service = Arc::new(LogService::new(std::env::temp_dir()));
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());
        let external_service_manager = create_test_external_service_manager(db.clone());
        let planner = WorkflowPlanner::new(
            db.clone(),
            log_service,
            external_service_manager,
            config_service,
            dsn_service,
            create_test_encryption_service(),
        );

        let (_project, _environment, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;

        // Verify execution order is set correctly
        for (index, job) in jobs.iter().enumerate() {
            assert_eq!(job.execution_order, Some(index as i32));
        }

        // Verify correct dependency order: download_repo -> build_image -> deploy_container -> mark_deployment_complete
        let job_order: Vec<String> = jobs.iter().map(|j| j.job_id.clone()).collect();
        let download_index = job_order.iter().position(|x| x == "download_repo").unwrap();
        let build_index = job_order.iter().position(|x| x == "build_image").unwrap();
        let deploy_index = job_order
            .iter()
            .position(|x| x == "deploy_container")
            .unwrap();
        let mark_complete_index = job_order
            .iter()
            .position(|x| x == "mark_deployment_complete")
            .unwrap();

        assert!(download_index < build_index);
        assert!(build_index < deploy_index);
        assert!(deploy_index < mark_complete_index);

        Ok(())
    }

    #[tokio::test]
    async fn test_job_dependencies() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let log_service = Arc::new(LogService::new(std::env::temp_dir()));
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());
        let external_service_manager = create_test_external_service_manager(db.clone());
        let planner = WorkflowPlanner::new(
            db.clone(),
            log_service,
            external_service_manager,
            config_service,
            dsn_service,
            create_test_encryption_service(),
        );

        let (_project, _environment, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;

        // Find specific jobs and check their dependencies
        let build_job = jobs.iter().find(|j| j.job_id == "build_image").unwrap();
        let deploy_job = jobs
            .iter()
            .find(|j| j.job_id == "deploy_container")
            .unwrap();

        // Check dependencies are stored correctly
        if let Some(build_deps) = &build_job.dependencies {
            let deps: Vec<String> = serde_json::from_value(build_deps.clone()).unwrap();
            assert!(deps.contains(&"download_repo".to_string()));
        }

        if let Some(deploy_deps) = &deploy_job.dependencies {
            let deps: Vec<String> = serde_json::from_value(deploy_deps.clone()).unwrap();
            assert!(deps.contains(&"build_image".to_string()));
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_job_configuration() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let encryption_service = create_test_encryption_service();
        let log_service = Arc::new(LogService::new(std::env::temp_dir()));
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());
        let external_service_manager = create_test_external_service_manager(db.clone());
        let planner = WorkflowPlanner::new(
            db.clone(),
            log_service,
            external_service_manager,
            config_service,
            dsn_service,
            encryption_service.clone(),
        );

        let (project, environment, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;

        // Check that jobs have proper configuration
        let build_job = jobs.iter().find(|j| j.job_id == "build_image").unwrap();
        assert!(build_job.job_config.is_some());

        if let Some(config) = &build_job.job_config {
            let config_obj: serde_json::Value = config.clone();
            assert!(
                config_obj.get("dockerfile_path").is_some(),
                "build_image config must expose dockerfile_path",
            );
            // Env-var-derived build args are sealed into `build_args_encrypted`
            // + a plaintext `build_args_keys` index (see `sensitive_envelope::write_sealed`).
            // The planner always injects a default `HOST=0.0.0.0` env var, so
            // the sealed fields are always written for projects without custom env vars too.
            assert!(
                config_obj.get("build_args_encrypted").is_some(),
                "build_image config must include sealed build_args_encrypted",
            );
            assert!(
                config_obj.get("build_args_keys").is_some(),
                "build_image config must include build_args_keys index",
            );
            let build_arg_keys = config_obj
                .get("build_args_keys")
                .and_then(|value| value.as_array())
                .expect("build_args_keys must be an array");
            assert!(
                build_arg_keys
                    .iter()
                    .any(|key| { key.as_str() == Some(BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG) }),
                "BuildKit cache namespace must be forwarded as a build arg",
            );
            // Plaintext `build_args` must NOT appear — that would leak env-var values.
            assert!(
                config_obj.get("build_args").is_none(),
                "plaintext build_args must not be present (envelope leak)",
            );
            let opened = crate::services::sensitive_envelope::read_sealed(
                config,
                Some(&encryption_service),
                "build_args",
            )?;
            let expected_namespace = buildkit_cache_mount_namespace(
                encryption_service.as_ref(),
                project.id,
                environment.id,
                &project.main_branch,
            );
            assert_eq!(
                opened
                    .get(BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG)
                    .map(String::as_str),
                Some(expected_namespace.as_str()),
                "planner must overwrite the reserved build arg with its HMAC namespace",
            );
        }

        let deploy_job = jobs
            .iter()
            .find(|j| j.job_id == "deploy_container")
            .unwrap();
        assert!(deploy_job.job_config.is_some());

        if let Some(config) = &deploy_job.job_config {
            let config_obj: serde_json::Value = config.clone();
            assert!(config_obj.get("port").is_some());
            assert!(config_obj.get("replicas").is_some());
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_static_build_args_are_sealed() -> Result<(), Box<dyn std::error::Error>> {
        const STATIC_SECRET: &str = "static-build-secret-must-not-leak";

        if std::env::var_os("TEMPS_TEST_DATABASE_URL").is_none()
            && !tokio::process::Command::new("docker")
                .arg("info")
                .output()
                .await
                .map(|output| output.status.success())
                .unwrap_or(false)
        {
            eprintln!("Docker unavailable; skipping static build-args sealing test");
            return Ok(());
        }
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let encryption_service = create_test_encryption_service();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            encryption_service.clone(),
        );

        let mut secrets = std::collections::HashMap::new();
        secrets.insert(
            "STATIC_DATABASE_PASSWORD".to_string(),
            STATIC_SECRET.to_string(),
        );
        let resolver: Arc<dyn temps_core::SecretsManagerResolver> =
            Arc::new(SucceedingSecretsResolver { secrets });
        *planner.secrets_resolver_handle().write().await = Some(resolver);

        let (project, environment, deployment) =
            create_test_project(db.as_ref(), Preset::Static).await?;
        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;
        let build_job = jobs
            .iter()
            .find(|job| job.job_id == "build_image")
            .expect("static deployment must include build_image");
        let config = build_job
            .job_config
            .as_ref()
            .expect("build_image must include job_config");

        assert!(
            config.get("build_args").is_none(),
            "static build args must never be persisted in plaintext",
        );
        assert!(config.get("build_args_encrypted").is_some());
        let build_arg_keys = config
            .get("build_args_keys")
            .and_then(serde_json::Value::as_array)
            .expect("static build args must include a plaintext key index");
        assert!(
            build_arg_keys
                .iter()
                .any(|key| key.as_str() == Some(BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG)),
            "static builds must receive the BuildKit cache namespace",
        );
        assert!(
            !config.to_string().contains(STATIC_SECRET),
            "sealed static job_config must not contain secret values",
        );

        let opened = crate::services::sensitive_envelope::read_sealed(
            config,
            Some(&encryption_service),
            "build_args",
        )?;
        assert_eq!(
            opened.get("STATIC_DATABASE_PASSWORD").map(String::as_str),
            Some(STATIC_SECRET),
            "executor must recover static build args from the sealed envelope",
        );
        let expected_namespace = buildkit_cache_mount_namespace(
            encryption_service.as_ref(),
            project.id,
            environment.id,
            &project.main_branch,
        );
        assert_eq!(
            opened
                .get(BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG)
                .map(String::as_str),
            Some(expected_namespace.as_str()),
        );

        Ok(())
    }

    #[tokio::test]
    async fn uploaded_source_compose_uses_bundle_and_project_location(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                eprintln!("Database unavailable; skipping uploaded Compose planner test: {error}");
                return Ok(());
            }
        };
        let db = test_db.connection_arc();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            create_test_encryption_service(),
        );
        let (project, _environment, deployment) =
            create_test_project(db.as_ref(), Preset::DockerCompose).await?;

        let mut project_update: projects::ActiveModel = project.into();
        project_update.source_type = Set(temps_entities::source_type::SourceType::UploadedSource);
        project_update.repo_owner = Set(String::new());
        project_update.repo_name = Set(String::new());
        project_update.git_provider_connection_id = Set(None);
        project_update.directory = Set("saved-root".to_string());
        project_update.preset_config =
            Set(Some(temps_entities::preset::PresetConfig::DockerCompose(
                temps_entities::preset::DockerComposeConfig {
                    compose_path: Some("stack/compose.yaml".to_string()),
                    ..Default::default()
                },
            )));
        project_update.update(db.as_ref()).await?;

        let mut deployment_update: deployments::ActiveModel = deployment.into();
        deployment_update.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
            source_bundle_path: Some("source-bundles/fixture.zip".to_string()),
            deployment_source_type: Some(temps_entities::source_type::SourceType::UploadedSource),
            ..Default::default()
        }));
        let deployment = deployment_update.update(db.as_ref()).await?;

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;
        let prepare = jobs
            .iter()
            .find(|job| job.job_id == "prepare_source_bundle")
            .expect("uploaded Compose must prepare its source archive");
        assert_eq!(prepare.job_type, "PrepareSourceBundleJob");
        assert_eq!(prepare.dependencies, None);
        assert_eq!(
            prepare
                .job_config
                .as_ref()
                .and_then(|config| config.get("archive_path"))
                .and_then(serde_json::Value::as_str),
            Some("source-bundles/fixture.zip")
        );

        let compose = jobs
            .iter()
            .find(|job| job.job_id == "deploy_compose")
            .expect("uploaded Compose must deploy the prepared stack");
        assert_eq!(compose.job_type, "DeployComposeJob");
        assert_eq!(
            compose.dependencies,
            Some(serde_json::json!(["prepare_source_bundle"]))
        );
        let compose_config = compose
            .job_config
            .as_ref()
            .expect("Compose job must include configuration");
        assert_eq!(
            compose_config
                .get("compose_path")
                .and_then(serde_json::Value::as_str),
            Some("stack/compose.yaml")
        );
        assert_eq!(
            compose_config
                .get("directory")
                .and_then(serde_json::Value::as_str),
            Some("saved-root")
        );

        Ok(())
    }

    /// Plan the jobs of an uploaded-source (Drop) deployment of `preset`.
    /// `None` when the test database (Docker) is unavailable.
    async fn plan_uploaded_source_jobs(
        preset: Preset,
    ) -> Result<Option<Vec<deployment_jobs::Model>>, Box<dyn std::error::Error>> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                eprintln!("Database unavailable; skipping uploaded-source planner test: {error}");
                return Ok(None);
            }
        };
        let db = test_db.connection_arc();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            create_test_encryption_service(),
        );
        let (project, _environment, deployment) = create_test_project(db.as_ref(), preset).await?;

        let mut project_update: projects::ActiveModel = project.into();
        project_update.source_type = Set(temps_entities::source_type::SourceType::UploadedSource);
        project_update.repo_owner = Set(String::new());
        project_update.repo_name = Set(String::new());
        project_update.git_provider_connection_id = Set(None);
        project_update.directory = Set(".".to_string());
        project_update.update(db.as_ref()).await?;

        let mut deployment_update: deployments::ActiveModel = deployment.into();
        deployment_update.metadata = Set(Some(temps_entities::deployments::DeploymentMetadata {
            source_bundle_path: Some("source-bundles/fixture.zip".to_string()),
            deployment_source_type: Some(temps_entities::source_type::SourceType::UploadedSource),
            ..Default::default()
        }));
        let deployment = deployment_update.update(db.as_ref()).await?;

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;
        Ok(Some(jobs))
    }

    fn planned_job<'a>(
        jobs: &'a [deployment_jobs::Model],
        id: &str,
    ) -> Option<&'a deployment_jobs::Model> {
        jobs.iter().find(|job| job.job_id == id)
    }

    fn assert_reads_temps_yaml_from(job: &deployment_jobs::Model, source_job: &str) {
        assert_eq!(
            job.dependencies,
            Some(serde_json::json!(["mark_deployment_complete"])),
            "{} must wait until the deployment is live",
            job.job_id
        );
        assert_eq!(
            job.job_config
                .as_ref()
                .and_then(|config| config.get("download_job_id"))
                .and_then(serde_json::Value::as_str),
            Some(source_job),
            "{} must read the tree {source_job} produced",
            job.job_id
        );
    }

    /// A Drop deployment has no git info, but its extracted bundle can carry a
    /// `.temps.yaml`; the cron and metric-alert jobs read it from there.
    #[tokio::test]
    async fn uploaded_source_deployment_plans_temps_yaml_jobs_from_the_bundle(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // A static site (no build) and a container app take different deploy
        // paths; both must reconcile `.temps.yaml`.
        for preset in [Preset::Static, Preset::NextJs] {
            let Some(jobs) = plan_uploaded_source_jobs(preset).await? else {
                return Ok(());
            };
            assert!(
                planned_job(&jobs, "prepare_source_bundle").is_some(),
                "{preset:?}: the upload must be extracted"
            );
            assert!(planned_job(&jobs, "download_repo").is_none());

            let crons = planned_job(&jobs, "configure_crons")
                .unwrap_or_else(|| panic!("{preset:?}: configure_crons must be planned"));
            assert_eq!(crons.job_type, "ConfigureCronsJob");
            assert_reads_temps_yaml_from(crons, "prepare_source_bundle");

            let alerts = planned_job(&jobs, "configure_metric_alerts")
                .unwrap_or_else(|| panic!("{preset:?}: configure_metric_alerts must be planned"));
            assert_eq!(alerts.job_type, "ConfigureMetricAlertsJob");
            assert_reads_temps_yaml_from(alerts, "prepare_source_bundle");

            let workflows = planned_job(&jobs, "deployment_workflows")
                .expect("deployment workflows must be planned");
            assert_reads_temps_yaml_from(workflows, "prepare_source_bundle");
            assert_eq!(
                workflows.job_config.as_ref().unwrap()["_required_for_completion"],
                false
            );
            // Agent definitions are synced from a git repository only.
            assert!(planned_job(&jobs, "configure_agents").is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn git_deployment_still_plans_crons_alerts_and_agents_from_download_repo(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                eprintln!("Database unavailable; skipping git planner test: {error}");
                return Ok(());
            }
        };
        let db = test_db.connection_arc();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            create_test_encryption_service(),
        );
        let (_project, _environment, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;

        assert!(planned_job(&jobs, "prepare_source_bundle").is_none());
        for id in [
            "configure_crons",
            "configure_metric_alerts",
            "deployment_workflows",
        ] {
            let job = planned_job(&jobs, id).unwrap_or_else(|| panic!("{id} must be planned"));
            assert_reads_temps_yaml_from(job, "download_repo");
        }
        assert!(planned_job(&jobs, "configure_agents").is_some());
        Ok(())
    }

    #[tokio::test]
    async fn compose_cache_namespace_is_sealed_build_only_and_tenant_proof(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_entities::{env_var_environments, env_vars};

        const TENANT_VALUE: &str = "tenant-controlled-cache-namespace";
        const CACHE_REF: &str = "feature/compose-cache";

        if std::env::var_os("TEMPS_TEST_DATABASE_URL").is_none()
            && !tokio::process::Command::new("docker")
                .arg("info")
                .output()
                .await
                .map(|output| output.status.success())
                .unwrap_or(false)
        {
            eprintln!("Docker unavailable; skipping Compose cache namespace test");
            return Ok(());
        }

        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let encryption_service = create_test_encryption_service();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            encryption_service.clone(),
        );

        let (project, environment, deployment) =
            create_test_project(db.as_ref(), Preset::DockerCompose).await?;
        let mut deployment_active: deployments::ActiveModel = deployment.into();
        deployment_active.branch_ref = Set(Some(CACHE_REF.to_string()));
        let deployment = deployment_active.update(db.as_ref()).await?;

        let tenant_var = env_vars::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            key: Set(BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG.to_string()),
            value: Set(TENANT_VALUE.to_string()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        env_var_environments::ActiveModel {
            env_var_id: Set(tenant_var.id),
            environment_id: Set(environment.id),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;
        let compose_job = jobs
            .iter()
            .find(|job| job.job_id == "deploy_compose")
            .expect("Compose deployment must include deploy_compose");
        let config = compose_job
            .job_config
            .as_ref()
            .expect("Compose job must have configuration");

        assert!(config.get("build_args").is_none());
        assert!(config.get("build_args_encrypted").is_some());
        let build_args = crate::services::sensitive_envelope::read_sealed(
            config,
            Some(&encryption_service),
            "build_args",
        )?;
        let expected_namespace = buildkit_cache_mount_namespace(
            encryption_service.as_ref(),
            project.id,
            environment.id,
            CACHE_REF,
        );
        assert_eq!(
            build_args
                .get(BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG)
                .map(String::as_str),
            Some(expected_namespace.as_str()),
        );
        assert!(!config.to_string().contains(TENANT_VALUE));

        let runtime_env = crate::services::sensitive_envelope::read_sealed(
            config,
            Some(&encryption_service),
            "environment_vars",
        )?;
        assert!(
            !runtime_env.contains_key(BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG),
            "reserved BuildKit namespace must never enter Compose service runtime environments",
        );
        assert!(!runtime_env
            .values()
            .any(|value| value == &expected_namespace));

        Ok(())
    }

    #[tokio::test]
    async fn test_log_id_format() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let log_service = Arc::new(LogService::new(std::env::temp_dir()));
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());
        let external_service_manager = create_test_external_service_manager(db.clone());
        let planner = WorkflowPlanner::new(
            db.clone(),
            log_service,
            external_service_manager,
            config_service,
            dsn_service,
            create_test_encryption_service(),
        );

        let (project, environment, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;

        // Verify log_id format - should be hierarchical: {project_slug}/{env_slug}/{year}/{month}/{day}/{hour}/{minute}/deployment-{id}-job-{job_id}.log
        for job in &jobs {
            assert!(
                job.log_id.contains(&project.slug),
                "log_id should contain project slug"
            );
            assert!(
                job.log_id.contains(&environment.slug),
                "log_id should contain environment slug"
            );
            assert!(
                job.log_id.contains(&format!(
                    "deployment-{}-job-{}.log",
                    deployment.id, job.job_id
                )),
                "log_id should contain deployment-{}-job-{}.log",
                deployment.id,
                job.job_id
            );
        }

        Ok(())
    }

    /// A deployment that repeats an earlier one pulls the digest that one
    /// recorded; any other pulls what it was asked for.
    #[tokio::test]
    async fn the_pull_is_planned_with_the_recorded_digest() -> Result<(), Box<dyn std::error::Error>>
    {
        const TAG: &str = "registry.example.com/team/app:main";
        let pinned = format!("registry.example.com/team/app@sha256:{}", "a".repeat(64));
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping the planned pull test: {error}");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let db = test_db.connection_arc();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            create_test_encryption_service(),
        );
        let (_, _, first) = create_test_project(db.as_ref(), Preset::Dockerfile).await?;
        for (slug, resolved) in [("new", None), ("moved", Some(pinned))] {
            let deployment = deployments::ActiveModel {
                project_id: Set(first.project_id),
                environment_id: Set(first.environment_id),
                slug: Set(slug.to_string()),
                state: Set("pending".to_string()),
                metadata: Set(Some(temps_entities::deployments::DeploymentMetadata {
                    external_image_ref: Some(TAG.to_string()),
                    deployment_source_type: Some(
                        temps_entities::source_type::SourceType::DockerImage,
                    ),
                    ..Default::default()
                })),
                image_name: Set(Some(TAG.to_string())),
                resolved_image: Set(resolved.clone()),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await?;
            let jobs = planner
                .create_deployment_jobs(
                    deployment.id,
                    temps_core::docker_socket_grant::DeployCaller::Platform,
                )
                .await
                .map_err(|error| format!("{slug}: {error}"))?;
            let pull = jobs
                .iter()
                .find(|job| job.job_id == "pull_external_image")
                .and_then(|job| job.job_config.as_ref())
                .ok_or("no pull job")?;
            assert_eq!(pull["image_ref"], TAG, "{slug}");
            assert_eq!(
                pull["recorded_image"].as_str(),
                resolved.as_deref(),
                "{slug}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_git_project_with_docker_image_deployment(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let log_service = Arc::new(LogService::new(std::env::temp_dir()));
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());
        let external_service_manager = create_test_external_service_manager(db.clone());
        let planner = WorkflowPlanner::new(
            db.clone(),
            log_service,
            external_service_manager,
            config_service,
            dsn_service,
            create_test_encryption_service(),
        );

        // Create a Git project (default source_type)
        let project = projects::ActiveModel {
            name: Set("Git Project".to_string()),
            slug: Set("git-project".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            main_branch: Set("main".to_string()),
            git_provider_connection_id: Set(Some(1)),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await?;

        // Verify it's a Git project
        assert_eq!(
            project.source_type,
            temps_entities::source_type::SourceType::Git
        );

        // Create environment
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("test.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("test.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let environment = environment.insert(db.as_ref()).await?;

        // Create deployment with Docker image metadata (simulating deploy_from_image handler)
        let deployment_metadata = temps_entities::deployments::DeploymentMetadata {
            external_image_ref: Some("ghcr.io/org/app:v1.0".to_string()),
            deployment_source_type: Some(temps_entities::source_type::SourceType::DockerImage),
            ..Default::default()
        };

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("test-docker-deploy".to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(deployment_metadata)),
            image_name: Set(Some("ghcr.io/org/app:v1.0".to_string())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let deployment = deployment.insert(db.as_ref()).await?;

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;

        let job_ids: Vec<String> = jobs.iter().map(|j| j.job_id.clone()).collect();

        // Should use Docker image pipeline, NOT Git pipeline
        assert!(
            job_ids.contains(&"pull_external_image".to_string()),
            "Expected pull_external_image job for Docker image deployment, got: {:?}",
            job_ids
        );
        assert!(
            job_ids.contains(&"deploy_container".to_string()),
            "Expected deploy_container job"
        );
        assert!(
            job_ids.contains(&"mark_deployment_complete".to_string()),
            "Expected mark_deployment_complete job"
        );

        // Should NOT contain Git pipeline jobs
        assert!(
            !job_ids.contains(&"download_repo".to_string()),
            "Should NOT contain download_repo for Docker image deployment"
        );
        assert!(
            !job_ids.contains(&"build_image".to_string()),
            "Should NOT contain build_image for Docker image deployment"
        );

        // A registry image is pulled by whichever worker runs the replica.
        let deploy_job = jobs
            .iter()
            .find(|j| j.job_id == "deploy_container")
            .expect("deploy_container job");
        let deploy_config = deploy_job
            .job_config
            .as_ref()
            .expect("deploy_container job config");
        assert_eq!(
            crate::jobs::DeployImageSource::from_job_config(deploy_config),
            Some(crate::jobs::DeployImageSource::Registry),
            "external image deploy must be registry-sourced: {deploy_config}"
        );

        Ok(())
    }

    /// Regression: an uploaded image (`temps deploy:local-image`) exists only in
    /// the control plane's Docker. Its deploy job must say so, or a replica
    /// scheduled on a worker asks that worker to pull `temps.internal/...` from
    /// a registry that doesn't exist.
    #[tokio::test]
    async fn test_uploaded_image_deployment_is_control_plane_local(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Docker/Postgres not available, skipping: {e}");
                return Ok(());
            }
        };
        let db = test_db.connection_arc();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            create_test_encryption_service(),
        );

        let project = projects::ActiveModel {
            name: Set("Uploaded Image Project".to_string()),
            slug: Set("uploaded-image-project".to_string()),
            repo_owner: Set(String::new()),
            repo_name: Set(String::new()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            source_type: Set(temps_entities::source_type::SourceType::DockerImage),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await?;

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("uploaded.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("uploaded.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let environment = environment.insert(db.as_ref()).await?;

        let image_ref = format!(
            "temps.internal/project-{}/environment-{}/upload-0f3c9a:immutable",
            project.id, environment.id
        );
        // Same metadata the upload handler writes.
        let deployment_metadata = temps_entities::deployments::DeploymentMetadata {
            external_image_ref: Some(image_ref.clone()),
            deployment_source_type: Some(temps_entities::source_type::SourceType::DockerImage),
            image_uploaded_locally: true,
            uploaded_image_id: Some("sha256:0f3c9a".to_string()),
            ..Default::default()
        };
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("uploaded-image-project-1".to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(deployment_metadata)),
            image_name: Set(Some(image_ref.clone())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let deployment = deployment.insert(db.as_ref()).await?;

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;

        let job_ids: Vec<&str> = jobs.iter().map(|j| j.job_id.as_str()).collect();
        assert!(
            job_ids.contains(&"verify_local_image") && !job_ids.contains(&"pull_external_image"),
            "uploaded image must be verified locally, not pulled: {job_ids:?}"
        );

        let deploy_config = jobs
            .iter()
            .find(|j| j.job_id == "deploy_container")
            .and_then(|j| j.job_config.as_ref())
            .expect("deploy_container job config");
        assert_eq!(
            deploy_config.get("image_name").and_then(|v| v.as_str()),
            Some(image_ref.as_str())
        );
        assert_eq!(
            crate::jobs::DeployImageSource::from_job_config(deploy_config),
            Some(crate::jobs::DeployImageSource::ControlPlaneLocal),
            "uploaded image deploy must be control-plane-local: {deploy_config}"
        );

        Ok(())
    }

    #[test]
    fn public_sentry_dsn_var_maps_each_preset_to_its_public_prefix() {
        use temps_entities::preset::Preset;

        // Vite-family — every framework that builds with Vite reads `VITE_*`.
        for preset in [
            Preset::Vite,
            Preset::React,
            Preset::Vue,
            Preset::SolidStart,
            Preset::Remix,
        ] {
            assert_eq!(
                public_sentry_dsn_var(preset),
                Some("VITE_SENTRY_DSN"),
                "expected VITE_SENTRY_DSN for {:?}",
                preset
            );
        }

        // Frameworks with their own public prefix.
        assert_eq!(
            public_sentry_dsn_var(Preset::NextJs),
            Some("NEXT_PUBLIC_SENTRY_DSN")
        );
        assert_eq!(
            public_sentry_dsn_var(Preset::Nuxt),
            Some("NUXT_PUBLIC_SENTRY_DSN")
        );
        for preset in [Preset::SvelteKit, Preset::Astro, Preset::Rsbuild] {
            assert_eq!(
                public_sentry_dsn_var(preset),
                Some("PUBLIC_SENTRY_DSN"),
                "expected PUBLIC_SENTRY_DSN for {:?}",
                preset
            );
        }
        assert_eq!(
            public_sentry_dsn_var(Preset::Docusaurus),
            Some("REACT_APP_SENTRY_DSN")
        );

        // Backend / generic presets get only server-side SENTRY_DSN.
        for preset in [
            Preset::Angular,
            Preset::Python,
            Preset::FastApi,
            Preset::Flask,
            Preset::Django,
            Preset::Rails,
            Preset::Go,
            Preset::Rust,
            Preset::Java,
            Preset::Laravel,
            Preset::NodeJs,
            Preset::Dockerfile,
            Preset::DockerCompose,
            Preset::Nixpacks,
            Preset::Static,
        ] {
            assert_eq!(
                public_sentry_dsn_var(preset),
                None,
                "expected no public DSN var for {:?}",
                preset
            );
        }
    }

    #[test]
    fn public_sentry_tunnel_var_mirrors_dsn_var_presets() {
        use temps_entities::preset::Preset;

        // Every preset that gets a public DSN var must also get a tunnel
        // var, under the same public prefix — they're both read by the same
        // `Sentry.init({ dsn, tunnel })` call in the browser bundle.
        for preset in [
            Preset::NextJs,
            Preset::Nuxt,
            Preset::Vite,
            Preset::React,
            Preset::Vue,
            Preset::SolidStart,
            Preset::Remix,
            Preset::SvelteKit,
            Preset::Astro,
            Preset::Rsbuild,
            Preset::Docusaurus,
        ] {
            let dsn_var = public_sentry_dsn_var(preset);
            let tunnel_var = public_sentry_tunnel_var(preset);
            assert!(
                dsn_var.is_some() && tunnel_var.is_some(),
                "expected both DSN and tunnel vars for {:?}",
                preset
            );
            assert_eq!(
                dsn_var.unwrap().replace("_DSN", "_TUNNEL"),
                tunnel_var.unwrap(),
                "tunnel var must share the DSN var's public prefix for {:?}",
                preset
            );
        }

        // Presets with no public DSN var get no tunnel var either.
        for preset in [
            Preset::Angular,
            Preset::Python,
            Preset::FastApi,
            Preset::Flask,
            Preset::Django,
            Preset::Rails,
            Preset::Go,
            Preset::Rust,
            Preset::Java,
            Preset::Laravel,
            Preset::NodeJs,
            Preset::Dockerfile,
            Preset::DockerCompose,
            Preset::Nixpacks,
            Preset::Autopack,
            Preset::Static,
        ] {
            assert_eq!(
                public_sentry_tunnel_var(preset),
                None,
                "expected no tunnel var for {:?}",
                preset
            );
        }
    }

    // -------------------------------------------------------------------------
    // SecretsManagerResolver seam tests (ADR 0009 §Decision-2)
    // -------------------------------------------------------------------------

    /// A mock resolver that always returns an error, simulating a Vault outage
    /// or misconfiguration.
    struct FailingSecretsResolver {
        message: String,
    }

    #[async_trait::async_trait]
    impl temps_core::SecretsManagerResolver for FailingSecretsResolver {
        async fn resolve_secrets_for_deployment(
            &self,
            _project_id: i32,
            _environment_id: i32,
        ) -> Result<
            std::collections::HashMap<String, String>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Err(self.message.clone().into())
        }
    }

    /// A mock resolver that returns a fixed set of secrets.
    struct SucceedingSecretsResolver {
        secrets: std::collections::HashMap<String, String>,
    }

    #[async_trait::async_trait]
    impl temps_core::SecretsManagerResolver for SucceedingSecretsResolver {
        async fn resolve_secrets_for_deployment(
            &self,
            _project_id: i32,
            _environment_id: i32,
        ) -> Result<
            std::collections::HashMap<String, String>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Ok(self.secrets.clone())
        }
    }

    /// ADR 0009 §S1: when the resolver returns `Err`, the entire deployment
    /// must be aborted (fail-closed). `create_deployment_jobs` must propagate
    /// the error rather than continuing with a partial or empty env-var map.
    #[tokio::test]
    async fn secrets_resolver_fail_closed_on_error() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let log_service = Arc::new(LogService::new(std::env::temp_dir()));
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());
        let external_service_manager = create_test_external_service_manager(db.clone());
        let planner = Arc::new(WorkflowPlanner::new(
            db.clone(),
            log_service,
            external_service_manager,
            config_service,
            dsn_service,
            create_test_encryption_service(),
        ));

        // Wire in a resolver that always fails.
        let resolver: Arc<dyn temps_core::SecretsManagerResolver> =
            Arc::new(FailingSecretsResolver {
                message: "simulated Vault outage".to_string(),
            });
        *planner.secrets_resolver_handle().write().await = Some(resolver);

        let (_project, _environment, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;

        let result = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await;

        assert!(
            result.is_err(),
            "create_deployment_jobs must fail when the secrets resolver returns Err (fail-closed)"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("Secrets-manager resolution failed"),
            "error message must mention secrets-manager resolution failure; got: {err_msg}"
        );
        assert!(
            err_msg.contains("simulated Vault outage"),
            "error message must include the original resolver error; got: {err_msg}"
        );

        Ok(())
    }

    /// When the resolver returns `Ok`, deployment planning must succeed and the
    /// resolved secrets must not appear in any error (they are merged silently
    /// into the env-var map used by subsequent job-config assembly steps).
    #[tokio::test]
    async fn secrets_resolver_success_does_not_break_planning(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let log_service = Arc::new(LogService::new(std::env::temp_dir()));
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());
        let external_service_manager = create_test_external_service_manager(db.clone());
        let planner = Arc::new(WorkflowPlanner::new(
            db.clone(),
            log_service,
            external_service_manager,
            config_service,
            dsn_service,
            create_test_encryption_service(),
        ));

        // Wire in a resolver that returns one secret.
        let mut secrets = std::collections::HashMap::new();
        secrets.insert("MY_API_KEY".to_string(), "super-secret-value".to_string());
        let resolver: Arc<dyn temps_core::SecretsManagerResolver> =
            Arc::new(SucceedingSecretsResolver { secrets });
        *planner.secrets_resolver_handle().write().await = Some(resolver);

        let (_project, _environment, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;

        // Deployment planning must succeed when the resolver returns Ok.
        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;
        assert!(
            !jobs.is_empty(),
            "create_deployment_jobs must succeed when the secrets resolver returns Ok"
        );

        Ok(())
    }

    /// ADR 0009 §Consequences (Positive): when no resolver is registered
    /// (`None`), `create_deployment_jobs` must succeed with exactly the same
    /// behaviour as before this seam was introduced — a strict no-op.
    #[tokio::test]
    async fn secrets_resolver_absent_is_strict_noop() -> Result<(), Box<dyn std::error::Error>> {
        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let log_service = Arc::new(LogService::new(std::env::temp_dir()));
        let config_service = create_test_config_service(db.clone());
        let dsn_service = create_test_dsn_service(db.clone());
        let external_service_manager = create_test_external_service_manager(db.clone());
        // Create planner without wiring any resolver — slot stays None.
        let planner = WorkflowPlanner::new(
            db.clone(),
            log_service,
            external_service_manager,
            config_service,
            dsn_service,
            create_test_encryption_service(),
        );

        // Verify the slot is indeed None.
        assert!(
            planner.secrets_resolver_handle().read().await.is_none(),
            "slot must start as None"
        );

        let (_project, _environment, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;

        // Deployment planning must succeed exactly as it did before ADR 0009.
        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;
        assert!(
            !jobs.is_empty(),
            "create_deployment_jobs must succeed when no secrets resolver is registered"
        );

        // The standard set of jobs must still be created (unchanged pre-ADR behaviour).
        let job_ids: Vec<String> = jobs.iter().map(|j| j.job_id.clone()).collect();
        assert!(
            job_ids.contains(&"download_repo".to_string()),
            "download_repo job must still be planned when secrets resolver is absent"
        );
        assert!(
            job_ids.contains(&"build_image".to_string()),
            "build_image job must still be planned when secrets resolver is absent"
        );
        assert!(
            job_ids.contains(&"deploy_container".to_string()),
            "deploy_container job must still be planned when secrets resolver is absent"
        );

        Ok(())
    }

    /// The `deploy_refusal` guard in `plan_deployment_workflow` fires before
    /// any DB queries. Verify the `Hosting` type's contract: Hosted always
    /// returns None (allow), External returns Some with the project name.
    /// The full workflow path is tested through the handler layer; this unit
    /// test pins the guard's shape so a refactor cannot silence it.
    #[test]
    fn external_hosting_produces_a_deploy_refusal() {
        use temps_entities::types::Hosting;
        assert!(
            Hosting::Hosted.deploy_refusal("my-app").is_none(),
            "Hosted projects must have no refusal"
        );
        let reason = Hosting::External
            .deploy_refusal("my-app")
            .expect("External projects must have a refusal reason");
        assert!(
            reason.contains("my-app"),
            "refusal reason must name the project; got: {reason}"
        );
    }

    /// ADR 045: the executor recovers the deploy authority from the job row
    /// the planner wrote, because there is no request left to re-derive it
    /// from. Everything that is not an explicit `true` must come back as an
    /// ordinary project writer — a job queued by an older build, a config
    /// whose key was dropped, or a future writer of job rows that never
    /// learned about the key — so that omission cannot start a host-root
    /// container.
    #[test]
    fn a_job_config_that_does_not_claim_authorization_plans_as_a_project_writer() {
        use temps_core::docker_socket_grant::DeployCaller;

        assert_eq!(
            planned_deploy_caller(&serde_json::json!({ DOCKER_SOCKET_AUTHORIZED_KEY: true })),
            DeployCaller::InstanceAdmin
        );
        for config in [
            serde_json::json!({ DOCKER_SOCKET_AUTHORIZED_KEY: false }),
            serde_json::json!({}),
            serde_json::json!({ DOCKER_SOCKET_AUTHORIZED_KEY: "true" }),
            serde_json::json!({ DOCKER_SOCKET_AUTHORIZED_KEY: 1 }),
            serde_json::json!({ DOCKER_SOCKET_AUTHORIZED_KEY: null }),
            serde_json::Value::Null,
        ] {
            assert_eq!(
                planned_deploy_caller(&config),
                DeployCaller::ProjectWriter,
                "must fail closed for {config}"
            );
        }
    }

    /// A name is sent to a worker build only while its final value is the
    /// one recorded as public: a secret source that later sets the same name
    /// keeps it on the control plane.
    #[test]
    fn public_build_values_follow_the_final_value() {
        let mut public = PublicBuildValues::default();
        public.record("HOST", "0.0.0.0");
        public.record("VITE_API_URL", "https://api.example.test");
        public.record("SENTRY_RELEASE", "abc123");
        public.record("NPM_TOKEN", "recorded-but-never-sent");
        public.record("BUILDKIT_SYNTAX", "recorded-but-never-sent");
        let build_args: std::collections::HashMap<String, String> = [
            ("HOST", "0.0.0.0"),
            ("VITE_API_URL", "https://api.example.test"),
            // Overridden later by a secret source.
            ("SENTRY_RELEASE", "secret-override"),
            ("TEMPS_API_TOKEN", "never-recorded"),
            ("NPM_TOKEN", "recorded-but-never-sent"),
            ("BUILDKIT_SYNTAX", "recorded-but-never-sent"),
            (BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG, "ns"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        assert_eq!(
            public.worker_build_arg_keys(&build_args),
            vec!["HOST".to_string(), "VITE_API_URL".to_string()]
        );
    }

    /// A non-secret variable inherited from the project's group is a public
    /// build value, exactly as the same variable set on the project is, so a
    /// remote builder receives it. A group secret, a group value the project
    /// overrode, and a group variable scoped to another environment never
    /// leave the control plane as the group's value.
    #[tokio::test]
    async fn inherited_group_variables_reach_worker_builds_only_when_public(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_entities::{
            env_var_environments, env_vars, project_group_env_vars, project_group_members,
            project_groups,
        };

        if std::env::var_os("TEMPS_TEST_DATABASE_URL").is_none()
            && !tokio::process::Command::new("docker")
                .arg("info")
                .output()
                .await
                .map(|output| output.status.success())
                .unwrap_or(false)
        {
            eprintln!("Docker unavailable; skipping group worker variables test");
            return Ok(());
        }

        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let encryption_service = create_test_encryption_service();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            encryption_service.clone(),
        );

        let catalog_preset = temps_presets::all_presets()
            .into_iter()
            .find(|preset| preset.slug() == "vite")
            .ok_or("the vite preset is in the catalog")?;
        let stored = catalog_preset.resolve_storage(None)?;
        let project = projects::ActiveModel {
            name: Set("Group worker vars".to_string()),
            slug: Set("group-worker-vars".to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            main_branch: Set("main".to_string()),
            git_provider_connection_id: Set(Some(1)),
            preset: Set(stored.preset),
            preset_config: Set(stored.config.clone()),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("group-worker-vars.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("group-worker-vars.example.com".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("group-worker-vars-deployment".to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;

        // The project's own variables: one public value that overrides the
        // group's, and one secret under a name the group sets publicly.
        for (key, value, is_secret) in [
            ("VITE_OVERRIDDEN", "project-public", false),
            ("VITE_SECRET_OVERRIDE", "project-secret", true),
        ] {
            let variable = env_vars::ActiveModel {
                project_id: Set(project.id),
                environment_id: Set(Some(environment.id)),
                key: Set(key.to_string()),
                value: Set(value.to_string()),
                is_secret: Set(is_secret),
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

        let group = project_groups::ActiveModel {
            name: Set("Worker vars group".to_string()),
            slug: Set("worker-vars-group".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await?;
        project_group_members::ActiveModel {
            project_id: Set(project.id),
            group_id: Set(group.id),
            position: Set(0),
            inherits_repository: Set(false),
            added_at: Set(Utc::now()),
        }
        .insert(db.as_ref())
        .await?;
        for (key, value, is_secret, environment_slug) in [
            ("VITE_API_URL", "https://api.example.test", false, None),
            ("VITE_GROUP_TOKEN", "group-secret-value", true, None),
            ("VITE_OVERRIDDEN", "group-public", false, None),
            ("VITE_SECRET_OVERRIDE", "group-public", false, None),
            (
                "VITE_STAGING_ONLY",
                "staging-value",
                false,
                Some("staging".to_string()),
            ),
        ] {
            project_group_env_vars::ActiveModel {
                group_id: Set(group.id),
                key: Set(key.to_string()),
                value: Set(encryption_service.encrypt_string(value)?),
                is_secret: Set(is_secret),
                environment_slug: Set(environment_slug),
                include_in_preview: Set(true),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await?;
        }

        let jobs = planner
            .create_deployment_jobs(
                deployment.id,
                temps_core::docker_socket_grant::DeployCaller::Platform,
            )
            .await?;
        let build_job = jobs
            .iter()
            .find(|job| job.job_id == "build_image")
            .ok_or("a vite project has a build job")?;
        let config = build_job
            .job_config
            .as_ref()
            .ok_or("a build job has configuration")?;
        let build_args = crate::services::sensitive_envelope::read_sealed(
            config,
            Some(&encryption_service),
            "build_args",
        )?;
        let keys: std::collections::BTreeSet<String> = config
            .get(WORKER_BUILD_ARG_KEYS_FIELD)
            .and_then(|value| value.as_array())
            .ok_or("the build job lists its worker build arguments")?
            .iter()
            .filter_map(|key| key.as_str().map(str::to_owned))
            .collect();

        // The public group value is built in and may go to a worker.
        assert_eq!(
            build_args.get("VITE_API_URL").map(String::as_str),
            Some("https://api.example.test")
        );
        assert!(keys.contains("VITE_API_URL"), "keys: {keys:?}");

        // The project's own public value wins and is the one a worker gets.
        assert_eq!(
            build_args.get("VITE_OVERRIDDEN").map(String::as_str),
            Some("project-public")
        );
        assert!(keys.contains("VITE_OVERRIDDEN"), "keys: {keys:?}");

        // A group secret is built in but stays on the control plane.
        assert_eq!(
            build_args.get("VITE_GROUP_TOKEN").map(String::as_str),
            Some("group-secret-value")
        );
        assert!(!keys.contains("VITE_GROUP_TOKEN"), "keys: {keys:?}");

        // The project's secret wins, and the group's public value under the
        // same name is not recorded, so the name is withheld.
        assert_eq!(
            build_args.get("VITE_SECRET_OVERRIDE").map(String::as_str),
            Some("project-secret")
        );
        assert!(!keys.contains("VITE_SECRET_OVERRIDE"), "keys: {keys:?}");

        // Another environment's variable is not inherited at all.
        assert!(!build_args.contains_key("VITE_STAGING_ONLY"));
        assert!(!keys.contains("VITE_STAGING_ONLY"), "keys: {keys:?}");
        Ok(())
    }

    /// A deploy selects the project's variables as a rollback does:
    /// project-wide ones reach every environment (a preview only when they opt
    /// in), an environment's own value wins, and a variable of another
    /// environment is never delivered.
    #[tokio::test]
    async fn project_wide_variables_are_delivered_and_other_environments_stay_out(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_entities::{env_var_environments, env_vars};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping project-wide variables test: {error}");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let db = test_db.connection_arc();
        let encryption_service = create_test_encryption_service();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            encryption_service.clone(),
        );
        let (project, production, deployment) =
            create_test_project(db.as_ref(), Preset::NextJs).await?;
        let add_environment = |slug: &str, is_preview: bool| {
            environments::ActiveModel {
                project_id: Set(project.id),
                name: Set(slug.to_string()),
                slug: Set(slug.to_string()),
                host: Set(String::new()),
                upstreams: Set(UpstreamList::default()),
                subdomain: Set(format!("test-project-{slug}")),
                is_preview: Set(is_preview),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
        };
        let staging = add_environment("staging", false).await?;
        let preview = add_environment("preview", true).await?;

        // (key, value, older environment column, link, in previews, secret).
        // Each override is inserted before the project-wide row, so the
        // newest row does not win by accident.
        for (key, value, column, link, include_in_preview, is_secret) in [
            ("WIDE", "wide", None, None, false, false),
            ("WIDE_SECRET", "wide-secret", None, None, false, true),
            ("WIDE_PREVIEW", "wide-preview", None, None, true, false),
            (
                "SHARED",
                "production",
                None,
                Some(production.id),
                false,
                true,
            ),
            ("SHARED", "wide", None, None, false, false),
            ("OLDER", "older", Some(production.id), None, false, false),
            ("STAGING", "staging", None, Some(staging.id), false, true),
            (
                "LINKED_PREVIEW",
                "linked",
                None,
                Some(production.id),
                true,
                false,
            ),
        ] {
            let variable = env_vars::ActiveModel {
                project_id: Set(project.id),
                environment_id: Set(column),
                key: Set(key.to_string()),
                value: Set(encryption_service.encrypt_string(value)?),
                is_encrypted: Set(true),
                is_secret: Set(is_secret),
                include_in_preview: Set(include_in_preview),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await?;
            if let Some(environment_id) = link {
                env_var_environments::ActiveModel {
                    env_var_id: Set(variable.id),
                    environment_id: Set(environment_id),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await?;
            }
        }

        let keys = [
            "WIDE",
            "WIDE_SECRET",
            "WIDE_PREVIEW",
            "SHARED",
            "OLDER",
            "STAGING",
            "LINKED_PREVIEW",
        ];
        for (environment, expected, expected_secrets) in [
            (
                &production,
                vec![
                    ("WIDE", "wide"),
                    ("WIDE_SECRET", "wide-secret"),
                    ("WIDE_PREVIEW", "wide-preview"),
                    ("SHARED", "production"),
                    ("OLDER", "older"),
                    ("LINKED_PREVIEW", "linked"),
                ],
                vec!["SHARED", "WIDE_SECRET"],
            ),
            (
                &staging,
                vec![
                    ("WIDE", "wide"),
                    ("WIDE_SECRET", "wide-secret"),
                    ("WIDE_PREVIEW", "wide-preview"),
                    ("SHARED", "wide"),
                    ("STAGING", "staging"),
                ],
                vec!["STAGING", "WIDE_SECRET"],
            ),
            (
                &preview,
                vec![
                    ("WIDE_PREVIEW", "wide-preview"),
                    ("LINKED_PREVIEW", "linked"),
                ],
                vec![],
            ),
        ] {
            let gathered = planner
                .gather_environment_variables(
                    &project,
                    environment,
                    &deployment,
                    DeploymentTokenAccess::ExistingOnly,
                )
                .await?;
            let delivered: Vec<(&str, &str)> = keys
                .iter()
                .filter_map(|key| Some((*key, gathered.values.get(*key)?.as_str())))
                .collect();
            assert_eq!(delivered, expected, "environment {}", environment.slug);

            let secret_names = gathered.secrets.names_in(&gathered.values);
            let public = gathered.public.worker_build_arg_keys(&gathered.values);
            for (key, _) in expected {
                let is_secret = expected_secrets.contains(&key);
                assert_eq!(secret_names.contains(key), is_secret, "{key}");
                assert_eq!(public.iter().any(|name| name == key), !is_secret, "{key}");
            }
        }
        Ok(())
    }

    /// Inherited group variables go through the same record as the project's:
    /// the winning non-secret value is sendable, a secret or an overridden
    /// value is not.
    #[test]
    fn inherited_non_secret_values_are_recorded_as_public() {
        use crate::services::group_env::{merge_inherited_beneath, InheritedGroupVariable};

        let inherited = |value: &str, is_secret: bool| InheritedGroupVariable {
            value: value.to_string(),
            is_secret,
        };
        let mut explicit: std::collections::HashMap<String, String> = [
            ("VITE_OVERRIDDEN", "project-public"),
            ("VITE_SECRET_OVERRIDE", "project-secret"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        let mut public = PublicBuildValues::default();
        public.record("VITE_OVERRIDDEN", "project-public");
        for (name, value) in merge_inherited_beneath(
            &mut explicit,
            [
                ("VITE_API_URL", inherited("https://api.example.test", false)),
                ("VITE_GROUP_TOKEN", inherited("group-secret", true)),
                ("VITE_OVERRIDDEN", inherited("group-public", false)),
                ("VITE_SECRET_OVERRIDE", inherited("group-public", false)),
            ]
            .into_iter()
            .map(|(name, variable)| (name.to_string(), variable))
            .collect(),
        ) {
            public.record(name, value);
        }

        assert_eq!(
            public.worker_build_arg_keys(&explicit),
            vec!["VITE_API_URL".to_string(), "VITE_OVERRIDDEN".to_string()]
        );
        assert_eq!(
            explicit.get("VITE_OVERRIDDEN").map(String::as_str),
            Some("project-public")
        );
    }

    /// Issue #1344, at the planner, for every preset in the catalog
    /// (`temps_presets::all_presets`): the build job records which of the
    /// variables it carries a worker may receive. That always includes the
    /// platform's public Sentry DSN and tunnel for the framework and the
    /// project's non-secret variables, never a secret or a platform
    /// credential -- so the platform's own variables can neither block nor
    /// downgrade a worker build.
    /// Uploads, builds and git are refused where a deployment gets its jobs,
    /// so whoever asked for it (a push, a schedule, the API) is refused.
    #[tokio::test]
    async fn a_source_that_is_turned_off_gets_no_job() -> Result<(), Box<dyn std::error::Error>> {
        use temps_core::{GateDecision, WorkloadSource, WorkloadSourceScope, WorkloadSources};
        use temps_entities::deployments::DeploymentMetadata;
        use temps_entities::source_type::SourceType;

        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let planner = |refused: Option<WorkloadSource>| {
            WorkflowPlanner::new(
                db.clone(),
                Arc::new(LogService::new(std::env::temp_dir())),
                create_test_external_service_manager(db.clone()),
                create_test_config_service(db.clone()),
                create_test_dsn_service(db.clone()),
                create_test_encryption_service(),
            )
            .with_workload_sources(WorkloadSources::gated_by(Arc::new(
                move |_: WorkloadSourceScope, sources: &[WorkloadSource]| match &refused {
                    Some(refused) if sources.contains(refused) => GateDecision::Block {
                        reason: format!("refused {refused:?}"),
                    },
                    _ => GateDecision::Allow,
                },
            )))
        };
        let pulled = WorkloadSource::Image {
            reference: "registry.example.com/team/app:main".to_string(),
            role: temps_core::ImageRole::Application,
        };
        let (_, _, first) = create_test_project(db.as_ref(), Preset::Dockerfile).await?;
        let git = DeploymentMetadata::default();
        let source = DeploymentMetadata {
            source_bundle_path: Some("source-bundles/fixture.zip".to_string()),
            deployment_source_type: Some(SourceType::UploadedSource),
            ..Default::default()
        };
        let image = DeploymentMetadata {
            external_image_ref: Some("temps.internal/project-1/app:1".to_string()),
            image_uploaded_locally: true,
            deployment_source_type: Some(SourceType::DockerImage),
            ..Default::default()
        };
        let registry = DeploymentMetadata {
            external_image_ref: Some("registry.example.com/team/app:main".to_string()),
            deployment_source_type: Some(SourceType::DockerImage),
            ..Default::default()
        };
        let moved = serde_json::json!({
            crate::services::deployment_sources::CONTINUES_DEPLOYMENT_KEY: first.id
        });
        for (index, (metadata, context, source, refused)) in [
            (&git, None, WorkloadSource::ImageUpload, false),
            (&git, None, WorkloadSource::Git, true),
            (&git, None, WorkloadSource::SourceBuild, true),
            (&source, None, WorkloadSource::Git, false),
            (&source, None, WorkloadSource::SourceBuild, true),
            (&image, None, WorkloadSource::SourceBuild, false),
            (&image, None, WorkloadSource::ImageUpload, true),
            (&registry, None, pulled.clone(), true),
            // Nobody asked for this image: its node was drained.
            (&registry, Some(moved), pulled.clone(), false),
        ]
        .into_iter()
        .enumerate()
        {
            let deployment = deployments::ActiveModel {
                project_id: Set(first.project_id),
                environment_id: Set(first.environment_id),
                slug: Set(format!("source-{index}")),
                state: Set("pending".to_string()),
                metadata: Set(Some(metadata.clone())),
                context_vars: Set(context),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await?;
            let outcome = planner(Some(source.clone()))
                .create_deployment_jobs(
                    deployment.id,
                    temps_core::docker_socket_grant::DeployCaller::Platform,
                )
                .await;
            if !refused {
                outcome.map_err(|error| format!("case {index}: {error}"))?;
                continue;
            }
            let error = outcome.expect_err("must be refused").to_string();
            assert!(
                error.contains(&format!("refused {source:?}")),
                "case {index}: {error}"
            );
            let jobs = deployment_jobs::Entity::find()
                .filter(deployment_jobs::Column::DeploymentId.eq(deployment.id))
                .all(db.as_ref())
                .await?;
            assert!(jobs.is_empty(), "case {index}");
        }
        Ok(())
    }

    /// An image a scan chose is refused by a rule about scans, whichever way it
    /// is deployed; one a person named is not.
    #[tokio::test]
    async fn an_image_a_scan_chose_gets_no_job_where_scans_may_not_choose(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::services::services::workload_source_tests::{
            database, NothingFollowed, PINNED, TAG,
        };
        use sea_orm::PaginatorTrait;
        use temps_entities::source_type::SourceType;

        let Some(test_db) = database().await? else {
            return Ok(());
        };
        let db = test_db.connection_arc();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            create_test_encryption_service(),
        )
        .with_workload_sources(temps_core::WorkloadSources::gated_by(Arc::new(
            NothingFollowed,
        )));
        let (_, _, first) = create_test_project(db.as_ref(), Preset::Dockerfile).await?;
        for (slug, context, refused) in [
            (
                "scanned",
                serde_json::json!({"trigger": "image_automation", "image_tag": "main"}),
                true,
            ),
            (
                "by-hand",
                serde_json::json!({"trigger": "remote_deploy"}),
                false,
            ),
        ] {
            let deployment = deployments::ActiveModel {
                project_id: Set(first.project_id),
                environment_id: Set(first.environment_id),
                slug: Set(slug.to_string()),
                state: Set("pending".to_string()),
                metadata: Set(Some(deployments::DeploymentMetadata {
                    external_image_ref: Some(PINNED.to_string()),
                    deployment_source_type: Some(SourceType::DockerImage),
                    ..Default::default()
                })),
                context_vars: Set(Some(context)),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await?;
            let outcome = planner
                .create_deployment_jobs(
                    deployment.id,
                    temps_core::docker_socket_grant::DeployCaller::Platform,
                )
                .await;
            if !refused {
                outcome.map_err(|error| format!("{slug}: {error}"))?;
                continue;
            }
            let error = outcome.expect_err("must be refused").to_string();
            assert!(
                error.contains(&format!("{PINNED} follows {TAG}")),
                "{error}"
            );
            let jobs = deployment_jobs::Entity::find()
                .filter(deployment_jobs::Column::DeploymentId.eq(deployment.id))
                .count(db.as_ref())
                .await?;
            assert_eq!(jobs, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn every_preset_plan_lets_worker_builds_receive_public_variables(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_entities::{env_var_environments, env_vars};

        if std::env::var_os("TEMPS_TEST_DATABASE_URL").is_none()
            && !tokio::process::Command::new("docker")
                .arg("info")
                .output()
                .await
                .map(|output| output.status.success())
                .unwrap_or(false)
        {
            eprintln!("Docker unavailable; skipping every-preset worker variables test");
            return Ok(());
        }

        let test_db = TestDatabase::with_migrations().await?;
        let db = test_db.connection_arc();
        let encryption_service = create_test_encryption_service();
        let planner = WorkflowPlanner::new(
            db.clone(),
            Arc::new(LogService::new(std::env::temp_dir())),
            create_test_external_service_manager(db.clone()),
            create_test_config_service(db.clone()),
            create_test_dsn_service(db.clone()),
            encryption_service.clone(),
        );
        const PUBLIC_USER_VARS: [&str; 4] = [
            "VITE_API_URL",
            "NEXT_PUBLIC_SITE_NAME",
            "PUBLIC_SITE_TITLE",
            "REACT_APP_FEATURE",
        ];
        // The last two reuse names the platform only sets conditionally (a
        // default, and a Next.js-only value): a project's secret under such
        // a name must stay a secret.
        const SECRET_USER_VARS: [&str; 4] = [
            "VITE_PRIVATE_TOKEN",
            "DATABASE_URL",
            "OTEL_SERVICE_VERSION",
            "NEXT_PUBLIC_TEMPS_ASSET_PREFIX",
        ];

        let mut planned = Vec::new();
        for (index, catalog_preset) in temps_presets::all_presets().into_iter().enumerate() {
            let slug = catalog_preset.slug();
            let stored = catalog_preset.resolve_storage(None)?;
            if stored.preset == Preset::DockerCompose {
                continue;
            }
            let project = projects::ActiveModel {
                name: Set(format!("Worker vars {slug}")),
                slug: Set(format!("worker-vars-{index}")),
                repo_owner: Set("test-owner".to_string()),
                repo_name: Set("test-repo".to_string()),
                main_branch: Set("main".to_string()),
                git_provider_connection_id: Set(Some(1)),
                preset: Set(stored.preset),
                preset_config: Set(stored.config.clone()),
                directory: Set("/".to_string()),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await?;
            let environment = environments::ActiveModel {
                project_id: Set(project.id),
                name: Set("Production".to_string()),
                slug: Set("production".to_string()),
                host: Set(format!("worker-vars-{index}.example.com")),
                upstreams: Set(UpstreamList::default()),
                subdomain: Set(format!("worker-vars-{index}.example.com")),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await?;
            let deployment = deployments::ActiveModel {
                project_id: Set(project.id),
                environment_id: Set(environment.id),
                slug: Set(format!("worker-vars-{index}-deployment")),
                state: Set("pending".to_string()),
                metadata: Set(Some(
                    temps_entities::deployments::DeploymentMetadata::default(),
                )),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await?;
            for (key, is_secret) in PUBLIC_USER_VARS
                .iter()
                .map(|key| (*key, false))
                .chain(SECRET_USER_VARS.iter().map(|key| (*key, true)))
            {
                let variable = env_vars::ActiveModel {
                    project_id: Set(project.id),
                    environment_id: Set(Some(environment.id)),
                    key: Set(key.to_string()),
                    value: Set(format!("synthetic-{}", key.to_ascii_lowercase())),
                    is_secret: Set(is_secret),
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

            let jobs = planner
                .create_deployment_jobs(
                    deployment.id,
                    temps_core::docker_socket_grant::DeployCaller::Platform,
                )
                .await?;
            let Some(build_job) = jobs.iter().find(|job| job.job_id == "build_image") else {
                // Nothing to build (e.g. a plain static site).
                continue;
            };
            let config = build_job
                .job_config
                .as_ref()
                .expect("a build job has configuration");
            let build_args = crate::services::sensitive_envelope::read_sealed(
                config,
                Some(&encryption_service),
                "build_args",
            )?;
            let keys: std::collections::BTreeSet<String> = config
                .get(WORKER_BUILD_ARG_KEYS_FIELD)
                .and_then(|value| value.as_array())
                .unwrap_or_else(|| panic!("{slug}: no {WORKER_BUILD_ARG_KEYS_FIELD}"))
                .iter()
                .filter_map(|key| key.as_str().map(str::to_owned))
                .collect();

            let mut must_send: Vec<&str> = PUBLIC_USER_VARS.to_vec();
            must_send.extend(["HOST", "SENTRY_DSN", "SENTRY_TUNNEL", "TEMPS_API_URL"]);
            must_send.extend(public_sentry_dsn_var(stored.preset));
            must_send.extend(public_sentry_tunnel_var(stored.preset));
            for name in must_send {
                assert!(build_args.contains_key(name), "{slug}: {name} not planned");
                assert!(
                    keys.contains(name),
                    "{slug}: {name} is withheld from workers"
                );
            }
            // Next.js is the one preset whose asset prefix the platform sets,
            // replacing the project's value; everywhere else the project's
            // secret under that name is what the build carries.
            let platform_asset_prefix = stored.preset == Preset::NextJs;
            for name in SECRET_USER_VARS.iter().copied().chain([
                "TEMPS_API_TOKEN",
                "CRON_SECRET",
                "TEMPS_PLUGIN_SECRET",
                "OTEL_EXPORTER_OTLP_HEADERS",
                "SENTRY_AUTH_TOKEN",
                BUILDKIT_CACHE_MOUNT_NAMESPACE_ARG,
            ]) {
                if name == "NEXT_PUBLIC_TEMPS_ASSET_PREFIX" && platform_asset_prefix {
                    assert!(keys.contains(name), "{slug}: {name} is withheld");
                    assert_ne!(
                        build_args.get(name).map(String::as_str),
                        Some("synthetic-next_public_temps_asset_prefix"),
                        "{slug}: the platform's asset prefix did not replace the project's"
                    );
                    continue;
                }
                assert!(
                    !keys.contains(name),
                    "{slug}: {name} would leave the control plane"
                );
            }
            for key in &keys {
                assert!(
                    build_args.contains_key(key),
                    "{slug}: {key} is not a build arg"
                );
            }
            // Only the project's own secret inlined variables could keep this
            // build off a worker; the platform's variables never do.
            let mut withheld_inlined = crate::jobs::build_image::build_inlined_variables(
                build_args
                    .keys()
                    .filter(|name| !keys.contains(*name))
                    .map(String::as_str),
            );
            withheld_inlined.sort();
            let mut expected = vec!["VITE_PRIVATE_TOKEN".to_string()];
            if !platform_asset_prefix {
                expected.insert(0, "NEXT_PUBLIC_TEMPS_ASSET_PREFIX".to_string());
            }
            assert_eq!(withheld_inlined, expected, "{slug}");
            planned.push(slug);
        }
        for slug in [
            "nextjs",
            "vite",
            "rsbuild",
            "docusaurus",
            "autopack",
            "dockerfile",
        ] {
            assert!(
                planned.iter().any(|planned| planned == slug),
                "{slug} not planned"
            );
        }
        Ok(())
    }
}
