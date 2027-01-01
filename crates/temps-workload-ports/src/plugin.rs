// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Registers the public port service once, for every workload kind. Each
//! kind takes [`PublicPortService`] and registers its adapter.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::handlers::{self, PublicPortPoolsApiDoc, PublicPortPoolsAppState};
use crate::service::PublicPortService;

#[derive(Default)]
pub struct WorkloadPortsPlugin;

impl WorkloadPortsPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl TempsPlugin for WorkloadPortsPlugin {
    fn name(&self) -> &'static str {
        "workload-ports"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let service = Arc::new(PublicPortService::new(
                context.require_service::<sea_orm::DatabaseConnection>(),
                temps_core::public_ports::process_host(),
                temps_host_policy::LocalHostPolicy::control_plane(
                    context.require_service::<temps_host_policy::HostPolicy>(),
                ),
            ));
            context.register_service(service);
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Turning the variable off stops nothing that runs, so say what
            // is still open. Never a reason not to start.
            let service = context.require_service::<PublicPortService>();
            match service.open_while_off().await {
                Ok(open) => {
                    for claim in open {
                        tracing::warn!(
                            port = claim.public_port,
                            transport = claim.transport.as_str(),
                            node_id = claim.node_id.unwrap_or_default(),
                            environment_id = ?claim.environment_id,
                            "Public ports are turned off, and this one is still open: its \
                             container was created before. Remove the public port from its \
                             environment to close it"
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not read which public ports are still open");
                }
            }
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        Some(PluginRoutes::new(handlers::router(Arc::new(
            PublicPortPoolsAppState {
                service: context.require_service::<PublicPortService>(),
                audit: context.require_service::<dyn temps_core::AuditLogger>(),
            },
        ))))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(<PublicPortPoolsApiDoc as OpenApiTrait>::openapi())
    }
}
