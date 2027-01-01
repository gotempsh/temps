// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_database::DbConnection;
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::{
    handler::handler::LbApiDoc,
    service::{
        ip_access_control_service::IpAccessControlService, lb_service::LbService,
        project_ip_access_service::ProjectIpAccessService, proxy_log_service::ProxyLogService,
    },
};

pub struct ProxyPlugin {
    /// Handle to the ClickHouse proxy-log storage's `RetentionResolver` slot,
    /// captured in `register_services` (before the storage is moved into
    /// `Arc<dyn ProxyLogStorage>`) and written into from
    /// `initialize_plugin_services`, which runs only after every plugin has
    /// registered its services. `register_services` runs in
    /// plugin-registration order and this plugin registers before any
    /// later-registered plugin (e.g. one implementing per-project retention)
    /// gets a chance to provide a resolver — same two-phase handoff
    /// `DeploymentsPlugin` uses for `DeploymentGate`.
    retention_resolver_slot: tokio::sync::OnceCell<Arc<temps_core::RetentionResolverSlot>>,
    /// Same two-phase handoff as `retention_resolver_slot`, for
    /// `ProjectIpGate`. See the field doc on
    /// `ConsoleApiParams::project_ip_gate_slot` for the security-review
    /// flag on this object — it is authorization-relevant, unlike
    /// `retention_resolver_slot`.
    project_ip_gate_slot: tokio::sync::OnceCell<Arc<temps_core::ProjectIpGateSlot>>,
    request_policy_gate_slot: tokio::sync::OnceCell<Arc<temps_core::RequestPolicyGateSlot>>,
    /// Fleet learning starts in `register_services`, before the audit log its
    /// automatic bans are recorded in may exist; `initialize_plugin_services`
    /// hands that over.
    shield_learning: tokio::sync::OnceCell<Arc<crate::shield::ShieldLearning>>,
}

impl TempsPlugin for ProxyPlugin {
    fn name(&self) -> &'static str {
        "proxy"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Get database connection
            let db = context.require_service::<DbConnection>();

            // Get IP service
            let ip_service = context.require_service::<temps_geo::IpAddressService>();

            // Get the server config so we can select the proxy-log storage
            // backend. When TEMPS_CLICKHOUSE_* is configured the handlers read
            // proxy/request logs from ClickHouse; otherwise they use TimescaleDB
            // exactly as before.
            //
            // ConfigService is always registered in the running server. We read
            // it via `get_service` (not `require_service`) so the storage
            // selection degrades to the default TimescaleDB backend if it is
            // somehow absent — proxy logging must never fail to register. When
            // present and CH is enabled, the handler reads go to ClickHouse.
            let config_service = context.get_service::<temps_config::ConfigService>();
            let server_config = config_service.as_ref().map(|cs| cs.get_server_config());
            // The ClickHouse wire-compression mode this process runs with,
            // resolved once from the stored setting by `ConfigPlugin`.
            let clickhouse_compression = config_service
                .as_ref()
                .map(|cs| cs.clickhouse_compression())
                .unwrap_or_default();

            // Pre-registered by the top-level `temps serve` orchestrator
            // (commands/serve/mod.rs) BEFORE any plugin's `register_services`
            // runs, specifically so this exact slot instance can also be
            // handed directly to `start_proxy_server` — the live Pingora
            // proxy builds its own isolated plugin context that can never see
            // anything registered here. A plugin (e.g. one implementing
            // per-project data retention policies) is wired in later from
            // `initialize_plugin_services`, once every plugin (including a
            // later-registered plugin) has finished registering.
            let retention_slot = context.require_service::<temps_core::RetentionResolverSlot>();
            let _ = self.retention_resolver_slot.set(retention_slot.clone());

            let ip_gate_slot = context.require_service::<temps_core::ProjectIpGateSlot>();
            let _ = self.project_ip_gate_slot.set(ip_gate_slot.clone());
            let request_policy_slot =
                context.require_service::<temps_core::RequestPolicyGateSlot>();
            let _ = self.request_policy_gate_slot.set(request_policy_slot);

            // D9 reads the evidence for promotion where the request logs
            // live.
            let shield_evidence = match &server_config {
                Some(config) => {
                    crate::shield::EvidenceStore::from_config(config, clickhouse_compression)
                }
                None => crate::shield::EvidenceStore::Postgres,
            };

