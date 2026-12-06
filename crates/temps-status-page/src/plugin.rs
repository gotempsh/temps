// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_core::{Job, JobQueue, JobReceiver};
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::routes::maintenance::{
    create_maintenance_router, MaintenanceApiDoc, MaintenanceRoutesState,
};
use crate::routes::page_password::{
    create_page_password_router, PagePasswordApiDoc, PagePasswordRoutesState,
};
use crate::routes::public::{create_public_router, PublicStatusState};
use crate::routes::public_subscriptions::{
    create_public_subscription_router, PublicSubscriptionState,
};
use crate::routes::status_page::{create_router, StatusPageApiDoc, StatusPageAppState};
use crate::routes::subscribers::{
    create_subscriber_router, SubscriberApiDoc, SubscriberRoutesState,
};
use crate::routes::target_monitors::{
    create_target_monitor_router, TargetMonitorApiDoc, TargetMonitorRoutesState,
};
use crate::routes::webhooks::{create_webhook_router, WebhookApiDoc, WebhookRoutesState};
use crate::services::checks::{
    NetworkProber, NodeProbeLocations, TargetChecks, TargetMonitorService,
};
use crate::services::maintenance::StatusPageMaintenanceService;
use crate::services::page_access::PageAccessService;
use crate::services::public_pages::{DomainServiceCertificates, StatusPageDomainService};
use crate::services::subscribers::{StatusPageSubscriberService, TempsEmailMailer};
use crate::services::webhooks::{PinnedWebhookTransport, StatusPageWebhookService};
use crate::services::{
    HealthCheckService, MonitorService, PublicStatusPageService, StatusPageService,
    StatusSnapshotCache,
};

/// Status Page Plugin for monitoring and incident management
pub struct StatusPagePlugin;

const MAX_CONCURRENT_POST_DEPLOY_CHECKS: usize = 10;

fn try_reserve_post_deploy_check(
    semaphore: &Arc<tokio::sync::Semaphore>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    semaphore.clone().try_acquire_owned().ok()
}

impl StatusPagePlugin {
    pub fn new() -> Self {
        Self
    }

