// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use utoipa::{openapi::OpenApi, OpenApi as UtoimaOpenApi};

use crate::{
    handlers,
    services::{
        DeploymentGateSlot, DeploymentService, JobProcessorService, SecretsResolverSlot,
        WorkflowExecutionService,
    },
    WorkflowPlanner,
};

/// Deployments Plugin for managing deployment operations
pub struct DeploymentsPlugin {
    /// Handle to the job processor's `deployment_gate` slot, captured in
    /// `register_services` (before the processor is moved into its spawned
    /// task) and written into from `initialize_plugin_services`, which runs
    /// only after every plugin has registered its services. See
    /// `JobProcessorService::deployment_gate` for why this two-phase
    /// handoff is needed: `register_services` runs in plugin-registration
    /// order, and this plugin registers (and starts its processor) before
    /// any later-registered plugin gets a chance to provide a gate.
    deployment_gate_slot: tokio::sync::OnceCell<DeploymentGateSlot>,
    /// Handle to the `WorkflowPlanner`'s `secrets_resolver` slot, captured
    /// before the planner is moved into the background task. Uses the same
    /// two-phase handoff pattern as `deployment_gate_slot`: the actual EE
    /// resolver is written in `initialize_plugin_services` once every plugin
    /// has registered.  Remains `None` on OSS-only builds — a strict no-op.
    secrets_resolver_slot: tokio::sync::OnceCell<SecretsResolverSlot>,
    /// The deployment job processor, built in `register_services` and parked
    /// here until `initialize_plugin_services` has finished wiring the audit
    /// logger, the deployment gate and the secrets resolver.
    ///
    /// It used to be spawned straight from `register_services`, which runs in
    /// plugin-registration order — i.e. before any later plugin exists. A
    /// deployment already queued at boot could then be processed in that
    /// window, and one that mounted the host Docker socket would skip the
    /// ADR-045 audit write without anything failing. Parking it turns that
    /// race into a bounded startup delay.
    pending_job_processor: tokio::sync::Mutex<Option<JobProcessorService>>,
}

impl DeploymentsPlugin {
    pub fn new() -> Self {
        Self {
            deployment_gate_slot: tokio::sync::OnceCell::new(),
            secrets_resolver_slot: tokio::sync::OnceCell::new(),
            pending_job_processor: tokio::sync::Mutex::new(None),
        }
    }

    /// Build the workload plane that runs `job` crons, start its
    /// reconciler and hand it to the cron scheduler.
    ///
    /// Runs on node 0 (this host) only: with local workloads disabled, or
    /// no Docker daemon, the plane still starts and reports every run as
    /// `NoEligibleNode` instead of the cron silently doing nothing. With no
    /// audit logger the plane is not started (its refusals must be
    /// audited) and `job` crons are recorded as failed with that reason.
    async fn start_workload_plane(&self, context: &PluginContext) {
        let Some(cron_service) =
            context.get_service::<crate::services::DatabaseCronConfigService>()
        else {
            tracing::warn!("Cron scheduler service is not registered; job crons cannot run");
            return;
        };
        let Some(audit) = context.get_service::<dyn temps_core::AuditLogger>() else {
            tracing::warn!(
                "No audit logger is registered; the workload plane is not started, so job \
                 crons are recorded as failed (HTTP crons are unaffected)"
            );
            return;
        };
        let db = context.require_service::<sea_orm::DatabaseConnection>();
        let deployment_service = context.require_service::<DeploymentService>();
        let docker_handle = context.require_service::<temps_core::DockerHandle>();
        let local_workloads =
            temps_core::policy_or_default(context.get_service::<temps_core::LocalWorkloadPolicy>());
        let driver = match docker_handle.cloned() {
            Some(docker) if local_workloads.local_workloads_enabled() => {
                let driver: Arc<dyn temps_workload::RuntimeDriver> = Arc::new(
                    // The legacy deployer's secrets root, so a replica's
                    // `/run/secrets` lives where it always has and survives
                    // a reboot.
                    temps_workload_docker::DockerDriver::new(docker.as_ref().clone())
                        .with_secrets_root(temps_workload_docker::secrets::default_secrets_root()),
                );
                Some(driver)
            }
            _ => {
                tracing::info!(
                    "No local Docker daemon for workloads in this process; job cron runs will \
                     report NoEligibleNode"
                );
                None
            }
        };

        let mut config = temps_workload_plane::PlaneConfig::new("temps");
        config.network = Some(temps_core::NETWORK_NAME.clone());
        config.admission.grant = temps_core::docker_socket_grant::process_grant().clone();
        // ADR-024: the same proxy-owned resolver slot the legacy deployer
        // injects, so a replica the plane starts here resolves `*.temps.local`
        // exactly as a legacy one does. The slot holds an address only while
        // cluster DNS is enabled and the resolver answers, so turning the
        // setting on or off needs no restart; while it is empty, replicas
        // keep Docker's embedded DNS.
        if local_workloads.local_workloads_enabled() {
            match context.get_service::<std::sync::RwLock<Option<std::net::IpAddr>>>() {
                Some(slot) => config.cluster_dns = Some(cluster_dns_resolver(slot)),
                None => tracing::warn!(
                    "no proxy resolver slot is registered; workloads the plane starts keep \
                     Docker's embedded DNS even when cluster DNS is enabled"
                ),
            }
            // The same host entries the legacy deployer gives its containers
            // (the PostgreSQL HA primary endpoint).
            config.node_hosts = context
                .get_service::<temps_workload::HostsSource>()
                .map(|hosts| hosts.as_ref().clone());
        }
        let placement = context.get_service::<crate::services::WorkloadPlacementService>();

        // ADR-055 §7: a run is placed like a one-replica deployment of its
        // environment, through the same scheduler policy as the deploy
        // path. With no worker nodes that is always the control plane, as
        // before.
        let image_builder = context.require_service::<dyn temps_deployer::ImageBuilder>();
        let node_service = Arc::new(crate::services::NodeService::new(db.clone()));
        let scheduler = Arc::new(
            crate::services::NodeScheduler::new(node_service.clone())
                .with_platform_source(image_builder.clone())
                .with_local_workloads_enabled(local_workloads.local_workloads_enabled())
                .with_docker_socket_grant(temps_core::docker_socket_grant::process_grant().clone()),
        );
        let attempt_placement = Arc::new(crate::services::NodeWorkloadPlacement::new(
            db.clone(),
            scheduler,
            context.require_service::<temps_config::ConfigService>(),
            context.require_service::<temps_core::EncryptionService>(),
            Some(image_builder),
        ));
        let volume_provider = docker_volume_provider(
            context.get_service::<temps_core::LocalWorkloadPolicy>(),
            Some(docker_handle.clone()),
        );
        let mut plane = temps_workload_plane::WorkloadPlane::new(
            db.clone(),
            temps_workload_plane::NodeDriver(driver),
            Arc::new(crate::services::cron_jobs::DeploymentEnvSource::new(
                deployment_service.clone(),
            )),
            audit,
            config,
        )
        .with_finalizer(Arc::new(crate::services::cron_jobs::CronRunFinalizer::new(
            db,
        )))
        .with_placement(attempt_placement);
        if let Some(provider) = volume_provider {
            plane = plane.with_volume_provider(provider);
        }
        // ADR-055 phase 10: runtimes the binary adds on the control plane
        // next to the node driver (the WASM driver, behind `temps-cli`'s
        // `wasm` feature). None registered: functions report it.
        if let Some(local) = context.get_service::<temps_workload_plane::LocalDrivers>() {
            for extra in local.drivers() {
                plane = plane.with_local_driver(extra.clone());
            }
        }
        // ADR-055 Phase 10: a host with a working Firecracker also runs
        // `micro_vm` deployment replicas on node 0. The explain endpoint is
        // told, so it answers as the plane schedules.
        if let Some(micro_vm) =
            context.get_service::<crate::services::plane_deployer::ControlPlaneMicroVmDriver>()
        {
            plane = plane.with_control_plane_driver(micro_vm.0.clone());
        }
        if let Some(placement) = placement.as_ref() {
            placement.set_control_plane_isolations(plane.control_plane_isolations());
        }
        // ADR-055 §8: the plane schedules from the product's node inventory
        // with the same threshold and control-plane policy as NodeScheduler.
        if let Some(placement) = placement {
            plane = plane
                .with_scheduler_config(placement.scheduler_config().clone())
                .with_inventory(placement);
        }
        let plane = Arc::new(plane);
        match plane.start() {
            // Dropping the handle leaves the reconciler running for the
            // life of the process.
            Ok(_handle) => {
                let node_state = context.require_service::<crate::services::NodeStateService>();
                node_state.set_plane(plane.clone());
                node_state.start_retention(node_service);
                cron_service.set_workload_plane(plane.clone());
                // Backups as jobs (Phase 9) read it from here.
                if let Some(slot) = context.get_service::<temps_workload_plane::PlaneSlot>() {
                    slot.set(plane.clone());
                }
                // `enforce` environments start replicas through it.
                if let Some(workflow) = context.get_service::<WorkflowExecutionService>() {
                    workflow.set_workload_plane(plane.clone());
                }
                // Rollback and promotion retire superseded `enforce`
                // replicas through it.
                deployment_service.set_workload_plane(plane.clone());
                // The shared container deployer answers for a replica Docker
                // cannot see (a microVM) through the plane: the health
                // monitor, the Containers view, metrics and logs all read it.
                if let Some(shared) =
                    context.get_service::<temps_deployer::replica_aware::ReplicaAwareDeployer>()
                {
                    shared.set_reader(Arc::new(
                        crate::services::plane_deployer::PlaneReplicaReader::new(plane.clone()),
                    ));
                }
                // microVM replicas have no Docker log stream; history follows
                // them through the plane.
                if let Some(source) = context.get_service::<crate::services::RemoteLogSourceImpl>()
                {
                    source.set_plane(plane.clone());
                }
                // Products registered beside deployments (functions) find
                // the started plane here.
                if let Some(shared) = context.get_service::<temps_workload_plane::SharedPlane>() {
                    shared.set(plane);
                }
                tracing::info!(
                    "Workload plane started; job crons are enabled and the node state stream \
                     is served"
                );
            }
            Err(e) => tracing::error!("Workload plane did not start: {e}"),
        }
    }
}

/// The resolvers the legacy deployer gives a container, read from the
/// proxy's slot at each create: only its address, so internal policy cannot
/// be bypassed through another nameserver (ADR-096), or Docker's default
/// while the proxy's resolver is not listening.
fn cluster_dns_resolver(
    slot: Arc<std::sync::RwLock<Option<std::net::IpAddr>>>,
) -> temps_workload::ResolverSource {
    temps_workload::ResolverSource::new(move || {
        slot.read()
            .ok()
            .and_then(|ip| ip.map(|ip| vec![ip.to_string()]))
            .map(temps_deployer::docker::dns_with_fallback)
    })
}

