// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! DNS plugin for Temps
//!
//! This plugin provides DNS provider management capabilities including:
//! - Multiple DNS provider support (Cloudflare, Namecheap, etc.)
//! - Automatic DNS record management for domains
//! - Encrypted credential storage

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use tracing::debug;
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::handlers::{self, dns_sync::DnsSyncAppState, DnsApiDoc, DnsAppState};
use crate::services::domain_delivery::DomainDeliveryService;
use crate::services::{DnsProviderService, DnsRecordService, DnsRegistry, ManagedDnsRecordService};

/// DNS Plugin for managing DNS providers and automatic DNS record configuration
pub struct DnsPlugin;

impl DnsPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for DnsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for DnsPlugin {
    fn name(&self) -> &'static str {
        "dns"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Get required dependencies from the service registry
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let encryption_service = context.require_service::<temps_core::EncryptionService>();

            // Create DnsProviderService
            // Optional: without the telemetry plugin nothing is reported.
            let telemetry = context
                .get_service::<dyn temps_core::telemetry::TelemetryReporter>()
                .unwrap_or_else(|| Arc::new(temps_core::telemetry::NoopTelemetryReporter));
            let provider_service = Arc::new(
                DnsProviderService::new(db.clone(), encryption_service.clone())
                    .with_telemetry(telemetry),
            );
            context.register_service(provider_service.clone());

            // Expose the provider service as the public hostname resolver so
            // other crates (routes, deployments) can resolve per-domain
            // Standard/Flat modes without depending on temps-dns.
            let hostname_resolver =
                provider_service.clone() as Arc<dyn temps_core::PublicHostnameResolver>;
            context.register_service(hostname_resolver);

            // Create DnsRecordService
            let record_service = Arc::new(DnsRecordService::new(provider_service.clone()));
            context.register_service(record_service.clone());

            let managed_record_service = Arc::new(ManagedDnsRecordService::new(
                db.clone(),
                provider_service.clone(),
                encryption_service.clone(),
            ));
            context.register_service(managed_record_service.clone());
            context.register_service(Arc::new(DomainDeliveryService::new(
                db.clone(),
                managed_record_service,
                encryption_service.clone(),
            )));

            // Internal DNS registry (ADR-011) — separate state, separate
            // auth model, separate consumer (per-node agents).
            let registry = Arc::new(DnsRegistry::new(db.clone()));
            context.register_service(registry.clone());
            let sync_state = Arc::new(DnsSyncAppState {
                registry,
                db: db.clone(),
            });
            context.register_service(sync_state);

            debug!("DNS plugin services registered successfully");
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        // User-facing routes
        let app_state = Arc::new(DnsAppState {
            provider_service: context.require_service::<DnsProviderService>(),
            record_service: context.require_service::<DnsRecordService>(),
            managed_record_service: context.require_service::<ManagedDnsRecordService>(),
            domain_delivery_service: context.require_service::<DomainDeliveryService>(),
            project_access_checker: context.get_service::<dyn temps_core::ProjectAccessChecker>(),
            queue: context.require_service::<dyn temps_core::JobQueue>(),
            audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
        });
        let dns_routes = handlers::configure_routes().with_state(app_state);

        // Internal sync routes (per-node agent → control plane)
        let sync_state = context.require_service::<DnsSyncAppState>();
        let sync_routes = handlers::configure_internal_routes().with_state(sync_state);

        Some(PluginRoutes::new(dns_routes.merge(sync_routes)))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(<DnsApiDoc as OpenApiTrait>::openapi())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_dns_plugin_name() {
        let dns_plugin = DnsPlugin::new();
        assert_eq!(dns_plugin.name(), "dns");
    }

    #[tokio::test]
    async fn test_dns_plugin_default() {
        let dns_plugin = DnsPlugin;
        assert_eq!(dns_plugin.name(), "dns");
    }
}
