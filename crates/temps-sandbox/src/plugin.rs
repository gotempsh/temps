// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Plugin registration for the standalone sandbox API.
//!
//! Wires up the `SandboxService`, `StandaloneSandboxRegistry`, and
//! `JobTracker`, and exposes HTTP routes under `/v1/sandbox/*`.
//!
//! Dependencies:
//! - `temps-ai-agents` plugin must run first to register the shared
//!   `Arc<dyn SandboxProvider>` we consume here.
//! - `temps-config` plugin for the `ConfigService` used to compute
//!   preview URL parts.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use temps_config::ConfigService;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_git::GitProviderManager;
use temps_sandbox_providers::SandboxProvider;
use tracing::{debug, info, warn};
use utoipa::OpenApi;

use crate::handlers::{configure_routes, SandboxApiDoc, SandboxAppState};
use crate::services::expiration_sweeper::SandboxExpirationSweeper;
use crate::services::job_tracker::JobTracker;
use crate::services::placement::{NodeProbe, ResolverNodeProbe};
use crate::services::registry::{SandboxNodeLookup, StandaloneSandboxRegistry};
use crate::services::sandbox_service::SandboxService;
use crate::services::snapshot_service::SnapshotService;
use temps_sandbox_providers::node_routing::DbRemoteNodeResolver;

pub struct SandboxPlugin;

impl SandboxPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SandboxPlugin {
    fn default() -> Self {
        Self::new()
    }
}

/// Root directory on the host where per-sandbox working directories live.
/// Mirrors the `agent-sessions` pattern used by `temps-ai-agents::executor`.
fn data_root() -> PathBuf {
    #[allow(
        clippy::disallowed_methods,
        reason = "bootstrap: TEMPS_DATA_DIR (with host lookup of HOME as fallback) locates the data directory and is fixed before the database exists"
    )]
    let root = std::env::var("TEMPS_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            // Match the rest of the codebase: $HOME/.temps when TEMPS_DATA_DIR
            // is unset. Falls back to `./.temps` on the unusual path where
            // $HOME is also unset (e.g. some container runtimes).
            std::env::var("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(".temps")
        });
    root.join("standalone-sandboxes")
}

impl TempsPlugin for SandboxPlugin {
    fn name(&self) -> &'static str {
        "sandbox"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Require the shared sandbox provider from the agents plugin.
            // If it's missing we register nothing — the plugin still loads,
            // but its HTTP routes will surface a 503 "Unavailable" so ops
            // can tell the difference between "agents plugin absent" and
            // "feature broken".
            let provider = match context.get_service::<dyn SandboxProvider>() {
                Some(p) => p,
                None => {
                    warn!(
                        "Sandbox plugin: no SandboxProvider registered — \
                         /v1/sandbox/* endpoints will return 503 until the \
                         agents plugin is loaded before this one"
                    );
                    return Ok(());
                }
            };

            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let platform_config = context.require_service::<ConfigService>();
            let cookie_crypto = context.require_service::<temps_core::CookieCrypto>();
            let git_provider_manager = context.require_service::<GitProviderManager>();
            let runtime_credentials =
                context.require_service::<dyn temps_core::SandboxRuntimeCredentialsProvider>();

            let registry = Arc::new(StandaloneSandboxRegistry::new(
                provider.clone(),
                db.clone() as Arc<dyn SandboxNodeLookup>,
            ));
            context.register_service(registry.clone());

            // ADR-048: a worker chosen for a new sandbox is asked over its
            // agent API whether it can run one, through the same resolver
            // (mTLS client, https-only) as every other call to that node.
            // The agents plugin registers the resolver alongside the
            // provider found above, so it is always present here.
            let node_probe: Arc<dyn NodeProbe> = Arc::new(ResolverNodeProbe::new(
                context.require_service::<DbRemoteNodeResolver>(),
            ));

            let jobs = Arc::new(JobTracker::new());
            context.register_service(jobs.clone());

            let root = data_root();
            if let Err(e) = std::fs::create_dir_all(&root) {
                warn!(
                    "Sandbox plugin: failed to pre-create data root '{}': {} \
                     — creation will be attempted per sandbox",
                    root.display(),
                    e
                );
            }

            // SnapshotService (ADR-037): wired with the same provider and
            // registry the sandbox service uses. Created first so it can be
            // injected into SandboxService for the destroy→nullify path.
            let snapshot_service = Arc::new(SnapshotService::new(
                db.clone(),
                registry.clone(),
                provider.clone(),
            ));
            context.register_service(snapshot_service.clone());

