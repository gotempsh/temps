// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Infrastructure Plugin implementation for the Temps plugin system
//!
//! This plugin provides infrastructure and platform information functionality including:
//! - PlatformInfoService for platform detection and network information
//! - Infrastructure diagnostics routes (platform info, IP addresses, access mode)
//! - Infrastructure health monitoring endpoints

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use tracing;
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::{
    routes::{configure_routes, DnsApiDoc, DnsAppState, InfraAppState, PlatformInfoApiDoc},
    services::{DnsService, PlatformInfoService},
};

/// State container for infrastructure plugin that implements InfraAppState and DnsAppState
#[derive(Clone)]
pub struct InfraState {
    platform_info_service: Arc<PlatformInfoService>,
    dns_service: Arc<DnsService>,
}

impl InfraState {
    pub fn new(
        platform_info_service: Arc<PlatformInfoService>,
        dns_service: Arc<DnsService>,
    ) -> Self {
        Self {
            platform_info_service,
            dns_service,
        }
    }
}

impl InfraAppState for InfraState {
    fn platform_info_service(&self) -> &PlatformInfoService {
        &self.platform_info_service
    }
}

impl DnsAppState for InfraState {
    fn dns_service(&self) -> &DnsService {
        &self.dns_service
    }
}

/// Infrastructure Plugin for managing platform information and network diagnostics
pub struct InfraPlugin;

impl InfraPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for InfraPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for InfraPlugin {
    fn name(&self) -> &'static str {
        "infra"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // The serve bootstrap always registers a DockerHandle — either
            // Available (when a daemon answered) or Disabled (control-plane
            // profile / no socket).  Absent from an embedded/test context, we
            // fall back to a handle built from the optional raw client so that
            // existing callers keep working.
            //
            // `require_service` is intentional: DockerHandle is always
            // registered by the serve bootstrap before plugins run.  In test
            // and embedded contexts that do NOT register a handle we fall back
            // to constructing one from the optional raw Docker service.
            let docker_handle = context
                .get_service::<temps_core::DockerHandle>()
                .map(|h| (*h).clone())
                .unwrap_or_else(|| {
                    // Fallback for embedded/test contexts that never registered
                    // a handle.  Matches the pre-handle behaviour: use the raw
                    // client if present, otherwise mark Docker unavailable.
                    match context.get_service::<bollard::Docker>() {
                        Some(client) => temps_core::DockerHandle::available(client),
                        None => temps_core::DockerHandle::disabled(
                            temps_core::PROFILE_FULL,
                            "DockerHandle was not registered before InfraPlugin ran",
                        ),
                    }
                });

            let docker_handle_for_facts = Arc::new(docker_handle.clone());

            // The serve bootstrap is the only place that knows the profile;
            // absent (embedded/test contexts) means the historical
            // everything-enabled single-binary behaviour.
            let policy = temps_core::policy_or_default(
                context.get_service::<temps_core::LocalWorkloadPolicy>(),
            );

            // Build the capability set from what this profile guarantees.
            let docker_reachable = docker_handle.is_available() && policy.docker_available();
            let features = if policy.local_workloads_enabled() {
                crate::types::PlatformFeatures::full(docker_reachable)
            } else {
                // control-plane profile: local-workload fields are always false
                // (see `PlatformFeatures::control_plane`'s own doc).
                //
                // `backups_remote` and `log_aggregation` are `true`, not
                // caller-supplied placeholders: `BackupPlugin` and
                // `LogAggregatorPlugin` are registered in EVERY serve profile
                // specifically so worker backup orchestration and remote log
                // collection/search keep working here (see the serve
                // bootstrap's registration comments for both). Reporting them
                // as unavailable would tell the CLI/console to hide or disable
                // capabilities that actually work. `kv` stays tied to
                // `local_workloads_enabled` because `KvPlugin` itself is
                // gated on it (managed Redis needs a local container), so it
                // is always `false` on this branch.
                crate::types::PlatformFeatures::control_plane(
                    docker_reachable,
                    true,  // backups_remote — BackupPlugin always registers
                    false, // kv — KvPlugin only registers when local_workloads_enabled
                    true,  // log_aggregation — LogAggregatorPlugin always registers
                )
            };

            let config_service = context.require_service::<temps_config::ConfigService>();
            let features = features.with_stateless_mode(
                config_service
                    .is_stateless_installation()
                    .await
                    .map_err(|error| {
                        PluginError::InitializationFailed(format!(
                            "Platform stateless configuration: {error}"
                        ))
                    })?,
            );

