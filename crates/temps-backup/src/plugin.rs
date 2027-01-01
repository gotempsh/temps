// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::execution::BackupExecutorBuilder;
use temps_core::log_transitions::{FailureLatch, FailureLog, KeyedFailureLatch};
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use tracing::{debug, error, info, warn};
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::{
    engines::{
        control_plane::{ControlPlaneDeps, ControlPlaneEngine},
        mariadb_dump::{MariadbDumpDeps, MariadbDumpEngine},
        mariadb_physical::{MariadbPhysicalDeps, MariadbPhysicalEngine},
        mongodb::{MongodbDeps, MongodbEngine},
        postgres_cluster::{PostgresClusterDeps, PostgresClusterEngine},
        postgres_pgdump::{PostgresPgDumpDeps, PostgresPgDumpEngine},
        postgres_walg::{PostgresWalgDeps, PostgresWalgEngine},
        redis::{RedisDeps, RedisEngine},
        s3_mirror::{S3MirrorDeps, S3MirrorEngine},
        worker_agent::{WorkerAgentDeps, WorkerAgentEngine},
        workload_job::{PostgresWorkloadJobDeps, PostgresWorkloadJobEngine},
    },
    handlers::{self, create_backup_app_state, BackupAppState},
    managed_schedule::ManagedScheduleProvisioner,
    services::{
        close_recovered_backup_alarms, sweep_backup_alerts, BackupNotificationAdapter,
        BackupService, RestoreService, S3LifecycleService,
    },
};
use temps_providers::externalsvc::postgres_upgrade::{
    PostgresContainerLifecycle, PreUpgradeBackupProvider,
};
use temps_providers::postgres_lifecycle::PostgresLifecycleAdapter;
use temps_providers::postgres_upgrade_service::PostgresUpgradeService;

/// Every engine that drives a local Docker container end to end, and so can
/// only run in a process that owns a Docker daemon.
///
/// Sourced from each engine's own `ENGINE_KEY` rather than re-spelled here, so
/// a renamed engine cannot silently drop out of the unavailable set and start
/// failing backups on a Dockerless control plane again.
const DOCKER_BACKED_ENGINES: [&str; 2] = [
    crate::engines::postgres_pgdump::ENGINE_KEY,
    crate::engines::s3_mirror::ENGINE_KEY,
];

/// Why [`DOCKER_BACKED_ENGINES`] cannot run in this process, phrased for the
/// operator who finds it on a failed backup in the console.
///
/// The `DockerHandle`'s own message already names the profile and the reason;
/// this adds what it means for backups specifically and where the capability
/// does exist, because a self-hosted operator reading a stuck backup row has
/// nobody to ask what to do next.
fn docker_engine_unavailable_reason(handle: &temps_core::DockerHandle) -> String {
    let cause = match handle.unavailable_error() {
        Some(error) => error.to_string(),
        // Unreachable via the call site (only taken when the handle has no
        // client), but stating the condition beats an empty sentence.
        None => "this process has no local Docker daemon".to_string(),
    };
    format!(
        "{cause}. Container-backed backups (the {} engines) run only where the database's \
         container runs; start this instance with the full profile on a host with Docker, or \
         run the backup from the node hosting the service",
        DOCKER_BACKED_ENGINES.join(", ")
    )
}

/// Backup Plugin: registers backup services + the in-process executor.
pub struct BackupPlugin;

impl BackupPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BackupPlugin {
    fn default() -> Self {
        Self::new()
    }
}

/// Deprecated environment variable replaced by `backup_executor.max_concurrent`.
const BACKUP_EXECUTOR_MAX_CONCURRENT_ENV: &str = "TEMPS_BACKUP_EXECUTOR_MAX_CONCURRENT";
const BACKUP_EXECUTOR_MAX_CONCURRENT_SETTING: &str = "backup_executor.max_concurrent";

/// One-release shim: read the deprecated variable once at boot.
#[allow(
    clippy::disallowed_methods,
    reason = "one-release deprecation shim: read once at boot and persisted into \
              backup_executor.max_concurrent; never read again at runtime"
)]
fn backup_executor_env_value() -> Option<String> {
    std::env::var(BACKUP_EXECUTOR_MAX_CONCURRENT_ENV).ok()
}

/// What the deprecated variable means for the stored setting. Pure, so the
/// shim's decision is testable without process environment.
fn plan_backup_executor_env_migration(
    env_value: Option<&str>,
    stored: &temps_config::BackupExecutorSettings,
) -> temps_config::EnvSettingMigration<u32> {
    temps_config::decide_env_setting_migration(
        env_value,
        &stored.max_concurrent,
        &temps_config::DEFAULT_BACKUP_EXECUTOR_MAX_CONCURRENT,
        |raw| match raw.parse::<u32>() {
            Ok(value)
                if (1..=temps_config::MAX_BACKUP_EXECUTOR_MAX_CONCURRENT).contains(&value) =>
            {
                Ok(value)
            }
            _ => Err(format!(
                "expected an integer between 1 and {}",
                temps_config::MAX_BACKUP_EXECUTOR_MAX_CONCURRENT
            )),
        },
    )
}

/// Resolve the backup executor settings, persisting a value from the
/// deprecated `TEMPS_BACKUP_EXECUTOR_MAX_CONCURRENT` once when the setting has
/// never been configured. A settings read or write failure never blocks
/// startup: the defaults (or, if only the write failed, the environment
/// value for this boot) apply and the failure is logged.
async fn migrate_backup_executor_env(
    config_service: &temps_config::ConfigService,
    audit: &dyn temps_core::AuditLogger,
) -> temps_config::BackupExecutorSettings {
    let stored = match config_service.get_settings().await {
        Ok(settings) => settings.backup_executor,
        Err(e) => {
            error!(
                "Failed to read backup_executor settings; using the default concurrency of {}: {}",
                temps_config::DEFAULT_BACKUP_EXECUTOR_MAX_CONCURRENT,
                e
            );
            return temps_config::BackupExecutorSettings::default();
        }
    };

    let env_value = backup_executor_env_value();
    let ledger = config_service.env_migration_ledger_or_empty().await;
    let plan = plan_backup_executor_env_migration(env_value.as_deref(), &stored)
        .unless_handled(&ledger, BACKUP_EXECUTOR_MAX_CONCURRENT_ENV);
    plan.log(
        BACKUP_EXECUTOR_MAX_CONCURRENT_ENV,
        BACKUP_EXECUTOR_MAX_CONCURRENT_SETTING,
    );
    if plan.is_settled_without_write() {
        config_service
            .mark_env_migrations_handled(&[BACKUP_EXECUTOR_MAX_CONCURRENT_ENV])
            .await;
    }
    let Some(value) = plan.into_persist() else {
        return stored;
    };

    match config_service
        .update_backup_executor_settings(|settings| settings.max_concurrent = value)
        .await
    {
        Ok(saved) => {
            config_service
                .mark_env_migrations_handled(&[BACKUP_EXECUTOR_MAX_CONCURRENT_ENV])
                .await;
            temps_config::record_env_setting_persisted(
                Some(audit),
                BACKUP_EXECUTOR_MAX_CONCURRENT_ENV,
                BACKUP_EXECUTOR_MAX_CONCURRENT_SETTING,
            )
            .await;
            saved
        }
        Err(e) => {
            error!(
                "Failed to persist {} into {}; honouring it for this boot only: {}",
                BACKUP_EXECUTOR_MAX_CONCURRENT_ENV, BACKUP_EXECUTOR_MAX_CONCURRENT_SETTING, e
            );
            temps_config::BackupExecutorSettings {
                max_concurrent: value,
            }
        }
    }
}

