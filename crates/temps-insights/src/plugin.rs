// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Insights plugin registration.
//!
//! One background task: the person deletion worker, which leases one job at
//! a time and polls every ten seconds. Also registers the analytics series
//! that metric alert rules count (ADR-126 D5).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use sea_orm::DatabaseConnection;
use temps_analytics::api_traffic::ApiTrafficService;
use temps_analytics_events::services::{
    AnalyticsEvents, AnalyticsEventsService, ClickHouseEventsBackend,
};
use temps_analytics_funnels::goals::AnalyticsGoalService;
use temps_analytics_funnels::services::FunnelService;
use temps_core::analytics_series::{AnalyticsAlertWiring, AnalyticsSeriesSource};
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_core::AuditLogger;
use tracing::debug;
use utoipa::openapi::OpenApi;

use crate::ai_cost::AiCostService;
use crate::capabilities::CapabilityService;
use crate::common::StorageProfile;
use crate::errors::ErrorImpactService;
use crate::experiments::{
    exposure::run_writer, spawn_safety_checker, ExperimentService, ExposureRecorder, SafetyChecker,
};
use crate::exports::ExportService;
use crate::funnels::DropOffService;
use crate::handlers::{configure_routes, InsightsAppState};
use crate::impact::{AnalyticsSeriesProvider, ImpactService, RequestTraffic};
use crate::incidents::IncidentImpactService;
use crate::persons::{spawn_deletion_worker, PersonDeletionService, PersonService};
use crate::retention::RetentionService;
use crate::saved_insights::SavedInsightService;
use crate::what_changed::WhatChangedService;

pub struct InsightsPlugin;

impl InsightsPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for InsightsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

/// Where this installation stores events and request logs, and a ClickHouse
/// client when it replicates events there.
/// Where events are read from. The settings service is required: without
/// it, a ClickHouse install would silently be read as PostgreSQL-only and
/// every event aggregate would come back empty.
fn storage(context: &ServiceRegistrationContext) -> (StorageProfile, Option<clickhouse::Client>) {
    let config = context.require_service::<temps_config::ConfigService>();
    let server = config.get_server_config();
    if !server.is_clickhouse_enabled() {
        return (StorageProfile::postgres_only(), None);
    }
    let backend = temps_analytics_backend::clickhouse::ClickHouseBackend::new(
        temps_analytics_backend::clickhouse::ClickHouseConfig::new(
            server.clickhouse_url.as_deref().unwrap_or_default(),
            server.clickhouse_database.as_deref().unwrap_or_default(),
            server.clickhouse_user.as_deref().unwrap_or_default(),
            server.clickhouse_password.as_deref().unwrap_or_default(),
        )
        .with_compression(config.clickhouse_compression()),
    );
    (StorageProfile::clickhouse(), Some(backend.client_clone()))
}

