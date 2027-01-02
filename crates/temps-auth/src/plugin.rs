// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Auth Plugin implementation for the Temps plugin system
//!
//! This plugin provides core authentication functionality including:
//! - AuthService for user authentication and session management
//! - UserService for user management and MFA
//! - Authentication middleware and handlers
//! - User management routes (login, logout, MFA, etc.)

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    PluginContext, PluginError, PluginMiddlewareCollection, PluginRoutes,
    ServiceRegistrationContext, TempsPlugin,
};
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::{auth_service::AuthService, handlers, state::AuthState, user_service::UserService};

/// Auth Plugin for managing authentication, authorization, and user management
pub struct AuthPlugin;

impl AuthPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for AuthPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for AuthPlugin {
    fn name(&self) -> &'static str {
        "auth"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Get required dependencies from the service registry
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let audit_service = context.require_service::<dyn temps_core::AuditLogger>();
            let encryption_service = context.require_service::<temps_core::EncryptionService>();
            let cookie_crypto = context.require_service::<temps_core::CookieCrypto>();

            let permission_denial_recorder =
                crate::permission_denial_recorder::PermissionDenialRecorder::new(
                    audit_service.clone(),
                );
            context.register_service(permission_denial_recorder);

            // Require notification service
            let notification_service =
                context.require_service::<dyn temps_core::notifications::NotificationService>();

            // Create AuthService
            let auth_service = Arc::new(AuthService::new(
                db.clone(),
                notification_service.clone(),
                encryption_service.clone(),
            ));
            context.register_service(auth_service);

            // Create UserService
            let user_service = Arc::new(UserService::new(db.clone(), encryption_service.clone()));
            context.register_service(user_service.clone());

            let sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer> =
                Arc::new(crate::DefaultSensitiveActionAuthorizer::new(db.clone()));
            context.register_service(sensitive_action_authorizer);

            // Second-person approvals (ADR-136). The replay handle is filled
            // once the server has built its router; until then an approval
            // answers that it cannot run yet.
            let approval_replay = Arc::new(crate::approvals::ApprovalReplayHandle::new());
            context.register_service(approval_replay.clone());
            let approval_service = Arc::new(crate::approvals::ApprovalService::new(
                db.clone(),
                encryption_service.clone(),
                approval_replay,
            ));
            context.register_service(approval_service.clone());