/// Stop the bundled control-plane database from keeping every WAL segment:
/// it starts with archive_mode=on and no archive_command, and PostgreSQL
/// keeps all WAL in that state. Logs what was done; never fails startup.
async fn reconcile_internal_wal_archiving_on_startup(backup_service: &BackupService) {
    match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        backup_service.reconcile_internal_wal_archiving(),
    )
    .await
    {
        Ok(Ok(crate::services::InternalArchiveReconcile::Unaffected)) => {}
        Ok(Ok(crate::services::InternalArchiveReconcile::Released { container_id })) => {
            warn!(
                container_id = %container_id,
                archive_command = crate::services::NO_ARCHIVE_DESTINATION_COMMAND,
                "Control-plane database had WAL archiving on with no archive_command, so it \
                 was keeping every WAL segment. Set archive_command so WAL is recycled \
                 normally; control-plane backups are logical dumps and do not need it. \
                 Set your own archive_command to archive WAL elsewhere",
            )
        }
        Ok(Ok(crate::services::InternalArchiveReconcile::LeftToOperator { reason })) => {
            warn!(
                reason = %reason,
                "Control-plane database has WAL archiving on with no archive_command or \
                 archive_library, so it keeps every WAL segment until one is set. Temps \
                 left its settings unchanged (see reason): set archive_command or \
                 archive_library, or turn archive_mode off",
            )
        }
        Ok(Err(e)) => error!(
            "Failed to check WAL archiving on the control-plane database: {}",
            e
        ),
        Err(_) => {
            error!("Checking WAL archiving on the control-plane database timed out after 30s")
        }
    }
}

impl TempsPlugin for BackupPlugin {
    fn name(&self) -> &'static str {
        "backup"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let external_service_manager =
                context.require_service::<temps_providers::ExternalServiceManager>();
            let alarm_service =
                context.require_service::<temps_alarms::alarm_service::AlarmService>();
            let config_service = context.require_service::<temps_config::ConfigService>();
            let encryption_service = context.require_service::<temps_core::EncryptionService>();
            // Shared workspace JobQueue. Producers (BackupService) publish
            // Job::BackupRequested here; the BackupJobProcessor subscribes
            // and dispatches to the executor. Required up front: a missing
            // queue fails plugin registration at startup instead of
            // panicking on the first backup trigger.
            let job_queue = context.require_service::<dyn temps_core::JobQueue>();

            let telemetry = context
                .get_service::<dyn temps_core::telemetry::TelemetryReporter>()
                .unwrap_or_else(|| {
                    std::sync::Arc::new(temps_core::telemetry::NoopTelemetryReporter)
                });

            // Create BackupService.
            let backup_service = Arc::new(
                BackupService::new(
                    db.clone(),
                    external_service_manager.clone(),
                    alarm_service.clone(),
                    config_service.clone(),
                    encryption_service.clone(),
                    Arc::clone(&job_queue),
                )
                .with_telemetry(Arc::clone(&telemetry)),
            );
            context.register_service(backup_service.clone());
            // The Cloud plugin creates and releases the managed destination's
            // nightly schedule through this seam (ADR-044).
            context.register_service(Arc::new(ManagedScheduleProvisioner::new(
                db.clone(),
                backup_service.clone(),
            ))
                as Arc<dyn temps_core::ManagedBackupScheduleProvisioner>);

            // The workload plane, bound once `temps serve` starts it (the
            // deployments plugin registers the slot). Backups and restores
            // of databases on worker nodes run as jobs through it.
            let plane_slot = context
                .get_service::<temps_workload_plane::PlaneSlot>()
                .unwrap_or_else(|| Arc::new(temps_workload_plane::PlaneSlot::new()));

            // ADR-102: the one place a worker job's S3 credential is derived,
            // registered by the providers plugin.
            let worker_credentials = context
                .require_service::<temps_providers::worker_s3_scope::WorkerCredentialScoper>(
            );

            // Create RestoreService — orchestrates generic restore across all
            // engines via the ExternalService trait.
            let restore_service = Arc::new(
                RestoreService::new(
                    db.clone(),
                    external_service_manager.clone(),
                    encryption_service.clone(),
                )
                .with_telemetry(Arc::clone(&telemetry))
                .with_workload_plane(plane_slot.clone())
                .with_worker_credentials(worker_credentials.clone()),
            );
            context.register_service(restore_service.clone());

            let audit_service = context.require_service::<dyn temps_core::AuditLogger>();

            // Postgres major-upgrade service. The handle is always registered
            // (every profile, including `control-plane`, which never has a
            // local Docker daemon); the lifecycle adapter and upgrade service
            // resolve the daemon lazily, at the point of use, and return a
            // typed `DockerUnavailable` there instead of this registration
            // step panicking.
            let docker_handle = context.require_service::<temps_core::DockerHandle>();
            let log_service = context.require_service::<temps_deployment_logs::LogService>();
            let backup_provider: Arc<dyn PreUpgradeBackupProvider> = backup_service.clone();
            let lifecycle: Arc<dyn PostgresContainerLifecycle> =
                Arc::new(PostgresLifecycleAdapter::new(
                    db.clone(),
                    docker_handle.clone(),
                    external_service_manager.clone(),
                    encryption_service.clone(),
                ));
            let pg_upgrade_service = Arc::new(PostgresUpgradeService::new(
                db.clone(),
                docker_handle.clone(),
                backup_provider,
                lifecycle,
                log_service,
            ));
            context.register_service(pg_upgrade_service.clone());

