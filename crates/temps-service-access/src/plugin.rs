// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use sea_orm::DatabaseConnection;
use temps_alarms::alarm_service::AlarmService;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_core::AuditLogger;
use temps_service_access_runtime::AuditSlot;
use tracing::{debug, info};
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::access_log::{AccessLogRuntime, AccessLogService};
use crate::agent::{AgentAccessService, AgentGateway};
use crate::handlers::{configure_routes, AccessAppState, ServiceAccessApiDoc};
use crate::service::ServiceAccessService;
use crate::{
    coordinator::ServiceAccessCoordinator, reconciler::ServiceAccessReconciler,
    transport::WorkerTransport,
};

pub struct ServiceAccessPlugin;

impl ServiceAccessPlugin {
    pub fn new() -> Self {
        Self
    }
    pub(crate) fn register_with_credentials(
        &self,
        context: &ServiceRegistrationContext,
        github: Arc<dyn crate::github::GithubCredentialResolver>,
    ) -> Result<(), PluginError> {
        let db = context.require_service::<DatabaseConnection>();
        let encryption = context.require_service::<temps_core::EncryptionService>();
        let agent_slot = Arc::new(AgentAuditSlot(Arc::new(AuditSlot::default())));
        let gateway = AgentGateway::new(
            Arc::clone(&db),
            Arc::clone(&encryption),
            context.require_service::<dyn AuditLogger>(),
            Arc::clone(&agent_slot.0),
        )
        .map_err(|error| PluginError::PluginRegistrationFailed {
            plugin_name: "service-access".to_owned(),
            error: error.to_string(),
        })?;
        let gateway = Arc::new(gateway);
        // A rotated, revoked, deleted or shortened agent key ends or cuts its
        // sessions in the database; the API keys endpoints wake the proxy so
        // it drops them now.
        context
            .register_service(Arc::clone(&gateway) as Arc<dyn temps_auth::AgentKeyChangeListener>);
        context.register_service(Arc::new(
            AgentAccessService::new(
                Arc::clone(&db),
                context.require_service::<temps_config::ConfigService>(),
                gateway,
            )
            // Registered by startup before any plugin.
            .with_credential_limits(context.require_service::<temps_core::CredentialLimitsSlot>()),
        ));
        context.register_service(agent_slot);
        context.register_service(Arc::new(AccessLogService::new(Arc::clone(&db))));
        context.register_service(Arc::new(AccessLogRuntime::default()));
        let service = Arc::new(ServiceAccessService::new(
            Arc::clone(&db),
            Arc::clone(&encryption),
            Arc::new(crate::broker::EmbeddedTokenlessBroker),
        ));
        let transport = Arc::new(WorkerTransport::new(
            context.require_service::<dyn temps_sandbox_providers::SandboxProvider>(),
        ));
        let project_access = Arc::new(crate::planner::ProjectAccessBinding::default());
        context.register_service(Arc::clone(&project_access));
        context.register_service(Arc::new(
            ServiceAccessCoordinator::new(
                db,
                encryption,
                context.require_service::<dyn AuditLogger>(),
                Arc::clone(&service),
                transport,
                None,
                github,
            )
            .with_project_access_binding(project_access),
        ));
        context.register_service(service);
        context.register_service(Arc::new(ServiceAccessReconciler::default()));

        debug!("Sandbox service access plugin services registered successfully");
        Ok(())
    }
}

/// The agent proxy's audit slot, kept apart from the sandbox provider's
/// [`AuditSlot`] (a service registry holds one value per type).
pub(crate) struct AgentAuditSlot(pub(crate) Arc<AuditSlot>);

/// Sends this host's credential proxy audit batches to the access log.
///
/// The sandbox provider is built before this plugin, so it holds an
/// [`AuditSlot`] and the writer attaches to it here. There is no slot when
/// this host runs no local Docker sandboxes (a control plane that runs
/// workloads only on worker nodes, or a host without Linux Unix-socket
/// mounts); then nothing on this host emits events to log.
///
/// The agent proxy runs in this process on every host, so its slot always
/// takes the same writer. Dropped batches are counted across both proxies.
fn start_access_log(context: &PluginContext) {
    let host = context.get_service::<AuditSlot>();
    let agent = context.get_service::<AgentAuditSlot>();
    if host.is_none() && agent.is_none() {
        debug!("No credential proxy on this host; the vault access log has nothing to record here");
        return;
    }
    let (host_drops, agent_drops) = (host.clone(), agent.clone());
    let shipper = context.require_service::<AccessLogRuntime>().start(
        context.require_service::<DatabaseConnection>(),
        context.require_service::<AlarmService>(),
        Arc::new(move || {
            host_drops
                .as_ref()
                .map_or(0, |slot| slot.upstream_dropped())
                + agent_drops
                    .as_ref()
                    .map_or(0, |slot| slot.0.upstream_dropped())
        }),
    );
    match host {
        Some(slot) if slot.attach(shipper.clone()) => {
            info!("Vault access log records every request through this host's credential proxy");
        }
        Some(_) => {}
        None => {
            debug!("No local credential proxy on this host; only agent requests are logged here")
        }
    }
    if let Some(slot) = agent {
        if slot.0.attach(shipper) {
            info!("Vault access log records every request through the agent proxy");
        }
    }
}

