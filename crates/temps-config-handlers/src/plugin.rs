// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Config Plugin implementation for the Temps plugin system
//!
//! This plugin provides configuration management functionality including:
//! - Server configuration management
//! - Application settings
//! - Logging configuration

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    MiddlewareCondition, MiddlewarePriority, PluginContext, PluginError,
    PluginMiddlewareCollection, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_core::{WorkloadSourceGate, WorkloadSources};
use utoipa::{openapi::OpenApi, OpenApi as OpenApiTrait};

use crate::handler::SettingsState;
use crate::{configure_routes, SettingsApiDoc};
use temps_config::{ConfigService, ServerConfig};

/// Config Plugin for managing application configuration
pub struct ConfigPlugin {
    server_config: Arc<ServerConfig>,
}

impl ConfigPlugin {
    pub fn new(server_config: Arc<ServerConfig>) -> Self {
        Self { server_config }
    }
}

impl TempsPlugin for ConfigPlugin {
    fn name(&self) -> &'static str {
        "config"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Get required dependencies from the service registry
            let db = context.require_service::<sea_orm::DatabaseConnection>();

            // Create ConfigService. The ClickHouse wire-compression mode is
            // resolved here, once, from the stored setting: this is the first
            // point where the database is reachable and still before any
            // plugin builds a ClickHouse client, and every such client reads
            // it back through `ConfigService::clickhouse_compression`.
            let config_service = ConfigService::new(self.server_config.clone(), db.clone());
            let clickhouse_compression = config_service.stored_clickhouse_compression().await;
            let config_service =
                Arc::new(config_service.with_clickhouse_compression(clickhouse_compression));

            // Preflight the instance's ClickHouse connection and keep
            // re-checking it, so a server whose codec the client cannot decode
            // is reported once, clearly, at startup, instead of surfacing much
            // later as `Code: 60` on a dashboard.
            if let (Some(url), Some(database), Some(user), Some(password)) = (
                self.server_config.clickhouse_url.as_ref(),
                self.server_config.clickhouse_database.as_ref(),
                self.server_config.clickhouse_user.as_ref(),
                self.server_config.clickhouse_password.as_ref(),
            ) {
                let clickhouse = temps_clickhouse::ClickHouseConfig::new(
                    url.clone(),
                    database.clone(),
                    user.clone(),
                    password.clone(),
                )
                .with_compression(clickhouse_compression);
                context.register_service(temps_clickhouse::ClickHouseHealth::spawn_monitor(
                    clickhouse,
                ));
            }

            // Start the cross-process settings cache invalidation listener on
            // THIS shared singleton (Postgres LISTEN/NOTIFY on `settings_change`).
            // Non-fatal on failure: the 5s cache TTL remains the safety net.
            config_service.start_settings_listener();

            context.register_service(config_service);

            // Before any plugin added from outside, which reports here.
            let enforced = Arc::new(temps_config::plugin_rules::EnforcedPluginRules::default());
            context.register_service(Arc::new(
                temps_config::plugin_rules::PluginRulesService::new(db, enforced.clone()),
            ));
            context.register_service(enforced);

            // Held by every service that accepts a workload, and still empty:
            // a plugin that has something to say registers later.
            context.register_service(Arc::new(WorkloadSources::default()));

            tracing::debug!("Config plugin services registered successfully");
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Every plugin has registered its services by now, and none has
            // been initialized before this one has, so the guard is asked
            // about everything they store from here on. It is not asked about
            // what some store while they register their services: a value from
            // a deprecated environment variable, once.
            if let Some(guard) =
                context.get_service::<dyn temps_config::settings_guard::SettingsWriteGuard>()
            {
                temps_config::settings_guard::install_settings_write_guard(guard);
                tracing::info!("A plugin checks every change to the settings before it is stored");
            }