            // The build `temps serve` registers before any plugin runs. A host
            // that registers none (tests, embedded contexts) reports this
            // crate's version instead.
            let version = crate::types::PlatformVersion::from_build(
                context
                    .get_service::<temps_core::worker_install::PlaneBuild>()
                    .as_deref()
                    .map(temps_core::worker_install::PlaneBuild::build)
                    .unwrap_or_default(),
            );

            // Create PlatformInfoService
            let platform_info_service = Arc::new(
                PlatformInfoService::with_handle(Arc::new(docker_handle))
                    .with_features(features)
                    .with_version(version),
            );
            context.register_service(platform_info_service.clone());

            let server_config = config_service.get_server_config();
            // Full addresses, not just ports: a proxy bound to one LAN or
            // overlay address answers only there.
            let temps_listeners: Vec<std::net::SocketAddr> =
                std::iter::once(server_config.address.as_str())
                    .chain(server_config.tls_address.as_deref())
                    .filter_map(crate::services::host_facts::listener_probe_address)
                    .collect();
            let host_facts_service = Arc::new(crate::services::HostFactsService::new(
                platform_info_service.clone(),
                docker_handle_for_facts,
                crate::services::host_facts::TempsProxy {
                    listeners: temps_listeners,
                    // The proxy proves who it is on its HTTP listener.
                    http: crate::services::host_facts::listener_probe_address(
                        &server_config.address,
                    ),
                    key: server_config.encryption_key.clone(),
                },
                config_service.data_dir(),
            ));
            context.register_service(host_facts_service);
            // Make it reachable asks the server for its public address
            // instead of resolving the console's hostname.
            let public_address: Arc<dyn temps_core::server_public_address::ServerPublicAddress> =
                platform_info_service.clone();
            context.register_service(public_address);

            // Create DnsService
            let dns_service = Arc::new(DnsService::new());
            context.register_service(dns_service.clone());

            // Create InfraState for handlers
            let infra_state = Arc::new(InfraState::new(platform_info_service, dns_service));
            context.register_service(infra_state);

            tracing::debug!("Infrastructure plugin services registered successfully");
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        // Get the InfraState
        let infra_state = context.require_service::<InfraState>();

        // Configure infrastructure routes
        let host_facts_service = context.require_service::<crate::services::HostFactsService>();
        let infra_routes = configure_routes::<InfraState>()
            .with_state(infra_state)
            .merge(crate::routes::configure_host_facts_routes().with_state(host_facts_service));

        Some(PluginRoutes::new(infra_routes))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        let mut platform_api = <PlatformInfoApiDoc as OpenApiTrait>::openapi();
        let dns_api = <DnsApiDoc as OpenApiTrait>::openapi();
        platform_api.merge(<crate::routes::HostFactsApiDoc as OpenApiTrait>::openapi());

        // Merge DNS API paths into platform API
        platform_api.paths.paths.extend(dns_api.paths.paths);

        // Merge DNS API components into platform API
        if let Some(dns_components) = dns_api.components {
            if let Some(ref mut platform_components) = platform_api.components {
                // Merge schemas
                platform_components.schemas.extend(dns_components.schemas);
            } else {
                platform_api.components = Some(dns_components);
            }
        }