impl Default for ServiceAccessPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for ServiceAccessPlugin {
    fn name(&self) -> &'static str {
        "service-access"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let github = Arc::new(crate::github::ProjectGithubCredentials::new(
                context.require_service::<dyn temps_git::services::git_provider_manager_trait::GitProviderManagerTrait>(),
            ));
            self.register_with_credentials(context, github)
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Phase two sees checkers registered by extensions after built-ins.
            context
                .require_service::<crate::planner::ProjectAccessBinding>()
                .0
                .get_or_init(|| context.get_service::<dyn temps_core::ProjectAccessChecker>());
            context
                .require_service::<ServiceAccessReconciler>()
                .start(context.require_service::<ServiceAccessCoordinator>());
            start_access_log(context);
            context
                .require_service::<AgentAccessService>()
                .start_proxy()
                .await;
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let service = context.require_service::<ServiceAccessService>();
        let audit_service = context.require_service::<dyn AuditLogger>();
        // Optional team-based access checker (present only when a plugin
        // registers one); `None` in plain OSS, where the guard is a no-op.
        let project_access_checker = context.get_service::<dyn temps_core::ProjectAccessChecker>();

        let app_state = Arc::new(AccessAppState {
            coordinator: context.require_service::<ServiceAccessCoordinator>(),
            access_log: context.require_service::<AccessLogService>(),
            agent: context.require_service::<AgentAccessService>(),
            service,
            audit_service,
            // Resolved here, after every plugin registered its services, so
            // an authorizer registered late still applies.
            sensitive_action_authorizer: context
                .require_service::<dyn temps_core::SensitiveActionAuthorizer>(),
            project_access_checker,
        });

        Some(PluginRoutes::new(temps_authz::never_for_plugins(
            configure_routes().with_state(app_state),
            "Access to the network of a service",
        )))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(<ServiceAccessApiDoc as OpenApiTrait>::openapi())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    struct NoNotifications;
    #[async_trait::async_trait]
    impl temps_core::notifications::NotificationService for NoNotifications {
        async fn send_notification(
            &self,
            _notification: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn send_email(
            &self,
            _message: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(false)
        }
    }

    struct NoQueue;
    #[async_trait::async_trait]
    impl temps_core::JobQueue for NoQueue {
        async fn send(&self, _job: temps_core::Job) -> Result<(), temps_core::QueueError> {
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!("not needed for these tests")
        }
    }

    /// An alarm service that notifies nobody, for tests that initialise the plugin.
    pub(crate) fn alarms(db: Arc<DatabaseConnection>) -> Arc<AlarmService> {
        Arc::new(AlarmService::new(
            db,
            Arc::new(NoNotifications),
            Arc::new(NoQueue),
        ))
    }

    fn context(slot: Option<Arc<AuditSlot>>) -> PluginContext {
        let registry = Arc::new(temps_core::plugin::ServiceRegistry::new());
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        registry.register(alarms(Arc::clone(&db)));
        registry.register(db);
        registry.register(Arc::new(AccessLogRuntime::default()));
        if let Some(slot) = slot {
            registry.register(slot);
        }
        PluginContext::new(
            registry,
            Arc::new(temps_core::plugin::PluginStateRegistry::new()),
        )
    }

    /// The Docker provider's proxy reports through the slot; once this
    /// plugin initialises, the access log is what it reports to.
    #[tokio::test]
    async fn the_access_log_takes_over_this_hosts_proxy_audit_slot() {
        let slot = Arc::new(AuditSlot::default());
        let context = context(Some(Arc::clone(&slot)));
        start_access_log(&context);
        assert!(
            !slot.attach(Arc::new(temps_service_access_runtime::HostAudit)),
            "the access log must already hold the slot"
        );
        // Starting again (a second initialisation) is harmless.
        start_access_log(&context);
    }

    #[tokio::test]
    async fn without_a_local_proxy_the_access_log_starts_nothing() {
        let context = context(None);
        start_access_log(&context);
        assert!(context.get_service::<AuditSlot>().is_none());
    }

    #[test]
    fn openapi_schema_exposes_all_service_access_operations() {
        let schema = ServiceAccessPlugin::new()
            .openapi_schema()
            .expect("service-access plugin must expose an OpenAPI schema");
        for (path, method, operation_id) in [
            ("/vault-access-events", "GET", "list_vault_access_events"),
            (
                "/projects/{project_id}/sandboxes/{sandbox_id}/service-grants/approve",
                "POST",
                "approve_service_grant",
            ),
            (
                "/projects/{project_id}/access-services/{service_id}",
                "GET",
                "get_access_service",
            ),
            (
                "/projects/{project_id}/service-access/capability",
                "GET",
                "access_capability",
            ),
            (
                "/projects/{project_id}/access-services",
                "GET",
                "list_access_services",
            ),
            (
                "/projects/{project_id}/access-services",
                "POST",
                "create_access_service",
            ),
            (
                "/projects/{project_id}/access-services/{service_id}",
                "PUT",
                "update_access_service",
            ),
            (
                "/projects/{project_id}/sandboxes/{sandbox_id}/service-grants",
                "GET",
                "list_service_grants",
            ),
            (
                "/projects/{project_id}/sandboxes/{sandbox_id}/service-grants",
                "POST",
                "request_service_grant",
            ),
            (
                "/projects/{project_id}/sandboxes/{sandbox_id}/service-grants/{grant_id}/revoke",
                "POST",
                "revoke_service_grant",
            ),
        ] {
            let item = schema
                .paths
                .paths
                .get(path)
                .unwrap_or_else(|| panic!("missing OpenAPI path: {path}"));
            let operation = match method {
                "GET" => item.get.as_ref(),
                "POST" => item.post.as_ref(),
                "PUT" => item.put.as_ref(),
                _ => panic!("unsupported test method: {method}"),
            }
            .unwrap_or_else(|| panic!("missing OpenAPI operation: {method} {path}"));
            assert_eq!(
                operation.operation_id.as_deref(),
                Some(operation_id),
                "{method} {path}"
            );
        }
    }
}