            // A control plane owns its cluster trust root independently of
            // whether a worker has joined yet. Full `temps serve` processes
            // pre-register the encryption service, so initialize the CA as
            // part of startup. The standalone proxy intentionally does not
            // carry encryption material and therefore skips this step; the
            // control-plane process remains the sole CA owner.
            //
            // The first start stores the CA in the settings, so this comes
            // after the guard is installed. Whoever needs the CA earlier gets
            // it from `ensure_cluster_ca` too.
            if let Some(encryption_service) = context.get_service::<temps_core::EncryptionService>()
            {
                let config_service = context.require_service::<ConfigService>();
                match temps_config::cluster_ca::ensure_cluster_ca(
                    &config_service,
                    &encryption_service,
                )
                .await
                {
                    Ok(_) => tracing::info!("Cluster CA is initialized"),
                    // The console is where an administrator repairs this, so
                    // it starts. Nothing takes the CA's place: whatever needs
                    // it asks for it again and fails with the same error.
                    Err(error @ temps_config::cluster_ca::ClusterCaError::Unreadable { .. }) => {
                        tracing::error!(
                            %error,
                            "Nodes cannot be reached or enrolled until the cluster CA can be \
                             read. Put back the encryption key this installation was using and \
                             restart; if that key is lost, rotate the cluster CA \
                             (POST /api/settings/cluster-ca/rotate) and enroll the nodes again"
                        );
                    }
                    // Made at the first start with the right key.
                    Err(error @ temps_config::cluster_ca::ClusterCaError::KeyDoubted) => {
                        tracing::error!(%error, "Nodes cannot be enrolled until there is one");
                    }
                    Err(error) => {
                        return Err(PluginError::PluginRegistrationFailed {
                            plugin_name: self.name().to_string(),
                            error: format!("failed to initialize cluster CA: {error}"),
                        });
                    }
                }
            }

            if let Some(gate) = context.get_service::<dyn WorkloadSourceGate>() {
                context.require_service::<WorkloadSources>().set_gate(gate);
                tracing::info!("A plugin decides where workloads may come from");
            }
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        // Get the ConfigService from the context
        let config_service = context.require_service::<ConfigService>();
        let audit_service = context.require_service::<dyn temps_core::AuditLogger>();
        let sensitive_action_authorizer =
            context.require_service::<dyn temps_core::SensitiveActionAuthorizer>();
        let encryption_service = context.require_service::<temps_core::EncryptionService>();
        let db = context.require_service::<sea_orm::DatabaseConnection>();
        let enrollment_token_service =
            Arc::new(temps_config::enrollment_tokens::EnrollmentTokenService::new(db.clone()));

        // Get the route table refresher if available (it's registered by the proxy subsystem)
        let route_table_refresher =
            context.get_service::<dyn temps_core::route_table::RouteTableRefresher>();

        // Update-notifier slot, when the host process runs one (`temps serve`
        // registers it; the standalone proxy's isolated plugin context does
        // not). Optional: without it, update-status just reports "no update".
        let update_status = context.get_service::<temps_core::UpdateStatusSlot>();

        // Same optionality as the slot above, for the same reason: only a host
        // that owns the binary and the process lifecycle registers an updater.
        // ADR-135: such a host also loaded its host policy file before any
        // plugin ran, so it is required alongside the updater.
        let self_updater = context
            .get_service::<dyn temps_core::SelfUpdater>()
            .map(|updater| crate::handler::ConsoleSelfUpdater {
                updater,
                host_policy: temps_host_policy::LocalHostPolicy::control_plane(
                    context.require_service::<temps_host_policy::HostPolicy>(),
                ),
            });

        // Present only when ClickHouse is configured (see `register_services`).
        let clickhouse_health = context.get_service::<temps_clickhouse::ClickHouseHealth>();

        let onboarding_state = Arc::new(crate::onboarding::OnboardingHandlerState {
            onboarding_service: Arc::new(temps_config::onboarding::OnboardingService::new(
                db.clone(),
            )),
            audit_service: audit_service.clone(),
        });

