// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};

use temps_cloud_client::CloudLink;
use temps_config::ConfigService;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use utoipa::{openapi::OpenApi, OpenApi as _};

use crate::{cloud_routes, CloudApiDoc, CloudService};

pub struct CloudPlugin {
    data_dir: PathBuf,
    agent_version: String,
    allow_loopback_development: bool,
}

impl CloudPlugin {
    pub fn new(data_dir: PathBuf, agent_version: impl Into<String>) -> Self {
        Self {
            data_dir,
            agent_version: agent_version.into(),
            allow_loopback_development: false,
        }
    }

    /// Explicit CLI/development configuration. No ambient environment value
    /// may weaken managed-backend URL validation.
    pub fn new_for_loopback_development(
        data_dir: PathBuf,
        agent_version: impl Into<String>,
    ) -> Self {
        Self {
            data_dir,
            agent_version: agent_version.into(),
            allow_loopback_development: true,
        }
    }
}

impl TempsPlugin for CloudPlugin {
    fn name(&self) -> &'static str {
        "cloud"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let config = context.require_service::<ConfigService>();
            let encryption = context.require_service::<temps_core::EncryptionService>();
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let stateless = config.is_stateless_installation().await.map_err(|error| {
                PluginError::PluginRegistrationFailed {
                    plugin_name: "cloud".to_string(),
                    error: error.to_string(),
                }
            })?;
            // The start judged the key before any plugin was registered.
            let key_is_recorded =
                temps_config::installation_key_is_recorded(db.as_ref(), &encryption)
                    .await
                    .map_err(|error| PluginError::PluginRegistrationFailed {
                        plugin_name: "cloud".to_string(),
                        error: format!(
                            "could not read whether the encryption key is recorded: {error}"
                        ),
                    })?;
            let link = if stateless {
                Arc::new(
                    CloudLink::load_encrypted_postgres(
                        self.data_dir.clone(),
                        self.agent_version.clone(),
                        encryption.clone(),
                        db.clone(),
                        config.get_server_config().database_url.clone(),
                        self.allow_loopback_development,
                    )
                    .await
                    .map_err(|error| {
                        PluginError::PluginRegistrationFailed {
                            plugin_name: "cloud".to_string(),
                            error: format!(
                                "stateless Cloud link state initialization failed: {error}"
                            ),
                        }
                    })?,
                )
            } else if self.allow_loopback_development {
                Arc::new(CloudLink::load_encrypted_for_loopback_development(
                    self.data_dir.clone(),
                    self.agent_version.clone(),
                    encryption.clone(),
                    key_is_recorded,
                ))
            } else {
                Arc::new(CloudLink::load_encrypted(
                    self.data_dir.clone(),
                    self.agent_version.clone(),
                    encryption.clone(),
                    key_is_recorded,
                ))
            };
            let service = Arc::new(CloudService::new(
                link.clone(),
                config,
                db,
                encryption.clone(),
                self.allow_loopback_development,
            ));
            // ADR-102: worker jobs get credentials Cloud scopes for them.
            let scoped_credentials: Arc<dyn temps_core::ManagedBackupScopedCredentials> =
                Arc::new(crate::CloudScopedCredentialMinter::new(link.clone()));
            context.register_service(scoped_credentials);
            context.register_service(link);
            context.register_service(service);
            // ADR-045 §3: the console router does not exist yet at this point
            // of startup, so register an empty dispatch slot the host process
            // fills once it has assembled the router (see `temps-cli`'s
            // console startup). The worker reads the slot per request.
            context.register_service(Arc::new(temps_cloud_client::ConsoleDispatchSlot::new()));
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let service = context.require_service::<CloudService>();
            // The backup plugin is optional; without it the Cloud settings
            // page simply has no schedule to show (ADR-044).
            match context.get_service::<dyn temps_core::ManagedBackupScheduleProvisioner>() {
                Some(provisioner) => service.set_schedule_provisioner(provisioner),
                None => tracing::info!(
                    "backup plugin not registered; Temps Cloud managed backup schedules unavailable"
                ),
            }
            // ADR-045 §4: hand over the auth plugin's `OidcService` so this
            // plugin can provision/revoke the managed console-access
            // provider. `get_service`, not `require_service`: a build with
            // no auth plugin has no console to authenticate into, and must
            // still start (`apply_console_oidc_config`/
            // `revoke_console_oidc_provider` degrade to a logged no-op).
            match context.get_service::<temps_auth::oidc_service::OidcService>() {
                Some(oidc_service) => service.set_oidc_service(oidc_service),
                None => tracing::info!(
                    "auth plugin's OidcService not registered; Temps Cloud console access has \
                     no managed OIDC provider to provision"
                ),
            }
            // ADR-094: independent of the link's health, so Cloud sessions
            // stay bounded even when initialization reports a problem.
            service.start_console_session_checker();
            if cloud_initialization_succeeded(service.initialize().await) {
                service.start_backup_mirror(
                    context.require_service::<sea_orm::DatabaseConnection>(),
                    context.require_service::<temps_core::EncryptionService>(),
                );
                service.start_backup_credential_rotation();
                service.start_heartbeat_sender();
                service.start_console_proxy_worker(
                    context
                        .require_service::<temps_cloud_client::ConsoleDispatchSlot>()
                        .as_ref()
                        .clone(),
                    context.require_service::<dyn temps_core::AuditLogger>(),
                );
                service.start_backup_lifecycle_notify(
                    context.require_service::<dyn temps_core::JobQueue>(),
                );
            }
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        Some(PluginRoutes::new(cloud_routes(
            context.require_service::<CloudService>(),
            context.require_service::<dyn temps_core::AuditLogger>(),
            temps_auth::ApprovalGate::from_context(context),
            context.require_service::<dyn temps_core::security_events::CloudSecurityDestination>(),
            // ADR-042 P3, and deliberately `get_service`: a build with no OTel
            // plugin, or an instance with no local span source, has nothing to
            // activate and must still be able to enroll. `require_service` here
            // would turn "no telemetry history to ship" into a startup failure.
            context.get_service::<dyn temps_core::CloudTelemetryActivationTrigger>(),
        )))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(CloudApiDoc::openapi())
    }
}

fn cloud_initialization_succeeded(result: Result<(), crate::CloudServiceError>) -> bool {
    match result {
        Ok(()) => true,
        Err(error) => {
            tracing::error!(%error, "Optional Cloud integration failed to initialize; console startup will continue");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_initialization_failure_does_not_become_a_plugin_failure() {
        let initialized =
            cloud_initialization_succeeded(Err(crate::CloudServiceError::InvalidBackend {
                reason: "invalid test backend".to_string(),
            }));

        assert!(!initialized);
    }
}