            // ADR 063: on a control plane that runs no workloads, sandboxes
            // are placed on worker nodes only.
            let local_workloads = temps_core::policy_or_default(
                context.get_service::<temps_core::LocalWorkloadPolicy>(),
            )
            .local_workloads_enabled();
            let workload_sources = context.require_service::<temps_core::WorkloadSources>();
            let service = Arc::new(
                SandboxService::new(
                    db.clone(),
                    registry.clone(),
                    jobs,
                    platform_config,
                    cookie_crypto,
                    git_provider_manager,
                    root,
                    node_probe,
                )
                .with_workload_sources(workload_sources.as_ref().clone())
                .with_runtime_credentials(runtime_credentials)
                .with_snapshot_service(snapshot_service)
                .with_local_workloads(local_workloads),
            );
            let network_reconciler: Arc<dyn temps_core::ApplicationDataNetworkReconciler> =
                service.clone();
            context.register_service(network_reconciler);

            // Pre-pulling the default sandbox image on the hosts that run
            // sandboxes, under the policy stored per host. Through the same
            // provider every create goes through, so a create joins a pull
            // this service started instead of starting a second one.
            let image_preparation = Arc::new(
                crate::services::image_preparation::ImagePreparationService::new(
                    db.clone(),
                    provider,
                    service.clone(),
                ),
            );
            context.register_service(image_preparation);
            context.register_service(service);

