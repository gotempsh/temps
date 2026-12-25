// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Screenshots Plugin
//!
//! Plugin for capturing screenshots of deployed applications

use std::sync::Arc;
use temps_config::ConfigService;
use temps_core::plugin::{PluginContext, PluginError, ServiceRegistrationContext};
use tracing::{debug, info};

use crate::service::ScreenshotService;

pub struct ScreenshotsPlugin {}

impl ScreenshotsPlugin {
    pub fn new() -> Self {
        Self {}
    }
}

impl Default for ScreenshotsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl temps_core::plugin::TempsPlugin for ScreenshotsPlugin {
    fn name(&self) -> &'static str {
        "screenshots"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> std::pin::Pin<
        Box<
            dyn std::prelude::rust_2024::Future<
                    Output = temps_core::anyhow::Result<(), PluginError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            debug!("Registering screenshot service");

            let config_service = context.require_service::<ConfigService>();
            let audit_service = context.require_service::<dyn temps_core::AuditLogger>();
            // Absent only where no policy was registered (an embedded or test
            // context), which means "full".
            let policy = temps_core::policy_or_default(
                context.get_service::<temps_core::LocalWorkloadPolicy>(),
            );

            // Always create the screenshot service, even if disabled
            // This is required because DeploymentsPlugin depends on it
            let screenshot_service = ScreenshotService::new_with_audit(
                config_service.clone(),
                Some(audit_service.as_ref()),
                policy.local_workloads_enabled(),
            )
            .await
            .map_err(|e| PluginError::PluginRegistrationFailed {
                plugin_name: "screenshots".to_string(),
                error: format!("Failed to create screenshot service: {}", e),
            })?;

            // Check if screenshots are enabled (for logging purposes only)
            let screenshots_enabled = config_service
                .get_settings()
                .await
                .ok()
                .map(|s| s.screenshots.enabled)
                .unwrap_or(false);

            if screenshots_enabled {
                info!(
                    "Screenshot service registered with provider: {}",
                    screenshot_service.provider_name()
                );
            } else {
                info!(
                    "Screenshot service registered (provider: {}), but screenshots are disabled in configuration",
                    screenshot_service.provider_name()
                );
            }

            context.register_service(Arc::new(screenshot_service));
            Ok(())
        })
    }

    fn configure_routes(
        &self,
        _context: &PluginContext,
    ) -> Option<temps_core::plugin::PluginRoutes> {
        // Screenshots don't need HTTP routes - they're used internally by jobs
        None
    }

    fn openapi_schema(&self) -> Option<utoipa::openapi::OpenApi> {
        None
    }

    fn configure_middleware(
        &self,
        _context: &PluginContext,
    ) -> Option<temps_core::plugin::PluginMiddlewareCollection> {
        None
    }
}