/// The control plane's Docker volume provider, when this process has a
/// Docker daemon for local workloads.
fn docker_volume_provider(
    policy: Option<Arc<temps_core::LocalWorkloadPolicy>>,
    docker: Option<Arc<temps_core::DockerHandle>>,
) -> Option<Arc<dyn temps_workload_volumes::VolumeProvider>> {
    if !temps_core::policy_or_default(policy).local_workloads_enabled() {
        return None;
    }
    let docker = docker.and_then(|handle| handle.cloned())?;
    Some(Arc::new(temps_workload_docker::DockerVolumeProvider::new(
        docker.as_ref().clone(),
    )))
}

impl Default for DeploymentsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for DeploymentsPlugin {
    fn name(&self) -> &'static str {
        "deployments"
    }

    /// The cross-crate services this plugin cannot be constructed without.
    /// Declared so a serve profile that skips one of their providers fails at
    /// startup with a list, instead of panicking inside `require_service`.
    fn required_services(&self) -> Vec<temps_core::plugin::RequiredService> {
        use temps_core::plugin::RequiredService;
        vec![
            RequiredService::of::<sea_orm::DatabaseConnection>(),
            RequiredService::of::<temps_deployment_logs::LogService>(),
            RequiredService::of::<temps_deployment_logs::DockerLogService>(),
            RequiredService::of::<temps_config::ConfigService>(),
            RequiredService::of::<temps_core::DockerHandle>(),
            RequiredService::of::<dyn temps_deployer::ContainerDeployer>(),
            RequiredService::of::<dyn temps_deployer::ImageBuilder>(),
            RequiredService::of::<dyn temps_deployer::static_deployer::StaticDeployer>(),
            RequiredService::of::<temps_screenshots::ScreenshotService>(),
            RequiredService::of::<temps_providers::ExternalServiceManager>(),
            RequiredService::of::<temps_error_tracking::DSNService>(),
            // Deliberately absent: `temps_blob::BlobService` is optional (see
            // `AppState::blob_service`) -- `BlobPlugin` skips registering it
            // when this process has no local Docker daemon.
            //
            // The recording service and recorder every workload kind shares
            // (`WorkloadEgressPlugin`): environments register with them in
            // phase two.
            RequiredService::of::<temps_workload_egress::EgressRecordingService>(),
            RequiredService::of::<temps_workload_egress::local::LocalEgressRecorder>(),
            // Likewise for public TCP and UDP ports (`WorkloadPortsPlugin`).
            RequiredService::of::<temps_workload_ports::PublicPortService>(),
            // Registered by startup before any plugin.
            RequiredService::of::<temps_core::CredentialLimitsSlot>(),
        ]
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Get required dependencies from the service registry
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let log_service = context.require_service::<temps_deployment_logs::LogService>();
            let config_service = context.require_service::<temps_config::ConfigService>();
            let queue_service = context.require_service::<dyn temps_core::JobQueue>();
            let docker_log_service =
                context.require_service::<temps_deployment_logs::DockerLogService>();
            // Always registered, in every profile; the daemon behind it is
            // not always there. Resolved lazily via `.require()` at each
            // point of use, so a control-plane process (no local daemon)
            // never panics here at registration.
            let docker_handle = context.require_service::<temps_core::DockerHandle>();
            // ADR-135: what this machine refuses whatever the API is asked,
            // loaded from its host policy file before the console started.
            // Required: a deployment path built without it would apply
            // exceptions and open exec sessions this host's operator denied.
            let host_policy = temps_host_policy::LocalHostPolicy::control_plane(
                context.require_service::<temps_host_policy::HostPolicy>(),
            );
            // Whether this process may run containers itself. Absent in
            // embeddings that never register one, which keeps the historical
            // single-binary behaviour (see `LocalWorkloadPolicy::default`).
            let local_workloads = temps_core::policy_or_default(
                context.get_service::<temps_core::LocalWorkloadPolicy>(),
            );
            let deployer = context.require_service::<dyn temps_deployer::ContainerDeployer>();
            let git_provider = context.require_service::<dyn temps_git::GitProviderManagerTrait>();
            let image_builder = context.require_service::<dyn temps_deployer::ImageBuilder>();
            let git_provider_manager = context.require_service::<temps_git::GitProviderManager>();
            let encryption_service = context.require_service::<temps_core::EncryptionService>();

            // Anonymous telemetry reporter (optional). Defaults to a no-op when
            // the TelemetryPlugin isn't registered, so deploys never depend on it.
            let telemetry = context
                .get_service::<dyn temps_core::telemetry::TelemetryReporter>()
                .unwrap_or_else(|| Arc::new(temps_core::telemetry::NoopTelemetryReporter));

            // The accounts that pull private images.
            let registry_logins = context
                .require_service::<temps_registry_logins::RegistryLoginService>()
                as Arc<dyn temps_registry_logins::RegistryCredentialSource>;

            // Required: without it, stopping the server would leave the
            // shells of open container terminals running.
            let exit = context.require_service::<temps_core::HandoffGates>();

            // Create DeploymentService
            let workload_sources = context
                .require_service::<temps_core::WorkloadSources>()
                .as_ref()
                .clone();
            let deployment_service = Arc::new(
                DeploymentService::new(
                    db.clone(),
                    log_service.clone(),
                    config_service.clone(),
                    queue_service.clone(),
                    docker_log_service,
                    docker_handle.clone(),
                    deployer.clone(),
                    image_builder.clone(),
                    encryption_service.clone(),
                    host_policy.clone(),
                    registry_logins.clone(),
                )
                .with_workload_sources(workload_sources.clone())
                .with_exit(exit.as_ref().clone()),
            );
            // Wire telemetry for deploy-funnel events (rollback_triggered).
            deployment_service.set_telemetry(telemetry.clone());
            let environment_addresses =
                context.get_service::<temps_core::environment_address::EnvironmentAddressSlot>();
            if let Some(slot) = environment_addresses.clone() {
                deployment_service.set_environment_addresses(slot);
            }
            context.register_service(deployment_service.clone());
            // Deploy-failure reporting (redact + preview + send). See
            // `crate::services::failure_report_service` -- deliberately
            // separate from the anonymous telemetry pipeline, which never
            // carries free text. Built here rather than in `configure_routes`
            // so an HTTP client failure fails startup with a typed error.
            let failure_report_service = crate::services::FailureReportService::new(
                deployment_service.clone(),
                log_service.clone(),
                encryption_service.clone(),
            )
            .map_err(|error| PluginError::PluginRegistrationFailed {
                plugin_name: "deployments".to_string(),
                error: format!("Failed to build FailureReportService: {error}"),
            })?;
            context.register_service(Arc::new(failure_report_service));
            // The node state stream (ADR-055 §7). Registered now so the
            // node routes can be built; the plane is handed to it once it
            // starts, in `initialize_plugin_services`.
            context.register_service(Arc::new(crate::services::NodeStateService::new()));
            let runtime_resolver =
                deployment_service.clone() as Arc<dyn temps_monitoring::ContainerRuntimeResolver>;
            context.register_service(runtime_resolver);

            // Preserve uploaded archives until runtime cleanup succeeds, then
            // remove them before the project rows cascade away.
            let project_cleanup =
                deployment_service.clone() as Arc<dyn temps_core::ProjectArchiveCleaner>;
            context.register_service(project_cleanup);

            // Also register as DeploymentCanceller trait for temps-environments
            let deployment_canceller =
                deployment_service.clone() as Arc<dyn temps_core::DeploymentCanceller>;
            context.register_service(deployment_canceller);

            let deployment_container_cleaner =
                deployment_service.clone() as Arc<dyn temps_core::DeploymentContainerCleaner>;
            context.register_service(deployment_container_cleaner);

            // Read a deleted project's built images before its rows cascade
            // away, and remove them from every runtime holding them after.
            let project_image_cleaner =
                deployment_service.clone() as Arc<dyn temps_core::ProjectImageCleaner>;
            context.register_service(project_image_cleaner);

            // Where the durable workflows engine invokes an environment's code
            // (ADR-106): the current deployment's healthy replicas. Absent in
            // embeddings that never register a runtime context, which keeps
            // the historical host behaviour, as for `LocalWorkloadPolicy`.
            let runtime_context = context
                .get_service::<temps_core::RuntimeContext>()
                .unwrap_or_else(|| Arc::new(temps_core::RuntimeContext::host()));
            let executor_endpoints: Arc<dyn temps_core::ExecutorEndpoints> = Arc::new(
                crate::services::DeploymentExecutorEndpoints::new(db.clone(), runtime_context),
            );
            context.register_service(executor_endpoints);

            // Remote container log source — lets the log-aggregator collect logs
            // from containers on remote worker nodes into searchable history. The
            // aggregator picks this up via get_service and runs its reconcile
            // loop; single-node setups simply have nothing to collect.
            let remote_log_source = Arc::new(crate::services::RemoteLogSourceImpl::new(
                db.clone(),
                config_service.clone(),
                encryption_service.clone(),
            ));
            // The concrete type too, so the started plane can be attached for
            // the microVM replicas Docker cannot read.
            context.register_service(remote_log_source.clone());
            context.register_service(
                remote_log_source as Arc<dyn temps_log_aggregator::RemoteContainerLogSource>,
            );

            // Cancel any running deployments from previous server instance
            // Complete restart reconciliation before the durable queue consumer
            // starts. Spawning this used to race a replayed deployment: the new
            // workflow could transition to running and then be cancelled by the
            // predecessor cleanup task.
            deployment_service
                .cancel_running_deployments(
                    crate::services::job_processor::SERVER_RESTART_CANCELLED_REASON,
                )
                .await
                .map_err(|error| {
                    PluginError::InitializationFailed(format!(
                        "failed to reconcile running deployments before queue startup: {error}"
                    ))
                })?;

            // Get encryption service for deployment token encryption (needed by cron service and workflow planner)
            let encryption_service = context.require_service::<temps_core::EncryptionService>();

            // Create DeploymentTokenService for cron secret retrieval
            // This instance backs the token routes, so the tokens somebody
            // makes through it follow the limits in the slot startup
            // registered.
            let deployment_token_service = Arc::new(
                crate::services::deployment_token_service::DeploymentTokenService::new(
                    db.clone(),
                    encryption_service.clone(),
                )
                .with_credential_limits(
                    context.require_service::<temps_core::CredentialLimitsSlot>(),
                ),
            );
            // Register so other plugins (e.g. workspace) can resolve it via the service registry.
            context.register_service(deployment_token_service.clone());
            // Mints the `TEMPS_API_TOKEN` of project-attached workspace sandboxes.
            let sandbox_api_tokens: Arc<dyn temps_core::SandboxApiTokenIssuer> =
                deployment_token_service.clone();
            context.register_service(sandbox_api_tokens);

            // Create DatabaseCronConfigService to manage cron jobs
            let database_cron_service = Arc::new(
                crate::services::DatabaseCronConfigService::new(
                    db.clone(),
                    queue_service.clone(),
                    deployment_token_service.clone(),
                    encryption_service.clone(),
                )
                .map_err(|error| PluginError::PluginRegistrationFailed {
                    plugin_name: "deployments".to_string(),
                    error: error.to_string(),
                })?,
            );
            let cron_service =
                database_cron_service.clone() as Arc<dyn crate::jobs::CronConfigService>;

            // Register database_cron_service for handlers
            context.register_service(database_cron_service.clone());

            // Create DatabaseMetricAlertConfigService for reconciling .temps.yaml alerts.
            let database_alert_service = Arc::new(
                crate::services::DatabaseMetricAlertConfigService::new(db.clone()),
            );
            let alert_service =
                database_alert_service.clone() as Arc<dyn crate::jobs::MetricAlertConfigService>;

            // Start cron scheduler in background
            let scheduler_service = database_cron_service.clone();
            tokio::spawn(async move {
                tracing::debug!("Starting cron scheduler");
                scheduler_service.start_cron_scheduler().await;
            });

            // One-paste node pairing (ADR 048 D2b): dial the nodes operators
            // are pairing until they answer with their WireGuard key. Only
            // UDP out, so it runs whether or not this process has workloads.
            crate::services::node_pairing::spawn_pairing_initiator(
                db.clone(),
                encryption_service.clone(),
            );
            // Servers being added over SSH (ADR 048 D2c) lost their sessions
            // with the previous process.
            match crate::services::node_ssh_enrollment::fail_interrupted(&db).await {
                Ok(0) => {}
                Ok(count) => tracing::warn!(
                    count,
                    "marked SSH enrollments interrupted by the restart as failed"
                ),
                Err(error) => {
                    tracing::warn!(%error, "could not mark interrupted SSH enrollments as failed")
                }
            }

            let ci_dispatch = crate::services::ci_dispatch::CiDispatchService::new(
                db.clone(),
                encryption_service.clone(),
                config_service.data_dir(),
            )
            .map_err(|error| PluginError::InitializationFailed(error.to_string()))?;
            // The only instance: the deployment job that executes a CI build
            // and the routes its runner calls share this one's state, so every
            // user takes it from the registry.
            let ci_dispatch = Arc::new(ci_dispatch);
            context.register_service(ci_dispatch.clone());
            if let Err(error) = ci_dispatch.reconcile().await {
                tracing::warn!(%error, "CI cancellation reconciliation pending; leases remain fenced by deployment state and will be retried");
            }
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    if let Err(error) = ci_dispatch.reconcile().await {
                        tracing::warn!(%error, "CI cancellation reconciliation failed; will retry");
                    }
                }
            });

            // Resolve the CAS asset store backend once and share it across every
            // write-side consumer in this plugin (the cleanup service below, and
            // the workflow execution service further down). `TEMPS_STATIC_STORAGE_BACKEND`
            // is unset for every existing self-hosted install, so this resolves to
            // the same `FsFileStore` under `TEMPS_DATA_DIR/cas` as before this change.
            // No byte cache here: caching only matters for the proxy's *read* path
            // (see `temps-proxy/src/server.rs`), never for these write-side uses.
            let instance_id = config_service
                .stateless_instance_id()
                .await
                .map_err(|error| PluginError::PluginRegistrationFailed {
                    plugin_name: "deployments".to_string(),
                    error: format!("Could not read persisted installation mode: {error}"),
                })?;
            let stateless_storage =
                temps_file_store::s3_config::resolve_stateless_storage_for(instance_id.as_deref())
                    .map_err(|error| PluginError::PluginRegistrationFailed {
                        plugin_name: "deployments".to_string(),
                        error: error.to_string(),
                    })?;
            let cas_file_store: Arc<dyn temps_file_store::FileStore> =
                match temps_file_store::s3_config::resolve_static_storage_backend_for(
                    &stateless_storage,
                )
                .map_err(|error| PluginError::PluginRegistrationFailed {
                    plugin_name: "deployments".to_string(),
                    error: format!("❌ CAS asset store configuration is invalid\n\n{error}"),
                })? {
                    temps_file_store::s3_config::StaticStorageBackend::Filesystem => {
                        let cas_dir = config_service.data_dir().join("cas");
                        Arc::new(temps_file_store::fs_store::FsFileStore::new(cas_dir))
                    }
                    temps_file_store::s3_config::StaticStorageBackend::S3(s3_config) => {
                        tracing::info!(
                            bucket = %s3_config.bucket,
                            region = %s3_config.region,
                            "CAS assets will be persisted to S3 (TEMPS_STATIC_STORAGE_BACKEND=s3)"
                        );
                        Arc::new(temps_file_store::s3_store::S3FileStore::new(s3_config))
                    }
                };

            // Start Docker cleanup scheduler in background (nightly cleanup at 2 AM UTC)
            let cleanup_file_store = cas_file_store.clone();
            // Operator-configured image retention (settings row, not an env
            // var). Falls back to the built-in default when settings cannot be
            // read so a transient DB hiccup at boot cannot silently disable or
            // over-aggressively enable image pruning.
            let image_retention = match config_service.get_settings().await {
                Ok(settings) => settings.image_retention,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "Could not read image retention settings; using defaults"
                    );
                    temps_config::ImageRetentionSettings::default()
                }
            };
            // Images of deleted projects: swept on this host when it runs
            // workloads, and on every reachable worker node through its
            // agent, with this install's owner ID (database row + data
            // directory marker).
            let orphan_sweeper =
                temps_docker_housekeeping::services::orphaned_images::OrphanImageSweeper::new(
                    db.clone(),
                )
                .with_local_daemon(local_workloads.local_workloads_enabled().then(|| {
                    Arc::new(crate::services::DefaultDockerClient)
                        as Arc<dyn temps_docker_housekeeping::services::orphaned_images::OwnedImageDaemon>
                }))
                .with_worker_daemons(deployment_service.clone()
                    as Arc<dyn temps_docker_housekeeping::services::orphaned_images::WorkerImageDaemons>)
                .with_data_dir(config_service.data_dir());
            let docker_cleanup = Arc::new(
                crate::services::DockerCleanupService::new(
                    Arc::new(crate::services::DefaultDockerClient),
                    db.clone(),
                    cleanup_file_store,
                )
                .with_static_dir(config_service.static_dir())
                .with_image_retention(&image_retention)
                .with_config_service(config_service.clone())
                .with_orphan_sweeper(orphan_sweeper),
            );
            // Names Temps did not give, on images uploaded to an older
            // version. In the background, once per server.
            let uploaded_image_names = Arc::new(
                temps_docker_housekeeping::services::uploaded_image_names::UploadedImageNamesService::new(
                    db.clone(),
                    encryption_service.clone(),
                    config_service.clone(),
                    local_workloads.local_workloads_enabled().then(|| {
                        Arc::new(crate::services::DefaultDockerClient)
                            as Arc<dyn temps_docker_housekeeping::services::uploaded_image_names::ImageNameHost>
                    }),
                    deployment_service.clone(),
                ),
            );
            context.register_service(uploaded_image_names.clone());
            tokio::spawn(async move { uploaded_image_names.run().await });
            // Checkouts that older versions left in /tmp. In the background:
            // the first sweep may delete gigabytes and must not delay startup.
            #[cfg(target_os = "linux")]
            crate::scratch::sweep::ScratchSweeper::new(
                &crate::scratch::DeploymentScratchRoot::new(&config_service.data_dir()),
                Arc::new(crate::scratch::sweep::DockerContainerMounts::new(
                    docker_handle.clone(),
                )),
                Arc::new(crate::scratch::sweep::DatabaseRecords::new(db.clone())),
            )
            .spawn();
            // The cleanup scheduler prunes images, containers and build cache
            // on THIS host's Docker daemon. With no local workloads there is
            // nothing of ours on it to prune, so the nightly sweep would only
            // wake up to fail against an absent socket.
            if local_workloads.local_workloads_enabled() {
                tokio::spawn({
                    let cleanup_service = docker_cleanup.clone();
                    async move {
                        tracing::debug!("Starting Docker cleanup scheduler");
                        cleanup_service.start_cleanup_scheduler().await;
                    }
                });
            } else {
                tracing::info!(
                    "local workloads are disabled for this process; not starting the Docker \
                     cleanup scheduler (worker nodes prune their own daemons), only the sweep \
                     of worker nodes' images of deleted projects"
                );
                // A worker's own housekeeping has no database, so it cannot
                // tell a deleted project's image from a live one: the
                // control plane sweeps workers whether or not it runs
                // workloads itself.
                tokio::spawn({
                    let cleanup_service = docker_cleanup.clone();
                    async move {
                        cleanup_service.start_orphan_sweep_scheduler().await;
                    }
                });
            }

            // Get screenshot service (required)
            let screenshot_service =
                context.require_service::<temps_screenshots::ScreenshotService>();

            // Get static deployer (required)
            let static_deployer =
                context.require_service::<dyn temps_deployer::static_deployer::StaticDeployer>();

            // Late-bind the Compose executor onto DeploymentService, but only
            // when this process actually has a local Docker daemon. A
            // Compose-based cleanup has no daemon-independent behaviour to
            // keep working (see `PostgresUpgradeService` for a contrast
            // where most methods don't need Docker at all), so on
            // `--profile control-plane` there is nothing to construct here:
            // `DeploymentService::cleanup_containers` already treats an unset
            // compose executor as "nothing Compose-managed to sweep" and
            // skips it, rather than needing an `Option` threaded through.
            if let Some(docker) = docker_handle.cloned() {
                let mut executor = temps_deployer::compose::ComposeExecutor::new(
                    docker,
                    config_service.data_dir(),
                )
                .with_host_policy(host_policy.policy().clone(), host_policy.node());
                if let Some(hosts) = context.get_service::<temps_workload::HostsSource>() {
                    executor = executor.with_node_hosts(hosts.as_ref().clone());
                }
                deployment_service.set_compose_executor(Arc::new(executor));
            } else {
                tracing::info!(
                    "local workloads are disabled for this process; Compose-managed \
                     volumes/networks will not be cleaned up locally on project/environment \
                     deletion (worker nodes clean up their own)"
                );
            }

            // One capture slot per deployment, shared by the pipeline's
            // TakeScreenshotJob and on-demand `take_screenshot` operations.
            let capture_guard = Arc::new(crate::jobs::DeploymentCaptureGuard::default());
            context.register_service(capture_guard.clone());

            // Create WorkflowExecutionService
            let workflow_execution_service = Arc::new(
                WorkflowExecutionService::new(
                    db.clone(),
                    queue_service.clone(),
                    git_provider,
                    image_builder.clone(),
                    deployer,
                    static_deployer,
                    log_service.clone(),
                    cron_service,
                    alert_service,
                    context
                        .get_service::<dyn crate::jobs::AgentSyncService>()
                        .unwrap_or_else(|| Arc::new(crate::jobs::NoOpAgentSyncService)),
                    config_service.clone(),
                    screenshot_service,
                    capture_guard.clone(),
                    docker_handle,
                    context.require_service::<crate::services::ci_dispatch::CiDispatchService>(),
                    host_policy.clone(),
                    registry_logins.clone(),
                )
                .with_workload_sources(workload_sources.clone()),
            );

            // Wire SourceMapService for auto-capture during deployments (optional)
            if let Some(source_map_service) =
                context.get_service::<temps_error_tracking::services::SourceMapService>()
            {
                workflow_execution_service.set_source_map_service(source_map_service);
                tracing::debug!("Source map service wired into workflow execution service");
            }

            // Wire NodeScheduler for multi-node deployments. It needs the
            // control plane's own container platform so the `Local` slot takes
            // part in architecture filtering like any worker: on a cluster
            // where the CP is amd64 and an arm64-only image is deployed, Local
            // must drop out of the pool instead of taking the replica.
            let node_service = Arc::new(crate::services::NodeService::new(db.clone()));
            let node_scheduler = Arc::new(
                crate::services::NodeScheduler::new(node_service.clone())
                    .with_platform_source(image_builder.clone())
                    // Without this the `Local` slot stays in the pool even in a
                    // profile with no Docker daemon, and a zero-node install
                    // would place every replica on a host that cannot start it.
                    .with_local_workloads_enabled(local_workloads.local_workloads_enabled())
                    // ADR 045: the control plane's OWN grant, so a project
                    // granted host Docker access can be placed on `Local`
                    // when — and only when — this process grants it.
                    .with_docker_socket_grant(
                        temps_core::docker_socket_grant::process_grant().clone(),
                    ),
            );
            workflow_execution_service.set_node_scheduler(node_scheduler.clone());

            // ADR-055 Phase 5: the unified scheduler's view of the nodes,
            // built from the same settings as NodeScheduler so a shadow run
            // differs only where the ADR says it does. Feeds the workload
            // plane's scheduler and the admin placement API.
            let workload_placement = Arc::new(crate::services::WorkloadPlacementService::new(
                db.clone(),
                node_service,
                config_service.clone(),
                &node_scheduler,
            ));
            workflow_execution_service.set_workload_placement(workload_placement.clone());
            context.register_service(workload_placement);

            // ADR-055 Phase 9: environment volumes, and the slot the backup
            // plugin reads the plane from once it starts.
            let volume_provider: Option<Arc<dyn temps_workload_volumes::VolumeProvider>> =
                docker_volume_provider(
                    context.get_service::<temps_core::LocalWorkloadPolicy>(),
                    context.get_service::<temps_core::DockerHandle>(),
                );
            context.register_service(Arc::new(crate::services::WorkloadVolumeService::new(
                db.clone(),
                volume_provider,
            )));
            context.register_service(Arc::new(temps_workload_plane::PlaneSlot::new()));
            // A process with no Docker compiles external plugins on a joined
            // worker; the external-plugins plugin looks this service up.
            if let Some(encryption_service) = context.get_service::<temps_core::EncryptionService>()
            {
                let builder: Arc<dyn temps_core::plugin_builder::RemotePluginBuilder> = Arc::new(
                    crate::services::node_plugin_builder::NodePluginBuilder::new(
                        node_scheduler.clone(),
                        config_service.clone(),
                        encryption_service,
                    ),
                );
                context.register_service(builder);
            }
            deployment_service.set_node_scheduler(node_scheduler);

            // Wire encryption service for decrypting node tokens during remote deployments
            if let Some(encryption_service) = context.get_service::<temps_core::EncryptionService>()
            {
                workflow_execution_service.set_encryption_service(encryption_service);
            }
            tracing::debug!("Node scheduler wired into workflow execution service");

            // Wire content-addressable file store for static asset deduplication
            // (same shared instance resolved once above — filesystem by default,
            // S3 when TEMPS_STATIC_STORAGE_BACKEND=s3).
            workflow_execution_service.set_file_store(cas_file_store.clone());
            tracing::debug!("File store wired into workflow execution service");

            // Wire telemetry for deploy-funnel events (deploy_attempted,
            // deploy_succeeded, deploy_failed, first_deploy_succeeded).
            workflow_execution_service.set_telemetry(telemetry.clone());
            tracing::debug!("Telemetry wired into workflow execution service");
            if let Some(slot) = environment_addresses.clone() {
                workflow_execution_service.set_environment_addresses(slot);
            }

            // The audit sink is wired in `initialize_plugin_services`, which is
            // the first phase where every plugin has registered.

            // Get ExternalServiceManager for accessing external service env vars
            let external_service_manager =
                context.require_service::<temps_providers::ExternalServiceManager>();

            // Get DSN service for automatic Sentry DSN generation (required)
            let dsn_service = context.require_service::<temps_error_tracking::DSNService>();

            // Create JobProcessor with workflow execution capability
            let job_receiver = queue_service.subscribe_durable(temps_queue::DEPLOYMENT_CONSUMER);
            let workflow_planner = Arc::new(
                WorkflowPlanner::new(
                    db.clone(),
                    log_service.clone(),
                    external_service_manager.clone(),
                    config_service.clone(),
                    dsn_service.clone(),
                    encryption_service.clone(),
                )
                .with_workload_sources(workload_sources.clone()),
            );
            deployment_service.set_workflow_planner(workflow_planner.clone());
            let source_drop_planner = workflow_planner.clone();

            // Capture the secrets-resolver handle BEFORE moving workflow_planner
            // into the job processor.  This is the two-phase handoff: the actual
            // EE resolver (if any) is written into this slot in
            // initialize_plugin_services, which runs only after every plugin has
            // registered its services.  Any EE plugin that registers a
            // SecretsManagerResolver will register AFTER this plugin, so looking
            // it up here with get_service would always return None.
            let secrets_resolver_handle = workflow_planner.secrets_resolver_handle();

            // Wire the shared environment-variable resolver into
            // DeploymentService. It shares the same late-bound EE secrets
            // resolver as WorkflowPlanner so normal, promotion, and rollback
            // deployments use the same precedence layers.
            let env_resolver = Arc::new(crate::services::env_resolver::DeploymentEnvResolver {
                db: db.clone(),
                encryption_service: encryption_service.clone(),
                config_service: config_service.clone(),
                external_service_manager: external_service_manager.clone(),
                dsn_service: dsn_service.clone(),
                deployment_token_service: deployment_token_service.clone(),
                secrets_resolver: secrets_resolver_handle.clone(),
            });
            deployment_service.set_env_resolver(env_resolver);

            // Clone workflow_execution_service before passing to job processor
            // (the job processor takes ownership, but we need to register it too)
            let workflow_execution_service_for_processor = workflow_execution_service.clone();

            let job_processor = JobProcessorService::with_external_service_manager(
                db.clone(),
                job_receiver,
                queue_service.clone(),
                workflow_execution_service_for_processor,
                workflow_planner,
                git_provider_manager,
            );

            // Capture a handle to the job processor's gate slot before it's
            // parked for phase 2 below. Any plugin that registers after this
            // one would still be unregistered at this point, so looking the
            // gate up here with get_service would always find nothing —
            // initialize_plugin_services (below) does the actual lookup once
            // every plugin has registered.
            if self
                .deployment_gate_slot
                .set(job_processor.deployment_gate_handle())
                .is_err()
            {
                unreachable!("register_services runs exactly once per plugin instance");
            }

            if self
                .secrets_resolver_slot
                .set(secrets_resolver_handle)
                .is_err()
            {
                unreachable!("register_services runs exactly once per plugin instance");
            }

            let deployment_gate = self.deployment_gate_slot.get().cloned().ok_or_else(|| {
                PluginError::InitializationFailed(
                    "deployment gate slot was not initialized for source Drop".to_string(),
                )
            })?;
            let source_drop_service = Arc::new(crate::services::SourceDropService::new(
                db.clone(),
                config_service.data_dir(),
                source_drop_planner,
                workflow_execution_service.clone(),
                queue_service.clone(),
                deployment_gate,
                config_service
                    .is_stateless_installation()
                    .await
                    .map_err(|error| {
                        PluginError::InitializationFailed(format!(
                        "could not resolve stateless configuration for source Drop service: {error}"
                    ))
                    })?,
            ));
            context.register_service(source_drop_service.clone());
            let source_drop_deployer =
                source_drop_service as Arc<dyn temps_core::SourceDropDeployer>;
            context.register_service(source_drop_deployer);

            // Hand the processor to phase 2 rather than spawning it here.
            // `register_services` runs in plugin-registration order, before
            // any later plugin has registered anything, so a processor started
            // at this point is already draining the queue while the audit
            // logger, the deployment gate and the secrets resolver are all
            // still unwired. A deployment queued at boot could therefore be
            // processed in that window and, if it mounted the host Docker
            // socket, skip the ADR-045 `DEPLOYMENT_DOCKER_SOCKET_MOUNTED`
            // audit write entirely — silently, since the deployment itself
            // succeeds. `initialize_plugin_services` spawns it once wiring is
            // complete; `PluginManager::initialize_plugins` always runs both
            // phases, so this is a delay, never a skipped start.
            if self
                .pending_job_processor
                .lock()
                .await
                .replace(job_processor)
                .is_some()
            {
                unreachable!("register_services runs exactly once per plugin instance");
            }

            // Compose configuration checks outside a deployment: the
            // "Run compose check" action, the settings preview (via the
            // `ComposeConfigurationChecker` trait, so temps-git runs the
            // deploy job's own validation without depending on this crate),
            // the host Compose CLI status and post-upgrade revalidation.
            let compose_check_service = Arc::new(
                crate::services::compose_check_service::ComposeCheckService::new(
                    context.require_service::<sea_orm::DatabaseConnection>(),
                    context.require_service::<temps_core::EncryptionService>(),
                    context.require_service::<temps_git::GitProviderManager>(),
                    // With this server's host policy, so "Run compose check" and
                    // the settings preview reject what a deployment here would.
                    Arc::new(
                        temps_deployer::compose::ComposeExecutor::new_with_handle(
                            context.require_service::<temps_core::DockerHandle>(),
                            config_service.data_dir(),
                        )
                        .with_host_policy(host_policy.policy().clone(), host_policy.node()),
                    ),
                )
                .with_workload_sources(
                    context
                        .require_service::<temps_core::WorkloadSources>()
                        .as_ref()
                        .clone(),
                )
                .with_local_workloads_enabled(
                    temps_core::policy_or_default(
                        context.get_service::<temps_core::LocalWorkloadPolicy>(),
                    )
                    .local_workloads_enabled(),
                ),
            );
            context.register_service(compose_check_service.clone());
            let compose_checker: Arc<
                dyn temps_presets::compose_check::ComposeConfigurationChecker,
            > = compose_check_service.clone();
            context.register_service(compose_checker);
            // Probe once at startup: an outdated Compose CLI is reported as a
            // platform warning before the first deployment hits it.
            tokio::spawn({
                let service = compose_check_service.clone();
                async move {
                    service.probe_host().await;
                }
            });
            // Re-check Compose projects whose stored check predates this
            // binary's validation rules, after boot has settled. Sequential
            // and one-shot; see `revalidate_outdated_projects`.
            tokio::spawn({
                let service = compose_check_service;
                async move {
                    tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                    match service.revalidate_outdated_projects().await {
                        Ok(0) => tracing::debug!("Compose revalidation found no failing projects"),
                        Ok(flagged) => tracing::warn!(
                            flagged,
                            "Compose revalidation flagged project(s) that would fail their next deployment; see each project's Git settings"
                        ),
                        Err(error) => {
                            tracing::error!("Compose revalidation after upgrade failed: {error}")
                        }
                    }
                }
            });

            // Get the db connection for RemoteDeploymentService
            let db_for_remote = context.require_service::<sea_orm::DatabaseConnection>();

            // Create RemoteDeploymentService
            let remote_deployment_service =
                Arc::new(crate::services::RemoteDeploymentService::new(db_for_remote));
            context.register_service(remote_deployment_service);

            // Register WorkflowExecutionService for use in remote deployments
            context.register_service(workflow_execution_service);

            context.register_service(Arc::new(
                crate::services::runtime_health::RuntimeHealthService::new(
                    context.require_service::<sea_orm::DatabaseConnection>(),
                    context.require_service::<DeploymentService>(),
                    context.require_service::<temps_core::DockerHandle>(),
                ),
            ));

            tracing::debug!("Deployments plugin services registered successfully");
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // ADR-135 §9: when this control plane's host policy file differs
            // from the policy last recorded for it, say so in the audit log.
            // In the background: it reads the audit log, and startup must not
            // wait on that. A failure is logged and changes nothing else.
            let recorder =
                temps_nodes::services::host_policy_overview::HostPolicyOverviewService::new(
                    context.require_service::<sea_orm::DatabaseConnection>(),
                    temps_host_policy::LocalHostPolicy::control_plane(
                        context.require_service::<temps_host_policy::HostPolicy>(),
                    ),
                    context.require_service::<dyn temps_core::AuditLogger>(),
                );
            tokio::spawn(async move {
                match recorder.record_control_plane_policy().await {
                    Ok(changes) if !changes.is_empty() => tracing::info!(
                        added = ?changes.added_capabilities,
                        removed = ?changes.removed_capabilities,
                        added_compose_pins = ?changes.added_compose_pins,
                        removed_compose_pins = ?changes.removed_compose_pins,
                        "This control plane's host policy changed since it was last recorded; \
                         recorded in the audit log"
                    ),
                    Ok(_) => {}
                    Err(error) => tracing::warn!(
                        %error,
                        "Could not compare this control plane's host policy with the one last \
                         recorded"
                    ),
                }
            });
            let runtime_health =
                context.require_service::<crate::services::runtime_health::RuntimeHealthService>();
            runtime_health
                .set_alarm_service(context.require_service::<temps_monitoring::AlarmService>());
            runtime_health.start();
            // A failover recovery redeploy that fails raises an alarm instead
            // of leaving the environment down without a word.
            std::sync::Arc::new(crate::services::FailoverRecoveryAlarms::new(
                context.require_service::<sea_orm::DatabaseConnection>(),
                context.require_service::<temps_monitoring::AlarmService>(),
            ))
            .spawn(context.require_service::<dyn temps_core::JobQueue>());
            // Every other failed deployment notifies through the alarm
            // service, as the notification preferences ask.
            std::sync::Arc::new(crate::services::DeploymentFailureAlarms::new(
                context.require_service::<sea_orm::DatabaseConnection>(),
                context.require_service::<temps_monitoring::AlarmService>(),
                context.require_service::<temps_notifications::NotificationPreferencesService>(),
            ))
            .spawn(context.require_service::<dyn temps_core::JobQueue>());
            wire_egress_recording(context).await;
            // ADR-142: environments can hold public TCP and UDP ports.
            let public_ports =
                std::sync::Arc::new(crate::services::public_ports::PublicPortRollout::new(
                    context.require_service::<sea_orm::DatabaseConnection>(),
                    context.require_service::<temps_workload_ports::PublicPortService>(),
                    context.require_service::<dyn temps_deployer::ContainerDeployer>(),
                    context.require_service::<temps_config::ConfigService>(),
                    context.require_service::<temps_core::EncryptionService>(),
                    context.require_service::<dyn temps_core::JobQueue>(),
                ));
            context
                .require_service::<WorkflowExecutionService>()
                .set_public_ports(public_ports.clone());
            context
                .require_service::<DeploymentService>()
                .set_public_ports(public_ports);
            context
                .require_service::<temps_workload_ports::PublicPortService>()
                .register(Arc::new(
                    crate::services::public_ports::EnvironmentPortsAdapter::new(
                        context.require_service::<sea_orm::DatabaseConnection>(),
                        context.require_service::<DeploymentService>(),
                        temps_core::policy_or_default(
                            context.get_service::<temps_core::LocalWorkloadPolicy>(),
                        )
                        .local_workloads_enabled(),
                    ),
                ));
            // Runs after every plugin has registered its services, so this
            // is the first point at which an optional DeploymentGate (e.g.
            // from a plugin implementing manual approvals) can actually be
            // found.
            if let Some(slot) = self.deployment_gate_slot.get() {
                if let Some(gate) = context.get_service::<dyn temps_core::DeploymentGate>() {
                    *slot.write().await = Some(gate);
                    tracing::debug!("Deployment gate wired into job processor");
                }
            }

            // An optional last check on images (e.g. from a plugin verifying
            // signatures). These start containers from a project's image: the
            // workflow for ordinary deploys, DeploymentService for rollback
            // and promotion, the cron scheduler for `job` runs.
            if let Some(admission) =
                context.get_service::<dyn temps_deployer::image_admission::ImageAdmission>()
            {
                context
                    .require_service::<WorkflowExecutionService>()
                    .set_image_admission(admission.clone());
                let deployments = context.require_service::<DeploymentService>();
                deployments.set_image_admission(admission);
                context
                    .require_service::<crate::services::DatabaseCronConfigService>()
                    .set_image_check(deployments);
                tracing::debug!("Image admission wired into deployments");
            }

            // Wire the optional EE-provided SecretsManagerResolver into the
            // WorkflowPlanner.  Uses get_service (not require_service) so that
            // OSS-only builds — where no EE plugin registers the resolver —
            // continue to work without secrets support (strict no-op).
            if let Some(slot) = self.secrets_resolver_slot.get() {
                if let Some(resolver) =
                    context.get_service::<dyn temps_core::SecretsManagerResolver>()
                {
                    *slot.write().await = Some(resolver);
                    tracing::debug!("SecretsManagerResolver wired into WorkflowPlanner");
                }
            }

            // Failed cron invocations raise alarms (#1289). The monitoring
            // plugin registers after this one, so the alarm service is only
            // resolvable here.
            match (
                context.get_service::<temps_monitoring::alarm_service::AlarmService>(),
                context.get_service::<crate::services::DatabaseCronConfigService>(),
            ) {
                (Some(alarm_service), Some(cron_service)) => {
                    cron_service.set_alarm_service(alarm_service);
                    tracing::debug!("AlarmService wired into cron scheduler");
                }
                (None, _) => tracing::warn!(
                    "AlarmService not available - failed cron invocations will only be \
                     recorded in their execution history, with no alarm or notification"
                ),
                (Some(_), None) => tracing::warn!(
                    "Cron scheduler service is not registered; cron failure alarms are off"
                ),
            }

            // `workflow` crons start durable workflow runs (ADR-106 §9).
            // The workflows plugin may register after this one, so its
            // control is only resolvable here.
            match (
                context.get_service::<dyn temps_core::WorkflowControl>(),
                context.get_service::<crate::services::DatabaseCronConfigService>(),
            ) {
                (Some(control), Some(cron_service)) => {
                    cron_service.set_workflow_control(control.clone());
                    context
                        .require_service::<WorkflowExecutionService>()
                        .set_workflow_control(control);
                    tracing::debug!("workflow control wired into cron scheduler");
                }
                (None, _) => tracing::info!(
                    "durable workflows are not loaded: workflow crons are recorded as failed \
                     with that reason"
                ),
                (Some(_), None) => tracing::warn!(
                    "Cron scheduler service is not registered; workflow crons cannot run"
                ),
            }

            // The workload plane runs `job` crons (ADR-055 §14). Built here,
            // not at registration, because it audit-logs its admission
            // refusals and the audit logger is only resolvable now. Started
            // once per process. `http` crons never touch it.
            self.start_workload_plane(context).await;

            // Wire auditing for deploy-path security events — currently the
            // ADR-045 record that a deployment received the host Docker
            // socket. Optional: an install with no audit sink still deploys,
            // it just logs the event instead of persisting it.
            // Both services build deploy jobs: the workflow execution service
            // for ordinary deploys, and DeploymentService for the inline
            // rollback/promotion paths. Wiring only the first left rollback
            // and promotion permanently on the "no audit sink" branch.
            match context.get_service::<dyn temps_core::AuditLogger>() {
                Some(audit_logger) => {
                    if let Some(workflow_execution_service) =
                        context.get_service::<WorkflowExecutionService>()
                    {
                        workflow_execution_service.set_audit_logger(audit_logger.clone());
                        tracing::debug!("Audit logger wired into workflow execution service");
                    }
                    if let Some(deployment_service) = context.get_service::<DeploymentService>() {
                        deployment_service.set_audit_logger(audit_logger);
                        tracing::debug!(
                            "Audit logger wired into deployment service (rollback/promotion)"
                        );
                    }
                }
                None => tracing::warn!(
                    "No audit logger is registered; a deployment that receives the host \
                     Docker socket (ADR 045) will be logged but not recorded in the audit \
                     trail"
                ),
            }

            // Rescans (daily, manual) know only a deployment id. Tell the scan
            // service how to find the build node that holds a worker-built
            // image, which this process may not have a copy of. Needs the node
            // scheduler, so it is wired once that exists.
            match (
                context.get_service::<temps_vulnerability_scanner::VulnerabilityScanService>(),
                context.get_service::<WorkflowExecutionService>(),
            ) {
                (Some(scan_service), Some(workflow_execution_service)) => {
                    match workflow_execution_service.build_node_scanner_resolver() {
                        Some(resolver) => {
                            scan_service.set_deployment_scanner_resolver(resolver);
                            tracing::debug!("Build-node scanner wired into vulnerability scans");
                        }
                        None => tracing::warn!(
                            "Build nodes are not reachable from this process yet; rescans of \
                             worker-built images will be scanned on this host"
                        ),
                    }
                }
                _ => tracing::debug!(
                    "Vulnerability scan service is not registered; rescans are not routed to \
                     build nodes"
                ),
            }

            // Last, and deliberately so: every wire-up above must be in place
            // before the first queued deployment can be picked up. Starting
            // the processor in `register_services` meant a deployment queued
            // at boot could be planned with no deployment gate, no secrets
            // resolver and no audit sink — and a deployment that received the
            // host Docker socket in that window produced no ADR-045 audit
            // record, while succeeding normally.
            match self.pending_job_processor.lock().await.take() {
                Some(mut job_processor) => {
                    tokio::spawn(async move {
                        tracing::debug!("Starting deployment job processor");
                        if let Err(e) = job_processor.run().await {
                            tracing::error!("Deployment job processor error: {}", e);
                        }
                    });
                    tracing::debug!("Deployment job processor started successfully");
                }
                // `register_services` always parks one, and this phase runs
                // once. Reaching this means the processor was never built, so
                // nothing would drain the deployment queue — an operator
                // would otherwise see deployments queue forever with no
                // explanation anywhere.
                None => {
                    return Err(PluginError::InitializationFailed(
                        "the deployment job processor was not handed over by register_services; \
                         no deployment would ever be processed"
                            .to_string(),
                    ))
                }
            }

            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let deployment_service = context.require_service::<DeploymentService>();
        let log_service = context.require_service::<temps_deployment_logs::LogService>();
        let cron_service = context.require_service::<crate::services::DatabaseCronConfigService>();

        // Optional. configure_routes runs only after every plugin's
        // initialize_plugin_services has completed (see PluginManager::initialize_plugins),
        // so unlike register_services this get_service call reliably finds
        // a gate registered by any plugin.
        let deployment_gate = context.get_service::<dyn temps_core::DeploymentGate>();

        // Create external deployment manager for handling external images and operations
        let external_deployment_manager =
            Arc::new(crate::services::ExternalDeploymentManager::new());

        // Get RemoteDeploymentService for handling remote deployments
        let remote_deployment_service =
            context.require_service::<crate::services::RemoteDeploymentService>();

        // Get services needed for remote deployment triggering
        let db = context.require_service::<sea_orm::DatabaseConnection>();
        let queue_service = context.require_service::<dyn temps_core::JobQueue>();
        let config_service = context.require_service::<temps_config::ConfigService>();
        let screenshot_operations = Arc::new(crate::services::ScreenshotOperationService::new(
            db.clone(),
            context.require_service::<temps_screenshots::ScreenshotService>(),
            config_service.clone(),
            external_deployment_manager.clone(),
            context.require_service::<crate::jobs::DeploymentCaptureGuard>(),
        ));
        let external_service_manager =
            context.require_service::<temps_providers::ExternalServiceManager>();
        let dsn_service = context.require_service::<temps_error_tracking::DSNService>();
        let encryption_service = context.require_service::<temps_core::EncryptionService>();

        let workload_sources = context
            .require_service::<temps_core::WorkloadSources>()
            .as_ref()
            .clone();
        // Create WorkflowPlanner for remote deployments
        let workflow_planner = Arc::new(
            WorkflowPlanner::new(
                db.clone(),
                log_service.clone(),
                external_service_manager.clone(),
                config_service.clone(),
                dsn_service,
                encryption_service,
            )
            .with_workload_sources(workload_sources.clone()),
        );

        // Wire the SecretsManagerResolver into this secondary WorkflowPlanner
        // (used for the remote-deployment handlers). configure_routes runs
        // after initialize_plugin_services, so the resolver is already in the
        // service registry if an EE plugin provided one.  The lock is freshly
        // created and uncontested, so try_write() always succeeds here.
        if let Some(resolver) = context.get_service::<dyn temps_core::SecretsManagerResolver>() {
            match workflow_planner.secrets_resolver_handle().try_write() {
                Ok(mut guard) => {
                    *guard = Some(resolver);
                    tracing::debug!("SecretsManagerResolver wired into secondary WorkflowPlanner");
                }
                Err(_) => {
                    tracing::warn!(
                        "Could not acquire secrets resolver slot in configure_routes; \
                         secrets-manager bindings will be unavailable for remote deployments"
                    );
                }
            }
        }

        // Get WorkflowExecutionService
        let workflow_executor = context.require_service::<WorkflowExecutionService>();

        // Get DeploymentTokenService for deployment-token management routes
        let deployment_token_service =
            context.require_service::<crate::services::deployment_token_service::DeploymentTokenService>();

        // Get ImageBuilder for uploading Docker image tarballs
        let image_builder = context.require_service::<dyn temps_deployer::ImageBuilder>();

        // Get BlobService for static bundle uploads. Not registered by
        // `BlobPlugin` when this process has no local Docker daemon
        // (`--profile control-plane`) or Blob isn't enabled -- `get_service`
        // rather than `require_service` so that absence degrades to local
        // storage instead of failing plugin initialization for the whole
        // process.
        let blob_service = context.get_service::<temps_blob::BlobService>();

        // Get audit service for logging write operations
        let audit_service = context.require_service::<dyn temps_core::AuditLogger>();

        // Optional: team-based project access checker registered by a plugin.
        // `configure_routes` runs after all plugins have completed
        // `initialize_plugin_services`, so a checker registered by another
        // plugin is guaranteed to be present in the registry by this point.
        // When absent (plain OSS binary), project_access_guard! is a no-op.
        let project_access_checker = context.get_service::<dyn temps_core::ProjectAccessChecker>();

        // Central sensitive-action policy (MFA step-up), used to gate
        // destructive node operations like drain.
        let sensitive_action_authorizer =
            context.require_service::<dyn temps_core::SensitiveActionAuthorizer>();

        // Deployment-token management routes carry their own app state
        // (`DeploymentTokenAppState`), so build it here and mount the router as
        // a sub-router below. Without this wiring the token endpoints -- create,
        // list, get, update, delete, and the rotate route -- 404 at runtime and
        // never appear in the OpenAPI schema.
        let deployment_token_state =
            Arc::new(handlers::deployment_tokens::DeploymentTokenAppState {
                deployment_token_service,
                audit_service: audit_service.clone(),
                project_access_checker: project_access_checker.clone(),
                sensitive_action_authorizer: sensitive_action_authorizer.clone(),
            });

        // Get data directory for local file storage
        let data_dir = config_service.data_dir();
        // Create NodeService for admin node routes (list/get with session auth)
        let node_service = Arc::new(crate::services::NodeService::new(db.clone()));

        // Same placement policy the deploy path uses, so the node capability
        // endpoint cannot report "schedulable" for a process that would then
        // refuse every replica.
        let node_scheduler = Arc::new(
            crate::services::NodeScheduler::new(node_service.clone())
                .with_local_workloads_enabled(
                    temps_core::policy_or_default(
                        context.get_service::<temps_core::LocalWorkloadPolicy>(),
                    )
                    .local_workloads_enabled(),
                )
                .with_docker_socket_grant(temps_core::docker_socket_grant::process_grant().clone()),
        );

        // Re-fetch encryption service for AppState (the first ref was moved into WorkflowPlanner)
        let encryption_service = context.require_service::<temps_core::EncryptionService>();

        // Docker handle for container exec/terminal and claiming local images.
        // Always registered by the serve bootstrap (see `console.rs`); resolved
        // lazily via `.require()` at point of use, never dialed here, so a
        // control-plane process (no local daemon) never panics at boot.
        let docker_for_exec = context.require_service::<temps_core::DockerHandle>();

        // ADR-024: which applications still run without the cluster resolver.
        // The proxy's resolver slot exists only in a process that runs
        // workloads; without it, only workers' heartbeat reports are listed.
        let resolver_slot = if temps_core::policy_or_default(
            context.get_service::<temps_core::LocalWorkloadPolicy>(),
        )
        .local_workloads_enabled()
        {
            context.get_service::<std::sync::RwLock<Option<std::net::IpAddr>>>()
        } else {
            None
        };
        let resolver_coverage = Arc::new(crate::services::ResolverCoverageService::new(
            db.clone(),
            docker_for_exec.clone(),
            resolver_slot,
        ));

        // Resolves the per-managed-domain public hostname strategy. Falls back to
        // the Standard resolver when no DNS provider plugin registered one.
        let hostname_resolver = context
            .get_service::<dyn temps_core::PublicHostnameResolver>()
            .unwrap_or_else(|| {
                Arc::new(temps_core::StandardHostnameResolver)
                    as Arc<dyn temps_core::PublicHostnameResolver>
            });

        // Optional: metrics store for container CPU/memory history, present
        // only when metrics collection is enabled on this server.
        let metrics_store = context.get_service::<dyn temps_metrics::MetricsStore>();

        // Deploy-failure reporting, built in `register_services`.
        let failure_report_service =
            context.require_service::<crate::services::FailureReportService>();

        // WireGuard mesh and node pairing admin (ADR 048). Their handlers are
        // mounted with the admin node routes and read these as request
        // extensions (layered onto those routes below).
        // Enrollment tokens are the ones `temps join` redeems; use the
        // registered service when a plugin provides one.
        let enrollment_token_service = context
            .get_service::<temps_config::EnrollmentTokenService>()
            .unwrap_or_else(|| Arc::new(temps_config::EnrollmentTokenService::new(db.clone())));
        let wireguard_mesh_state = handlers::wireguard_mesh::WireguardMeshAdminState {
            mesh_service: Arc::new(crate::services::wireguard_mesh::WireguardMeshService::new(
                db.clone(),
                node_service.clone(),
                config_service.clone(),
            )),
            audit_service: audit_service.clone(),
            sensitive_action_authorizer: sensitive_action_authorizer.clone(),
        };
        let cluster_network_state = handlers::cluster_network::ClusterNetworkAdminState {
            service: Arc::new(
                crate::services::cluster_network::ClusterNetworkService::new(db.clone()),
            ),
            audit_service: audit_service.clone(),
            sensitive_action_authorizer: sensitive_action_authorizer.clone(),
        };
        let node_pairing_admin = Arc::new(
            crate::services::node_pairing_admin::NodePairingAdminService::new(
                db.clone(),
                config_service.clone(),
                encryption_service.clone(),
                enrollment_token_service.clone(),
            ),
        );
        // Optional: only `temps serve` knows the version it was built as.
        // Without it the pairing command installs the newest stable
        // release, as it did before it was pinned.
        let plane_build = context
            .get_service::<temps_core::worker_install::PlaneBuild>()
            .unwrap_or_else(|| {
                tracing::debug!(
                    "no PlaneBuild registered; pairing commands install the newest stable release"
                );
                Arc::new(temps_core::worker_install::PlaneBuild::new(""))
            });
        let node_pairing_state = handlers::node_pairings::NodePairingAdminState {
            pairing_service: node_pairing_admin.clone(),
            audit_service: audit_service.clone(),
            sensitive_action_authorizer: sensitive_action_authorizer.clone(),
            plane_build,
        };

        let node_public_ingress_service = Arc::new(
            crate::services::node_public_ingress::NodePublicIngressService::new(
                db.clone(),
                node_service.clone(),
            ),
        );
        let node_admin_state = Arc::new(temps_nodes::handlers::types::NodeAdminState {
            db: db.clone(),
            node_service: node_service.clone(),
            node_public_ingress_service,
            node_scheduler: node_scheduler.clone(),
            resolver_coverage,
            node_pairing_admin,
            enrollment_token_service,
            encryption_service: encryption_service.clone(),
            config_service: config_service.clone(),
            image_builder: image_builder.clone(),
            audit_service: audit_service.clone(),
            metrics_store: metrics_store.clone(),
            sensitive_action_authorizer: sensitive_action_authorizer.clone(),
            cluster_dns: Arc::new(temps_nodes::services::cluster_dns::ClusterDnsService::new(
                db.clone(),
                // Registered with the metrics store at startup; the
                // TimescaleDB store is the default it falls back to.
                context
                    .get_service::<temps_dns::DnsObservabilityService>()
                    .unwrap_or_else(|| {
                        Arc::new(temps_dns::DnsObservabilityService::new(
                            db.clone(),
                            metrics_store.clone().unwrap_or_else(|| {
                                Arc::new(temps_metrics::TimescaleMetricsStore::new(db.clone()))
                            }),
                        ))
                    }),
                config_service.clone(),
                encryption_service.clone(),
            )),
            lost_node_members: Arc::new(
                crate::services::lost_node_members::ManagedLostNodeMembers::new(
                    external_service_manager.clone(),
                ),
            ),
            // ADR-135: adding a server over SSH runs on the control plane, so
            // its own host policy file alone decides it.
            host_policy: temps_host_policy::LocalHostPolicy::control_plane(
                context.require_service::<temps_host_policy::HostPolicy>(),
            ),
        });
        let ci_admin_routes = handlers::ci_dispatch::admin_routes().with_state(Arc::new(
            handlers::ci_dispatch::CiAdminState {
                dispatch: context
                    .require_service::<crate::services::ci_dispatch::CiDispatchService>(),
                audit_service: audit_service.clone(),
            },
        ));
        let app_state = Arc::new(handlers::types::AppState {
            deployment_service,
            log_service,
            cron_service,
            external_deployment_manager,
            screenshot_operations,
            remote_deployment_service,
            db,
            workflow_planner,
            workflow_executor,
            queue_service,
            blob_service,
            data_dir,
            image_builder,
            audit_service,
            node_service,
            node_scheduler,
            encryption_service,
            config_service: config_service.clone(),
            docker: docker_for_exec,
            deployment_gate,
            project_access_checker,
            hostname_resolver,
            metrics_store,
            failure_report_service,
            sensitive_action_authorizer,
            approval_gate: temps_auth::ApprovalGate::from_context(context),
        });

        // Traefik label discovery is an operator-level, host-scoped feature
        // whose watcher (when enabled) is started by `temps serve`, which
        // registers the resulting handle here. When nothing registered one —
        // an embedded bootstrap, or a process that doesn't run the watcher —
        // fall back to a handle that reports the environment's intent and
        // says the watcher is not running, so the endpoints still answer
        // `configured: false` with a reason instead of 404'ing. A feature that
        // disappears when unconfigured is indistinguishable from one that was
        // never built (CLAUDE.md, Feature Discoverability).
        let traefik_discovery_handle = context
            .get_service::<temps_deployer::traefik_discovery::TraefikDiscoveryHandle>()
            .unwrap_or_else(|| {
                Arc::new(
                    temps_deployer::traefik_discovery::TraefikDiscoveryHandle::disabled_from_env(
                        &temps_core::NETWORK_NAME,
                    ),
                )
            });
        // ADR-041 §8: the TLS provisioner bridges temps-deployments to
        // temps-domains without introducing a direct crate dependency.
        // It is registered by the serve wiring layer (console.rs) after all
        // plugins have initialized, following the same pattern as
        // AlarmServiceDriftSink. `require_service` fails loudly at startup if
        // the provisioner was not registered, per CLAUDE.md's dependency rule.
        let provisioner = context.require_service::<dyn crate::services::traefik_discovery_service::DiscoveredHostTlsProvisioner>();
        let traefik_discovery_state =
            Arc::new(handlers::traefik_discovery::TraefikDiscoveryAppState {
                traefik_discovery_service: Arc::new(
                    crate::services::TraefikDiscoveryAdminService::new(
                        context.require_service::<sea_orm::DatabaseConnection>(),
                        traefik_discovery_handle,
                        provisioner,
                    ),
                ),
                audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
            });

        let deployments_routes = handlers::deployments::configure_routes();
        let cron_routes = handlers::crons::configure_routes();
        let external_images_routes = handlers::external_images::configure_routes();
        let remote_deployments_routes = handlers::remote_deployments::configure_routes();
        let admin_node_routes = handlers::nodes::configure_admin_routes()
            .layer(axum::Extension(wireguard_mesh_state))
            .layer(axum::Extension(cluster_network_state))
            .layer(axum::Extension(node_pairing_state))
            .with_state(node_admin_state);

        // Token routes use their own state; apply it before merging so the
        // combined router resolves to a single `Router<()>`.
        let deployment_token_routes =
            handlers::deployment_tokens::configure_routes().with_state(deployment_token_state);

        let traefik_discovery_routes =
            handlers::traefik_discovery::configure_routes().with_state(traefik_discovery_state);

        let compose_check_routes =
            handlers::compose_check::configure_routes()
                .with_state(Arc::new(handlers::compose_check::ComposeCheckAppState {
                compose_check_service: context
                    .require_service::<crate::services::compose_check_service::ComposeCheckService>(
                ),
                project_access_checker: context
                    .get_service::<dyn temps_core::ProjectAccessChecker>(),
            }));

        // ADR-134: which roles run on which machines. The serve bootstrap
        // registers the process facts; without them (an embedded or test
        // context) the status reports each of them as unknown.
        let topology_routes = handlers::topology::configure_routes().with_state(Arc::new(
            handlers::topology::TopologyAppState {
                topology_service: Arc::new(temps_nodes::services::topology::TopologyService::new(
                    context.require_service::<sea_orm::DatabaseConnection>(),
                    temps_core::policy_or_default(
                        context.get_service::<temps_core::LocalWorkloadPolicy>(),
                    ),
                    context.get_service::<temps_core::topology::ControlPlaneProcess>(),
                )),
            },
        ));

        let compose_placement_routes = handlers::compose_placement::configure_routes().with_state(
            Arc::new(handlers::compose_placement::ComposePlacementAppState {
                placement_service: Arc::new(
                    crate::services::compose_placement::ComposePlacementService::new(
                        context.require_service::<sea_orm::DatabaseConnection>(),
                    ),
                ),
                audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
                project_access_checker: context
                    .get_service::<dyn temps_core::ProjectAccessChecker>(),
            }),
        );

        let routes = deployments_routes
            .merge(cron_routes)
            .merge(external_images_routes)
            .merge(remote_deployments_routes)
            .merge(admin_node_routes)
            .merge(handlers::node_operations::configure_routes())
            .with_state(app_state)
            .merge(ci_admin_routes)
            .merge(
                handlers::docker_disk_usage::configure_routes()
                    .with_state(Arc::new(crate::services::DockerDiskUsageService::local())),
            )
            .merge(
                handlers::uploaded_image_names::configure_routes().with_state(
                    context.require_service::<temps_docker_housekeeping::services::uploaded_image_names::UploadedImageNamesService>(),
                ),
            )
            .merge(deployment_token_routes)
            .merge(traefik_discovery_routes)
            .merge(compose_check_routes)
            .merge(
                handlers::workload_placement::configure_routes().with_state(Arc::new(
                    handlers::workload_placement::WorkloadPlacementAppState {
                        service: context
                            .require_service::<crate::services::WorkloadPlacementService>(),
                        audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
                    },
                )),
            )
            .merge(
                handlers::workload_volumes::configure_routes().with_state(Arc::new(
                    handlers::workload_volumes::WorkloadVolumesAppState {
                        service: context
                            .require_service::<crate::services::WorkloadVolumeService>(),
                        audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
                    },
                )),
            )
            .merge(
                handlers::node_state::configure_status_routes().with_state(Arc::new(
                    handlers::node_state::NodeStateStatusAppState {
                        node_state: context.require_service::<crate::services::NodeStateService>(),
                    },
                )),
            )
            .merge(
                handlers::runtime_health::routes()
                    .with_state(Arc::new(handlers::runtime_health::RuntimeHealthAppState {
                    service: context
                        .require_service::<crate::services::runtime_health::RuntimeHealthService>(),
                    project_access_checker: context
                        .get_service::<dyn temps_core::ProjectAccessChecker>(),
                    audit: context.require_service::<dyn temps_core::AuditLogger>(),
                })),
            )
            .merge(compose_placement_routes)
            .merge(topology_routes)
            // The environment's own URLs and authorization over the
            // recording service every workload kind shares.
            .merge(handlers::egress_recording::routes().with_state(Arc::new(
                handlers::egress_recording::EnvironmentEgressAppState {
                    service: Arc::new(crate::services::egress_recording::EnvironmentEgress::new(
                        context.require_service::<sea_orm::DatabaseConnection>(),
                        context.require_service::<temps_workload_egress::EgressRecordingService>(),
                    )),
                    audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
                    project_access_checker:
                        context.get_service::<dyn temps_core::ProjectAccessChecker>(),
                },
            )))
            // Public TCP and UDP ports of an environment (ADR-142).
            .merge(handlers::public_ports::routes().with_state(Arc::new(
                handlers::public_ports::EnvironmentPublicPortsAppState {
                    service: Arc::new(crate::services::public_ports::EnvironmentPublicPorts::new(
                        context.require_service::<sea_orm::DatabaseConnection>(),
                        context.require_service::<temps_workload_ports::PublicPortService>(),
                        context.require_service::<dyn temps_deployer::ImageBuilder>(),
                    )),
                    audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
                    project_access_checker:
                        context.get_service::<dyn temps_core::ProjectAccessChecker>(),
                },
            )))
            // How the environment's deployments receive credentials (ADR-137).
            .merge(handlers::credential_delivery::routes().with_state(Arc::new(
                handlers::credential_delivery::CredentialDeliveryAppState {
                    service: Arc::new(
                        crate::services::credential_delivery::EnvironmentCredentialDeliveryService::new(
                            context.require_service::<sea_orm::DatabaseConnection>(),
                        ),
                    ),
                    audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
                    project_access_checker:
                        context.get_service::<dyn temps_core::ProjectAccessChecker>(),
                },
            )));

        Some(PluginRoutes::new(routes))
    }

    fn configure_public_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let state = Arc::new(handlers::ci_dispatch::CiRunnerState {
            dispatch: context.require_service::<crate::services::ci_dispatch::CiDispatchService>(),
            log_service: context.require_service::<temps_deployment_logs::LogService>(),
            audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
        });
        Some(PluginRoutes::new(
            handlers::ci_dispatch::runner_routes().with_state(state),
        ))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        let deployments_schema =
            <handlers::deployments::DeploymentsApiDoc as UtoimaOpenApi>::openapi();
        let cron_schema = <handlers::crons::CronApiDoc as UtoimaOpenApi>::openapi();
        let external_images_schema =
            <handlers::external_images::ExternalImagesApiDoc as UtoimaOpenApi>::openapi();
        let remote_deployments_schema =
            <handlers::remote_deployments::RemoteDeploymentsApiDoc as UtoimaOpenApi>::openapi();
        // Merged rather than listed below: the drain path has operations in
        // both documents, and `merge_openapi_schemas` replaces a whole path.
        let mut nodes_schema = <handlers::nodes::NodesApiDoc as UtoimaOpenApi>::openapi();
        nodes_schema
            .merge(<handlers::node_operations::NodeOperationsApiDoc as UtoimaOpenApi>::openapi());
        nodes_schema.merge(<handlers::cluster_dns::ClusterDnsApiDoc as UtoimaOpenApi>::openapi());
        nodes_schema.merge(
            <handlers::primary_endpoints::PrimaryEndpointsApiDoc as UtoimaOpenApi>::openapi(),
        );
        let node_state_schema = <handlers::node_state::NodeStateApiDoc as UtoimaOpenApi>::openapi();
        let deployment_tokens_schema =
            <handlers::deployment_tokens::DeploymentTokensApiDoc as UtoimaOpenApi>::openapi();
        let traefik_discovery_schema =
            <handlers::traefik_discovery::TraefikDiscoveryApiDoc as UtoimaOpenApi>::openapi();
        let compose_check_schema =
            <handlers::compose_check::ComposeCheckApiDoc as UtoimaOpenApi>::openapi();
        let compose_placement_schema =
            <handlers::compose_placement::ComposePlacementApiDoc as UtoimaOpenApi>::openapi();

        Some(temps_core::openapi::merge_openapi_schemas(
            deployments_schema,
            vec![
                cron_schema,
                external_images_schema,
                remote_deployments_schema,
                nodes_schema,
                node_state_schema,
                <handlers::ci_dispatch::CiDispatchApiDoc as UtoimaOpenApi>::openapi(),
                <handlers::docker_disk_usage::DockerDiskUsageApiDoc as UtoimaOpenApi>::openapi(),
                <handlers::uploaded_image_names::UploadedImageNamesApiDoc as UtoimaOpenApi>::openapi(),
                deployment_tokens_schema,
                traefik_discovery_schema,
                compose_check_schema,
                <handlers::runtime_health::RuntimeHealthApiDoc as UtoimaOpenApi>::openapi(),
                <handlers::workload_placement::WorkloadPlacementApiDoc as UtoimaOpenApi>::openapi(),
                <handlers::workload_volumes::WorkloadVolumesApiDoc as UtoimaOpenApi>::openapi(),
                compose_placement_schema,
                <handlers::topology::TopologyApiDoc as UtoimaOpenApi>::openapi(),
                <handlers::egress_recording::EnvironmentEgressApiDoc as UtoimaOpenApi>::openapi(),
                <handlers::public_ports::EnvironmentPublicPortsApiDoc as UtoimaOpenApi>::openapi(),
                <handlers::credential_delivery::CredentialDeliveryApiDoc as UtoimaOpenApi>::openapi(
                ),
            ],
        ))
    }
}