            // ── BackupExecutor: registers every engine ───────────────────────
            // Concurrency comes from the `backup_executor` setting; a value
            // left in the deprecated environment variable is migrated into
            // it once (see `migrate_backup_executor_env`).
            let executor_max_concurrent =
                migrate_backup_executor_env(&config_service, audit_service.as_ref())
                    .await
                    .effective_max_concurrent();

            let executor_notifier: Arc<dyn crate::execution::BackupFailureNotifier> = Arc::new(
                BackupNotificationAdapter::new(alarm_service.clone(), db.clone()),
            );

            let mut executor_builder = BackupExecutorBuilder::new(db.clone())
                .with_max_concurrent(executor_max_concurrent)
                .with_notifier(executor_notifier)
                .with_event_publisher(Arc::clone(&job_queue))
                .register_engine(Arc::new(ControlPlaneEngine::new(ControlPlaneDeps {
                    db: db.clone(),
                    encryption_service: encryption_service.clone(),
                    config_service: config_service.clone(),
                    // Without Docker the dump runs from this server's
                    // PostgreSQL client instead (ADR-100).
                    docker: docker_handle.cloned().map(|docker| docker.as_ref().clone()),
                })))
                // ADR-055 Phase 9: databases on worker nodes, backed up by a
                // job on their node through the workload plane. Needs no
                // local Docker; it is selected for every standalone
                // PostgreSQL database on a worker (see
                // `engines::workload_job`).
                .register_engine(Arc::new(PostgresWorkloadJobEngine::new(
                    PostgresWorkloadJobDeps {
                        db: db.clone(),
                        encryption_service: encryption_service.clone(),
                        plane: plane_slot.clone(),
                        worker_credentials: worker_credentials.clone(),
                    },
                )))
                // Storage services on worker nodes, backed up by their
                // node's agent. Needs no local
                // Docker either (see `engines::worker_agent`).
                .register_engine(Arc::new(WorkerAgentEngine::new(WorkerAgentDeps {
                    db: db.clone(),
                    encryption_service: encryption_service.clone(),
                    manager: external_service_manager.clone(),
                    worker_credentials: worker_credentials.clone(),
                })))
                // PostgreSQL WAL-G: here with this host's Docker, or on a
                // worker through its agent (ADR-099). A server without
                // Docker still backs up its workers' databases with it.
                .register_engine(Arc::new(PostgresWalgEngine::new(PostgresWalgDeps {
                    db: db.clone(),
                    encryption_service: encryption_service.clone(),
                    docker: docker_handle.cloned().map(|docker| docker.as_ref().clone()),
                    manager: external_service_manager.clone(),
                    worker_credentials: worker_credentials.clone(),
                })))
                // MongoDB: here with this host's Docker, or on a worker
                // through its agent (ADR-099), like PostgreSQL WAL-G.
                .register_engine(Arc::new(MongodbEngine::new(MongodbDeps {
                    db: db.clone(),
                    encryption_service: encryption_service.clone(),
                    docker: docker_handle.cloned().map(|docker| docker.as_ref().clone()),
                    manager: external_service_manager.clone(),
                    worker_credentials: worker_credentials.clone(),
                })))
                // Redis: the same, here with this host's Docker or on a
                // worker through its agent.
                .register_engine(Arc::new(RedisEngine::new(RedisDeps {
                    db: db.clone(),
                    encryption_service: encryption_service.clone(),
                    docker: docker_handle.cloned().map(|docker| docker.as_ref().clone()),
                    manager: external_service_manager.clone(),
                    worker_credentials: worker_credentials.clone(),
                })))
                // MariaDB physical (WAL-G) and dump: likewise here or on a
                // worker through its agent (ADR-099).
                .register_engine(Arc::new(MariadbPhysicalEngine::new(MariadbPhysicalDeps {
                    db: db.clone(),
                    encryption_service: encryption_service.clone(),
                    docker: docker_handle.cloned().map(|docker| docker.as_ref().clone()),
                    manager: external_service_manager.clone(),
                    worker_credentials: worker_credentials.clone(),
                })))
                .register_engine(Arc::new(MariadbDumpEngine::new(MariadbDumpDeps {
                    db: db.clone(),
                    encryption_service: encryption_service.clone(),
                    docker: docker_handle.cloned().map(|docker| docker.as_ref().clone()),
                    manager: external_service_manager.clone(),
                    worker_credentials: worker_credentials.clone(),
                })))
                // PostgreSQL HA clusters: from the current primary, here
                // with this host's Docker or on the primary's worker through
                // its agent, wherever the member runs.
                .register_engine(Arc::new(PostgresClusterEngine::new(PostgresClusterDeps {
                    db: db.clone(),
                    external_service_manager: external_service_manager.clone(),
                    encryption_service: encryption_service.clone(),
                    docker: docker_handle.cloned().map(|docker| docker.as_ref().clone()),
                    worker_credentials: worker_credentials.clone(),
                })));

            // Every other engine drives a local Docker container end to end
            // (dump/restore inside it, snapshot its volume, etc.), so there is
            // nothing useful to register when this process has no daemon —
            // unlike the Postgres upgrade path above, these have no
            // Docker-independent behaviour to keep working. Log this once,
            // clearly, rather than registering engines that would fail every
            // job with an opaque error the first time one is dispatched.
            //
            // They are still *declared* to the executor as unavailable (see
            // the `else` arm), so failures explain the missing capability
            // rather than claiming the engine key is unknown.
            if let Some(docker) = docker_handle.cloned() {
                executor_builder = executor_builder
                    .register_engine(Arc::new(PostgresPgDumpEngine::new(PostgresPgDumpDeps {
                        db: db.clone(),
                        encryption_service: encryption_service.clone(),
                        docker: docker.as_ref().clone(),
                    })))
                    .register_engine(Arc::new(S3MirrorEngine::new(S3MirrorDeps {
                        db: db.clone(),
                        encryption_service: encryption_service.clone(),
                        docker: docker.as_ref().clone(),
                    })));

                info!(
                    "BackupExecutor: registered 11 engines: control_plane, \
                     postgres_workload_job, worker_agent, postgres_walg, mongodb, redis, \
                     mariadb_physical, mariadb_dump, postgres_cluster, postgres_pgdump, \
                     s3_mirror",
                );
            } else {
                let reason = docker_engine_unavailable_reason(&docker_handle);
                executor_builder = executor_builder
                    .with_unavailable_engines(DOCKER_BACKED_ENGINES, reason.clone());

                // control_plane needs Docker or a local PostgreSQL client;
                // say which this server has rather than that it needs
                // neither.
                let control_plane = crate::engines::control_plane::no_docker_summary().await;
                warn!(
                    engines = %DOCKER_BACKED_ENGINES.join(", "),
                    "BackupExecutor: no local Docker. {control_plane}. The worker engines \
                     postgres_workload_job, worker_agent, postgres_walg, mongodb, redis, \
                     mariadb_physical, mariadb_dump and postgres_cluster (for worker services) \
                     need no local Docker. The other engines are unavailable — {reason}. Backups requesting \
                     one of them fail immediately with that reason",
                );
            }