            // Settles requests nobody is reading (expired, or cut off by a
            // restart) and writes decision audit events that failed the first
            // time. Three indexed statements when there is nothing to do.
            let approvals_sweep = approval_service.clone();
            let approvals_audit = audit_service.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(crate::approvals::SWEEP_INTERVAL);
                // The first tick fires at once; skip it, as start-up is busy.
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    let swept = match approvals_sweep.settle_overdue().await {
                        Ok(()) => {
                            approvals_sweep
                                .deliver_due_audits(approvals_audit.as_ref())
                                .await
                        }
                        Err(error) => Err(error),
                    };
                    if let Err(error) = swept {
                        tracing::warn!(%error, "The approvals sweep failed; it will be retried");
                    }
                }
            });
            let change_approvals: Arc<dyn temps_core::ChangeApprovals> = approval_service;
            context.register_service(change_approvals);
            context.register_service(Arc::new(crate::approvals::ApprovalSettingsService::new(
                db.clone(),
            )));

            // Create OidcService
            let oidc_service = Arc::new(crate::oidc_service::OidcService::new(
                db.clone(),
                encryption_service.clone(),
                user_service.clone(),
            ));
            context.register_service(oidc_service.clone());

            // Spawn a background sweeper for `oidc_login_states`. The
            // service has an in-line cleanup at the top of
            // `start_login`, but that only runs when a real user
            // begins a login — on an idle instance (operator
            // configured SSO but few users) or under an enumeration
            // attack (a probe spamming the start endpoint with
            // forged values), expired rows would otherwise pile up
            // until the next legitimate login. 15 minutes is well
            // under the 10-minute state TTL so we never let more
            // than a single cycle of stale rows live at once.
            let sweeper_service = oidc_service.clone();
            tokio::spawn(async move {
                let interval = std::time::Duration::from_secs(15 * 60);
                let mut ticker = tokio::time::interval(interval);
                // First tick fires immediately; skip it so we don't
                // race the service initialization that just
                // completed.
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    if let Err(e) = sweeper_service.cleanup_expired_login_states().await {
                        tracing::warn!(
                            target: "temps_auth::oidc",
                            "Periodic cleanup of oidc_login_states failed: {e}. Will retry in 15m."
                        );
                    }
                }
            });

            // End sessions nobody used for longer than the idle limit. The
            // check on each request already refuses them; this ends what
            // keeps running on behalf of a session that makes none.
            let sessions_db = db.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticker.tick().await;
                    match crate::session_idle::end_idle_sessions(sessions_db.as_ref()).await {
                        Ok(0) => {}
                        Ok(ended) => {
                            tracing::info!(sessions = ended, "Ended idle console sessions");
                        }
                        Err(error) => {
                            tracing::warn!(%error, "Could not end idle console sessions; trying again in a minute");
                        }
                    }
                }
            });

            // Resolve the telemetry reporter; default to no-op so auth never
            // hard-fails if the telemetry crate isn't registered.
            let telemetry = context
                .get_service::<dyn temps_core::telemetry::TelemetryReporter>()
                .unwrap_or_else(|| {
                    Arc::new(temps_core::telemetry::NoopTelemetryReporter)
                        as Arc<dyn temps_core::telemetry::TelemetryReporter>
                });

            // Create AuthState for handlers
            // The key `temps login` receives is issued from this state, so it
            // reads its limits from the slot startup registered.
            let auth_state = Arc::new(
                AuthState::new(
                    db.clone(),
                    audit_service.clone(),
                    encryption_service.clone(),
                    cookie_crypto.clone(),
                    notification_service.clone(),
                    telemetry,
                    oidc_service,
                )
                .with_credential_limits(
                    context.require_service::<temps_core::CredentialLimitsSlot>(),
                ),
            );
            context.register_service(auth_state);

            tracing::debug!("Auth plugin services registered successfully");
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        // Get the AuthState
        let auth_state = Arc::new(
            (*context.require_service::<AuthState>())
                .clone()
                .with_sensitive_action_authorizer(
                    context.require_service::<dyn temps_core::SensitiveActionAuthorizer>(),
                )
                .with_approval_gate(crate::approvals::ApprovalGate::from_context(context)),
        );

        let audit_service = context.require_service::<dyn temps_core::AuditLogger>();
        let approvals = context.require_service::<crate::approvals::ApprovalService>();
        // Lets an approval notice that the requester lost access to the
        // project meanwhile. Registered by the teams plugin; without it,
        // project access follows from the role alone, which is checked anyway.
        if let Some(checker) = context.get_service::<dyn temps_core::ProjectAccessChecker>() {
            approvals.set_project_access(checker);
        }
        let approvals_state = Arc::new(crate::approvals::ApprovalsState {
            approvals,
            settings: context.require_service::<crate::approvals::ApprovalSettingsService>(),
            gate: crate::approvals::ApprovalGate::from_context(context),
            audit_service,
        });

        // Use the existing configure_routes function which includes all endpoints
        let auth_routes = handlers::configure_routes()
            .merge(crate::oidc_handler::configure_oidc_routes())
            .with_state(auth_state)
            .merge(crate::approvals::configure_routes().with_state(approvals_state));
        Some(PluginRoutes::new(temps_authz::never_for_plugins(
            auth_routes,
            "Sign-in, sessions and accounts",
        )))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        // We need to merge both AuthApiDoc and UserApiDoc
        // For now, let's create a combined schema manually
        use utoipa::openapi::tag::TagBuilder;
        use utoipa::openapi::*;

        let auth_schema = <handlers::AuthApiDoc as OpenApiTrait>::openapi();
        let user_schema = <handlers::UserApiDoc as OpenApiTrait>::openapi();
        let oidc_schema = <crate::oidc_handler::OidcApiDoc as OpenApiTrait>::openapi();
        let approvals_schema = <crate::approvals::ApprovalsApiDoc as OpenApiTrait>::openapi();

        // Create a new combined OpenAPI schema
        let mut combined = OpenApiBuilder::new()
            .info(
                InfoBuilder::new()
                    .title("Authentication & User Management API")
                    .description(Some(
                        "Complete API for authentication, authorization, and user management. \
                        Includes login/logout, MFA, user CRUD operations, role management, \
                        password reset, and email verification.",
                    ))
                    .version("1.0.0")
                    .build(),
            )
            .build();

        // Merge paths from both schemas
        for (path, path_item) in auth_schema.paths.paths {
            combined.paths.paths.insert(path, path_item);
        }
        for (path, path_item) in user_schema.paths.paths {
            combined.paths.paths.insert(path, path_item);
        }
        for (path, path_item) in oidc_schema.paths.paths {
            combined.paths.paths.insert(path, path_item);
        }
        for (path, path_item) in approvals_schema.paths.paths {
            combined.paths.paths.insert(path, path_item);
        }

        // Merge components from auth, user, and OIDC schemas.
        let mut merged_components = ComponentsBuilder::new();
        for schema_source in [
            auth_schema.components.as_ref(),
            user_schema.components.as_ref(),
            oidc_schema.components.as_ref(),
            approvals_schema.components.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            for (name, schema) in &schema_source.schemas {
                merged_components = merged_components.schema(name.clone(), schema.clone());
            }
        }
        combined.components = Some(merged_components.build());

        // Add tags
        combined.tags = Some(vec![
            TagBuilder::new()
                .name("Authentication")
                .description(Some("Authentication and authorization endpoints"))
                .build(),
            TagBuilder::new()
                .name("Users")
                .description(Some("User management endpoints"))
                .build(),
            TagBuilder::new()
                .name("Approvals")
                .description(Some("Second-person approval of sensitive changes"))
                .build(),
        ]);

        Some(combined)
    }

    fn configure_middleware(&self, context: &PluginContext) -> Option<PluginMiddlewareCollection> {
        let mut middleware_collection = PluginMiddlewareCollection::new();

        // Get the AuthState from the plugin context (same as in configure_routes)
        let auth_service = context.require_service::<AuthService>();
        let user_service = context.require_service::<UserService>();
        let cookie_crypto = context.require_service::<temps_core::CookieCrypto>();
        let api_key_service = context.require_service::<crate::apikey_service::ApiKeyService>();
        let db = context.require_service::<sea_orm::DatabaseConnection>();
        let permission_denial_recorder =
            context
                .require_service::<crate::permission_denial_recorder::PermissionDenialRecorder>();

        // Request-metadata middleware (runs on BOTH admin and public routers
        // because public ingest endpoints — session-replay init, analytics
        // events — still need `Extension<RequestMetadata>`).
        let request_metadata_middleware =
            temps_core::RequestMetadataMiddleware::new(cookie_crypto.clone());
        middleware_collection.add_temps_middleware(Arc::new(request_metadata_middleware));

        // Auth middleware (admin router only — public routes authenticate
        // themselves via API key / DSN / host lookups inside their handlers).
        let auth_middleware = crate::temps_middleware::AuthMiddleware::new(
            api_key_service,
            auth_service,
            user_service,
            cookie_crypto,
            db,
            permission_denial_recorder,
        );
        middleware_collection.add_temps_middleware(Arc::new(auth_middleware));

        Some(middleware_collection)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_auth_plugin_name() {
        let auth_plugin = AuthPlugin::new();
        assert_eq!(auth_plugin.name(), "auth");
    }

    #[tokio::test]
    async fn test_auth_plugin_default() {
        let auth_plugin = AuthPlugin;
        assert_eq!(auth_plugin.name(), "auth");
    }

    /// Temps Cloud ends sign-ins through the registered service, and the
    /// sign-in routes have to notice: both must be the same instance.
    #[tokio::test]
    async fn the_sign_in_routes_use_the_registered_oidc_service() {
        use crate::http_test_support::{NoopAudit, NoopNotifications};
        let context = ServiceRegistrationContext::new();
        context.register_service(Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        ));
        context.register_service(Arc::new(NoopAudit) as Arc<dyn temps_core::AuditLogger>);
        context.register_service(Arc::new(temps_core::EncryptionService::new_from_password(
            "auth-plugin-test",
        )));
        context.register_service(Arc::new(temps_core::CookieCrypto::from_bytes(&[9; 32])));
        context
            .register_service(Arc::new(NoopNotifications)
                as Arc<dyn temps_core::notifications::NotificationService>);
        context.register_service(Arc::new(temps_core::CredentialLimitsSlot::default()));

        AuthPlugin::new()
            .register_services(&context)
            .await
            .expect("registration must succeed");

        assert!(Arc::ptr_eq(
            &context.require_service::<crate::oidc_service::OidcService>(),
            &context.require_service::<AuthState>().oidc_service,
        ));
    }

    /// The plugin publishes one document merged from several, a whole path
    /// at a time, so a method can be routed and still go missing from the
    /// spec the API clients are generated from.
    #[test]
    fn published_spec_lists_every_second_factor_operation() {
        let spec = AuthPlugin::new()
            .openapi_schema()
            .expect("the auth plugin publishes an OpenAPI document");
        let spec = serde_json::to_value(&spec).expect("the document serializes");

        let expected = [
            ("/users/me/mfa", "get", "get_mfa_status"),
            ("/users/me/mfa", "delete", "disable_mfa"),
            ("/users/me/mfa/setup", "post", "setup_mfa"),
            ("/users/me/mfa/verify", "post", "verify_and_enable_mfa"),
            ("/users/me/mfa/totp", "delete", "remove_authenticator_app"),
            ("/users/me/mfa/passkeys", "get", "list_passkeys"),
            ("/users/me/mfa/passkeys", "post", "register_passkey"),
            (
                "/users/me/mfa/passkeys/options",
                "post",
                "start_passkey_registration",
            ),
            (
                "/users/me/mfa/passkeys/{passkey_id}",
                "patch",
                "rename_passkey",
            ),
            (
                "/users/me/mfa/passkeys/{passkey_id}",
                "delete",
                "remove_passkey",
            ),
            ("/auth/verify-mfa/methods", "get", "mfa_challenge_methods"),
            (
                "/auth/verify-mfa/passkey/options",
                "post",
                "start_mfa_challenge_passkey",
            ),
            (
                "/auth/verify-mfa/passkey",
                "post",
                "verify_mfa_challenge_passkey",
            ),
            (
                "/auth/step-up/passkey/options",
                "post",
                "start_step_up_passkey",
            ),
            ("/auth/step-up/passkey", "post", "verify_step_up_passkey"),
        ];
        for (path, method, operation_id) in expected {
            assert_eq!(
                spec["paths"][path][method]["operationId"], operation_id,
                "{method} {path} is missing from the published spec"
            );
        }
    }
}