/// Makes environments a recordable workload kind: registers the
/// environment adapter with the shared recording service and, when this
/// host runs deployments on its own Docker, tells the shared recorder how
/// their traffic reaches it and gives the deploy path the recorder to send
/// new replicas through.
async fn wire_egress_recording(context: &PluginContext) {
    use crate::services::egress_recording::traffic::DeploymentTraffic;
    use crate::services::egress_recording::EnvironmentEgressAdapter;

    let db = context.require_service::<sea_orm::DatabaseConnection>();
    let recording = context.require_service::<temps_workload_egress::EgressRecordingService>();
    let adapter = Arc::new(EnvironmentEgressAdapter::new(db.clone()));
    recording.register(adapter.clone());

    let local_workloads =
        temps_core::policy_or_default(context.get_service::<temps_core::LocalWorkloadPolicy>())
            .local_workloads_enabled();
    if !local_workloads {
        return;
    }
    let docker = match context
        .require_service::<temps_core::DockerHandle>()
        .require()
    {
        Ok(docker) => (*docker).clone(),
        Err(error) => {
            tracing::info!(%error, "egress recording: no local Docker, so this host records no deployment");
            return;
        }
    };
    let recorder = context.require_service::<temps_workload_egress::local::LocalEgressRecorder>();
    adapter.set_recorder(&recorder);
    context
        .require_service::<WorkflowExecutionService>()
        .set_egress_recorder(recorder.clone());
    context
        .require_service::<DeploymentService>()
        .set_egress_recorder(recorder.clone());
    recorder
        .add_source(Arc::new(DeploymentTraffic::new(
            db,
            docker,
            temps_core::NETWORK_NAME.to_string(),
            recorder.installation(),
        )))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The container gets the slot's resolver and nothing else: a host or
    /// public nameserver after it would let a container resolve around
    /// internal DNS policy (ADR-096); the resolver forwards outside names
    /// itself.
    #[test]
    fn the_plane_resolver_follows_the_proxy_slot() {
        let slot = Arc::new(std::sync::RwLock::new(None));
        let resolver = cluster_dns_resolver(slot.clone());
        assert_eq!(resolver.resolvers(), None, "no listener, Docker's default");

        *slot.write().expect("slot") = Some(std::net::IpAddr::from([10, 0, 0, 53]));
        assert_eq!(
            resolver.resolvers(),
            Some(vec!["10.0.0.53".to_string()]),
            "only the internal resolver"
        );

        *slot.write().expect("slot") = None;
        assert_eq!(resolver.resolvers(), None, "follows the slot back");
    }

    #[tokio::test]
    async fn test_deployments_plugin_name() {
        let deployments_plugin = DeploymentsPlugin::new();
        assert_eq!(deployments_plugin.name(), "deployments");
    }

    #[tokio::test]
    async fn test_deployments_plugin_default() {
        let deployments_plugin = DeploymentsPlugin::default();
        assert_eq!(deployments_plugin.name(), "deployments");
    }

    #[test]
    fn test_plugin_has_job_processor_integration() {
        // This test ensures that the plugin integration code compiles
        // and that the job processor is properly integrated
        let plugin = DeploymentsPlugin::new();
        assert_eq!(plugin.name(), "deployments");

        // The actual job processor functionality is tested separately
        // This test just verifies the plugin structure is correct
    }

    struct RunnerAudit;
    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RunnerAudit {
        async fn create_audit_log(
            &self,
            _: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }
    #[tokio::test]
    async fn ci_runner_routes_are_public_while_settings_stay_admin() {
        use temps_core::plugin::ServiceRegistrationContext;
        use tower::ServiceExt;
        let context = ServiceRegistrationContext::new();
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let dispatch = Arc::new(
            crate::services::ci_dispatch::CiDispatchService::new(
                db,
                Arc::new(temps_core::EncryptionService::new_from_password(
                    "synthetic-route-test",
                )),
                root.path().into(),
            )
            .unwrap(),
        );
        context.register_service(dispatch);
        context.register_service(Arc::new(temps_deployment_logs::LogService::new(
            root.path().join("logs"),
        )));
        context.register_service::<dyn temps_core::AuditLogger>(Arc::new(RunnerAudit));
        let plugin = DeploymentsPlugin::new();
        let public = plugin
            .configure_public_routes(&context.create_plugin_context())
            .unwrap()
            .router;
        let id = uuid::Uuid::new_v4();
        // No console session or API key: runner endpoints execute their own
        // authentication/extractors, including all six routes, on the public surface.
        for (method, suffix, body, expected) in [
            (
                "POST",
                "claim",
                "{}",
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            ),
            ("GET", "context", "", axum::http::StatusCode::UNAUTHORIZED),
            ("GET", "lease", "", axum::http::StatusCode::UNAUTHORIZED),
            (
                "POST",
                "result",
                "{}",
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "POST",
                "failure",
                r#"{"message":"stopped"}"#,
                axum::http::StatusCode::UNAUTHORIZED,
            ),
            (
                "POST",
                "logs",
                r#"{"lines":[]}"#,
                axum::http::StatusCode::UNAUTHORIZED,
            ),
        ] {
            let response = public
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(format!("/internal/ci-builds/{id}/{suffix}"))
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{suffix}");
        }
        for (method, path) in [
            ("GET", "/settings/ci-builder"),
            ("PUT", "/settings/ci-builder"),
            ("POST", "/settings/ci-builder/provision"),
        ] {
            let response = public
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(path)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::NOT_FOUND,
                "{path}"
            );
        }
    }

    // Guards against the deployment-token router/schema being dropped from the
    // plugin wiring: those endpoints previously never appeared in the OpenAPI
    // schema (and 404'd at runtime) because `deployment_tokens` was merged into
    // neither `configure_routes` nor `openapi_schema`.
    #[test]
    fn openapi_schema_exposes_deployment_token_routes() {
        let schema = DeploymentsPlugin::new()
            .openapi_schema()
            .expect("deployments plugin must expose an OpenAPI schema");
        let paths = schema.paths.paths;

        assert!(
            paths.contains_key("/projects/{project_id}/deployment-tokens/{token_id}/rotate"),
            "deployment-token rotate path must be in the merged OpenAPI schema; got paths: {:?}",
            paths.keys().collect::<Vec<_>>()
        );
        assert!(
            paths.contains_key("/projects/{project_id}/deployment-tokens"),
            "deployment-token create/list paths must be in the merged OpenAPI schema"
        );
        assert!(
            paths.contains_key("/projects/{project_id}/deployment-tokens/{token_id}"),
            "deployment-token item route must be in the merged OpenAPI schema"
        );
    }

    // The drain path has operations in two documents, and
    // `merge_openapi_schemas` replaces a whole path, so one of them could
    // silently disappear from the merged schema.
    #[test]
    fn openapi_schema_keeps_every_operation_on_the_drain_path() {
        let schema = DeploymentsPlugin::new()
            .openapi_schema()
            .expect("deployments plugin must expose an OpenAPI schema");
        let drain = schema
            .paths
            .paths
            .get("/internal/nodes/{node_id}/drain")
            .expect("drain path must be in the merged OpenAPI schema");

        assert!(drain.get.is_some(), "drain status");
        assert!(drain.post.is_some(), "drain");
        assert!(drain.delete.is_some(), "undrain");
    }

    // Same guard for the Traefik discovery surface: it is merged into the
    // plugin's router and schema, and a drop from either would leave the
    // feature invisible to the console and the CLI.
    #[test]
    fn openapi_schema_exposes_traefik_discovery_routes() {
        let schema = DeploymentsPlugin::new()
            .openapi_schema()
            .expect("deployments plugin must expose an OpenAPI schema");
        let paths = schema.paths.paths;

        for expected in [
            "/traefik-discovery/status",
            "/traefik-discovery/routes",
            "/traefik-discovery/routes/{host}/enabled",
            "/traefik-discovery/routes/{host}/certificate",
            "/traefik-discovery/tls/import",
        ] {
            assert!(
                paths.contains_key(expected),
                "{expected} must be in the merged OpenAPI schema; got paths: {:?}",
                paths.keys().collect::<Vec<_>>()
            );
        }
    }
}
