// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Registers the drive service, once, for every workload kind.
//!
//! A kind that can attach drives (sandboxes) takes [`DriveService`] in its
//! second phase and registers its adapter and how drives reach its nodes.
//! This plugin then keeps every node in line with what is attached.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use tracing::warn;
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::handlers::{self, DrivesApiDoc, DrivesAppState};
use crate::service::DriveService;

/// How often every node that holds a drive is checked: a mounter that died
/// is remounted and a drive nothing uses is unmounted within this long.
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);
/// The first pass waits for the workload kinds to register in phase two.
const RECONCILE_STARTUP_DELAY: Duration = Duration::from_secs(15);

pub struct WorkloadDrivesPlugin;

impl WorkloadDrivesPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for WorkloadDrivesPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for WorkloadDrivesPlugin {
    fn name(&self) -> &'static str {
        "workload-drives"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let encryption = context.require_service::<temps_core::EncryptionService>();
            context.register_service(Arc::new(DriveService::new(db, encryption)));
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let drives = context.require_service::<DriveService>();
            // Ends with the process. One bounded read and at most one call
            // per node that holds a drive, each pass.
            tokio::spawn(async move {
                tokio::time::sleep(RECONCILE_STARTUP_DELAY).await;
                let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    if let Err(error) = drives.reconcile().await {
                        warn!(%error, "drives: reconcile pass failed");
                    }
                }
            });
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let state = Arc::new(DrivesAppState {
            drives: context.require_service::<DriveService>(),
            audit: context.require_service::<dyn temps_core::AuditLogger>(),
        });
        Some(PluginRoutes::new(handlers::router(state)))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(<DrivesApiDoc as OpenApiTrait>::openapi())
    }
}