        // ADR-115 D2: the consent wakes the control plane's private-ingress
        // loop when one runs in this process (`temps serve --role all`).
        let private_ingress_state = Arc::new(crate::private_ingress::PrivateIngressHandlerState {
            private_ingress_service: Arc::new(
                temps_config::private_ingress::PrivateIngressService::new(
                    db.clone(),
                    context
                        .get_service::<temps_core::private_ingress::ControlPlanePrivateIngress>(),
                ),
            ),
            audit_service: audit_service.clone(),
        });
        let plugin_rules_state = Arc::new(crate::plugin_rules::PluginRulesHandlerState {
            plugin_rules: context
                .require_service::<temps_config::plugin_rules::PluginRulesService>(),
            audit_service: audit_service.clone(),
        });
        let outbound_state = Arc::new(crate::outbound::OutboundHandlerState {
            config_service: config_service.clone(),
            audit_service: audit_service.clone(),
        });

        // The standalone proxy's plugin context has no data keys.
        let data_keys = context.get_service::<temps_config::data_keys::DataKeys>();
        let encryption_state = data_keys.clone().map(|data_keys| {
            Arc::new(crate::encryption::EncryptionHandlerState {
                db: db.clone(),
                data_keys,
                start: context.require_service::<temps_config::data_keys::backup::GuardedStart>(),
                audit_service: context.require_service::<temps_audit::AuditService>(),
                sensitive_action_authorizer: sensitive_action_authorizer.clone(),
            })
        });
        let encryption_key_state = Arc::new(crate::encryption_key::EncryptionKeyHandlerState {
            config_service: config_service.clone(),
            encryption_service: encryption_service.clone(),
            data_keys: data_keys.clone(),
        });
        let keep_encryption_key_state = data_keys.map(|data_keys| {
            Arc::new(crate::encryption_key::keep::KeepEncryptionKeyState {
                config_service: config_service.clone(),
                encryption_service: encryption_service.clone(),
                data_keys,
                sensitive_action_authorizer: sensitive_action_authorizer.clone(),
                audit_service: context.require_service::<temps_audit::AuditService>(),
            })
        });

        // Create SettingsState
        let settings_state = Arc::new(SettingsState {
            config_service,
            encryption_service,
            audit_service,
            // The writer itself: a security settings change writes its record
            // inside the settings transaction.
            security_audit_service: context.require_service::<temps_audit::AuditService>(),
            sensitive_action_authorizer,
            route_table_refresher,
            enrollment_token_service,
            update_status,
            self_updater,
            clickhouse_health,
        });

        // Configure routes with the state
        let routes = configure_routes()
            .with_state(settings_state)
            .merge(crate::onboarding::configure_onboarding_routes().with_state(onboarding_state))
            .merge(
                crate::private_ingress::configure_private_ingress_routes()
                    .with_state(private_ingress_state),
            )
            .merge(crate::outbound::configure_outbound_routes().with_state(outbound_state))
            .merge(
                crate::encryption_key::configure_encryption_key_routes()
                    .with_state(encryption_key_state),
            )
            .merge(
                crate::plugin_rules::configure_plugin_rules_routes().with_state(plugin_rules_state),
            );

        let routes = match encryption_state {
            Some(state) => {
                routes.merge(crate::encryption::configure_encryption_routes().with_state(state))
            }
            None => routes,
        };
        let routes = match keep_encryption_key_state {
            Some(state) => routes.merge(
                crate::encryption_key::keep::configure_keep_encryption_key_routes()
                    .with_state(state),
            ),
            None => routes,
        };

