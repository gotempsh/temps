// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Insights plugin registration.
//!
//! One background task: the person deletion worker, which leases one job at
//! a time and polls every ten seconds.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use sea_orm::DatabaseConnection;
use temps_analytics_funnels::goals::AnalyticsGoalService;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_core::AuditLogger;
use tracing::{debug, warn};
use utoipa::openapi::OpenApi;

use crate::capabilities::CapabilityService;
use crate::common::StorageProfile;
use crate::handlers::{configure_routes, InsightsAppState};
use crate::persons::{spawn_deletion_worker, PersonDeletionService, PersonService};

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
fn storage(context: &ServiceRegistrationContext) -> (StorageProfile, Option<clickhouse::Client>) {
    let Some(config) = context.get_service::<temps_config::ConfigService>() else {
        warn!("insights: settings service unavailable; assuming PostgreSQL-only storage");
        return (StorageProfile::postgres_only(), None);
    };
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
            context.register_service(Arc::new(PersonService::new(db.clone(), goals)));
            context.register_service(Arc::new(PersonDeletionService::new(db.clone(), clickhouse)));
            context.register_service(Arc::new(CapabilityService::new(db, profile)));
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
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let state = Arc::new(InsightsAppState {
            persons: context.require_service::<PersonService>(),
            deletions: context.require_service::<PersonDeletionService>(),
            capabilities: context.require_service::<CapabilityService>(),
            audit_service: context.require_service::<dyn AuditLogger>(),
            project_access_checker: context.get_service::<dyn temps_core::ProjectAccessChecker>(),
        });
        Some(PluginRoutes::new(configure_routes().with_state(state)))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(crate::handlers::openapi())
    }
}