            // Create LB service
            let lb_service = Arc::new(LbService::new(db.clone()));

            // ADR 066, I8: the Shield event sink, for events this process
            // receives from elsewhere (workers post theirs to the console).
            // Same backend choice as the request log; the Pingora proxy
            // keeps its own instance for its decisions.
            let (shield_events, shield_event_writer) =
                crate::shield::ShieldEventStore::new(crate::shield::EventBackend::from_config(
                    server_config.as_deref(),
                    db.clone(),
                    clickhouse_compression,
                ));
            tokio::spawn(shield_event_writer.run());

            // Build the proxy-log storage backend (ClickHouse when enabled, else
            // TimescaleDB) and wire it into the read service the handlers use.
            // When ClickHouse is NOT configured this resolves to the default
            // TimescaleDB path with no behaviour change.
            let proxy_log_storage = match server_config.as_ref() {
                Some(config) => crate::storage::build_proxy_log_storage(
                    config,
                    db.clone(),
                    ip_service.clone(),
                    retention_slot as Arc<dyn temps_core::RetentionResolver>,
                    clickhouse_compression,
                ),
                None => {
                    tracing::debug!(
                        "Proxy plugin: ConfigService unavailable; proxy logs use the \
                         default TimescaleDB backend"
                    );
                    Arc::new(crate::storage::TimescaleDbProxyLogStore::new(
                        db.clone(),
                        ip_service.clone(),
                    )) as Arc<dyn crate::storage::ProxyLogStorage>
                }
            };

            // Create Proxy Log service dispatching reads through the selected
            // storage backend. `db`/`ip_service` are still held for the
            // (handler-unused) enriching `create` path.
            let proxy_log_service = Arc::new(ProxyLogService::with_storage(
                db.clone(),
                ip_service,
                proxy_log_storage,
            ));
            let api_traffic_data_source: Arc<
                dyn temps_analytics::api_traffic::ApiTrafficDataSource,
            > = proxy_log_service.clone();

            // Create IP Access Control service
            let ip_access_control_service = Arc::new(IpAccessControlService::new(db.clone()));

            // Per-project / per-environment IP allow/deny lists (management
            // side; enforcement is the gate installed in the proxy slot).
            // Every policy is also checked against the addresses Temps' own
            // uptime monitor connects from, so a list that refuses it says so
            // instead of the monitor reporting a bare 403. Only while the gate
            // the proxy ends up enforcing (resolved after every plugin has
            // registered) decides from these saved lists: behind a plugin's
            // gate they explain nothing.
            let monitor_addresses = server_config
                .as_ref()
                .map(|config| {
                    temps_core::uptime_monitor_ip_access::monitor_source_addresses(
                        &config.address,
                        config.tls_address.as_deref(),
                    )
                })
                .unwrap_or_default();
            let project_ip_access_service = Arc::new(
                ProjectIpAccessService::new(db.clone()).with_monitor_addresses(
                    monitor_addresses,
                    ip_gate_slot.clone() as Arc<dyn temps_core::ProjectIpGate>,
                ),
            );
            // The status page registers before this plugin and reads the
            // slot when a managed check is refused.
            temps_core::uptime_monitor_ip_access::UptimeMonitorIpAccessSlot::get_or_register(
                context,
            )
            .set(project_ip_access_service.clone());

            // Project edge rules (ADR-089), management side; the proxy's
            // EdgeRuleGate picks writes up from the change feed.
            let edge_rule_service = Arc::new(
                crate::service::edge_rule_service::EdgeRuleService::new(db.clone()),
            );

            // ADR 066 D2: fetch the Shield reputation lists and compile
            // them into the snapshots every ingress loads. Every control
            // plane runs this; claims and an advisory lock keep it to one.
            // D9: promote what the fleet's events show, and prune.
            match crate::shield::ShieldSources::new(db.clone()) {
                Ok(sources) => {
                    let sources = match &config_service {
                        Some(config) => sources.with_config(config.clone()),
                        None => sources,
                    };
                    let sources = Arc::new(sources);
                    sources.clone().spawn();
                    let learning =
                        crate::shield::ShieldLearning::new(db.clone(), shield_evidence, sources);
                    let learning = match &config_service {
                        Some(config) => learning.with_config(config.clone()),
                        None => learning,
                    };
                    let learning = Arc::new(learning);
                    let _ = self.shield_learning.set(learning.clone());
                    learning.spawn();
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    "Shield lists will not be fetched: no HTTP client"
                ),
            }

