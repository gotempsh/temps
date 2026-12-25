// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::services::environment_service::EnvironmentService;
use crate::services::environment_teardown::EnvironmentTeardownService;
use crate::services::ingress_service::IngressService;
use crate::services::preview_cleanup::PreviewCleanupService;
use crate::services::secret_service::SecretService;
use crate::EnvVarService;

/// Environments Plugin for managing environment lifecycle and configurations
pub struct EnvironmentsPlugin {
    local_workloads_enabled: bool,
}

impl EnvironmentsPlugin {
    fn environment_teardown(context: &PluginContext) -> Arc<EnvironmentTeardownService> {
        Arc::new(EnvironmentTeardownService::new(
            context.require_service::<EnvironmentService>(),
            context.require_service::<dyn temps_core::DeploymentCanceller>(),
            context.require_service::<dyn temps_core::DeploymentContainerCleaner>(),
        ))
    }

    pub fn new() -> Self {
        Self {
            local_workloads_enabled: true,
        }
    }

    /// Whether the control plane itself runs workloads, for what's reported about
    /// where an environment's replicas can go.
    pub fn with_local_workloads(mut self, enabled: bool) -> Self {
        self.local_workloads_enabled = enabled;
        self
    }
}

impl Default for EnvironmentsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for EnvironmentsPlugin {
    fn name(&self) -> &'static str {
        "environments"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Get required dependencies from the service registry
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let config_service = context.require_service::<temps_config::ConfigService>();
            let queue_service = context.require_service::<dyn temps_core::JobQueue>();

            // Create EnvironmentService with queue service
            let environment_service = Arc::new(
                EnvironmentService::new(db.clone(), config_service)
                    .with_queue_service(queue_service)
                    .with_local_workloads(self.local_workloads_enabled),
            );
            context.register_service(environment_service);
            let encryption_service = context.require_service::<temps_core::EncryptionService>();
            let env_var_service =
                Arc::new(EnvVarService::new(db.clone(), encryption_service.clone()));
            context.register_service(env_var_service);
            let secret_service = Arc::new(SecretService::new(db.clone(), encryption_service));
            context.register_service(secret_service);
            context.register_service(Arc::new(IngressService::new(db.clone())));
            tracing::debug!("Environments plugin services registered successfully");
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Built here, not in `register_services`: the deployment canceller
            // and container cleaner are registered by the deployments plugin.
            let cleanup = Arc::new(PreviewCleanupService::new(
                Self::environment_teardown(context),
                context.require_service::<dyn temps_core::AuditLogger>(),
            ));
            let receiver = context
                .require_service::<dyn temps_core::JobQueue>()
                .subscribe();
            tokio::spawn(cleanup.run(receiver));
            tracing::debug!("Preview cleanup listening for closed branches");
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let environment_service = context.require_service::<EnvironmentService>();
        let audit_service = context.require_service::<dyn temps_core::AuditLogger>();
        let env_var_service = context.require_service::<EnvVarService>();
        let secret_service = context.require_service::<SecretService>();
        let environment_teardown = Self::environment_teardown(context);
        let on_demand_waker = context.get_service::<dyn temps_core::OnDemandWaker>();
        let integration_env_provider =
            context.get_service::<dyn temps_core::ProjectEnvVarsProvider>();
        let telemetry = context
            .get_service::<dyn temps_core::telemetry::TelemetryReporter>()
            .unwrap_or_else(|| std::sync::Arc::new(temps_core::telemetry::NoopTelemetryReporter));
        let project_access_checker = context.get_service::<dyn temps_core::ProjectAccessChecker>();
        let sensitive_action_authorizer =
            context.require_service::<dyn temps_core::SensitiveActionAuthorizer>();

        let ingress_state = Arc::new(crate::handlers::ingress::IngressAppState {
            ingress_service: context.require_service::<IngressService>(),
            environment_service: environment_service.clone(),
            cookie_crypto: context.require_service::<temps_core::CookieCrypto>(),
            audit_service: audit_service.clone(),
            project_access_checker: project_access_checker.clone(),
        });

        let app_state = crate::handlers::create_environment_app_state(
            environment_service,
            env_var_service,
            secret_service,
            audit_service,
            environment_teardown,
            on_demand_waker,
            integration_env_provider,
            telemetry,
            project_access_checker,
            sensitive_action_authorizer,
            temps_auth::ApprovalGate::from_context(context),
        );

        let routes = crate::handlers::configure_routes()
            .with_state(app_state)
            .merge(crate::handlers::ingress::configure_routes().with_state(ingress_state));
        Some(PluginRoutes::new(routes))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        let mut doc = <crate::handlers::ApiDoc as OpenApiTrait>::openapi();
        doc.merge(<crate::handlers::ingress::IngressApiDoc as OpenApiTrait>::openapi());
        Some(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_environments_plugin_name() {
        let environments_plugin = EnvironmentsPlugin::new();
        assert_eq!(environments_plugin.name(), "environments");
    }

    #[tokio::test]
    async fn test_environments_plugin_default() {
        let environments_plugin = EnvironmentsPlugin::new();
        assert_eq!(environments_plugin.name(), "environments");
    }

    /// Whether an operation's `security` list requires bearer auth. The
    /// entries are alternatives, so every one must name `bearer_auth`; an
    /// empty one (`{}`) lets an anonymous caller in.
    fn requires_bearer_auth(security: &serde_json::Value) -> bool {
        security.as_array().is_some_and(|alternatives| {
            !alternatives.is_empty()
                && alternatives
                    .iter()
                    .all(|requirement| requirement.get("bearer_auth").is_some())
        })
    }

    #[test]
    fn an_anonymous_alternative_does_not_count_as_bearer_auth() {
        use serde_json::json;
        assert!(requires_bearer_auth(&json!([{ "bearer_auth": [] }])));
        assert!(!requires_bearer_auth(&json!([{}, { "bearer_auth": [] }])));
        assert!(!requires_bearer_auth(&json!([{}])));
        assert!(!requires_bearer_auth(&json!([])));
        assert!(!requires_bearer_auth(&json!(null)));
    }

    /// Every route this plugin serves requires an authenticated caller, so
    /// every operation it publishes must say so. An operation without a
    /// `security` declaration reads as public in the spec and in the clients
    /// generated from it.
    #[test]
    fn every_published_operation_declares_bearer_auth() {
        let doc = EnvironmentsPlugin::new()
            .openapi_schema()
            .expect("the environments plugin publishes an OpenAPI document");
        let mut operations = 0;
        let mut undeclared = Vec::new();
        for (path, item) in &doc.paths.paths {
            let methods = [
                ("GET", &item.get),
                ("POST", &item.post),
                ("PUT", &item.put),
                ("PATCH", &item.patch),
                ("DELETE", &item.delete),
            ];
            for (method, operation) in methods {
                let Some(operation) = operation else { continue };
                operations += 1;
                let security = serde_json::to_value(&operation.security)
                    .expect("security requirements serialize");
                if !requires_bearer_auth(&security) {
                    undeclared.push(format!("{method} {path}"));
                }
            }
        }
        assert!(
            operations > 20,
            "expected the environment, variable and secret operations, found {operations}"
        );
        assert!(
            undeclared.is_empty(),
            "operations without security((\"bearer_auth\" = [])): {undeclared:?}"
        );
    }
}