            debug!("Sandbox plugin services registered");
            Ok(())
        })
    }

    /// The recording service and recorder every workload kind shares
    /// (`WorkloadEgressPlugin`, registered after this plugin): sandboxes
    /// register with them in phase two and serve their recording routes
    /// through them.
    fn required_services(&self) -> Vec<temps_core::plugin::RequiredService> {
        vec![
            temps_core::plugin::RequiredService::of::<temps_workload_egress::EgressRecordingService>(
            ),
            temps_core::plugin::RequiredService::of::<
                temps_workload_egress::local::LocalEgressRecorder,
            >(),
            temps_core::plugin::RequiredService::of::<temps_workload_drives::DriveService>(),
        ]
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            wire_egress_recording(context).await;
            wire_drives(context);
            if let (Some(service), Some(checker)) = (
                context.get_service::<SandboxService>(),
                context.get_service::<dyn temps_core::ProjectAccessChecker>(),
            ) {
                service.set_project_access(checker);
            }
            if let Some(service) = context.get_service::<SandboxService>() {
                match context.get_service::<dyn temps_core::SandboxApiTokenIssuer>() {
                    Some(issuer) => service.set_api_tokens(issuer),
                    None => warn!(
                        "Sandbox plugin: no deployment token issuer registered; workspaces \
                         attached to a project are created without TEMPS_API_TOKEN"
                    ),
                }
            }
            if let (Some(service), Some(audit)) = (
                context.get_service::<SandboxService>(),
                context.get_service::<dyn temps_core::AuditLogger>(),
            ) {
                service.set_audit_logger(audit);
            }
            // Optional: without the telemetry plugin nothing is reported.
            if let (Some(service), Some(reporter)) = (
                context.get_service::<SandboxService>(),
                context.get_service::<dyn temps_core::telemetry::TelemetryReporter>(),
            ) {
                service.set_telemetry(reporter);
            }

            // Recover live handles for any sandbox row still marked running.
            // Without this, a server restart leaves zombie DB rows whose
            // containers we can no longer reach until the user stops them,
            // at which point `destroy` would fail with "not found".
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
            use temps_entities::sandboxes;

            let registry = match context.get_service::<StandaloneSandboxRegistry>() {
                Some(r) => r,
                None => {
                    debug!("Sandbox plugin: registry absent, skipping recovery");
                    return Ok(());
                }
            };
            let db = context.require_service::<sea_orm::DatabaseConnection>();

            let sandbox_service = context.get_service::<SandboxService>();
            // ADR 063: a control plane that runs no workloads has nothing of
            // its own to recover or reconcile; worker sandboxes are recovered
            // lazily, as on every install.
            let local_sandboxes = sandbox_service
                .as_ref()
                .is_none_or(|service| service.runs_local_sandboxes());

            // Firecracker and microsandbox VMs are children of this process,
            // so a service manager that kills the whole unit on restart takes
            // them down. Say so while the operator is looking at the logs, in
            // the background: it shells out to `systemctl`.
            {
                use temps_sandbox_providers::SandboxBackend;
                let provider = registry.provider();
                if provider.supports_backend(SandboxBackend::Firecracker)
                    || provider.supports_backend(SandboxBackend::Microsandbox)
                {
                    tokio::spawn(crate::services::service_manager::warn_if_restart_kills_vms());
                }
            }

            // Inject this plugin's service into the agents' sandbox registry
            // so agent runs (autofixer, workflow agents) create first-class
            // `sandboxes` rows instead of untracked containers.
            match (
                context.get_service::<temps_sandbox_providers::sandbox_registry::SandboxRegistry>(),
                sandbox_service.clone(),
            ) {
                (Some(agent_registry), Some(service)) => {
                    agent_registry.set_managed(Arc::new(
                        crate::services::agent_run_bridge::AgentRunSandboxBridge::new(service),
                    ));
                    info!("Sandbox plugin: agent-run sandboxes now tracked in the sandbox API");
                }
                _ => {
                    debug!(
                        "Sandbox plugin: agents registry or sandbox service absent — \
                         agent runs keep using the raw provider"
                    );
                }
            }

            if !local_sandboxes {
                info!(
                    "Sandbox plugin: this control plane runs no workloads; sandboxes run on \
                     worker nodes, so no sandbox on this host is recovered or reconciled"
                );
            }
            let local_rows = if local_sandboxes {
                sandboxes::Entity::find()
                    .filter(sandboxes::Column::Status.eq("running"))
                    .all(db.as_ref())
                    .await
            } else {
                Ok(Vec::new())
            };
            match local_rows {
                Ok(rows) => {
                    // Control-plane sandboxes only. Worker-node sandboxes
                    // (ADR-048) are recovered lazily on first use (the
                    // registry reads the row's node): one unreachable worker
                    // must not add a timeout per sandbox to startup.
                    let local_rows: Vec<sandboxes::Model> = rows
                        .into_iter()
                        // Agent-run sandboxes use `temps-sandbox-<run_id>`
                        // container names and are recovered by the agents'
                        // own registry — skip them here.
                        .filter(|r| r.agent_run_id.is_none())
                        .filter(|r| r.node_id.is_none())
                        .collect();
                    let entries: Vec<(i32, String)> = local_rows
                        .iter()
                        .map(|r| {
                            let label = r
                                .public_id
                                .strip_prefix("sbx_")
                                .unwrap_or(&r.public_id)
                                .to_string();
                            (r.id, label)
                        })
                        .collect();
                    if !entries.is_empty() {
                        let recovered = registry.recover_active(&entries).await;
                        info!(
                            "Sandbox plugin: recovered {}/{} standalone sandboxes on startup",
                            recovered,
                            entries.len()
                        );
                    }

                    // Recovery only re-attaches handles; it does not prove the
                    // VMs behind them are running. Firecracker and microsandbox
                    // VMs die with the Temps process when the service manager
                    // kills its whole control group on restart, and with the
                    // host on reboot, leaving rows that say `running` for
                    // sandboxes with nothing behind them. Move those to
                    // `stopped` now so listings are true and `resume` works.
                    match &sandbox_service {
                        // ADR 063: no VM runs on a control plane without
                        // workloads, so there is nothing to reconcile.
                        Some(_) if !local_sandboxes => {}
                        Some(service) => {
                            // In the background: a wedged VM costs up to the
                            // per-check deadline, and startup must not wait
                            // for it. The same check runs lazily on first
                            // access, so nothing depends on this finishing.
                            // Rows are read in bounded pages inside the task.
                            let service = service.clone();
                            tokio::spawn(async move {
                                let report = service.reconcile_all_running_vms().await;
                                if report.checked == 0 {
                                    return;
                                }
                                if report.all_alive() {
                                    info!(
                                        checked = report.checked,
                                        alive = report.alive,
                                        "Sandbox plugin: every running VM sandbox row has a live VM"
                                    );
                                } else {
                                    warn!(
                                        checked = report.checked,
                                        alive = report.alive,
                                        unverified = report.unverified,
                                        not_marked = report.not_marked,
                                        marked_stopped = report.marked_stopped_total,
                                        marked_stopped_ids = ?report.marked_stopped,
                                        "Sandbox plugin: not every running VM sandbox has a confirmed live VM; \
                                         rows whose VM is down were marked stopped (resume them with \
                                         `temps sandbox resume <id>`)"
                                    );
                                }
                            });
                        }
                        None => warn!(
                            "Sandbox plugin: sandbox service absent — skipping VM state reconciliation"
                        ),
                    }
                }
                Err(e) => {
                    warn!("Sandbox plugin: failed to list running sandboxes: {}", e);
                }
            }

            // Agent-run counterpart of the recovery above: runs that were
            // in flight when the server died were just marked failed by
            // `AgentRunService::recover_stuck_runs` (register phase), but
            // their `sandboxes` rows still say "running" — and both the
            // scan above and the expiration sweeper skip agent-run rows by
            // design. Release them (container destroy by run id + row flip)
            // so a restart can't leave zombie rows or leaked containers.
            match &sandbox_service {
                Some(service) => match service.release_orphaned_agent_run_sandboxes().await {
                    Ok(0) => {}
                    Ok(n) => info!(
                        "Sandbox plugin: released {} orphaned agent-run sandbox(es) on startup",
                        n
                    ),
                    Err(e) => warn!(
                        "Sandbox plugin: failed to release orphaned agent-run sandboxes: {}",
                        e
                    ),
                },
                None => {
                    warn!(
                        "Sandbox plugin: sandbox service absent — skipping orphaned \
                         agent-run sandbox cleanup"
                    );
                }
            }

            // Spawn the expiration sweeper *after* recovery so the first
            // tick has a fully-populated in-memory handle map to consult.
            // Without recovery first, the sweeper would see expired rows
            // but not find their handles in the registry — we'd still
            // flip the DB status (by design, so zombie rows don't linger)
            // but we'd skip the provider-side container stop.
            let sweeper = Arc::new(SandboxExpirationSweeper::new(db.clone(), registry.clone()));
            tokio::spawn(async move {
                sweeper.run().await;
            });

            // Destroy ephemeral sandboxes left stopped past the retention
            // period; the sweeper above only stops them.
            if let Some(service) = sandbox_service.clone() {
                tokio::spawn(async move {
                    service.run_stopped_sandbox_retention().await;
                });
            }

            // Keep the hosts an operator asked to keep prepared on the
            // current default image: re-pull after an upgrade changes it and
            // remove the image it replaced. Only hosts with the policy on.
            if let Some(image_preparation) =
                context.get_service::<crate::services::image_preparation::ImagePreparationService>()
            {
                tokio::spawn(image_preparation.run_reconciler());
            }

            // Preview URLs of sandboxes on worker nodes: the proxy hands them
            // to this relay, which reaches the sandbox through its worker.
            let relay = Arc::new(
                crate::services::worker_preview_relay::WorkerPreviewRelayServer::new(
                    db.clone(),
                    registry.clone(),
                ),
            );
            if let Err(error) = relay.start().await {
                tracing::error!(
                    %error,
                    "Could not start the worker sandbox preview relay; previews of sandboxes on \
                     worker nodes will answer 502 until the server restarts"
                );
            }

            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        // If no service was registered (missing SandboxProvider), expose no
        // routes — callers will get 404 instead of a misleading 503. The
        // warn! in `register_services` is the operator-facing signal.
        let sandbox_service = context.get_service::<SandboxService>()?;

        // Optional: only present when a plugin registers a checker. Absent
        // means `project_access_guard!` is inert and the scope guard plus
        // per-sandbox ownership are the only gates — same posture as every
        // other crate that takes this dependency optionally.
        let project_access_checker = context.get_service::<dyn temps_core::ProjectAccessChecker>();

        // SnapshotService is optional at the router level: absent when the
        // sandbox provider doesn't support snapshots (Firecracker-only builds).
        // Handlers check `Option<Arc<SnapshotService>>` and return 501 when None.
        let snapshot_service = context.get_service::<SnapshotService>();

        // Audit service is optional — absent in OSS builds without the audit
        // plugin. Handlers log a warning on audit failure but never fail the
        // primary request because of it.
        let audit_service = context.get_service::<dyn temps_core::AuditLogger>();

        // Central sensitive-action policy (MFA step-up) for destructive
        // operator actions, the same one that gates draining a node.
        let sensitive_action_authorizer =
            context.require_service::<dyn temps_core::SensitiveActionAuthorizer>();

        // Registered next to `SandboxService`, so present whenever it is:
        // its absence is a wiring bug, reported at startup.
        let image_preparation = context
            .require_service::<crate::services::image_preparation::ImagePreparationService>();

        let app_state = Arc::new(SandboxAppState {
            sandbox_service,
            snapshot_service,
            project_access_checker,
            audit_service,
            sensitive_action_authorizer,
            image_preparation,
        });
        // The sandbox's own URLs and authorization over the recording
        // service every workload kind shares.
        let recording_state =
            Arc::new(crate::handlers::egress_recording::EgressRecordingAppState {
                service: Arc::new(crate::services::egress_recording::SandboxEgress::new(
                    context.require_service::<sea_orm::DatabaseConnection>(),
                    context.require_service::<temps_workload_egress::EgressRecordingService>(),
                )),
                audit_service: app_state.audit_service.clone(),
            });
        let recording_router = crate::handlers::egress_recording::routes()
            .route_layer(axum::middleware::from_fn_with_state(
                app_state.clone(),
                crate::handlers::hide_managed_application_workspaces,
            ))
            .with_state(recording_state);
        let router = configure_routes()
            .route_layer(axum::middleware::from_fn_with_state(
                app_state.clone(),
                crate::handlers::hide_managed_application_workspaces,
            ))
            .with_state(app_state)
            .merge(recording_router);
        Some(PluginRoutes::new(temps_auth::never_for_plugins(
            router,
            "Sandboxes",
        )))
    }

    fn openapi_schema(&self) -> Option<utoipa::openapi::OpenApi> {
        Some(SandboxApiDoc::openapi())
    }
}

