// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_presets::templates::TemplateService;
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::services::custom_domains::CustomDomainService;
use crate::services::data_purge::{ProjectDataPurgeConfig, ProjectDataPurger};
use crate::services::operations::OperationsService;
use crate::services::project::ProjectService;

/// Projects Plugin for managing project lifecycle and configurations
pub struct ProjectsPlugin;

impl ProjectsPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ProjectsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for ProjectsPlugin {
    fn name(&self) -> &'static str {
        "projects"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Get required dependencies from the service registry
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let queue_service = context.require_service::<dyn temps_core::JobQueue>();
            let config_service = context.require_service::<temps_config::ConfigService>();
            let external_service_manager =
                context.require_service::<temps_providers::ExternalServiceManager>();
            let git_provider_manager = context.require_service::<temps_git::GitProviderManager>();
            let environment_service =
                context.require_service::<temps_environments::EnvironmentService>();
            let encryption_service = context.require_service::<temps_core::EncryptionService>();

            let workload_sources = context.require_service::<temps_core::WorkloadSources>();

            // Removes deleted projects' telemetry in the background; the
            // project delete only records what to purge. Several control
            // planes may run it: each purge is leased to one worker at a time.
            Arc::new(ProjectDataPurger::new(
                db.clone(),
                ProjectDataPurgeConfig::default(),
            ))
            .spawn(queue_service.clone());

            // Create ProjectService
            let project_service = Arc::new(
                ProjectService::new(
                    db.clone(),
                    queue_service,
                    config_service,
                    external_service_manager,
                    git_provider_manager,
                    environment_service,
                    encryption_service,
                )
                .with_workload_sources(workload_sources.as_ref().clone()),
            );
            if let Some(slot) =
                context.get_service::<temps_core::environment_address::EnvironmentAddressSlot>()
            {
                project_service.set_environment_addresses(slot);
            }
            context.register_service(project_service);

            // The list other plugins add their project deletion hooks to;
            // whichever plugin registers first creates it.
            temps_core::ProjectDeletionHooks::get_or_register(context);

            // Create CustomDomainService
            let custom_domain_service = Arc::new(CustomDomainService::new(db.clone()));
            context.register_service(custom_domain_service);

            // Read-only operations feed for the console tray
            let operations_service = Arc::new(OperationsService::new(db.clone()));
            context.register_service(operations_service);

            // Which Linux capabilities a project's containers get back
            let container_security_service = Arc::new(
                crate::services::container_security::ContainerSecurityService::new(db.clone()),
            );
            context.register_service(container_security_service);

            // Which Compose security checks a project switched off
            // ADR-135: the host policy file is loaded before any plugin runs,
            // so a missing registration is a wiring bug, not "no restrictions".
            let host_policy = temps_host_policy::LocalHostPolicy::control_plane(
                context.require_service::<temps_host_policy::HostPolicy>(),
            );
            context.register_service(Arc::new(
                crate::services::compose_security::ComposeSecurityService::new(
                    db.clone(),
                    host_policy,
                ),
            ));

            // How a project's builds coordinate with identical builds (ADR 114)
            let identical_build_settings_service = Arc::new(
                crate::services::identical_builds::IdenticalBuildSettingsService::new(db.clone()),
            );
            context.register_service(identical_build_settings_service);

            // Where apps send telemetry, for the framework-agnostic setup
            let ingest_setup_service =
                Arc::new(crate::services::IngestSetupService::new(db.clone()));
            context.register_service(ingest_setup_service);

            // Every `/projects/{id}` and `/nodes/{id}` route answers 404 for an
            // id that does not exist, before its handler runs.
            let scoped_route_guard = Arc::new(
                crate::services::scoped_routes::ScopedResourceGuard::new(db.clone()),
            );
            context.register_service(scoped_route_guard.clone());
            context.register_service::<dyn temps_core::scoped_route_guard::ScopedRouteGuard>(
                scoped_route_guard,
            );