            let executor = Arc::new(executor_builder.build());

            // Spawn the consumer loop. It subscribes to the workspace
            // queue and dispatches every Job::BackupRequested to the
            // executor (which owns concurrency, cancel tokens, DB writes).
            {
                let processor = crate::execution::BackupJobProcessor::new(Arc::clone(&executor));
                let receiver = job_queue.subscribe();
                tokio::spawn(async move {
                    if let Err(e) = processor.run(receiver).await {
                        error!("BackupJobProcessor exited: {}", e);
                    }
                });
                info!("BackupJobProcessor started");
            }

            // Completion events are broadcast hints for publishing the
            // aggregate recovery set consumed by `temps backup restore`.
            // The finalizer re-reads every sibling from the database and only
            // publishes when the entire fan-out succeeded. It also reconciles
            // unpublished completed runs at startup and after receiver lag so
            // an in-memory event loss cannot strand a valid recovery set.
            {
                let recovery_service = Arc::clone(&backup_service);
                let mut receiver = job_queue.subscribe();
                tokio::spawn(async move {
                    if let Err(error) = recovery_service.reconcile_completed_recovery_sets().await {
                        warn!(
                            error = %error,
                            "Initial native recovery-set reconciliation failed"
                        );
                    }
                    let mut reconciliation =
                        tokio::time::interval(std::time::Duration::from_secs(300));
                    reconciliation.tick().await;

                    loop {
                        let event = tokio::select! {
                            event = receiver.recv() => Some(event),
                            _ = reconciliation.tick() => None,
                        };
                        let Some(event) = event else {
                            if let Err(error) =
                                recovery_service.reconcile_completed_recovery_sets().await
                            {
                                warn!(
                                    error = %error,
                                    "Periodic native recovery-set reconciliation failed"
                                );
                            }
                            continue;
                        };
                        let backup_id = match event {
                            Ok(temps_core::Job::BackupCompleted(event)) => Some(event.backup_id),
                            Ok(temps_core::Job::BackupFailed(event)) => Some(event.backup_id),
                            Ok(_) => None,
                            Err(temps_core::QueueError::ChannelClosed) => {
                                info!("Native recovery-set finalizer stopped: queue closed");
                                break;
                            }
                            Err(error) => {
                                warn!(
                                    error = %error,
                                    "Native recovery-set finalizer lagged; reconciling durable state"
                                );
                                if let Err(reconcile_error) =
                                    recovery_service.reconcile_completed_recovery_sets().await
                                {
                                    warn!(
                                        error = %reconcile_error,
                                        "Native recovery-set reconciliation after queue lag failed"
                                    );
                                }
                                None
                            }
                        };

                        let Some(backup_id) = backup_id else {
                            continue;
                        };
                        match recovery_service
                            .publish_recovery_set_if_complete(backup_id)
                            .await
                        {
                            Ok(crate::services::RecoverySetPublication::Published {
                                schedule_run_id,
                                backup_id,
                            }) => info!(
                                schedule_run_id,
                                backup_id, "Published native whole-instance recovery set"
                            ),
                            Ok(crate::services::RecoverySetPublication::ManualPublished {
                                backup_id,
                            }) => info!(
                                backup_id,
                                "Published manual control-plane backup to the recovery index"
                            ),
                            Ok(crate::services::RecoverySetPublication::Withdrawn {
                                backup_id,
                            }) => info!(
                                backup_id,
                                "Control-plane backup was deleted while being published; it is not in the recovery index"
                            ),
                            Ok(crate::services::RecoverySetPublication::Incomplete {
                                schedule_run_id,
                                failed_backup_ids,
                            }) => warn!(
                                schedule_run_id,
                                ?failed_backup_ids,
                                "Schedule run is incomplete; native recovery set was not published"
                            ),
                            Ok(_) => {}
                            Err(error) => error!(
                                backup_id,
                                error = %error,
                                "Failed to finalize native recovery set"
                            ),
                        }
                    }
                });
                info!("Native recovery-set finalizer started");
            }

            // Anonymous backup_succeeded / backup_failed telemetry, derived from
            // the executor's lifecycle events so every run is covered.
            crate::telemetry::spawn_backup_telemetry(job_queue.as_ref(), Arc::clone(&telemetry));

            // Thread the telemetry reporter into the pg upgrade service so
            // orchestrators it spawns can emit PgMajorUpgradeCompleted.
            pg_upgrade_service.set_telemetry(Arc::clone(&telemetry));

            let sensitive_action_authorizer =
                context.require_service::<dyn temps_core::SensitiveActionAuthorizer>();

            let backup_app_state_inner = create_backup_app_state(
                backup_service,
                restore_service,
                audit_service,
                pg_upgrade_service,
                db.clone(),
                Arc::clone(&executor),
                telemetry,
                context.get_service::<dyn temps_core::ProjectAccessChecker>(),
                sensitive_action_authorizer,
            );

            context.register_service(backup_app_state_inner);

            // Per-database backups: one project's own database on a shared
            // server, authorized by the project.
            let database_backup_service = Arc::new(crate::services::DatabaseBackupService::new(
                db.clone(),
                external_service_manager.clone(),
                encryption_service.clone(),
                docker_handle.clone(),
            ));
            context.register_service(database_backup_service);

            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let encryption_service = context.require_service::<temps_core::EncryptionService>();
            let backup_app_state = context.require_service::<BackupAppState>();
            let executor = Arc::clone(&backup_app_state.backup_executor);

            // Boot-time orphan reconcile: flip any backups left running/pending
            // by the previous process to `failed`. The executor is the sole
            // owner of in-flight tasks, so anything the DB thinks is running
            // when we boot is by definition dead.
            match executor.reconcile_orphans_on_startup().await {
                Ok(n) if n > 0 => info!(
                    flipped = n,
                    "BackupExecutor: flipped orphan in-flight backups to failed on startup",
                ),
                Ok(_) => {}
                Err(e) => error!("BackupExecutor: orphan reconcile failed at startup: {}", e,),
            }