/// Makes sandboxes a recordable workload kind: registers the sandbox
/// adapter with the shared recording service and, when this host runs
/// sandboxes on its own Docker, tells the shared recorder how their
/// traffic reaches it.
async fn wire_egress_recording(context: &PluginContext) {
    use crate::services::egress_recording::local::{SandboxTraffic, SidecarRefresh};
    use crate::services::egress_recording::{LocalSteering, SandboxEgressAdapter};
    use temps_sandbox_providers::docker::publish_egress_recording;

    let db = context.require_service::<sea_orm::DatabaseConnection>();
    let recording = context.require_service::<temps_workload_egress::EgressRecordingService>();
    let adapter = Arc::new(SandboxEgressAdapter::new(db.clone()));
    recording.register(adapter.clone());

    let runs_local_sandboxes = context
        .get_service::<SandboxService>()
        .is_some_and(|service| service.runs_local_sandboxes());
    if !runs_local_sandboxes {
        // Sidecars hand nothing to a recorder this host does not run.
        publish_egress_recording(None);
        return;
    }
    let docker = match context
        .get_service::<temps_core::DockerHandle>()
        .map(|handle| handle.require())
    {
        Some(Ok(docker)) => (*docker).clone(),
        Some(Err(error)) => {
            info!(%error, "egress recording: no local Docker, so this host records no sandbox");
            publish_egress_recording(None);
            return;
        }
        None => {
            publish_egress_recording(None);
            return;
        }
    };
    let sidecars: Option<Arc<dyn SidecarRefresh>> = context
        .get_service::<StandaloneSandboxRegistry>()
        .map(|registry| registry as Arc<dyn SidecarRefresh>);
    let recorder = context.require_service::<temps_workload_egress::local::LocalEgressRecorder>();
    let traffic = Arc::new(SandboxTraffic::new(
        db,
        docker,
        recorder.installation(),
        sidecars,
    ));
    adapter.set_local(LocalSteering {
        recorder: Arc::downgrade(&recorder),
        traffic: traffic.clone(),
    });
    // A recorded sandbox's new policy reaches the recorder before the
    // policy update answers.
    if let Some(service) = context.get_service::<SandboxService>() {
        service.set_egress_observer(Arc::new(
            crate::services::egress_recording::RecorderPolicyRefresh {
                recorder: Arc::downgrade(&recorder),
                traffic: Arc::downgrade(&traffic),
            },
        ));
    }
    recorder.add_source(traffic).await;
}

