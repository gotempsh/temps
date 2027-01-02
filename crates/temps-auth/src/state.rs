// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::{
    apikey_service::ApiKeyService, auth_service::AuthService,
    deployment_token_service::DeploymentTokenValidationService, user_service::UserService,
};
use sea_orm::DatabaseConnection;
use std::sync::Arc;
use temps_core::notifications::DynNotificationService;
use temps_core::{CookieCrypto, EncryptionService};

/// Application state containing all authentication services for Axum
#[derive(Clone)]
pub struct AuthState {
    /// Database connection
    pub db: Arc<DatabaseConnection>,
    /// Authentication service
    pub auth_service: Arc<AuthService>,
    /// Encryption service
    pub encryption_service: Arc<EncryptionService>,
    /// Audit service
    pub audit_service: Arc<dyn temps_core::AuditLogger>,
    /// Api
    pub api_key_service: Arc<ApiKeyService>,
    /// CLI device login state changes
    pub cli_device_service: Arc<crate::cli_device_service::CliDeviceService>,
    /// User service
    pub user_service: Arc<UserService>,
    /// Passkeys as a second factor
    pub passkey_service: Arc<crate::passkey_service::PasskeyService>,
    /// Session-scoped sensitive-action verification service
    pub step_up_service: Arc<crate::StepUpService>,
    /// Final sensitive-action policy used by every auth-owned credential path.
    pub sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    /// Holds account and sign-in changes for a second person while approvals
    /// are on (ADR-136).
    pub approval_gate: crate::ApprovalGate,
    /// Per-session limiter layered on top of the route's IP limiter.
    pub step_up_rate_limiter: crate::rate_limit::AuthRateLimiter,
    /// Cookie crypto service
    pub cookie_crypto: Arc<CookieCrypto>,
    /// Deployment token validation service
    pub deployment_token_service: Arc<DeploymentTokenValidationService>,
    /// OIDC SSO service
    pub oidc_service: Arc<crate::oidc_service::OidcService>,
    /// Anonymous product telemetry reporter
    pub telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
}

impl AuthState {
    /// Hold the keys this state issues (the one `temps login` receives) to
    /// what `provider` returns. Without it the default limits apply.
    pub fn with_credential_limits(
        mut self,
        provider: Arc<dyn temps_core::CredentialLimitsProvider>,
    ) -> Self {
        self.api_key_service =
            Arc::new(ApiKeyService::new(self.db.clone()).with_credential_limits(provider));
        self
    }

    /// Whether `user_id` holds an administrator role, for the audit row of a
    /// sign-in or of a change to the account. `None`, logged, when it cannot
    /// be read: the operation goes ahead and the row says nothing about it.
    /// A deleted account keeps its roles, so this also answers for one.
    pub(crate) async fn is_administrator_for_audit(&self, user_id: i32) -> Option<bool> {
        match self.user_service.holds_administrator_role(user_id).await {
            Ok(administrator) => Some(administrator),
            Err(error) => {
                tracing::warn!(
                    user_id,
                    error = %error,
                    "could not record whether an audited account is an administrator's"
                );
                None
            }
        }
    }

    /// Create new AuthState with all services.
    ///
    /// `oidc_service` is the instance the plugin registers, not one of its
    /// own: Temps Cloud changes and ends sign-ins through the registered one,
    /// and the routes only learn of it through state both share.
    pub fn new(
        db: Arc<DatabaseConnection>,
        audit_service: Arc<dyn temps_core::AuditLogger>,
        encryption_service: Arc<EncryptionService>,
        cookie_crypto: Arc<CookieCrypto>,
        notification_service: DynNotificationService,
        telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
        oidc_service: Arc<crate::oidc_service::OidcService>,
    ) -> Self {
        let auth_service = Arc::new(AuthService::new(
            db.clone(),
            notification_service,
            encryption_service.clone(),
        ));
        let api_key_service = Arc::new(ApiKeyService::new(db.clone()));
        let cli_device_service =
            Arc::new(crate::cli_device_service::CliDeviceService::new(db.clone()));
        let user_service = Arc::new(UserService::new(db.clone(), encryption_service.clone()));
        let passkey_service = Arc::new(crate::passkey_service::PasskeyService::new(
            db.clone(),
            user_service.clone(),
        ));
        let step_up_service = Arc::new(crate::StepUpService::new(db.clone(), user_service.clone()));
        let sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer> =
            Arc::new(crate::DefaultSensitiveActionAuthorizer::new(db.clone()));
        // Records nothing until the plugin supplies the registered service:
        // while approvals are off that is never asked for.
        let approval_gate = crate::ApprovalGate::new(
            sensitive_action_authorizer.clone(),
            Arc::new(temps_core::NoChangeApprovals),
            audit_service.clone(),
        );
        let deployment_token_service = Arc::new(DeploymentTokenValidationService::new(db.clone()));
        Self {
            db,
            auth_service,
            audit_service,
            api_key_service,
            cli_device_service,
            encryption_service,
            user_service,
            passkey_service,
            step_up_service,
            sensitive_action_authorizer,
            approval_gate,
            step_up_rate_limiter: crate::rate_limit::AuthRateLimiter::new(
                crate::rate_limit::AuthRateLimitConfig::default(),
            ),
            cookie_crypto,
            deployment_token_service,
            oidc_service,
            telemetry,
        }
    }

    /// Replace the default policy after every plugin has registered services.
    /// This keeps handler state aligned with the final registry override.
    pub fn with_sensitive_action_authorizer(
        mut self,
        sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    ) -> Self {
        self.approval_gate = self
            .approval_gate
            .with_authorizer(sensitive_action_authorizer.clone());
        self.sensitive_action_authorizer = sensitive_action_authorizer;
        self
    }

    /// Hold account and sign-in changes through `approval_gate`.
    pub fn with_approval_gate(mut self, approval_gate: crate::ApprovalGate) -> Self {
        self.approval_gate = approval_gate;
        self
    }
}