            // Restore runs orphaned by the previous process. The snapshot is
            // taken here, before the API serves requests, so only runs with
            // no owner in this process are reconciled. Fencing (stopping a
            // surviving helper container) can take a while, so it runs in the
            // background; runs whose helpers cannot be fenced yet stay active
            // and are retried.
            match crate::services::active_restore_run_ids(db.as_ref()).await {
                Ok(run_ids) if !run_ids.is_empty() => {
                    let manager =
                        context.require_service::<temps_providers::ExternalServiceManager>();
                    let fence = crate::services::ManagerRestoreFence::new(Arc::clone(&manager));
                    // A worker restore keeps running on its node: it is
                    // resumed from the node's outcome (or its job, through
                    // the workload plane the deployments plugin binds once
                    // `temps serve` starts it), not interrupted.
                    let plane_slot = context
                        .get_service::<temps_workload_plane::PlaneSlot>()
                        .unwrap_or_else(|| Arc::new(temps_workload_plane::PlaneSlot::new()));
                    let workers = crate::services::ManagerWorkerRestoreResume::new(
                        db.clone(),
                        Arc::clone(&encryption_service),
                        manager,
                        plane_slot,
                    );
                    let restore_db = db.clone();
                    tokio::spawn(async move {
                        reconcile_restores_with_retry(restore_db, run_ids, fence, workers).await;
                    });
                }
                Ok(_) => {}
                Err(e) => error!(
                    "Failed to list restore runs left active by the previous process: {}",
                    e
                ),
            }

            spawn_login_rules_rebuild(
                db.clone(),
                context.require_service::<temps_providers::ExternalServiceManager>(),
                std::time::Duration::from_secs(60),
            );

            // Per-database backups and restores a restart interrupted (those
            // created before now) are failed, retrying until the database
            // answers, then the schedule loop starts.
            let database_backups =
                context.require_service::<crate::services::DatabaseBackupService>();
            let process_started = chrono::Utc::now();
            tokio::spawn({
                let database_backups = Arc::clone(&database_backups);
                async move {
                    let cancel = tokio_util::sync::CancellationToken::new();
                    database_backups
                        .recover_interrupted(process_started, &cancel)
                        .await;
                    database_backups.run_scheduler(cancel).await;
                }
            });

            // Closes the failure alarms a later backup made obsolete.
            spawn_backup_alarm_recovery(
                db.clone(),
                context.require_service::<temps_alarms::alarm_service::AlarmService>(),
                std::time::Duration::from_secs(5 * 60),
            );