/// Phase two of drives: sandboxes say which of them exist and where, and
/// their provider carries each node's drives to it. Without a sandbox
/// provider no node runs sandboxes, and a create that asks for a drive is
/// refused by the drive service with that reason.
fn wire_drives(context: &PluginContext) {
    let drives = context.require_service::<temps_workload_drives::DriveService>();
    let db = context.require_service::<sea_orm::DatabaseConnection>();
    drives.register_adapter(Arc::new(crate::services::drives::SandboxDriveAdapter::new(
        db,
    )));
    if let Some(registry) = context.get_service::<StandaloneSandboxRegistry>() {
        drives.set_nodes(Arc::new(crate::services::drives::SandboxDriveNodes::new(
            registry.provider_arc(),
        )));
    }
    if let Some(service) = context.get_service::<SandboxService>() {
        service.set_drives(drives);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_name_is_sandbox() {
        assert_eq!(SandboxPlugin::new().name(), "sandbox");
    }

    #[test]
    fn data_root_uses_env_when_set() {
        // Not asserting exact path — just that the function doesn't panic
        // and returns something terminated by `standalone-sandboxes`.
        std::env::set_var("TEMPS_DATA_DIR", "/tmp/temps-test-xyz");
        let got = data_root();
        assert!(got.ends_with("standalone-sandboxes"));
        std::env::remove_var("TEMPS_DATA_DIR");
    }
}
