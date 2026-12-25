// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Image automation plugin registration.
//!
//! Registers the image source service and its routes, and starts the
//! reconciler once every plugin's services exist. With no image source
//! configured the reconciler's tick is one indexed query that returns no
//! rows.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use sea_orm::DatabaseConnection;
use temps_core::jobs::JobQueue;
use temps_core::notifications::NotificationService;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_core::AuditLogger;
use tracing::debug;
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::access::InstanceRegistryAccess;
use crate::handlers::{configure_routes, ImageAutomationApiDoc, ImageAutomationAppState};
use crate::reconciler::ImageReconciler;
use crate::registry::HttpImageRegistry;
use crate::services::ImageSourceService;

pub struct ImageAutomationPlugin;

impl ImageAutomationPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ImageAutomationPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for ImageAutomationPlugin {
    fn name(&self) -> &'static str {
        "image-automation"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let db = context.require_service::<DatabaseConnection>();
            let workload_sources = context
                .require_service::<temps_core::WorkloadSources>()
                .as_ref()
                .clone();
            context.register_service(Arc::new(
                ImageSourceService::new(db).with_workload_sources(workload_sources),
            ));

            debug!("Image automation plugin services registered successfully");
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let reconciler = Arc::new(ImageReconciler::new(
                context.require_service::<ImageSourceService>(),
                Arc::new(HttpImageRegistry::new()),
                Arc::new(InstanceRegistryAccess::new(
                    context.require_service::<temps_registry_logins::RegistryLoginService>(),
                    context.require_service::<temps_config::ConfigService>(),
                )),
                context.require_service::<dyn JobQueue>(),
                context.require_service::<dyn AuditLogger>(),
                // Optional: without it, repeated failures are only shown on
                // the source.
                context.get_service::<dyn NotificationService>(),
            ));
            // Runs for the life of the process. Nothing needs to stop it: a
            // scan that is cut short by shutdown left a claim that expires by
            // itself. A digest already marked attempted keeps its queued job
            // only where the queue is durable: with the in-memory queue the
            // job is lost with the process and is not sent again until
            // somebody asks for a redeploy (ADR-140, "Not in this change").
            tokio::spawn(reconciler.run());

            debug!("Image source reconciler started");
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let app_state = Arc::new(ImageAutomationAppState {
            source_service: context.require_service::<ImageSourceService>(),
            audit_service: context.require_service::<dyn AuditLogger>(),
            // Optional team-based access checker (present only when a plugin
            // registers one); `None` otherwise, where the guard is a no-op.
            project_access_checker: context.get_service::<dyn temps_core::ProjectAccessChecker>(),
        });

        Some(PluginRoutes::new(configure_routes().with_state(app_state)))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(<ImageAutomationApiDoc as OpenApiTrait>::openapi())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_name_is_stable() {
        assert_eq!(ImageAutomationPlugin::new().name(), "image-automation");
    }

    #[test]
    fn openapi_schema_exposes_the_image_source_routes() {
        let schema = ImageAutomationPlugin::new()
            .openapi_schema()
            .expect("the plugin has an OpenAPI document");
        let source = schema
            .paths
            .paths
            .get("/projects/{project_id}/environments/{environment_id}/image-source")
            .expect("image-source path");
        assert!(source.get.is_some(), "GET image-source");
        assert!(source.put.is_some(), "PUT image-source");
        assert!(source.delete.is_some(), "DELETE image-source");
        let sync = schema
            .paths
            .paths
            .get("/projects/{project_id}/environments/{environment_id}/image-source/sync")
            .expect("image-source sync path");
        assert!(sync.post.is_some(), "POST image-source/sync");
    }
}