            // Alert watcher: detects overdue schedules and stalled jobs. Fires
            // every 5 minutes; `Skip` so a slow DB doesn't accumulate ticks.
            let alert_db = db.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(5 * 60));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let failures = FailureLatch::default();
                loop {
                    tick.tick().await;
                    match sweep_backup_alerts(alert_db.as_ref()).await {
                        Ok(stats) => {
                            report_periodic_success(&failures, "backup alert sweep");
                            if stats.has_changes() {
                                info!(
                                    opened_overdue = stats.opened_overdue,
                                    opened_stalled = stats.opened_stalled,
                                    resolved_overdue = stats.resolved_overdue,
                                    resolved_stalled = stats.resolved_stalled,
                                    "backup alert sweep: state changes detected"
                                );
                            }
                        }
                        Err(e) => {
                            report_periodic_failure(&failures, "backup alert sweep", &e);
                        }
                    }
                }
            });

            // Postgres major-upgrade resume.
            let pg_upgrade_service =
                context.require_service::<temps_providers::postgres_upgrade_service::PostgresUpgradeService>();
            match pg_upgrade_service.resume_active_upgrades().await {
                Ok(n) if n > 0 => {
                    info!(resumed = n, "resumed Postgres major upgrades after restart",)
                }
                Ok(_) => {}
                Err(temps_providers::externalsvc::postgres_upgrade::PostgresUpgradeError::DockerUnavailable(e)) => {
                    // Expected on every boot of a profile with no local
                    // Docker daemon — not a failure, so don't log it as one.
                    // Any upgrade left `pending`/`running` by a previous
                    // process stays that way until this process (or one with
                    // a daemon) resumes it.
                    info!("Postgres major-upgrade resume skipped: {}", e);
                }
                Err(e) => error!("Failed to resume Postgres major upgrades on boot: {}", e),
            }

            // Rollback volume retention sweep.
            let sweeper = pg_upgrade_service.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
                let failures = FailureLatch::new(HOURLY_SWEEP_REMINDER);
                loop {
                    tick.tick().await;
                    match sweeper.sweep_expired_rollback_volumes().await {
                        Ok(0) => report_periodic_success(&failures, "Rollback-volume sweep"),
                        Ok(n) => {
                            report_periodic_success(&failures, "Rollback-volume sweep");
                            info!(
                                removed = n,
                                "swept expired Postgres-upgrade rollback volumes"
                            )
                        }
                        Err(temps_providers::externalsvc::postgres_upgrade::PostgresUpgradeError::DockerUnavailable(e)) => {
                            // Expected on every tick of a profile with no
                            // local Docker daemon — nothing to sweep here.
                            info!("Rollback-volume sweep skipped: {}", e);
                        }
                        Err(e) => {
                            report_periodic_failure(&failures, "Rollback-volume sweep", &e);
                        }
                    }
                }
            });

            // S3 lifecycle drift reconciler. Walks S3 sources that are
            // actually in scope for Temps-managed lifecycle rules — those
            // with at least one enabled backup schedule, plus Cloud's own
            // managed bucket — hourly, and re-pushes lifecycle rules so
            // manual edits in the AWS console (or missed event-driven
            // reconciles) eventually converge to the desired state.
            // App-side `enforce_retention` is still the primary cleanup
            // path; this only handles drift on the storage provider side.
            //
            // Deliberately excludes sources with no enabled schedule,
            // `managed_by_cloud = false`, and no pending retry: those are
            // buckets the operator configured with their own credentials
            // but never attached to a Temps backup schedule (e.g. an
            // unrelated production bucket), so `reconcile_bucket` has never
            // had anything to apply for them and a
            // `PutBucketLifecycleConfiguration` / `DeleteBucketLifecycle`
            // call against them is pure waste — paid API operations on
            // infrastructure Temps doesn't manage. A source with a failed
            // reconcile attempt stays in scope regardless of schedule state
            // (see `S3LifecycleService::sources_in_scope`) so this sweep is
            // also the retry path for a transient failure at disable time.
            let lifecycle_db = db.clone();
            let lifecycle_enc = encryption_service.clone();
            tokio::spawn(async move {
                // First tick is one interval out — give the rest of the
                // server time to settle before hammering S3.
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
                tick.tick().await;
                let svc = S3LifecycleService::new(lifecycle_db, lifecycle_enc);
                let list_failures = FailureLatch::new(HOURLY_SWEEP_REMINDER);
                let source_failures = KeyedFailureLatch::new(HOURLY_SWEEP_REMINDER);
                loop {
                    tick.tick().await;
                    let sources = match svc.sources_in_scope().await {
                        Ok(s) => {
                            report_periodic_success(&list_failures, "S3 lifecycle sweep");
                            s
                        }
                        Err(e) => {
                            report_periodic_failure(
                                &list_failures,
                                "S3 lifecycle sweep (listing S3 sources)",
                                &e,
                            );
                            continue;
                        }
                    };
                    let in_scope: std::collections::HashSet<i32> =
                        sources.iter().map(|source| source.id).collect();
                    source_failures.retain(|id| in_scope.contains(id));
                    for source in sources {
                        match svc.reconcile_bucket(source.id).await {
                            Ok(_) => {
                                if let Some(failures) = source_failures.record_success(&source.id) {
                                    info!(
                                        s3_source_id = source.id,
                                        previous_failures = failures,
                                        "S3 lifecycle reconcile recovered",
                                    );
                                }
                            }
                            Err(e) => {
                                report_lifecycle_reconcile_failure(&source_failures, source.id, &e);
                            }
                        }
                    }
                }
            });

            let backup_service = context.require_service::<BackupService>();

            // Awaited here, before the scheduler starts, so it cannot overwrite
            // the command a backup in this process sets.
            reconcile_internal_wal_archiving_on_startup(&backup_service).await;

            // Start the schedule loop. It ticks at the top of each hour, finds
            // due `backup_schedules`, and calls `executor.spawn` for each.
            let schedule_cancel = tokio_util::sync::CancellationToken::new();
            tokio::spawn({
                let backup_service = Arc::clone(&backup_service);
                let token = schedule_cancel.clone();
                async move {
                    if let Err(e) = backup_service.start_backup_scheduler(token).await {
                        error!("Backup scheduler exited with error: {}", e);
                    }
                }
            });
            drop(schedule_cancel);

            // Default-backup auto-provisioner. Every 5 minutes, ensure each
            // MariaDB external service has a covering daily full-backup
            // schedule (base backups -> point-in-time recovery out of the
            // box). Gated by the per-service `default_backup_provisioned`
            // latch so it provisions exactly once and never recreates a
            // schedule the operator deletes. Errors are logged and swallowed
            // so a reconcile failure never crashes the task; the next tick
            // retries (handles "default S3 source configured later").
            tokio::spawn({
                let backup_service = Arc::clone(&backup_service);
                async move {
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5 * 60));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // First tick fires immediately so newly-created MariaDB
                    // services get a schedule shortly after startup.
                    let failures = FailureLatch::default();
                    loop {
                        tick.tick().await;
                        match backup_service
                            .reconcile_default_external_service_schedules()
                            .await
                        {
                            Ok(()) => report_periodic_success(
                                &failures,
                                "default-backup auto-provision reconcile",
                            ),
                            Err(e) => {
                                report_periodic_failure(
                                    &failures,
                                    "default-backup auto-provision reconcile",
                                    &e,
                                );
                            }
                        }
                    }
                }
            });

            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let backup_app_state = context.require_service::<BackupAppState>();

        // Rebind the authorizer here rather than trust the one captured in
        // `register_services`: an EE/custom `SensitiveActionAuthorizer` may
        // be registered by a plugin later in registration order, and
        // last-write-wins service registration means the earliest-registered
        // instance otherwise wins silently. `configure_routes` runs only
        // after every plugin's `register_services` has completed, so
        // re-resolving here always sees the final policy — same pattern as
        // AuthPlugin's `with_sensitive_action_authorizer`.
        let backup_app_state = Arc::new(BackupAppState {
            sensitive_action_authorizer: context
                .require_service::<dyn temps_core::SensitiveActionAuthorizer>(),
            ..(*backup_app_state).clone()
        });

        let database_backup_state = Arc::new(handlers::DatabaseBackupAppState {
            service: context.require_service::<crate::services::DatabaseBackupService>(),
            audit_service: Arc::clone(&backup_app_state.audit_service),
            project_access_checker: backup_app_state.project_access_checker.clone(),
        });
        let routes = handlers::configure_routes()
            .merge(handlers::pg_upgrade_handler::configure_routes())
            .merge(handlers::restore_handler::configure_routes())
            .with_state(backup_app_state)
            .merge(handlers::database_backup::configure_routes().with_state(database_backup_state));
        Some(PluginRoutes::new(routes))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        let mut doc = <handlers::backup_handler::BackupApiDoc as OpenApiTrait>::openapi();
        doc.merge(<handlers::pg_upgrade_handler::PgUpgradeApiDoc as OpenApiTrait>::openapi());
        doc.merge(<handlers::restore_handler::RestoreApiDoc as OpenApiTrait>::openapi());
        doc.merge(<handlers::database_backup::DatabaseBackupApiDoc as OpenApiTrait>::openapi());
        Some(doc)
    }
}

/// How often a still-failing *hourly* sweep is re-reported. The default
/// one-hour reminder would re-log every tick of an hourly loop.
/// Interval between attempts to fence restore runs whose helpers could not
/// be stopped yet (e.g. the Docker daemon was still starting).
const RESTORE_RECONCILE_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
/// Attempts before giving up for this process lifetime (~30 minutes). Runs
/// still left then stay active and are picked up again at the next restart.
const RESTORE_RECONCILE_MAX_ATTEMPTS: u32 = 60;

/// Reconcile the restore runs orphaned by the previous process, retrying the
/// ones whose helpers could not be fenced. Only the boot-time snapshot is
/// ever retried, so a restore started by this process is never touched.
async fn reconcile_restores_with_retry(
    db: Arc<sea_orm::DatabaseConnection>,
    mut run_ids: Vec<i32>,
    fence: crate::services::ManagerRestoreFence,
    workers: crate::services::ManagerWorkerRestoreResume,
) {
    for attempt in 1..=RESTORE_RECONCILE_MAX_ATTEMPTS {
        match crate::services::reconcile_interrupted_restores(
            db.as_ref(),
            &run_ids,
            &fence,
            &workers,
        )
        .await
        {
            Ok(report) => {
                if !report.resumed.is_empty() {
                    info!(
                        resumed = ?report.resumed,
                        "Worker restore runs left active by a restart are resumed from their \
                         nodes' outcomes",
                    );
                }
                if !report.interrupted.is_empty() {
                    info!(
                        interrupted = ?report.interrupted,
                        "Restore runs orphaned by a restart were marked interrupted",
                    );
                }
                if report.deferred.is_empty() {
                    return;
                }
                run_ids = report.deferred;
            }
            Err(e) => error!(
                "Restore startup reconciliation failed (attempt {}/{}): {}",
                attempt, RESTORE_RECONCILE_MAX_ATTEMPTS, e
            ),
        }
        tokio::time::sleep(RESTORE_RECONCILE_RETRY_INTERVAL).await;
    }
    error!(
        run_ids = ?run_ids,
        "Restore runs are still active after {} reconciliation attempts because their \
         restore helpers could not be fenced; they will be retried at the next restart",
        RESTORE_RECONCILE_MAX_ATTEMPTS
    );
}