            // ADR 066 I10: the console's Shield tab reads the same backend
            // as the request log.
            let shield_console_service = Arc::new(
                crate::service::shield_console_service::ShieldConsoleService::new(
                    db.clone(),
                    crate::storage::shield_stats::build_shield_stats_storage(
                        server_config.as_deref(),
                        db.clone(),
                        clickhouse_compression,
                    ),
                ),
            );

            // Register the services for other plugins to use
            context.register_service(shield_console_service);
            context.register_service(lb_service);
            context.register_service(proxy_log_service);
            context.register_service(api_traffic_data_source);
            context.register_service(ip_access_control_service);
            context.register_service(project_ip_access_service);
            context.register_service(edge_rule_service);
            context.register_service(shield_events as Arc<dyn temps_shield::EventSink>);

            tracing::debug!("Proxy plugin services registered successfully");
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(learning) = self.shield_learning.get() {
                learning.set_audit_logger(context.require_service::<dyn temps_core::AuditLogger>());
            }

            // Runs after every plugin has registered its services, so this is
            // the first point at which an optional plugin-provided
            // RetentionResolver (e.g. from a plugin implementing per-project
            // retention) can actually be found.
            if let Some(slot) = self.retention_resolver_slot.get() {
                if let Some(resolver) = context.get_service::<dyn temps_core::RetentionResolver>() {
                    if slot.set(resolver) {
                        tracing::debug!(
                            "proxy: RetentionResolver wired in from a registered plugin"
                        );
                    } else {
                        tracing::warn!(
                            "proxy: RetentionResolver slot was already claimed; \
                             this plugin's resolver was NOT installed. \
                             Check plugin registration order."
                        );
                    }
                }
            }

            // Same handoff for ProjectIpGate. Absent a registered plugin,
            // the slot stays on OpenIpGate — every project remains
            // unrestricted, matching a build with no such plugin present.
            //
            // When neither the bootstrap nor a plugin supplied a gate, install
            // the built-in per-project/environment allow/deny list gate. A
            // plugin gate (e.g. one with its own policy templates) always
            // wins: the slot is write-once, and we only build ours when it is
            // still unclaimed after the plugin lookup.
            if let Some(slot) = self.project_ip_gate_slot.get() {
                if slot.is_claimed() {
                    tracing::debug!(
                        "proxy: ProjectIpGate slot already contains the authoritative \
                         gate constructed by the proxy bootstrap"
                    );
                } else if let Some(gate) = context.get_service::<dyn temps_core::ProjectIpGate>() {
                    if slot.set(gate) {
                        tracing::debug!("proxy: ProjectIpGate wired in from a registered plugin");
                    }
                } else {
                    let db = context.require_service::<DbConnection>();
                    let gate = Arc::new(crate::ip_access::ProjectIpAccessGate::new(db));
                    // A failed initial load must not leave the slot open: the
                    // error aborts plugin initialisation, and the slot stays
                    // fail-closed because it is never finished.
                    gate.hydrate().await.map_err(|e| {
                        PluginError::InitializationFailed(format!(
                            "project IP access gate failed to load its rules: {e}"
                        ))
                    })?;
                    gate.spawn_refresh_loop(&tokio::runtime::Handle::current());
                    if slot.set(gate) {
                        tracing::debug!("proxy: built-in project IP access gate installed");
                    }
                }
                slot.finish_registration();
            }
            if let Some(slot) = self.request_policy_gate_slot.get() {
                if let Some(gate) = context.get_service::<dyn temps_core::RequestPolicyGate>() {
                    if !slot.set(gate) {
                        tracing::debug!(
                            "proxy: RequestPolicyGate slot already contains the authoritative \
                             gate constructed by the proxy bootstrap"
                        );
                    }
                }
                slot.finish_registration();
            }
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        // Get the required services from the service registry
        let lb_service = context.require_service::<LbService>();
        let proxy_log_service = context.require_service::<ProxyLogService>();
        let project_access_checker = context.get_service::<dyn temps_core::ProjectAccessChecker>();
        let ip_access_control_service = context.require_service::<IpAccessControlService>();
        let project_ip_access_service = context.require_service::<ProjectIpAccessService>();
        // ADR 064 D9: the ingress plugin knows which addresses come through a
        // tunnel. Every plugin has registered its services by now.
        if let Some(ways_in) = context.get_service::<dyn temps_core::ways_in::EnvironmentWaysIn>() {
            project_ip_access_service.attach_ways_in(ways_in);
        }
        let project_ip_access_state =
            Arc::new(crate::handler::project_ip_access::ProjectIpAccessState {
                service: project_ip_access_service,
                audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
                project_access_checker: project_access_checker.clone(),
            });

