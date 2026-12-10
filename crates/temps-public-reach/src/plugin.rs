// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Public reachability plugin: the measurement service and its routes.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_config::ConfigService;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_core::public_reach::ReachChallenges;
use temps_core::AuditLogger;
use tracing::debug;
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::client::ObserverClient;
use crate::handlers::{routes, PublicReachApiDoc, PublicReachAppState};
use crate::service::PublicReachService;

pub struct PublicReachPlugin;

impl PublicReachPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for PublicReachPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for PublicReachPlugin {
    fn name(&self) -> &'static str {
        "public-reach"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let config = context.require_service::<ConfigService>();
            // Present only when the proxy runs in this process (`temps
            // serve --role=all`): it is what answers the observer. Without
            // it the capability reports why nothing can be measured here.
            let challenges = context.get_service::<ReachChallenges>();
            let client =
                ObserverClient::new().map_err(|error| PluginError::PluginRegistrationFailed {
                    plugin_name: "public-reach".to_string(),
                    error: error.to_string(),
                })?;
            context.register_service(Arc::new(PublicReachService::new(
                config,
                Arc::new(client),
                challenges,
            )));
            debug!("Public reachability plugin services registered");
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let state = Arc::new(PublicReachAppState {
            service: context.require_service::<PublicReachService>(),
            audit: context.require_service::<dyn AuditLogger>(),
        });
        Some(PluginRoutes::new(routes().with_state(state)))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(<PublicReachApiDoc as OpenApiTrait>::openapi())
    }
}