/// Finish, every `every`, what restores left to do for the access rules of
/// project logins (see [`crate::services::rebuild_login_rules`]).
fn spawn_login_rules_rebuild(
    db: Arc<sea_orm::DatabaseConnection>,
    manager: Arc<temps_providers::ExternalServiceManager>,
    every: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let failures = FailureLatch::default();
        let waiting =
            KeyedFailureLatch::new(temps_core::log_transitions::DEFAULT_REMINDER_INTERVAL);
        loop {
            tick.tick().await;
            match crate::services::rebuild_login_rules(db.as_ref(), &manager).await {
                Ok(report) => {
                    report_periodic_success(&failures, "project login rules rebuild");
                    waiting.retain(|id| report.waiting.iter().any(|run| run.restore_run_id == *id));
                    for run in report.waiting {
                        if waiting.record_failure(run.restore_run_id).should_log() {
                            warn!(
                                restore_run_id = run.restore_run_id,
                                service_id = run.service_id,
                                reason = %run.reason,
                                "Apps may not connect with project logins after a restore: the \
                                 access rules are not rebuilt yet"
                            );
                        }
                    }
                }
                Err(e) => {
                    report_periodic_failure(&failures, "project login rules rebuild", &e);
                }
            }
        }
    })
}

/// Run [`close_recovered_backup_alarms`] every `every`, in a task of its own: a
/// slow notification provider must not delay the checks that open alerts. One
/// pass at a time, and a pass that overruns the interval is followed by a full
/// interval, not by the ticks it missed.
fn spawn_backup_alarm_recovery(
    db: Arc<sea_orm::DatabaseConnection>,
    alarm_service: Arc<temps_alarms::alarm_service::AlarmService>,
    every: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let failures = FailureLatch::default();
        loop {
            tick.tick().await;
            match close_recovered_backup_alarms(db.as_ref(), alarm_service.as_ref()).await {
                Ok(closed) => {
                    report_periodic_success(&failures, "backup alarm sweep");
                    if !closed.is_empty() {
                        info!(
                            alarm_ids = ?closed,
                            "backup alarm sweep: closed failures that no longer hold"
                        );
                    }
                }
                Err(e) => {
                    report_periodic_failure(&failures, "backup alarm sweep", &e);
                }
            }
        }
    })
}

const HOURLY_SWEEP_REMINDER: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Log a failed run of a periodic backup task on state transitions only.
///
/// These loops (alert sweep, default-schedule reconcile, rollback-volume
/// sweep) fail when the database or Docker is unreachable — Temps faults, so
/// ERROR — but they re-run every few minutes, and logging every run turned
/// one outage into a steady stream of identical ERROR lines.
fn report_periodic_failure(
    latch: &FailureLatch,
    task: &str,
    error: &dyn std::fmt::Display,
) -> FailureLog {
    let outcome = latch.record_failure();
    match outcome {
        FailureLog::Started => error!("{task} failed (will retry next tick): {error}"),
        FailureLog::Reminder { consecutive } => error!(
            consecutive_failures = consecutive,
            "{task} is still failing: {error}"
        ),
        FailureLog::Suppressed { consecutive } => debug!(
            consecutive_failures = consecutive,
            "{task} failed (will retry next tick): {error}"
        ),
    }
    outcome
}

/// Log the recovery of a periodic backup task that had been failing.
fn report_periodic_success(latch: &FailureLatch, task: &str) {
    if let Some(failures) = latch.record_success() {
        info!(previous_failures = failures, "{task} recovered");
    }
}

/// Log a failed S3 lifecycle reconcile for one source on transitions only.
///
/// A provider rejecting `PutBucketLifecycleConfiguration` (missing
/// permission, a provider without lifecycle support, bad credentials) is the
/// operator's bucket configuration, so WARN; a database failure is ERROR.
/// The source stays in scope and is retried every hour either way.
fn report_lifecycle_reconcile_failure(
    latch: &KeyedFailureLatch<i32>,
    s3_source_id: i32,
    error: &crate::services::BackupError,
) -> FailureLog {
    let outcome = latch.record_failure(s3_source_id);
    let is_fault = matches!(error, crate::services::BackupError::Database(_));
    match (outcome.should_log(), is_fault) {
        (true, true) => error!(
            s3_source_id,
            consecutive_failures = outcome.consecutive(),
            error = %error,
            "S3 lifecycle reconcile failed during sweep",
        ),
        (true, false) => warn!(
            s3_source_id,
            consecutive_failures = outcome.consecutive(),
            error = %error,
            "S3 lifecycle reconcile failed during sweep; the bucket's lifecycle rules may be stale \
             until it succeeds (retried hourly)",
        ),
        (false, _) => debug!(
            s3_source_id,
            consecutive_failures = outcome.consecutive(),
            error = %error,
            "S3 lifecycle reconcile still failing",
        ),
    }
    outcome
}

#[cfg(test)]
mod tests {
    use temps_config::EnvSettingMigration;

    /// Never answers, as a provider that hangs.
    #[derive(Default)]
    struct HangingNotifications {
        sends: std::sync::atomic::AtomicU32,
    }

    #[async_trait::async_trait]
    impl temps_core::notifications::NotificationService for HangingNotifications {
        async fn send_notification(
            &self,
            _notification: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending().await
        }
        async fn send_email(
            &self,
            _message: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(true)
        }
    }

    struct NoQueue;

    #[async_trait::async_trait]
    impl temps_core::JobQueue for NoQueue {
        async fn send(&self, _job: temps_core::Job) -> Result<(), temps_core::QueueError> {
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!("not needed for these tests")
        }
    }