        Some(PluginRoutes::new(routes))
    }

    fn configure_middleware(&self, context: &PluginContext) -> Option<PluginMiddlewareCollection> {
        // The standalone proxy's plugin context has none.
        let data_keys = context.get_service::<temps_config::data_keys::DataKeys>()?;
        let mut middleware = PluginMiddlewareCollection::new();
        let without_data_keys = data_keys.clone();
        middleware.add_middleware(
            "saves_without_data_keys",
            self.name(),
            MiddlewarePriority::Business,
            MiddlewareCondition::Always,
            move |request, next| {
                let data_keys = without_data_keys.clone();
                Box::pin(async move {
                    Ok(crate::encryption::explain_refused_saves(data_keys, request, next).await)
                })
            },
        );
        middleware.add_middleware(
            "refused_saves",
            self.name(),
            MiddlewarePriority::Business,
            MiddlewareCondition::Always,
            move |request, next| {
                let data_keys = data_keys.clone();
                Box::pin(async move {
                    Ok(crate::encryption_key::refused_saves::explain_refused_saves(
                        data_keys, request, next,
                    )
                    .await)
                })
            },
        );
        Some(middleware)
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        let mut doc = SettingsApiDoc::openapi();
        doc.merge(crate::onboarding::OnboardingApiDoc::openapi());
        doc.merge(crate::private_ingress::PrivateIngressApiDoc::openapi());
        doc.merge(crate::outbound::OutboundApiDoc::openapi());
        doc.merge(crate::encryption_key::EncryptionKeyApiDoc::openapi());
        doc.merge(crate::plugin_rules::PluginRulesApiDoc::openapi());
        doc.merge(crate::encryption::EncryptionApiDoc::openapi());
        Some(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};

    #[tokio::test]
    async fn test_config_plugin_name() {
        let server_config = Arc::new(
            ServerConfig::new(
                "127.0.0.1:8000".to_string(),
                "sqlite:temps.db".to_string(),
                None,
                None,
            )
            .unwrap(),
        );
        let config_plugin = ConfigPlugin::new(server_config);
        assert_eq!(config_plugin.name(), "config");
    }

    /// A plugin registers its gate long after the services that ask it were
    /// built; without one, those services ask nobody.
    #[tokio::test]
    async fn a_gate_another_plugin_registered_reaches_the_services_built_before_it() {
        use temps_core::{GateDecision, WorkloadSource, WorkloadSourceScope};

        let server_config = Arc::new(
            ServerConfig::new(
                "127.0.0.1:8000".to_string(),
                "postgres://localhost/temps".to_string(),
                None,
                None,
            )
            .expect("valid test server config"),
        );
        for with_gate in [false, true] {
            let registrations = ServiceRegistrationContext::new();
            let held_by_a_service = WorkloadSources::default();
            registrations.register_service(Arc::new(held_by_a_service.clone()));
            if with_gate {
                let gate: Arc<dyn WorkloadSourceGate> = Arc::new(
                    |_: WorkloadSourceScope, _: &[WorkloadSource]| GateDecision::Block {
                        reason: "No".to_string(),
                    },
                );
                registrations.register_service(gate);
            }
            ConfigPlugin::new(server_config.clone())
                .initialize_plugin_services(&registrations.create_plugin_context())
                .await
                .expect("initialised");
            assert_eq!(held_by_a_service.has_gate(), with_gate);
            assert_eq!(
                held_by_a_service
                    .check_for_server(&[WorkloadSource::Git])
                    .await
                    .is_err(),
                with_gate
            );
        }
    }

    #[test]
    fn config_plugin_publishes_the_settings_api_doc() {
        let server_config = Arc::new(
            ServerConfig::new(
                "127.0.0.1:8000".to_string(),
                "postgres://localhost/temps".to_string(),
                None,
                None,
            )
            .expect("valid test server config"),
        );
        let schema = ConfigPlugin::new(server_config)
            .openapi_schema()
            .expect("the config plugin publishes an OpenAPI document");
        let mut expected = SettingsApiDoc::openapi();
        expected.merge(crate::onboarding::OnboardingApiDoc::openapi());
        expected.merge(crate::private_ingress::PrivateIngressApiDoc::openapi());
        expected.merge(crate::outbound::OutboundApiDoc::openapi());
        expected.merge(crate::plugin_rules::PluginRulesApiDoc::openapi());
        expected.merge(crate::encryption::EncryptionApiDoc::openapi());
        expected.merge(crate::encryption_key::EncryptionKeyApiDoc::openapi());
        assert_eq!(
            schema.paths.paths.keys().collect::<Vec<_>>(),
            expected.paths.paths.keys().collect::<Vec<_>>()
        );
        assert!(schema.paths.paths.contains_key("/settings"));
        assert!(schema.paths.paths.contains_key("/settings/onboarding"));
        assert!(schema.paths.paths.contains_key("/settings/private-ingress"));
        assert!(schema
            .paths
            .paths
            .contains_key("/settings/outbound-connections"));
        assert!(schema.paths.paths.contains_key("/settings/private-server"));
        assert!(schema.paths.paths.contains_key("/settings/encryption"));
        assert!(schema
            .paths
            .paths
            .contains_key("/settings/unenforced-rules"));
        assert!(schema.paths.paths.contains_key("/settings/encryption-key"));
        assert!(schema
            .paths
            .paths
            .contains_key("/settings/enrollment-tokens"));
    }

    /// Refuses every change to settings that ask for it, so that the
    /// process-wide guard does not reach the tests running next to this one.
    struct RefusesMarkedSettings;

    #[async_trait::async_trait]
    impl temps_config::settings_guard::SettingsWriteGuard for RefusesMarkedSettings {
        async fn check(
            &self,
            _transaction: &sea_orm::DatabaseTransaction,
            write: temps_config::settings_guard::SettingsWrite<'_>,
        ) -> Result<
            temps_config::settings_guard::SettingsWriteDecision,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            use temps_config::settings_guard::SettingsWriteDecision;
            Ok(match write.stored {
                Some(stored) if stored.get("test_refuse").is_some() => {
                    SettingsWriteDecision::Refuse {
                        reason: "Not on this instance.".to_string(),
                    }
                }
                _ => SettingsWriteDecision::Allow,
            })
        }

        fn uses_transaction(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn a_guard_that_a_plugin_registers_is_asked_about_settings_writes() {
        let server_config = Arc::new(
            ServerConfig::new(
                "127.0.0.1:8000".to_string(),
                "postgres://localhost/temps".to_string(),
                None,
                None,
            )
            .expect("valid test server config"),
        );
        // Registered after the config plugin has registered its services, as a
        // plugin that comes later does.
        let context = temps_core::plugin::ServiceRegistrationContext::new();
        let guard: Arc<dyn temps_config::settings_guard::SettingsWriteGuard> =
            Arc::new(RefusesMarkedSettings);
        context.register_service(guard);
        ConfigPlugin::new(server_config.clone())
            .initialize_plugin_services(&context.create_plugin_context())
            .await
            .expect("initialize the config plugin");

        let row = temps_entities::settings::Model {
            id: 1,
            data: serde_json::json!({ "test_refuse": true }),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[row]])
            .into_connection();
        let refused = ConfigService::new(server_config, Arc::new(db))
            .set_join_token_hash(None)
            .await;
        match refused {
            Err(temps_config::ConfigServiceError::ChangeRefused(refusal)) => {
                assert!(refusal.to_string().contains("Not on this instance."));
            }
            other => panic!("the guard was not asked: {other:?}"),
        }
    }

    #[tokio::test]
    async fn control_plane_startup_initializes_cluster_ca_before_any_node_joins() {
        let mut initialized_settings = temps_config::AppSettings::default();
        initialized_settings.multi_node.cluster_ca_cert_pem =
            Some("persisted-cluster-ca".to_string());
        initialized_settings.multi_node.cluster_ca_key_encrypted =
            Some("persisted-encrypted-key".to_string());
        let initialized_row = temps_entities::settings::Model {
            id: 1,
            data: initialized_settings.to_json(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // `ensure_cluster_ca` first reads settings, then asks whether the
            // encryption key is recorded or doubted, then locks and reads the
            // singleton row inside the initialization transaction. The final
            // result lets the assertion read what startup persisted.
            .append_query_results([
                Vec::<temps_entities::settings::Model>::new(),
                Vec::<temps_entities::settings::Model>::new(),
                Vec::<temps_entities::settings::Model>::new(),
                Vec::<temps_entities::settings::Model>::new(),
                vec![initialized_row.clone()],
                vec![initialized_row],
            ])
            .append_exec_results([MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();
        let context = ServiceRegistrationContext::new();
        context.register_service(Arc::new(db));
        context.register_service(Arc::new(
            temps_core::EncryptionService::new(&"11".repeat(32))
                .expect("valid test encryption key"),
        ));

        let plugin = ConfigPlugin::new(Arc::new(
            ServerConfig::new(
                "127.0.0.1:8000".to_string(),
                "postgres://localhost/temps".to_string(),
                None,
                None,
            )
            .expect("valid test server config"),
        ));

        plugin
            .register_services(&context)
            .await
            .expect("register the config service");
        plugin
            .initialize_plugin_services(&context.create_plugin_context())
            .await
            .expect("control-plane startup should initialize cluster trust");

        let settings = context
            .require_service::<ConfigService>()
            .get_settings()
            .await
            .expect("initialized settings should remain readable");
        assert_eq!(
            settings.multi_node.cluster_ca_cert_pem.as_deref(),
            Some("persisted-cluster-ca")
        );
        assert_eq!(
            settings.multi_node.cluster_ca_key_encrypted.as_deref(),
            Some("persisted-encrypted-key")
        );
    }

    /// Starts the plugin over settings that already hold a cluster CA, with
    /// another key than the one that sealed it.
    async fn start_with_stored_cluster_ca(
        key_encrypted: Option<String>,
    ) -> (Result<(), PluginError>, ServiceRegistrationContext) {
        let mut settings = temps_config::AppSettings::default();
        settings.multi_node.cluster_ca_cert_pem = Some("persisted-cluster-ca".to_string());
        settings.multi_node.cluster_ca_key_encrypted = key_encrypted;
        let row = temps_entities::settings::Model {
            id: 1,
            data: settings.to_json(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        // Reads only: a write would find no result to take, and fail.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row.clone()], vec![row.clone()], vec![row]])
            .into_connection();
        let context = ServiceRegistrationContext::new();
        context.register_service(Arc::new(db));
        context.register_service(Arc::new(
            temps_core::EncryptionService::new(&"22".repeat(32)).unwrap(),
        ));
        let plugin = ConfigPlugin::new(Arc::new(
            ServerConfig::new(
                "127.0.0.1:8000".to_string(),
                "postgres://localhost/temps".to_string(),
                None,
                None,
            )
            .unwrap(),
        ));
        plugin.register_services(&context).await.unwrap();
        let started = plugin
            .initialize_plugin_services(&context.create_plugin_context())
            .await;
        (started, context)
    }

    #[tokio::test]
    async fn the_console_starts_when_the_cluster_ca_cannot_be_read_and_keeps_it() {
        use temps_config::cluster_ca::{ensure_cluster_ca, ClusterCaError};
        let sealed = temps_core::EncryptionService::new(&"11".repeat(32))
            .unwrap()
            .encrypt(b"private key")
            .unwrap();
        let (started, context) = start_with_stored_cluster_ca(Some(sealed.clone())).await;
        started.expect("an administrator needs the console to repair this");

        let config = context.require_service::<ConfigService>();
        let encryption = context.require_service::<temps_core::EncryptionService>();
        assert!(matches!(
            ensure_cluster_ca(&config, &encryption).await,
            Err(ClusterCaError::Unreadable { .. })
        ));
        let settings = config.get_settings().await.unwrap();
        assert_eq!(settings.multi_node.cluster_ca_key_encrypted, Some(sealed));
    }

    #[tokio::test]
    async fn a_half_stored_cluster_ca_still_stops_the_console() {
        let (started, _) = start_with_stored_cluster_ca(None).await;
        let error = started.unwrap_err().to_string();
        assert!(
            error.contains("cluster CA settings are incomplete"),
            "{error}"
        );
    }
}