        Some(platform_api)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase};

    fn control_plane_context(db: DatabaseConnection) -> ServiceRegistrationContext {
        // Construct configuration directly: this fixture must not read process
        // environment or create installation secrets in the user's data dir.
        let config = temps_config::ServerConfig {
            address: "127.0.0.1:0".into(),
            database_url: "postgres://localhost/test".into(),
            tls_address: None,
            console_address: "127.0.0.1:0".into(),
            console_admin_address: None,
            console_ingress_address: None,
            admin_allowed_ips: vec![],
            admin_allowed_hosts: vec![],
            admin_trust_forwarded_for: false,
            data_dir: std::path::PathBuf::from("unused-test-data"),
            auth_secret: "test-auth-secret".into(),
            encryption_key: "test-encryption-key".into(),
            api_base_url: "http://localhost/api".into(),
            postgres_max_connections: None,
            postgres_min_connections: None,
            postgres_connect_timeout_secs: None,
            postgres_acquire_timeout_secs: None,
            postgres_idle_timeout_secs: None,
            postgres_max_lifetime_secs: None,
            clickhouse_url: None,
            clickhouse_database: None,
            clickhouse_user: None,
            clickhouse_password: None,
            docker_extra_networks: vec![],
        };
        let context = ServiceRegistrationContext::new();
        context.register_service(Arc::new(temps_config::ConfigService::new(
            Arc::new(config),
            Arc::new(db),
        )));
        context.register_service(Arc::new(temps_core::LocalWorkloadPolicy::control_plane(
            false,
        )));
        context
    }

    fn mode_database(stateless: bool) -> DatabaseConnection {
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                [std::collections::BTreeMap::from([("present", true.into())])],
                [std::collections::BTreeMap::from([(
                    "present",
                    stateless.into(),
                )])],
            ])
            .into_connection()
    }

    #[tokio::test]
    async fn stateless_control_plane_uses_persisted_capabilities() {
        let context = control_plane_context(mode_database(true));
        InfraPlugin::new()
            .register_services(&context)
            .await
            .unwrap();
        let state = context.require_service::<InfraState>();
        let features = state.platform_info_service().features();
        assert!(features.stateless);
        assert!(!features.persistent_workspaces);
        assert!(features.backups_remote);
        assert!(features.log_aggregation);
    }

    #[tokio::test]
    async fn installation_mode_lookup_failure_prevents_capability_registration() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("mode lookup unavailable".into())])
            .into_connection();
        let context = control_plane_context(db);
        let error = InfraPlugin::new()
            .register_services(&context)
            .await
            .unwrap_err();
        assert!(matches!(error, PluginError::InitializationFailed(message)
            if message.contains("mode lookup unavailable")));
        assert!(context.get_service::<InfraState>().is_none());
    }

    /// `GET /platform/version` reports the build `temps serve` registered,
    /// and this crate's version when nothing was registered.
    #[tokio::test]
    async fn the_reported_version_is_the_registered_build() {
        let context = control_plane_context(mode_database(false));
        context.register_service(Arc::new(temps_core::worker_install::PlaneBuild::new(
            "v0.1.0-beta.67 (1a2b3c4) built 2026-01-25 12:34:56 UTC",
        )));
        InfraPlugin::new()
            .register_services(&context)
            .await
            .unwrap();
        let state = context.require_service::<InfraState>();
        let version = state.platform_info_service().version();
        assert_eq!(version.version, "v0.1.0-beta.67");
        assert_eq!(
            version.build,
            "v0.1.0-beta.67 (1a2b3c4) built 2026-01-25 12:34:56 UTC"
        );

        let context = control_plane_context(mode_database(false));
        InfraPlugin::new()
            .register_services(&context)
            .await
            .unwrap();
        let state = context.require_service::<InfraState>();
        assert_eq!(
            state.platform_info_service().version().version,
            format!("v{}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[tokio::test]
    async fn test_infra_plugin_name() {
        let infra_plugin = InfraPlugin::new();
        assert_eq!(infra_plugin.name(), "infra");
    }

    #[tokio::test]
    async fn test_infra_plugin_default() {
        let infra_plugin = InfraPlugin;
        assert_eq!(infra_plugin.name(), "infra");
    }

    /// Regression test for a Greptile finding on PR #1031: `BackupPlugin` and
    /// `LogAggregatorPlugin` are registered in EVERY serve profile (worker
    /// backup orchestration and remote log collection/search keep running
    /// with no local Docker daemon), but `InfraPlugin::register_services` was
    /// reporting `backups_remote` and `log_aggregation` as `false` in the
    /// control-plane profile regardless -- a placeholder left for a bootstrap
    /// override (`.with_features()`) that console.rs never actually called.
    /// `GET /platform/features` would therefore tell the CLI/console those
    /// working capabilities were unavailable. `kv` must stay `false`: unlike
    /// the other two, `KvPlugin` really is gated on `local_workloads_enabled`.
    #[tokio::test]
    async fn control_plane_profile_reports_remote_backups_and_log_aggregation_as_available() {
        let context = control_plane_context(mode_database(false));

        let infra_plugin = InfraPlugin::new();
        infra_plugin
            .register_services(&context)
            .await
            .expect("register_services must succeed with no Docker daemon registered");

        let infra_state = context
            .get_service::<InfraState>()
            .expect("InfraPlugin must register InfraState");
        let features = infra_state.platform_info_service().features();

        assert_eq!(features.profile, temps_core::PROFILE_CONTROL_PLANE);
        assert!(!features.stateless);
        assert!(features.persistent_workspaces);
        assert!(
            features.backups_remote,
            "BackupPlugin runs in every profile; backups_remote must not be reported as unavailable"
        );
        assert!(
            features.log_aggregation,
            "LogAggregatorPlugin runs in every profile; log_aggregation must not be reported as unavailable"
        );
        assert!(
            !features.kv,
            "KvPlugin is gated on local_workloads_enabled and never registers in this profile"
        );
    }
}
