// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! API Key Plugin implementation for the Temps plugin system
//!
//! This plugin provides API key management functionality including:
//! - ApiKeyService for API key CRUD operations
//! - API key authentication and authorization
//! - HTTP handlers for API key management routes
//! - OpenAPI documentation for API key endpoints

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use axum::routing::{delete, get, patch, post};
use axum::Router;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_core::{CredentialLimitsProvider, CredentialLimitsSlot};
use tracing::{debug, info, warn};
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::{
    apikey_handler::{self, ApiKeyApiDoc, ApiKeyState},
    apikey_service::ApiKeyService,
};

/// API Key Plugin for managing API key operations
pub struct ApiKeyPlugin {
    /// The slot the credential services read their limits from, kept from
    /// `register_services` so `initialize_plugin_services` can move a
    /// provider another plugin registered into it.
    credential_limits_slot: OnceLock<Arc<CredentialLimitsSlot>>,
}

impl ApiKeyPlugin {
    pub fn new() -> Self {
        Self {
            credential_limits_slot: OnceLock::new(),
        }
    }
}

impl Default for ApiKeyPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for ApiKeyPlugin {
    fn name(&self) -> &'static str {
        "apikey"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Get required dependencies from the service registry
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            // Startup registers the slot before any plugin, so every service
            // that issues credentials holds the same one.
            let limits_slot = context.require_service::<CredentialLimitsSlot>();
            let _ = self.credential_limits_slot.set(limits_slot.clone());

            // Create ApiKeyService
            let apikey_service =
                Arc::new(ApiKeyService::new(db.clone()).with_credential_limits(limits_slot));
            context.register_service(apikey_service.clone());

            debug!("API Key plugin services registered successfully");
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Every plugin has registered by now. Optional on purpose: with
            // no provider the slot keeps answering with the defaults.
            let Some(slot) = self.credential_limits_slot.get() else {
                return Ok(());
            };
            if let Some(provider) = context.get_service::<dyn CredentialLimitsProvider>() {
                if slot.set(provider) {
                    info!("API keys and project tokens follow the limits a plugin provides");
                } else {
                    warn!(
                        "A plugin registered credential limits, but limits were already in \
                         force; the registered ones are ignored"
                    );
                }
            }
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        // Route state is assembled only after every plugin has registered its
        // services, so an installation-provided sensitive-action policy can
        // replace the default without handlers retaining a stale Arc.
        let telemetry = context
            .get_service::<dyn temps_core::telemetry::TelemetryReporter>()
            .unwrap_or_else(|| {
                Arc::new(temps_core::telemetry::NoopTelemetryReporter)
                    as Arc<dyn temps_core::telemetry::TelemetryReporter>
            });
        let apikey_state = Arc::new(ApiKeyState {
            api_key_service: context.require_service::<ApiKeyService>(),
            telemetry,
            audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
            sensitive_action_authorizer: context
                .require_service::<dyn temps_core::SensitiveActionAuthorizer>(),
            // Optional: present only when the vault plugin serves agent
            // sessions; without it a key change still takes effect through
            // the database and the proxy's next pass.
            agent_key_listener: context
                .get_service::<dyn crate::apikey_service::AgentKeyChangeListener>(),
        });

        // Build API key management routes
        let apikey_routes: Router = Router::new()
            .route("/api-keys", post(apikey_handler::create_api_key))
            .route("/api-keys", get(apikey_handler::list_api_keys))
            .route("/api-keys/{id}", get(apikey_handler::get_api_key))
            .route("/api-keys/{id}", patch(apikey_handler::update_api_key))
            .route("/api-keys/{id}", delete(apikey_handler::delete_api_key))
            .route(
                "/api-keys/{id}/activate",
                post(apikey_handler::activate_api_key),
            )
            .route(
                "/api-keys/{id}/deactivate",
                post(apikey_handler::deactivate_api_key),
            )
            .route(
                "/api-keys/{id}/rotate",
                post(apikey_handler::rotate_api_key),
            )
            .route(
                "/api-keys/permissions",
                get(apikey_handler::get_api_key_permissions),
            )
            .route(
                "/api-keys/ai-harness/status",
                get(apikey_handler::get_ai_harness_status),
            )
            .route(
                "/api-keys/limits",
                get(apikey_handler::get_credential_limits),
            )
            // A key that was created or rotated is always audited.
            .layer(axum::middleware::from_fn(
                temps_core::completed_writes::run_writes_to_completion,
            ))
            .with_state(apikey_state);

        Some(PluginRoutes::new(temps_authz::never_for_plugins(
            apikey_routes,
            "API keys",
        )))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(<ApiKeyApiDoc as OpenApiTrait>::openapi())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_apikey_plugin_name() {
        let apikey_plugin = ApiKeyPlugin::new();
        assert_eq!(apikey_plugin.name(), "apikey");
    }

    #[tokio::test]
    async fn test_apikey_plugin_default() {
        let apikey_plugin = ApiKeyPlugin::default();
        assert_eq!(apikey_plugin.name(), "apikey");
    }

    /// The router serves the update as PATCH. The OpenAPI document must say
    /// the same, or the generated clients send a method the server refuses
    /// with 405 (the console's Edit API key page did exactly that).
    #[test]
    fn update_api_key_is_documented_as_the_patch_it_is_routed_as() {
        let doc = <ApiKeyApiDoc as OpenApiTrait>::openapi();
        let item = doc
            .paths
            .paths
            .get("/api-keys/{id}")
            .expect("the API key item path is documented");
        let patch = item
            .patch
            .as_ref()
            .expect("the update is documented as PATCH");
        assert_eq!(patch.operation_id.as_deref(), Some("update_api_key"));
        assert!(
            item.put.is_none(),
            "no PUT route exists for /api-keys/{{id}}, so none may be documented"
        );
    }
}
