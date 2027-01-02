// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `MonitoringPlugin` — registers `AlarmService` in the shared service
//! registry and wires the alarms HTTP routes (ADR-025 Phase 1).
//!
//! ## Wiring decision
//!
//! Previously `AlarmService` was constructed ad-hoc in `console.rs` and passed
//! directly to the background loops (outage detection, container health, alert
//! evaluator). It was never placed in the service registry, so handlers could
//! not reach it.
//!
//! `MonitoringPlugin::register_services` now creates the **single**
//! `Arc<AlarmService>` and registers it in the service registry.
//! `console.rs` is updated to call
//! `service_context.get_service::<AlarmService>()` instead of constructing
//! its own instance, guaranteeing one object is shared between the HTTP
//! handlers and the background monitoring loops.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::alarm_service::AlarmService;
use crate::handlers::{AlarmAppState, AlarmsApiDoc};

/// Plugin that exposes the existing `AlarmService` over HTTP.
pub struct MonitoringPlugin;

impl MonitoringPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MonitoringPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for MonitoringPlugin {
    fn name(&self) -> &'static str {
        "monitoring"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let db = context.require_service::<sea_orm::DatabaseConnection>();

            // NotificationService is required; the plugin panics at startup
            // (via `require_service`) when it hasn't been registered yet.
            let notification_service =
                context.require_service::<dyn temps_core::notifications::NotificationService>();
            let job_queue = context.require_service::<dyn temps_core::JobQueue>();

            let alarm_service = Arc::new(AlarmService::new(
                db.clone(),
                notification_service,
                job_queue,
            ));

            // Register so both:
            //   1. Background loops (outage/container-health/evaluator) can get it
            //      via `service_context.get_service::<AlarmService>()`.
            //   2. `configure_routes` below can require it.
            context.register_service(alarm_service);
            context.register_service(Arc::new(crate::cron_monitors::CronMonitorService::new(
                db.clone(),
            )));
            let checks = crate::http_checks::HttpChecksService::new(
                db,
                context.require_service::<temps_core::EncryptionService>(),
                context.require_service::<dyn temps_core::notifications::NotificationService>(),
            )
            .map_err(|error| PluginError::InitializationFailed(error.to_string()))?;
            context.register_service(Arc::new(checks));

            // Whether deployed containers reach this instance. One object is
            // shared by its loop and the status endpoint.
            context.register_service(Arc::new(
                crate::control_plane_reach::ControlPlaneReach::new(
                    context.require_service::<temps_config::ConfigService>(),
                    Arc::new(crate::control_plane_reach::DockerVantage::new(
                        context.require_service::<temps_core::DockerHandle>(),
                    )),
                    Arc::new(crate::control_plane_reach::SystemLookup),
                    context.require_service::<AlarmService>(),
                ),
            ));

            tracing::debug!("MonitoringPlugin: AlarmService registered");
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            context.require_service::<AlarmService>().start_delivery();
            context
                .require_service::<crate::cron_monitors::CronMonitorService>()
                .start(context.require_service::<AlarmService>());
            context
                .require_service::<crate::http_checks::HttpChecksService>()
                .start();
            tokio::spawn(
                context
                    .require_service::<crate::control_plane_reach::ControlPlaneReach>()
                    .run(),
            );
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let alarm_service = context.require_service::<AlarmService>();
        let audit_service = context.require_service::<dyn temps_core::AuditLogger>();
        let project_access_checker = context.get_service::<dyn temps_core::ProjectAccessChecker>();

        let alarm_state = Arc::new(AlarmAppState {
            alarm_service,
            audit_service,
            project_access_checker,
        });

        let alarm_router =
            crate::handlers::alarm_handlers::configure_routes().with_state(alarm_state);

        let checks = crate::http_checks::handlers::routes().with_state(Arc::new(
            crate::http_checks::handlers::HttpChecksState {
                service: context.require_service::<crate::http_checks::HttpChecksService>(),
                audit: context.require_service::<dyn temps_core::AuditLogger>(),
                project_access_checker: context
                    .get_service::<dyn temps_core::ProjectAccessChecker>(),
            },
        ));
        let crons = crate::cron_monitors::handlers::routes().with_state(Arc::new(
            crate::cron_monitors::handlers::CronMonitorsState {
                service: context.require_service::<crate::cron_monitors::CronMonitorService>(),
                alarms: context.require_service::<AlarmService>(),
                audit: context.require_service::<dyn temps_core::AuditLogger>(),
                project_access_checker: context
                    .get_service::<dyn temps_core::ProjectAccessChecker>(),
            },
        ));
        let reach = crate::control_plane_reach::handlers::routes().with_state(Arc::new(
            crate::control_plane_reach::handlers::ControlPlaneReachAppState {
                reach: context.require_service::<crate::control_plane_reach::ControlPlaneReach>(),
            },
        ));
        Some(PluginRoutes::new(
            alarm_router.merge(checks).merge(crons).merge(reach),
        ))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        let mut api = <AlarmsApiDoc as OpenApiTrait>::openapi();
        api.merge(<crate::http_checks::handlers::HttpChecksApiDoc as OpenApiTrait>::openapi());
        api.merge(<crate::cron_monitors::handlers::CronMonitorsApiDoc as OpenApiTrait>::openapi());
        api.merge(
            <crate::control_plane_reach::handlers::ControlPlaneReachApiDoc as OpenApiTrait>::openapi(),
        );
        Some(api)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_monitoring_plugin_name() {
        assert_eq!(MonitoringPlugin::new().name(), "monitoring");
    }

    #[test]
    fn test_monitoring_plugin_default() {
        let p = MonitoringPlugin;
        assert_eq!(p.name(), "monitoring");
    }
}
