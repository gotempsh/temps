// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Startup stores settings too, and a guard that a plugin registers is asked
//! about them. A test binary of its own: the guard is process-wide, so a test
//! next to this one could install it and hide that startup did not.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use sea_orm::{DatabaseBackend, DatabaseTransaction, MockDatabase, MockExecResult};
use temps_config::settings_guard::{SettingsWrite, SettingsWriteDecision, SettingsWriteGuard};
use temps_config::ServerConfig;
use temps_config_handlers::ConfigPlugin;
use temps_core::plugin::{PluginError, PluginManager, ServiceRegistrationContext, TempsPlugin};

struct RefusesEverything;

#[async_trait::async_trait]
impl SettingsWriteGuard for RefusesEverything {
    async fn check(
        &self,
        _transaction: &DatabaseTransaction,
        _write: SettingsWrite<'_>,
    ) -> Result<SettingsWriteDecision, Box<dyn std::error::Error + Send + Sync>> {
        Ok(SettingsWriteDecision::Refuse {
            reason: "Not on this instance.".to_string(),
        })
    }

    fn uses_transaction(&self) -> bool {
        false
    }
}

/// Comes after the config plugin, as every plugin with a guard does.
struct GuardPlugin;

impl TempsPlugin for GuardPlugin {
    fn name(&self) -> &'static str {
        "guard"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let guard: Arc<dyn SettingsWriteGuard> = Arc::new(RefusesEverything);
            context.register_service(guard);
            Ok(())
        })
    }
}

#[tokio::test]
async fn a_guard_is_asked_before_startup_stores_the_first_cluster_ca() {
    let row = temps_entities::settings::Model {
        id: 1,
        data: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    // Read, no recorded encryption key and no doubt about it, read again under
    // the lock, and the result of the update that must not be made. The history
    // entry before it is rolled back.
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([
            vec![row.clone()],
            Vec::new(),
            Vec::new(),
            vec![row.clone()],
            vec![row],
        ])
        .append_exec_results([MockExecResult {
            last_insert_id: 1,
            rows_affected: 1,
        }])
        .into_connection();
    let mut manager = PluginManager::new();
    manager.service_context().register_service(Arc::new(db));
    manager.service_context().register_service(Arc::new(
        temps_core::EncryptionService::new(&"11".repeat(32)).expect("valid test encryption key"),
    ));
    manager.register_plugin(Box::new(ConfigPlugin::new(Arc::new(
        ServerConfig::new(
            "127.0.0.1:8000".to_string(),
            "postgres://localhost/temps".to_string(),
            None,
            None,
        )
        .expect("valid test server config"),
    ))));
    manager.register_plugin(Box::new(GuardPlugin));

    let error = manager
        .initialize_plugins()
        .await
        .expect_err("the guard was not asked about the cluster CA");
    assert!(
        error.to_string().contains("Not on this instance."),
        "{error}"
    );
}