impl TempsPlugin for InsightsPlugin {
    fn name(&self) -> &'static str {
        "insights"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let db = context.require_service::<DatabaseConnection>();
            let goals = context.require_service::<AnalyticsGoalService>();
            let (profile, clickhouse) = storage(context);
            // Event aggregates read from ClickHouse when it replicates them,
            // like the events plugin's own reads (ADR-126 D2).
            let events: Arc<dyn AnalyticsEvents> = match &clickhouse {
                Some(client) => Arc::new(ClickHouseEventsBackend::new(
                    Arc::new(client.clone()),
                    db.clone(),
                )),
                None => context.require_service::<AnalyticsEventsService>(),
            };
            let traffic: Arc<dyn RequestTraffic> = context.require_service::<ApiTrafficService>();
            let impact = Arc::new(ImpactService::new(
                db.clone(),
                goals.clone(),
                events.clone(),
                traffic.clone(),
            ));
            context.register_service(Arc::new(IncidentImpactService::new(
                db.clone(),
                impact.clone(),
            )));
            context.register_service(Arc::new(WhatChangedService::new(
                db.clone(),
                impact.clone(),
                events.clone(),
                traffic,
            )));
            context.register_service(Arc::new(RetentionService::new(
                db.clone(),
                events.clone(),
                profile,
            )));
            context.register_service(Arc::new(ExportService::new(
                db.clone(),
                events.clone(),
                context.require_service::<FunnelService>(),
            )));
            context.register_service(impact);
            // Visitors and conversions per window for metric alert rules
            // (ADR-126 D5); the OTel plugin hands it to its alert evaluator
            // in `initialize_plugin_services`, once every plugin has
            // registered (OTel registers before this plugin).
            context.register_service(Arc::new(AnalyticsSeriesProvider::new(
                db.clone(),
                goals.clone(),
                events,
            )) as Arc<dyn AnalyticsSeriesSource>);
            context.register_service(Arc::new(DropOffService::new(
                db.clone(),
                context.require_service::<FunnelService>(),
                profile,
            )));
            context.register_service(Arc::new(ErrorImpactService::new(db.clone(), goals.clone())));
            // Experiments (ADR-126 D7): ingest offers exposures to the
            // recorder, one writer drains its bounded queue.
            let (recorder, exposures) = ExposureRecorder::new();
            let recorder = Arc::new(recorder);
            tokio::spawn(run_writer(db.clone(), exposures, recorder.loss()));
            context.register_service(recorder.clone());
            context.register_service(Arc::new(ExperimentService::new(
                db.clone(),
                context.require_service::<temps_flags::FlagService>(),
                goals.clone(),
                context.require_service::<FunnelService>(),
                recorder,
                profile,
            )));
            context.register_service(Arc::new(AiCostService::new(db.clone())));
            context.register_service(Arc::new(SavedInsightService::new(db.clone())));
            context.register_service(Arc::new(PersonService::new(db.clone(), goals)));
            context.register_service(Arc::new(PersonDeletionService::new(db.clone(), clickhouse)));
            // Marked by the OTel plugin once its alert evaluator holds the
            // analytics series above; read by the capability endpoint.
            let alert_wiring = Arc::new(AnalyticsAlertWiring::new());
            context.register_service(alert_wiring.clone());
            context.register_service(Arc::new(CapabilityService::new(db, profile, alert_wiring)));
            debug!(?profile, "Insights plugin services registered");
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            spawn_deletion_worker(context.require_service::<PersonDeletionService>());
            let experiments = context.require_service::<ExperimentService>();
            let recorder = context.require_service::<ExposureRecorder>();
            context
                .require_service::<AnalyticsEventsService>()
                .set_exposure_sink(recorder);
            experiments.refresh_running_now().await;
            spawn_safety_checker(Arc::new(SafetyChecker::new(
                experiments,
                context.require_service::<dyn temps_core::notifications::NotificationService>(),
                context.require_service::<dyn AuditLogger>(),
            )));
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let state = Arc::new(InsightsAppState {
            persons: context.require_service::<PersonService>(),
            deletions: context.require_service::<PersonDeletionService>(),
            capabilities: context.require_service::<CapabilityService>(),
            impact: context.require_service::<ImpactService>(),
            drop_off: context.require_service::<DropOffService>(),
            error_impact: context.require_service::<ErrorImpactService>(),
            experiments: context.require_service::<ExperimentService>(),
            ai_cost: context.require_service::<AiCostService>(),
            incidents: context.require_service::<IncidentImpactService>(),
            what_changed: context.require_service::<WhatChangedService>(),
            retention: context.require_service::<RetentionService>(),
            saved_insights: context.require_service::<SavedInsightService>(),
            exports: context.require_service::<ExportService>(),
            audit_service: context.require_service::<dyn AuditLogger>(),
            project_access_checker: context.get_service::<dyn temps_core::ProjectAccessChecker>(),
        });
        Some(PluginRoutes::new(configure_routes().with_state(state)))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(crate::handlers::openapi())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Missing settings stop startup with the service's name instead of
    /// reading a ClickHouse install as PostgreSQL-only.
    #[test]
    #[should_panic(expected = "ConfigService' is required but not registered")]
    fn storage_needs_the_settings_service() {
        let context = ServiceRegistrationContext::new();
        let _ = storage(&context);
    }
}