        let ip_access_control_state =
            Arc::new(crate::handler::ip_access_control::IpAccessControlState {
                service: ip_access_control_service,
                audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
            });

        let edge_rules_state = Arc::new(crate::handler::edge_rules::EdgeRulesState {
            service: context
                .require_service::<crate::service::edge_rule_service::EdgeRuleService>(),
            audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
            project_access_checker: project_access_checker.clone(),
        });

        let shield_state = Arc::new(crate::handler::shield::ShieldConsoleState {
            service: context
                .require_service::<crate::service::shield_console_service::ShieldConsoleService>(),
            config_service: context.require_service::<temps_config::ConfigService>(),
            audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
            project_access_checker: project_access_checker.clone(),
        });

        // Create the app state directly
        let app_state = Arc::new(crate::handler::types::AppState {
            lb_service,
            audit_service: context.require_service::<dyn temps_core::AuditLogger>(),
        });

        let proxy_logs_state = Arc::new(crate::handler::proxy_logs::ProxyLogsState {
            service: proxy_log_service,
            project_access_checker,
        });

        // Configure routes with the app state
        let router = crate::handler::handler::configure_routes()
            .with_state(app_state)
            .merge(crate::handler::proxy_logs::create_routes().with_state(proxy_logs_state))
            .merge(
                crate::handler::ip_access_control::create_routes()
                    .with_state(ip_access_control_state),
            )
            .merge(
                crate::handler::project_ip_access::create_routes()
                    .with_state(project_ip_access_state),
            )
            .merge(crate::handler::edge_rules::create_routes().with_state(edge_rules_state))
            .merge(crate::handler::shield::create_routes().with_state(shield_state));

        Some(PluginRoutes::new(router))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        // Merge the OpenAPI specs from LB, Proxy Logs, and IP Access Control APIs
        let lb_spec = LbApiDoc::openapi();
        let proxy_logs_spec = crate::handler::proxy_logs::openapi();
        let ip_access_control_spec = crate::handler::ip_access_control::openapi();
        let project_ip_access_spec = crate::handler::project_ip_access::openapi();
        let shield_spec = crate::handler::shield::openapi();
        let edge_rules_spec = crate::handler::edge_rules::openapi();

        let merged = temps_core::openapi::merge_openapi_schemas(
            lb_spec,
            vec![
                proxy_logs_spec,
                ip_access_control_spec,
                project_ip_access_spec,
                shield_spec,
                edge_rules_spec,
            ],
        );

        Some(merged)
    }
}

impl ProxyPlugin {
    pub fn new() -> Self {
        Self {
            retention_resolver_slot: tokio::sync::OnceCell::new(),
            project_ip_gate_slot: tokio::sync::OnceCell::new(),
            request_policy_gate_slot: tokio::sync::OnceCell::new(),
            shield_learning: tokio::sync::OnceCell::new(),
        }
    }
}

