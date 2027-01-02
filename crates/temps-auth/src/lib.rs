// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests read fixture configuration (database/service URLs) from the environment"
    )
)]
mod ai_harness;
mod apikey_handler;
mod apikey_handler_types;
mod apikey_plugin;
mod apikey_service;
mod apikey_types;
pub mod approvals;
mod audit;
mod auth_cookies;
mod auth_service;
mod avatar;
mod awaited_second_factor_rule;
mod caller_refresh;
pub mod cli_auth_handler;
pub mod cli_device_handler;
mod cli_device_service;
mod deployment_token_service;
mod email_templates;
mod handler_task;
pub mod handlers;
#[cfg(test)]
mod http_test_support;
pub mod ingress_grants;
mod last_used_throttle;
mod login_guard;
mod mfa_guard;
mod middleware;
/// Public so other plugins (e.g. `temps-cloud`'s managed console-access
/// provider, ADR-045 §4) can hold an `Arc<OidcService>` and reuse the same
/// provider provisioning/role-resolution logic instead of a parallel SSO
/// stack.
pub mod oidc_errors;
mod oidc_handler;
pub mod oidc_service;
mod oidc_types;
/// Public so every crate that stores a password (environment and sandbox
/// preview passwords) hashes it in the same bounded slots as sign-in does.
pub mod password_hashing;
mod permission_denial_recorder;
mod plugin;
pub mod plugin_page;
pub mod rate_limit;
pub mod sensitive_action;
mod session_handler;
mod session_idle;
mod sso_audit;
mod sso_link_handler;
mod sso_mfa_enrollment;
mod sso_role_elevation_handler;
pub mod state;
mod temps_middleware;
#[cfg(test)]
mod test_locks;
mod types;
mod user_read_handler;
mod user_service;

pub use middleware::*;
pub use temps_core::resolve_client_ip;

pub use approvals::{
    approval_required_problem, ApprovalGate, ApprovalReplayHandle, ApprovalService,
    ApprovalSettingsService, ApprovalSubmission, HeldJson, HeldTarget, RequestAuthority,
};
pub use sensitive_action::{
    require_sensitive_action, DefaultSensitiveActionAuthorizer, StepUpError, StepUpService,
    STEP_UP_TTL_MINUTES,
};
pub use session_idle::{session_not_idle, session_not_idle_sql};
pub use state::*;

// Authorization primitives live in `temps-authz`; re-exported so existing
// `temps_auth::...` paths keep working.
pub use temps_authz::*;

// Export plugins
pub use apikey_plugin::ApiKeyPlugin;
pub use plugin::AuthPlugin;

// Export services
pub use apikey_service::{
    cap_api_key_grant, credential_limits_problem, current_owner_role, AgentKeyChangeListener,
    AgentKeyCutError, AgentKeyCutFuture, ApiKeyService, ApiKeyServiceError, CreateApiKeyRequest,
    CreateApiKeyResponse, KeyCaller, UpdateApiKeyRequest, AGENT_KEY_MAX_DAYS, AGENT_KEY_PREFIX,
};
pub use auth_service::{validate_password_complexity, AuthService, VerifiedSession};
pub use caller_refresh::{refresh_caller, CallerRefreshError};
pub use deployment_token_service::{
    DeploymentTokenValidationError, DeploymentTokenValidationService, ValidatedDeploymentToken,
};
pub use handler_task::run_to_completion;
pub use user_service::{
    clear_mfa_enrollment, current_session_role, ClearedMfaEnrollment, UserService,
};

// Export TempsMiddleware implementation
pub use temps_middleware::AuthMiddleware;