    /// The caller, and with it the alert checks, goes on while a recovery
    /// notification hangs, and no second pass starts beside the first.
    #[tokio::test(start_paused = true)]
    async fn a_hanging_notification_holds_only_the_recovery_task() {
        use std::sync::{atomic::Ordering, Arc};

        let now = chrono::Utc::now();
        // Its backup row is gone: closed on the first pass.
        let alarm = temps_entities::alarms::Model {
            id: 1,
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: "backup_failed".to_string(),
            severity: "critical".to_string(),
            status: "firing".to_string(),
            title: "Backup Failed: nightly".to_string(),
            message: None,
            metadata: Some(serde_json::json!({"backup_id": 5})),
            fired_at: now,
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: now,
            updated_at: now,
        };
        let mut db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres);
        for _pass in 0..2 {
            db = db
                .append_query_results([vec![alarm.clone()]])
                .append_query_results([Vec::<temps_entities::backups::Model>::new()])
                .append_query_results([
                    Vec::<temps_entities::external_service_backups::Model>::new(),
                ])
                .append_query_results([[std::collections::BTreeMap::from([(
                    "id",
                    sea_orm::Value::Int(Some(1)),
                )])]]);
        }
        let db = Arc::new(db.into_connection());
        let notifications = Arc::new(HangingNotifications::default());
        let alarms = Arc::new(temps_alarms::alarm_service::AlarmService::new(
            db.clone(),
            notifications.clone(),
            Arc::new(NoQueue),
        ));
        // Five passes end well before a send is given up.
        let every = std::time::Duration::from_secs(30);
        let task = super::spawn_backup_alarm_recovery(db, alarms, every);

        tokio::time::sleep(every * 5).await;
        assert_eq!(notifications.sends.load(Ordering::SeqCst), 1);
        assert!(!task.is_finished());
        task.abort();
    }

    #[test]
    fn backup_executor_env_is_persisted_when_the_setting_is_unset() {
        let stored = temps_config::BackupExecutorSettings::default();
        assert_eq!(
            super::plan_backup_executor_env_migration(Some("8"), &stored),
            EnvSettingMigration::Persist(8)
        );
    }

    #[test]
    fn backup_executor_env_is_ignored_when_the_setting_is_set() {
        let stored = temps_config::BackupExecutorSettings { max_concurrent: 2 };
        assert_eq!(
            super::plan_backup_executor_env_migration(Some("8"), &stored),
            EnvSettingMigration::SettingAlreadySet
        );
        assert_eq!(
            super::plan_backup_executor_env_migration(None, &stored),
            EnvSettingMigration::EnvUnset
        );
    }

    #[test]
    fn backup_executor_env_rejects_zero_and_garbage() {
        let stored = temps_config::BackupExecutorSettings::default();
        for raw in ["0", "-1", "lots", "65"] {
            assert!(matches!(
                super::plan_backup_executor_env_migration(Some(raw), &stored),
                EnvSettingMigration::Invalid { .. }
            ));
        }
    }

    use super::*;

    #[test]
    fn periodic_failures_are_logged_once_per_outage() {
        let latch = FailureLatch::default();
        assert_eq!(
            report_periodic_failure(&latch, "backup alert sweep", &"db down"),
            FailureLog::Started
        );
        for _ in 0..12 {
            assert!(
                !report_periodic_failure(&latch, "backup alert sweep", &"db down").should_log()
            );
        }
        report_periodic_success(&latch, "backup alert sweep");
        assert!(!latch.is_failing());
    }

    #[test]
    fn lifecycle_failures_are_tracked_per_source() {
        let latch = KeyedFailureLatch::new(HOURLY_SWEEP_REMINDER);
        let rejected = crate::services::BackupError::S3("AccessDenied".into());

        assert_eq!(
            report_lifecycle_reconcile_failure(&latch, 1, &rejected),
            FailureLog::Started
        );
        assert!(!report_lifecycle_reconcile_failure(&latch, 1, &rejected).should_log());
        assert_eq!(
            report_lifecycle_reconcile_failure(&latch, 2, &rejected),
            FailureLog::Started
        );
    }

    #[tokio::test]
    async fn test_backup_plugin_name() {
        let backup_plugin = BackupPlugin::new();
        assert_eq!(backup_plugin.name(), "backup");
    }

    /// The control-plane engine is the one engine that needs no daemon, so it
    /// must never appear in the unavailable set — otherwise a Dockerless
    /// control plane could not back up its own database either.
    #[test]
    fn control_plane_engine_is_not_docker_backed() {
        assert!(
            !DOCKER_BACKED_ENGINES.contains(&crate::engines::control_plane::ENGINE_KEY),
            "the control-plane engine runs without a daemon and must stay available",
        );
        // Registered without a daemon too: a worker's PostgreSQL is backed up
        // with it through its agent (ADR-099).
        assert!(
            !DOCKER_BACKED_ENGINES.contains(&crate::engines::postgres_walg::ENGINE_KEY),
            "the WAL-G engine backs up worker services without a local daemon",
        );
        assert!(
            !DOCKER_BACKED_ENGINES.contains(&crate::engines::mongodb::ENGINE_KEY),
            "the MongoDB engine backs up worker services without a local daemon",
        );
        assert!(
            !DOCKER_BACKED_ENGINES.contains(&crate::engines::redis::ENGINE_KEY),
            "the Redis engine backs up worker services without a local daemon",
        );
        for engine in [
            crate::engines::mariadb_physical::ENGINE_KEY,
            crate::engines::mariadb_dump::ENGINE_KEY,
        ] {
            assert!(
                !DOCKER_BACKED_ENGINES.contains(&engine),
                "{engine} backs up worker MariaDB services without a local daemon",
            );
        }
        assert!(
            !DOCKER_BACKED_ENGINES.contains(&crate::engines::postgres_cluster::ENGINE_KEY),
            "the cluster engine backs up a primary on a worker without a local daemon",
        );
        assert_eq!(
            DOCKER_BACKED_ENGINES.len(),
            DOCKER_BACKED_ENGINES
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            "engine keys must be unique",
        );
    }

    /// The reason attached to a failed backup is the only explanation a
    /// self-hosted operator gets, so it has to name the cause *and* the fix.
    #[test]
    fn unavailable_reason_names_the_cause_and_the_remedy() {
        let handle = temps_core::DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            temps_core::CONTROL_PLANE_DOCKER_REASON,
        );

        let reason = docker_engine_unavailable_reason(&handle);

        assert!(reason.contains("control-plane"), "{reason}");
        assert!(reason.contains("postgres_pgdump"), "{reason}");
        assert!(
            reason.contains("full profile") || reason.contains("node hosting the service"),
            "the reason must tell the operator where the backup can run: {reason}",
        );
    }
}