            tracing::debug!("Projects plugin services registered successfully");
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Every plugin has registered its services by now, so a team
            // access checker, when there is one, is in the registry.
            if let Some(checker) = context.get_service::<dyn temps_core::ProjectAccessChecker>() {
                context
                    .require_service::<crate::services::scoped_routes::ScopedResourceGuard>()
                    .set_access_checker(checker);
            }
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let project_service = context.require_service::<ProjectService>();
        let external_service_manager =
            context.require_service::<temps_providers::ExternalServiceManager>();
        let deployment_canceller = context.require_service::<dyn temps_core::DeploymentCanceller>();
        let deployment_container_cleaner =
            context.require_service::<dyn temps_core::DeploymentContainerCleaner>();
        let custom_domain_service = context.require_service::<CustomDomainService>();
        let audit_service = context.require_service::<dyn temps_core::AuditLogger>();
        let template_service = context.require_service::<TemplateService>();
        let config_service = context.require_service::<temps_config::ConfigService>();
        let public_hostname_resolver = context
            .get_service::<dyn temps_core::PublicHostnameResolver>()
            .unwrap_or_else(|| {
                Arc::new(temps_core::StandardHostnameResolver)
                    as Arc<dyn temps_core::PublicHostnameResolver>
            });
        let project_archive_cleaner =
            context.require_service::<dyn temps_core::ProjectArchiveCleaner>();
        let project_image_cleaner =
            context.require_service::<dyn temps_core::ProjectImageCleaner>();
        let telemetry = context
            .get_service::<dyn temps_core::telemetry::TelemetryReporter>()
            .unwrap_or_else(|| Arc::new(temps_core::telemetry::NoopTelemetryReporter));
        // Optional: team-based project access checker registered by a plugin.
        // `configure_routes` runs after all plugins have completed
        // `initialize_plugin_services`, so a checker registered by another
        // plugin is guaranteed to be present in the registry by this point.
        // When absent (plain OSS binary), project_access_guard! is a no-op.
        let project_access_checker = context.get_service::<dyn temps_core::ProjectAccessChecker>();
        let operations_state = Arc::new(crate::handlers::operations::OperationsAppState {
            operations_service: context.require_service::<OperationsService>(),
            project_access_checker: project_access_checker.clone(),
        });
        // Central sensitive-action policy (MFA step-up). Resolved here rather
        // than in `register_services` for the same reason as the access
        // checker above: `configure_routes` is the first point at which the
        // final policy implementation is guaranteed to be registered.
        let sensitive_action_authorizer =
            context.require_service::<dyn temps_core::SensitiveActionAuthorizer>();
        let ingest_setup_state = Arc::new(crate::handlers::ingest_setup::IngestSetupAppState {
            ingest_setup_service: context.require_service::<crate::services::IngestSetupService>(),
            config_service: config_service.clone(),
            project_access_checker: project_access_checker.clone(),
        });
        let container_security_state = Arc::new(
            crate::handlers::container_security::ContainerSecurityAppState {
                container_security_service: context
                    .require_service::<crate::services::container_security::ContainerSecurityService>(),
                audit_service: audit_service.clone(),
                project_access_checker: project_access_checker.clone(),
                sensitive_action_authorizer: sensitive_action_authorizer.clone(),
            },
        );
        let compose_security_state =
            Arc::new(crate::handlers::compose_security::ComposeSecurityAppState {
                compose_security_service: context
                    .require_service::<crate::services::compose_security::ComposeSecurityService>(
                ),
                audit_service: audit_service.clone(),
                approval_gate: temps_auth::ApprovalGate::from_context(context),
                project_access_checker: project_access_checker.clone(),
            });
        let identical_builds_state = Arc::new(
            crate::handlers::identical_builds::IdenticalBuildsAppState {
                identical_build_settings_service: context
                    .require_service::<crate::services::identical_builds::IdenticalBuildSettingsService>(),
                audit_service: audit_service.clone(),
                project_access_checker: project_access_checker.clone(),
            },
        );
        let app_state = Arc::new(crate::handlers::AppState {
            project_service,
            external_service_manager,
            deployment_canceller,
            deployment_container_cleaner,
            custom_domain_service,
            audit_service,
            template_service,
            config_service,
            public_hostname_resolver,
            project_archive_cleaner,
            project_image_cleaner,
            telemetry,
            project_access_checker,
            sensitive_action_authorizer,
            approval_gate: temps_auth::ApprovalGate::from_context(context),
            // Registered (possibly empty) by `register_services`, so always
            // present; plugins add their hooks to the same list.
            project_deletion_hooks: context.require_service::<temps_core::ProjectDeletionHooks>(),
        });
        let routes = crate::handlers::configure_routes()
            .with_state(app_state)
            .merge(
                crate::handlers::operations::configure_operations_routes()
                    .with_state(operations_state),
            )
            .merge(
                crate::handlers::ingest_setup::configure_ingest_setup_routes()
                    .with_state(ingest_setup_state),
            )
            .merge(
                crate::handlers::container_security::configure_container_security_routes()
                    .with_state(container_security_state),
            )
            .merge(
                crate::handlers::compose_security::configure_compose_security_routes()
                    .with_state(compose_security_state),
            )
            .merge(
                crate::handlers::identical_builds::configure_identical_builds_routes()
                    .with_state(identical_builds_state),
            );
        Some(PluginRoutes::new(routes))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(<crate::handlers::ApiDoc as OpenApiTrait>::openapi())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_projects_plugin_name() {
        let projects_plugin = ProjectsPlugin::new();
        assert_eq!(projects_plugin.name(), "projects");
    }

    #[tokio::test]
    async fn test_projects_plugin_default() {
        let projects_plugin = ProjectsPlugin;
        assert_eq!(projects_plugin.name(), "projects");
    }
}
