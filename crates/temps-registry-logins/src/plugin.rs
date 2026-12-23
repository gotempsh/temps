// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use sea_orm::DatabaseConnection;
use temps_config::ConfigService;
use temps_core::notifications::NotificationService;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_core::{AuditLogger, EncryptionService};
use tokio::task::JoinHandle;
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::check::{LoginChecker, RegistryLoginChecker};
use crate::handlers::{configure_routes, RegistryLoginsApiDoc, RegistryLoginsAppState};
use crate::services::{RegistryLoginService, RegistryLoginWatch};

#[derive(Default)]
pub struct RegistryLoginsPlugin {
    /// The periodic check, stopped with the plugin.
    watch: Mutex<Option<JoinHandle<()>>>,
}

impl RegistryLoginsPlugin {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Drop for RegistryLoginsPlugin {
    fn drop(&mut self) {
        if let Ok(Some(watch)) = self.watch.get_mut().map(Option::take) {
            watch.abort();
        }
    }
}

fn watch(context: &PluginContext) -> Arc<RegistryLoginWatch> {
    Arc::new(RegistryLoginWatch::new(
        context.require_service::<RegistryLoginService>(),
        context.require_service::<dyn LoginChecker>(),
        context.get_service::<dyn NotificationService>(),
    ))
}

impl TempsPlugin for RegistryLoginsPlugin {
    fn name(&self) -> &'static str {
        "registry-logins"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let checker = RegistryLoginChecker::new().map_err(|error| {
                PluginError::PluginRegistrationFailed {
                    plugin_name: self.name().to_string(),
                    error: format!("no HTTP client for checking registry logins: {error}"),
                }
            })?;
            context.register_service(Arc::new(checker) as Arc<dyn LoginChecker>);
            context.register_service(Arc::new(RegistryLoginService::new(
                context.require_service::<DatabaseConnection>(),
                context.require_service::<EncryptionService>(),
                context.require_service::<ConfigService>(),
            )));
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let task = tokio::spawn(watch(context).run());
            if let Ok(mut running) = self.watch.lock() {
                if let Some(previous) = running.replace(task) {
                    previous.abort();
                }
            }
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let state = Arc::new(RegistryLoginsAppState {
            logins: context.require_service::<RegistryLoginService>(),
            watch: watch(context),
            audit_service: context.require_service::<dyn AuditLogger>(),
        });
        Some(PluginRoutes::new(configure_routes().with_state(state)))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(<RegistryLoginsApiDoc as OpenApiTrait>::openapi())
    }
}
