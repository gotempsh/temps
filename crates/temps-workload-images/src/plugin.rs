// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Registers the image policy: a service over one small table, its routes,
//! and the admission check the deployment pipeline requires at startup.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use sea_orm::DatabaseConnection;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_core::AuditLogger;
use tracing::debug;
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::handlers::{configure_routes, ImagePolicyApiDoc, ImagePolicyAppState};
use crate::services::{ImageAdmissionService, ImagePolicyService};

pub struct WorkloadImagesPlugin;

impl WorkloadImagesPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for WorkloadImagesPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for WorkloadImagesPlugin {
    fn name(&self) -> &'static str {
        "workload-images"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let db = context.require_service::<DatabaseConnection>();
            let policy_service = Arc::new(ImagePolicyService::new(db));
            context.register_service(Arc::new(ImageAdmissionService::new(policy_service.clone())));
            context.register_service(policy_service);

            debug!("Image policy services registered");
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let app_state = Arc::new(ImagePolicyAppState {
            policy_service: context.require_service::<ImagePolicyService>(),
            audit_service: context.require_service::<dyn AuditLogger>(),
            project_access_checker: context.get_service::<dyn temps_core::ProjectAccessChecker>(),
        });
        Some(PluginRoutes::new(configure_routes().with_state(app_state)))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(<ImagePolicyApiDoc as OpenApiTrait>::openapi())
    }
}