impl Default for ProxyPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_core::plugin::{PluginStateRegistry, ServiceRegistry};
    use temps_test_utils::TestDatabase;

    #[tokio::test]
    async fn test_plugin_registration() {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let context = ServiceRegistrationContext::new();

        // Register database connection
        context.register_service(test_db.connection_arc().clone());

        // Register required IP service
        let geo_ip_service = Arc::new(temps_geo::GeoIpService::Mock(
            temps_geo::MockGeoIpService::new(),
        ));
        let ip_service = Arc::new(temps_geo::IpAddressService::new(
            test_db.connection_arc().clone(),
            geo_ip_service,
        ));
        context.register_service(ip_service);

        // Pre-registered by the top-level `temps serve` orchestrator in real
        // boot (commands/serve/mod.rs), before any plugin's register_services
        // runs — see the `retention_resolver_slot` field doc.
        context.register_service(Arc::new(temps_core::RetentionResolverSlot::new_default()));
        // Likewise for the IP gate slot — see `project_ip_gate_slot`.
        context.register_service(Arc::new(temps_core::ProjectIpGateSlot::new_default()));
        context.register_service(Arc::new(temps_core::RequestPolicyGateSlot::new_default()));

        // No ConfigService is registered here: the plugin reads it via
        // `get_service` and, when absent, selects the default TimescaleDB
        // proxy-log backend — which is exactly what we want to exercise.

        let plugin = ProxyPlugin::new();
        // Call register_services method correctly
        let result = plugin.register_services(&context).await;

        assert!(result.is_ok(), "Plugin registration should succeed");

        // Verify LB service was registered
        let lb_service = context.get_service::<LbService>();
        assert!(lb_service.is_some(), "LB service should be registered");
    }

    /// Stand-in for the audit service the console registers in real boot.
    struct NoopAuditLogger;

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for NoopAuditLogger {
        async fn create_audit_log(
            &self,
            _operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }

    #[test]
    fn test_plugin_metadata() {
        let plugin = ProxyPlugin::new();
        assert_eq!(plugin.name(), "proxy");
        // TempsPlugin trait doesn't have description() method, so we'll just test name
    }

    #[test]
    fn test_openapi_schema() {
        let plugin = ProxyPlugin::new();
        let spec = plugin.openapi_schema();
        assert!(spec.is_some(), "Plugin should provide OpenAPI spec");

        let spec = spec.unwrap();
        assert_eq!(spec.info.title, "Load Balancer API");
        assert_eq!(spec.info.version, "1.0.0");
    }

    #[tokio::test]
    async fn test_configure_routes() {
        let service_registry = Arc::new(ServiceRegistry::new());
        let state_registry = Arc::new(PluginStateRegistry::new());

        // Create mock services and register them in the service registry
        let test_db = TestDatabase::new().await.unwrap();
        let db_connection = test_db.connection_arc().clone();

        let lb_service = Arc::new(LbService::new(db_connection.clone()));

        // Create a mock GeoIP service and IP service for proxy_log_service
        let geo_ip_service = Arc::new(temps_geo::GeoIpService::Mock(
            temps_geo::MockGeoIpService::new(),
        ));
        let ip_service = Arc::new(temps_geo::IpAddressService::new(
            db_connection.clone(),
            geo_ip_service,
        ));
        let proxy_log_service = Arc::new(ProxyLogService::new(db_connection.clone(), ip_service));

        // Create IP Access Control service
        let ip_access_control_service =
            Arc::new(IpAccessControlService::new(db_connection.clone()));

        // Register all services in the service registry
        service_registry.register(db_connection.clone());
        service_registry.register(lb_service);
        service_registry.register(proxy_log_service);
        service_registry.register(ip_access_control_service);
        service_registry.register(Arc::new(ProjectIpAccessService::new(db_connection.clone())));
        service_registry.register(Arc::new(
            crate::service::edge_rule_service::EdgeRuleService::new(db_connection.clone()),
        ));
        service_registry.register(Arc::new(NoopAuditLogger) as Arc<dyn temps_core::AuditLogger>);
        // The Shield routes (ADR 066 I10) need their service and the
        // platform settings, as in the running server.
        service_registry.register(Arc::new(
            crate::service::shield_console_service::ShieldConsoleService::new(
                db_connection.clone(),
                Arc::new(crate::storage::shield_stats::PostgresShieldStats::new(
                    db_connection.clone(),
                )),
            ),
        ));
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgresql://test".to_string(),
            None,
            Some("127.0.0.1:8000".to_string()),
        )
        .expect("ServerConfig::new");
        service_registry.register(Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            db_connection.clone(),
        )));

        let plugin_context = PluginContext::new(service_registry, state_registry);
        let plugin = ProxyPlugin::new();

        let routes = plugin.configure_routes(&plugin_context);
        assert!(routes.is_some(), "Plugin should provide routes");
    }
}