    /// Process jobs related to project and environment lifecycle
    async fn process_jobs(
        mut receiver: Box<dyn JobReceiver>,
        monitor_service: Arc<MonitorService>,
        health_check_service: Arc<HealthCheckService>,
        public_status_page_service: Arc<PublicStatusPageService>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let post_deploy_checks = Arc::new(tokio::sync::Semaphore::new(
            MAX_CONCURRENT_POST_DEPLOY_CHECKS,
        ));
        loop {
            match receiver.recv().await {
                Ok(job) => {
                    match job {
                        Job::ProjectCreated(job) => {
                            tracing::info!("Received ProjectCreated job: {:?}", job);
                            // For project creation, we don't create monitors yet
                            // We wait for environments to be created
                        }
                        Job::ProjectDeleted(job) => {
                            tracing::info!("Received ProjectDeleted job: {:?}", job);
                            // When a project is deleted, all monitors for its environments
                            // will be deleted when environments are deleted. Its status
                            // pages cascade away in the database; stop serving them now
                            // rather than at the next snapshot refresh.
                            public_status_page_service
                                .remove_project_pages(job.project_id)
                                .await;
                        }
                        Job::EnvironmentCreated(job) => {
                            tracing::info!("Received EnvironmentCreated job: {:?}", job);
                            // Create a default monitor for the new environment
                            match monitor_service
                                .ensure_monitor_for_environment(
                                    job.project_id,
                                    job.environment_id,
                                    &job.environment_name,
                                )
                                .await
                            {
                                Ok(monitor) => {
                                    tracing::info!(
                                        "Created monitor {} for environment {} ({})",
                                        monitor.id,
                                        job.environment_id,
                                        job.environment_name
                                    );
                                }
                                Err(e) => {
                                    tracing::error!(
                                        "Failed to create monitor for environment {} ({}): {:?}",
                                        job.environment_id,
                                        job.environment_name,
                                        e
                                    );
                                }
                            }
                        }
                        Job::DeploymentSucceeded(job) => {
                            // Persist the deployment's health path before checking so
                            // the first post-deploy result reflects the service's real
                            // health endpoint rather than a stale `/` probe.
                            tracing::info!(
                                environment_id = job.environment_id,
                                project_id = job.project_id,
                                "Synchronizing managed monitor path with successful deployment"
                            );
                            if let Err(e) = monitor_service
                                .update_managed_check_path_for_environment(
                                    job.project_id,
                                    job.environment_id,
                                    job.health_check_path.as_deref(),
                                )
                                .await
                            {
                                tracing::error!(
                                    "Failed to synchronize managed monitor check_path for environment {}: {:?}",
                                    job.environment_id,
                                    e
                                );
                            }

                            // Existing monitors only receive MonitorCreated once, so
                            // relying on the 60-second scheduler leaves a successful
                            // deployment showing the previous Down/Unknown state. The
                            // HTTP probe must not block this shared lifecycle-event
                            // receiver, and the non-blocking permit prevents deployment
                            // bursts from creating an unbounded task backlog. If all
                            // permits are busy, the regular scheduler remains the
                            // eventual fallback.
                            if let Some(permit) = try_reserve_post_deploy_check(&post_deploy_checks)
                            {
                                let health_check_service = health_check_service.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    match health_check_service
                                        .check_monitors_for_environment(
                                            job.project_id,
                                            job.environment_id,
                                        )
                                        .await
                                    {
                                        Ok(checked) => tracing::info!(
                                            checked,
                                            environment_id = job.environment_id,
                                            deployment_id = job.deployment_id,
                                            "Recomputed monitor status after successful deployment"
                                        ),
                                        Err(e) => tracing::error!(
                                            environment_id = job.environment_id,
                                            deployment_id = job.deployment_id,
                                            error = ?e,
                                            "Failed to recompute monitor status after successful deployment"
                                        ),
                                    }
                                });
                            } else {
                                tracing::warn!(
                                    environment_id = job.environment_id,
                                    deployment_id = job.deployment_id,
                                    max_concurrent_checks = MAX_CONCURRENT_POST_DEPLOY_CHECKS,
                                    "Skipped immediate monitor recomputation because all post-deploy check slots are busy"
                                );
                            }
                        }
                        Job::EnvironmentDeleted(job) => {
                            tracing::info!("Received EnvironmentDeleted job: {:?}", job);
                            // Delete all monitors associated with the environment
                            match monitor_service
                                .list_monitors(job.project_id, Some(job.environment_id))
                                .await
                            {
                                Ok(monitors) => {
                                    for monitor in monitors {
                                        if let Err(e) =
                                            monitor_service.delete_monitor(monitor.id).await
                                        {
                                            tracing::error!(
                                                "Failed to delete monitor {} for environment {}: {:?}",
                                                monitor.id,
                                                job.environment_id,
                                                e
                                            );
                                        } else {
                                            tracing::info!(
                                                "Deleted monitor {} for deleted environment {}",
                                                monitor.id,
                                                job.environment_id
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::error!(
                                        "Failed to list monitors for environment {}: {:?}",
                                        job.environment_id,
                                        e
                                    );
                                }
                            }
                        }
                        _ => {
                            // Ignore other job types
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("Error receiving job: {:?}", e);
                    // Continue processing instead of breaking
                    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                }
            }
        }
    }
}

impl Default for StatusPagePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for StatusPagePlugin {
    fn name(&self) -> &'static str {
        "status-page"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let config_service = context.require_service::<temps_config::ConfigService>();
            let queue_service = context.require_service::<dyn JobQueue>();

            // Register status page service. ONE MonitorService instance (with a
            // job queue) backs both this and the job-listener loop below via
            // monitor_service_arc() -- see StatusPageService::with_job_queue's
            // doc comment for the bug two separate instances caused.
            let status_page_service = Arc::new(StatusPageService::with_job_queue(
                db.clone(),
                config_service.clone(),
                queue_service.clone(),
            ));
            context.register_service(status_page_service.clone());
            let monitor_service = status_page_service.monitor_service_arc();
            // Filled by the proxy plugin, which owns IP access policies and
            // registers after this one.
            let monitor_ip_access =
                temps_core::uptime_monitor_ip_access::UptimeMonitorIpAccessSlot::get_or_register(
                    context,
                );
            monitor_service.attach_monitor_ip_access(monitor_ip_access.clone());
            if let Some(slot) =
                context.get_service::<temps_core::environment_address::EnvironmentAddressSlot>()
            {
                monitor_service.attach_environment_addresses(slot);
            }

            // Create health check service with mandatory ConfigService and JobQueue
            // The service will emit StatusCheckCompleted jobs for outage detection
            // Monitors for targets outside Temps (ADR 108 D3, D4).
            // Worker nodes are probe locations for monitors that ask (D5).
            let encryption = context.require_service::<temps_core::EncryptionService>();
            let target_checks = Arc::new(TargetChecks::new(
                encryption.clone(),
                Arc::new(NetworkProber),
                Arc::new(NodeProbeLocations::new(
                    db.clone(),
                    config_service.clone(),
                    encryption,
                )),
            ));
            context.register_service(Arc::new(TargetMonitorService::new(
                db.clone(),
                target_checks.clone(),
            )));
            let mut health_check_service = HealthCheckService::new(
                db.clone(),
                config_service,
                queue_service.clone(),
                target_checks,
            )
            .map_err(|error| PluginError::PluginRegistrationFailed {
                plugin_name: "status-page".to_string(),
                error: error.to_string(),
            })?
            .with_monitor_ip_access(monitor_ip_access);
            // ADR 068 D4: probe each environment's primary address.
            if let Some(slot) =
                context.get_service::<temps_core::environment_address::EnvironmentAddressSlot>()
            {
                health_check_service = health_check_service.with_environment_addresses(slot);
            }
            let health_check_service = Arc::new(health_check_service);
            context.register_service(health_check_service.clone());

            // Publishable status pages (#1412): one snapshot cache shared by the
            // management service (writes) and the public router (reads), kept
            // fresh by a background loop so public traffic never queries.
            let snapshot_cache = Arc::new(StatusSnapshotCache::new(db.clone()));
            context.register_service(snapshot_cache.clone());
            let public_status_page_service = Arc::new(PublicStatusPageService::new(
                db.clone(),
                context.require_service::<temps_config::ConfigService>(),
                snapshot_cache.clone(),
            ));
            context.register_service(public_status_page_service.clone());
            temps_core::ProjectDeletionHooks::get_or_register(context)
                .add(public_status_page_service.clone());
            tokio::spawn(snapshot_cache.clone().run_refresh_loop());

            // Email subscribers (ADR 108 D2): mail goes through the
            // transactional email stack, which the email plugin registers
            // before this one.
            let mailer = Arc::new(TempsEmailMailer::new(
                context.require_service::<temps_email::services::EmailService>(),
                context.require_service::<temps_email::services::ProviderService>(),
                context.require_service::<temps_email::services::DomainService>(),
            ));
            let subscriber_service = Arc::new(StatusPageSubscriberService::new(
                db.clone(),
                snapshot_cache.clone(),
                context.require_service::<temps_core::EncryptionService>(),
                mailer,
                context.require_service::<temps_config::ConfigService>(),
            ));
            context.register_service(subscriber_service.clone());
            tokio::spawn(subscriber_service.run_dispatcher());

            // Page passwords (ADR 108 D2): access cookies are signed with a
            // key derived from the install's master key.
            context.register_service(Arc::new(PageAccessService::new(
                db.clone(),
                snapshot_cache.clone(),
                context
                    .require_service::<temps_core::EncryptionService>()
                    .as_ref(),
            )));

            // Webhooks (ADR 108 D2): owner-registered endpoints, delivered by
            // a bounded background dispatcher.
            let webhook_service = Arc::new(StatusPageWebhookService::new(
                db.clone(),
                snapshot_cache.clone(),
                context.require_service::<temps_core::EncryptionService>(),
                Arc::new(PinnedWebhookTransport),
            ));
            context.register_service(webhook_service.clone());
            tokio::spawn(webhook_service.run_dispatcher());

            // Maintenance windows (ADR 108 D2).
            context.register_service(Arc::new(StatusPageMaintenanceService::new(
                db.clone(),
                snapshot_cache.clone(),
            )));

            // Start the health check scheduler with job receiver for realtime monitor creation
            let scheduler_service = health_check_service.clone();
            let scheduler_job_receiver = queue_service.subscribe();
            tokio::spawn(async move {
                scheduler_service
                    .start_scheduler(scheduler_job_receiver)
                    .await;
            });

            // Start job listener for project/environment lifecycle events
            let job_receiver = queue_service.subscribe();
            let monitor_service_clone = monitor_service.clone();
            let health_check_service_clone = health_check_service.clone();
            let public_status_page_service_clone = public_status_page_service.clone();
            tokio::spawn(async move {
                tracing::debug!("Starting status page job listener");
                if let Err(e) = Self::process_jobs(
                    job_receiver,
                    monitor_service_clone,
                    health_check_service_clone,
                    public_status_page_service_clone,
                )
                .await
                {
                    tracing::error!("Status page job processor error: {}", e);
                }
            });

            tracing::debug!("Status page plugin services registered, health check scheduler started, and job listener active");
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let status_page_service = context.require_service::<StatusPageService>();
        let public_status_page_service = context.require_service::<PublicStatusPageService>();
        // Custom hostnames (#1412). Built here rather than in
        // `register_services` because the domain/ACME service and the route
        // table are registered by other plugins; `configure_routes` runs once
        // all of them are in the registry.
        let status_page_domain_service = Arc::new(StatusPageDomainService::new(
            context.require_service::<sea_orm::DatabaseConnection>(),
            context.require_service::<temps_config::ConfigService>(),
            context.require_service::<StatusSnapshotCache>(),
            Arc::new(DomainServiceCertificates::new(
                context.require_service::<temps_domains::DomainService>(),
            )),
            // Every attach checks the hostname against the route table; the
            // console registers it before any plugin runs, so a missing one
            // is a wiring bug that must stop startup, not a 503 per attach.
            context.require_service::<dyn temps_core::route_table::RouteTableRefresher>(),
        ));
        let telemetry = context
            .get_service::<dyn temps_core::TelemetryReporter>()
            .unwrap_or_else(|| Arc::new(temps_core::telemetry::NoopTelemetryReporter));

        let project_access_checker = context.get_service::<dyn temps_core::ProjectAccessChecker>();
        let audit_service = context.require_service::<dyn temps_core::AuditLogger>();

        struct AppState {
            status_page_service: Arc<StatusPageService>,
            public_status_page_service: Arc<PublicStatusPageService>,
            status_page_domain_service: Arc<StatusPageDomainService>,
            telemetry: Arc<dyn temps_core::TelemetryReporter>,
            audit_service: Arc<dyn temps_core::AuditLogger>,
            project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
        }

        impl StatusPageAppState for AppState {
            fn status_page_service(&self) -> &StatusPageService {
                &self.status_page_service
            }

            fn public_status_page_service(&self) -> &PublicStatusPageService {
                &self.public_status_page_service
            }

            fn status_page_domain_service(&self) -> &StatusPageDomainService {
                &self.status_page_domain_service
            }

            fn telemetry(&self) -> &Arc<dyn temps_core::TelemetryReporter> {
                &self.telemetry
            }

            fn audit_service(&self) -> &Arc<dyn temps_core::AuditLogger> {
                &self.audit_service
            }

            fn project_access_checker(&self) -> Option<Arc<dyn temps_core::ProjectAccessChecker>> {
                self.project_access_checker.clone()
            }
        }

        let app_state = Arc::new(AppState {
            status_page_service,
            public_status_page_service,
            status_page_domain_service,
            telemetry,
            audit_service,
            project_access_checker,
        });

        let subscriber_state = Arc::new(SubscriberRoutesState {
            subscribers: context.require_service::<StatusPageSubscriberService>(),
            pages: app_state.public_status_page_service.clone(),
            audit: app_state.audit_service.clone(),
            project_access_checker: app_state.project_access_checker.clone(),
        });
        let maintenance_state = Arc::new(MaintenanceRoutesState {
            maintenance: context.require_service::<StatusPageMaintenanceService>(),
            pages: app_state.public_status_page_service.clone(),
            audit: app_state.audit_service.clone(),
            project_access_checker: app_state.project_access_checker.clone(),
        });
        let password_state = Arc::new(PagePasswordRoutesState {
            access: context.require_service::<PageAccessService>(),
            pages: app_state.public_status_page_service.clone(),
            audit: app_state.audit_service.clone(),
            project_access_checker: app_state.project_access_checker.clone(),
        });
        let webhook_state = Arc::new(WebhookRoutesState {
            webhooks: context.require_service::<StatusPageWebhookService>(),
            pages: app_state.public_status_page_service.clone(),
            audit: app_state.audit_service.clone(),
            project_access_checker: app_state.project_access_checker.clone(),
        });
        let target_monitor_state = Arc::new(TargetMonitorRoutesState {
            monitors: context.require_service::<TargetMonitorService>(),
            audit: app_state.audit_service.clone(),
            project_access_checker: app_state.project_access_checker.clone(),
        });
        let routes = create_router()
            .with_state(app_state)
            .merge(create_subscriber_router(subscriber_state))
            .merge(create_maintenance_router(maintenance_state))
            .merge(create_page_password_router(password_state))
            .merge(create_webhook_router(webhook_state))
            .merge(create_target_monitor_router(target_monitor_state));
        Some(PluginRoutes::new(routes))
    }

    /// The unauthenticated, read-only public status pages (ADR-051 public
    /// surface). Reads only the snapshot cache; see `routes::public`.
    fn configure_public_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let cache = context.require_service::<StatusSnapshotCache>();
        let access = context.require_service::<PageAccessService>();
        let subscriptions = Arc::new(PublicSubscriptionState::new(
            cache.clone(),
            context.require_service::<StatusPageSubscriberService>(),
            access.clone(),
        ));
        let state = Arc::new(PublicStatusState::new(cache, access));
        Some(PluginRoutes::new(
            create_public_router(state).merge(create_public_subscription_router(subscriptions)),
        ))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        let mut doc = <StatusPageApiDoc as OpenApiTrait>::openapi();
        doc.merge(<SubscriberApiDoc as OpenApiTrait>::openapi());
        doc.merge(<MaintenanceApiDoc as OpenApiTrait>::openapi());
        doc.merge(<PagePasswordApiDoc as OpenApiTrait>::openapi());
        doc.merge(<WebhookApiDoc as OpenApiTrait>::openapi());
        doc.merge(<TargetMonitorApiDoc as OpenApiTrait>::openapi());
        Some(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_status_page_plugin_name() {
        let plugin = StatusPagePlugin::new();
        assert_eq!(plugin.name(), "status-page");
    }

    #[tokio::test]
    async fn test_status_page_plugin_default() {
        let plugin = StatusPagePlugin;
        assert_eq!(plugin.name(), "status-page");
    }

    #[test]
    fn post_deploy_monitor_checks_are_reserved_without_waiting_and_bounded() {
        let semaphore = Arc::new(tokio::sync::Semaphore::new(2));
        let first = try_reserve_post_deploy_check(&semaphore)
            .expect("the first post-deploy check should reserve a slot");
        let second = try_reserve_post_deploy_check(&semaphore)
            .expect("the second post-deploy check should reserve a slot");

        assert!(
            try_reserve_post_deploy_check(&semaphore).is_none(),
            "reservation must return immediately instead of queueing another check"
        );

        drop(first);
        assert!(try_reserve_post_deploy_check(&semaphore).is_some());
        drop(second);
    }
}
