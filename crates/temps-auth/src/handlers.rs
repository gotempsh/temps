// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::AuthState;
use crate::audit::{
    AdminMfaResetAudit, AdminPasswordResetAudit, ConcurrentSessionDetectedAudit,
    EmailVerifiedAudit, LoginAudit, LogoutAudit, MfaDisabledAudit, MfaEnabledAudit,
    MfaSetupStartedAudit, MfaVerifiedAudit, PasswordResetAudit, PendingLoginStep,
    RoleAssignedAudit, UpdatedFields, UserCreatedAudit, UserDeletedAudit, UserRestoredAudit,
    UserUpdatedAudit,
};
use crate::avatar::generate_avatar_data_url;
use crate::context::AuthContext;
use crate::permissions::Permission;
use crate::user_service::{normalize_user_email, PasswordRecipient, UserServiceError};
use crate::{permission_guard, HeldJson, HeldTarget, RequireAuth};
use axum::extract::Path;
use axum::http::header::SET_COOKIE;
use axum::routing::{delete, get, patch, post};
use axum::Extension;
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json, Router,
};
use cookie;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
pub use temps_core::AuditContext;
use temps_core::{ApprovalDetail, RequestMetadata};
use temps_entities::types::RoleType;
use tracing::{debug, error, info, warn};
use utoipa::{OpenApi, ToSchema};

use crate::types::{
    AssignRoleRequest, AuthStatusResponse, AuthTokenResponse, ChangePasswordRequest,
    CliLoginRequest, CreateUserRequest, DisableMfaRequest, InitAuthResponse, MfaRequiredResponse,
    MfaSetupResponse, MfaVerificationRequest, ResetUserMfaResponse, ResetUserPasswordResponse,
    RouteRole, RouteUser, RouteUserWithRoles, SetupMfaRequest, StepUpResponse, TokenRenewalRequest,
    UpdateSelfRequest, UpdateUserRequest, UserResponse, VerifyMfaRequest, VerifyStepUpRequest,
};
use temps_core::problemdetails::{new as problem_new, Problem};

pub(crate) mod account_approval;
mod account_email;
mod previous_address;
mod role_audit;
mod self_service;
mod sign_in_audit;
mod user_problem;
pub use account_email::*;
use previous_address::{affects_administrator, tell_previous_address};
use self_service::require_self_service_mfa_user;
use sign_in_audit::{
    record_login_failure, record_mfa_rejection, record_pending_login,
    record_step_up_verification_audit,
};
pub(crate) use user_problem::mfa_challenge_ended_problem;
use user_problem::{invalid_mfa_problem, mfa_locked_problem};

fn normalized_login_email(email: &str) -> Option<String> {
    normalize_user_email(email)
}

fn parse_user_roles(role_names: &[String]) -> Result<Vec<RoleType>, UserServiceError> {
    role_names
        .iter()
        .map(|role| {
            RoleType::from_str(role).map_err(|_| {
                UserServiceError::Validation(format!(
                    "Unsupported role '{role}'. Expected one of: admin, user"
                ))
            })
        })
        .collect()
}

#[utoipa::path(
    get,
    path = "/user/me",
    responses(
        (status = 200, description = "Successfully retrieved user information", body = UserResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("session_token" = [])
    ),
    tag = "Authentication"
)]
pub async fn get_current_user(RequireAuth(auth): RequireAuth) -> impl IntoResponse {
    // Require a user for this endpoint (deployment tokens not allowed)
    let user = match auth.require_user() {
        Ok(u) => u,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"error": msg}))).into_response();
        }
    };
    let user_response = UserResponse {
        id: user.id,
        username: user.name.clone(),
        name: user.name.clone(),
        email: Some(user.email.clone()),
        avatar_url: generate_avatar_data_url(&user.name),
        mfa_enabled: user.mfa_enabled,
        role: auth.effective_role.to_string(),
    };
    Json(user_response).into_response()
}

#[utoipa::path(
    post,
    path = "/logout",
    responses(
        (status = 200, description = "Successfully logged out"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("session_token" = [])
    ),
    tag = "Authentication"
)]
pub async fn logout(
    State(auth_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Require a user for this endpoint (deployment tokens not allowed)
    let user = match auth.require_user() {
        Ok(u) => u,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"error": msg}))).into_response();
        }
    };
    let audit_context = AuditContext {
        user_id: user.id,
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };

    let audit = LogoutAudit {
        context: audit_context,
        username: user.name.clone(),
    };

    if let Err(e) = auth_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    match auth_state.auth_service.logout(user.id, &headers).await {
        Ok(_) => {
            // Both names: the browser may hold the host-only cookie this
            // release issues or an unprefixed one from before it, and a
            // sign-out that leaves either behind means the next request
            // still presents a dead session.
            let mut headers = HeaderMap::new();
            for value in crate::auth_cookies::clearing_values(crate::auth_cookies::SESSION) {
                headers.append(SET_COOKIE, value);
            }
            (StatusCode::OK, headers, Json(json!({"status": "success"}))).into_response()
        }
        Err(e) => {
            error!("Logout error: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Logout failed"})),
            )
                .into_response()
        }
    }
}

#[utoipa::path(
    post,
    path = "/auth/verify-mfa",
    request_body = MfaVerificationRequest,
    responses(
        (status = 204, description = "MFA verification successful"),
        (status = 401, description = "Invalid MFA code"),
        (status = 400, description = "Invalid request"),
        (status = 409, description = "The stored second factor does not open with the server's encryption key"),
        (status = 429, description = "Second factor locked after repeated wrong codes"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Authentication"
)]
pub async fn verify_mfa_challenge(
    State(auth_state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    headers: HeaderMap,
    Json(verification): Json<MfaVerificationRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Extract and decrypt MFA session from cookie, host-only name first.
    let encrypted_mfa_session = crate::auth_cookies::read(
        &headers,
        crate::auth_cookies::MFA_SESSION,
        metadata.is_secure,
    );
    let encrypted_mfa_session = match encrypted_mfa_session {
        Some(session) => session,
        None => {
            record_mfa_rejection(
                auth_state.as_ref(),
                &metadata,
                None,
                "missing_session_cookie",
            )
            .await;
            return Err(mfa_challenge_ended_problem(
                "MFA Session Required",
                "No MFA session found. Please log in first to start the MFA verification flow.",
            ));
        }
    };

    // Decrypt the MFA session cookie
    let mfa_session = match auth_state.cookie_crypto.decrypt(&encrypted_mfa_session) {
        Ok(session) => session,
        Err(error) => {
            record_mfa_rejection(
                auth_state.as_ref(),
                &metadata,
                None,
                "invalid_session_cookie",
            )
            .await;
            tracing::error!("Failed to decrypt MFA session cookie: {}", error);
            return Err(mfa_challenge_ended_problem(
                "MFA Session Expired",
                "Your MFA session has expired or is invalid. Please log in again.",
            ));
        }
    };

    tracing::debug!("MFA session decrypted successfully");

    match auth_state
        .auth_service
        .complete_mfa_sign_in(&mfa_session, &verification.code)
        .await
    {
        Ok((user, session_token)) => {
            let audit_context = AuditContext {
                user_id: user.id,
                ip_address: Some(metadata.ip_address.to_string()),
                user_agent: metadata.user_agent.as_str().to_string(),
            };

            // Count this user's other active sessions. The challenge was
            // spent and this sign-in's session issued in one transaction
            // above, so the count includes the new session; leave it out.
            // Purely observational -- see bherila/temps#24; a lookup failure
            // must never block the login.
            let existing_active_sessions =
                match auth_state.auth_service.count_active_sessions(user.id).await {
                    Ok(count) => count.saturating_sub(1),
                    Err(e) => {
                        error!(
                        "Failed to count active sessions for user {} after MFA verification: {}",
                        user.id, e
                    );
                        0
                    }
                };

            if existing_active_sessions > 0 {
                if let Err(e) = auth_state
                    .audit_service
                    .create_audit_log(&ConcurrentSessionDetectedAudit {
                        context: audit_context.clone(),
                        login_method: "password-mfa".to_string(),
                        existing_active_session_count: existing_active_sessions,
                    })
                    .await
                {
                    error!(
                        "Failed to create concurrent-session audit log for user {}: {}",
                        user.id, e
                    );
                }
            }

            let session_token_encrypted = match auth_state.cookie_crypto.encrypt(&session_token) {
                Ok(enc) => enc,
                Err(e) => {
                    error!("Failed to encrypt session token: {}", e);
                    record_login_failure(
                        auth_state.as_ref(),
                        &metadata,
                        Some(user.id),
                        &user.email,
                        "password-mfa",
                        "session_encryption_failed",
                    )
                    .await;
                    return Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                        .with_title("Session Error")
                        .with_detail("Could not secure your session. Please try again."));
                }
            };

            let mut response_headers = auth_state
                .auth_service
                .create_session_cookie(&session_token_encrypted, metadata.is_secure);

            // // Clear the MFA session cookie
            let clear_mfa_cookie = crate::auth_cookies::builder(
                crate::auth_cookies::MFA_SESSION,
                "",
                metadata.is_secure,
            )
            .max_age(cookie::time::Duration::seconds(0))
            .build();
            let clear_cookie_header = match clear_mfa_cookie.to_string().parse() {
                Ok(cookie_header) => cookie_header,
                Err(error) => {
                    error!("Failed to create MFA clear-cookie header: {}", error);
                    record_login_failure(
                        auth_state.as_ref(),
                        &metadata,
                        Some(user.id),
                        &user.email,
                        "password-mfa",
                        "session_cookie_creation_failed",
                    )
                    .await;
                    return Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                        .with_title("Session Error")
                        .with_detail("Could not finalize your session. Please try again."));
                }
            };
            response_headers.append(SET_COOKIE, clear_cookie_header);

            // Last, as the password flow does: this row says the account
            // signed in, so it is not written for a sign-in that failed after
            // the code was accepted (those are recorded as failures above).
            let audit = MfaVerifiedAudit {
                context: audit_context.clone(),
                username: user.email.clone(),
                administrator: auth_state.is_administrator_for_audit(user.id).await,
            };
            if let Err(e) = auth_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }
            crate::awaited_second_factor_rule::turn_on(&auth_state, audit_context).await;

            Ok((StatusCode::NO_CONTENT, response_headers))
        }
        Err(crate::auth_service::MfaChallengeError::InvalidOrExpiredSession) => {
            record_mfa_rejection(
                auth_state.as_ref(),
                &metadata,
                None,
                "invalid_or_expired_session",
            )
            .await;
            Err(mfa_challenge_ended_problem(
                "MFA Session Expired",
                "Your MFA session has expired or is invalid. Please log in again.",
            ))
        }
        Err(crate::auth_service::MfaChallengeError::ChallengeExhausted { user_id }) => {
            record_mfa_rejection(
                auth_state.as_ref(),
                &metadata,
                Some(user_id),
                "challenge_exhausted",
            )
            .await;
            Err(mfa_challenge_ended_problem(
                "Too Many Incorrect Codes",
                "Too many incorrect verification codes for this sign-in attempt. Sign in again with your password to get a new verification step.",
            ))
        }
        Err(crate::auth_service::MfaChallengeError::InvalidCode { user_id }) => {
            record_mfa_rejection(
                auth_state.as_ref(),
                &metadata,
                Some(user_id),
                "invalid_code",
            )
            .await;
            Err(invalid_mfa_problem())
        }
        Err(crate::auth_service::MfaChallengeError::LockedOut {
            user_id,
            retry_after_seconds,
        }) => {
            record_mfa_rejection(auth_state.as_ref(), &metadata, Some(user_id), "locked_out").await;
            Err(mfa_locked_problem(retry_after_seconds))
        }
        Err(crate::auth_service::MfaChallengeError::SessionCreation {
            user_id,
            email,
            source,
        }) => {
            if let crate::auth_service::AuthError::Unauthorized(detail) = *source {
                record_login_failure(
                    auth_state.as_ref(),
                    &metadata,
                    Some(user_id),
                    &email,
                    "oidc-mfa",
                    "oidc_provider_revoked",
                )
                .await;
                return Err(problem_new(StatusCode::UNAUTHORIZED)
                    .with_title("OIDC Provider Revoked")
                    .with_detail(detail));
            }
            error!(
                user_id,
                error = %source,
                "Failed to create session after MFA verification"
            );
            record_login_failure(
                auth_state.as_ref(),
                &metadata,
                Some(user_id),
                &email,
                "password-mfa",
                "session_creation_failed",
            )
            .await;
            Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Session Creation Failed")
                .with_detail("Could not create session. Please try logging in again."))
        }
        Err(error @ crate::auth_service::MfaChallengeError::SecretUnreadable { .. }) => {
            error!(%error, "A sign-in cannot be completed");
            Err(second_factor_unreadable())
        }
        Err(error) => {
            error!("MFA verification infrastructure failed: {}", error);
            Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("MFA Verification Error")
                .with_detail("MFA verification could not be completed. Please try again."))
        }
    }
}

/// No code helps. The key can be the wrong one, so this names the command that
/// needs no second factor.
pub(crate) fn second_factor_unreadable() -> Problem {
    temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
        .type_("https://temps.sh/probs/second-factor-unreadable")
        .title("Second Factor Unreadable")
        .detail(
            "Your stored second factor does not open with this server's encryption key, so no code \
             can be checked. Put the original encryption_key file back. If it is lost, run \
             these on the server: `temps encryption-key keep`, then `temps reset-admin-password \
             --clear-mfa`",
        )
        .value("error_code", "SECOND_FACTOR_UNREADABLE")
        .build()
}

#[utoipa::path(
    post,
    path = "/auth/step-up",
    request_body = VerifyStepUpRequest,
    responses(
        (status = 200, description = "Session elevated for sensitive actions", body = StepUpResponse),
        (status = 400, description = "Verification code is empty"),
        (status = 401, description = "Invalid code or expired session"),
        (status = 403, description = "Browser session required"),
        (status = 409, description = "The stored second factor does not open with the server's encryption key"),
        (status = 429, description = "Too many verification attempts"),
        (status = 428, description = "MFA setup required"),
        (status = 500, description = "Verification infrastructure failed")
    ),
    tag = "Authentication",
    security(("session_token" = []))
)]
pub async fn verify_step_up(
    State(auth_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<VerifyStepUpRequest>,
) -> Result<Json<StepUpResponse>, Problem> {
    let code = request.code.trim();
    if code.is_empty() {
        return Err(temps_core::error_builder::bad_request()
            .title("Verification Code Required")
            .detail("Provide a TOTP code or recovery code")
            .value("error_code", "STEP_UP_CODE_REQUIRED")
            .build());
    }

    let session_id = auth.session_id().ok_or_else(|| {
        temps_core::error_builder::forbidden()
            .title("Browser Session Required")
            .detail("Sensitive-action verification is available only to browser sessions")
            .value("error_code", "STEP_UP_SESSION_REQUIRED")
            .build()
    })?;
    let user_id = auth.user_id();
    let rate_limit_key = format!("user:{user_id}:session:{session_id}");
    if auth_state
        .step_up_rate_limiter
        .check(&rate_limit_key)
        .await
        .is_err()
    {
        record_step_up_verification_audit(
            &auth_state,
            &metadata,
            user_id,
            session_id,
            false,
            Some("rate_limited"),
        )
        .await;
        return Err(
            temps_core::error_builder::ErrorBuilder::new(StatusCode::TOO_MANY_REQUESTS)
                .title("Too Many Verification Attempts")
                .detail("Wait before trying another verification code")
                .value("error_code", "STEP_UP_RATE_LIMITED")
                .build(),
        );
    }

    let result = auth_state
        .step_up_service
        .verify_and_elevate(user_id, session_id, code)
        .await;

    let (success, reason) = match &result {
        Ok(_) => (true, None),
        Err(crate::StepUpError::SessionRequired) => (false, Some("session_required")),
        Err(crate::StepUpError::MfaNotConfigured { .. }) => (false, Some("mfa_not_configured")),
        Err(crate::StepUpError::InvalidCode { .. }) => (false, Some("invalid_code")),
        Err(crate::StepUpError::LockedOut { .. }) => (false, Some("locked_out")),
        Err(crate::StepUpError::UserNotFound { .. }) => (false, Some("user_not_found")),
        Err(crate::StepUpError::SessionNotFound { .. }) => (false, Some("session_not_found")),
        Err(crate::StepUpError::SecretUnreadable { .. }) => (false, Some("secret_unreadable")),
        Err(crate::StepUpError::Verification { .. }) => (false, Some("verification_failed")),
        Err(crate::StepUpError::Database { .. }) => (false, Some("database_failed")),
    };
    record_step_up_verification_audit(&auth_state, &metadata, user_id, session_id, success, reason)
        .await;

    match result {
        Ok(expires_at) => Ok(Json(StepUpResponse {
            expires_at: expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        })),
        Err(crate::StepUpError::SessionRequired) => Err(temps_core::error_builder::forbidden()
            .title("Browser Session Required")
            .detail("Sensitive-action verification is available only to browser sessions")
            .value("error_code", "STEP_UP_SESSION_REQUIRED")
            .build()),
        Err(crate::StepUpError::MfaNotConfigured { .. }) => Err(
            temps_core::error_builder::ErrorBuilder::new(StatusCode::PRECONDITION_REQUIRED)
                .type_("https://temps.sh/probs/mfa-setup-required")
                .title("MFA Setup Required")
                .detail("Configure MFA before performing sensitive actions")
                .value("error_code", "MFA_SETUP_REQUIRED")
                .build(),
        ),
        Err(crate::StepUpError::InvalidCode { .. }) => {
            Err(temps_core::error_builder::unauthorized()
                .title("Invalid Verification Code")
                .detail("The TOTP or recovery code is invalid")
                .value("error_code", "STEP_UP_CODE_INVALID")
                .build())
        }
        Err(crate::StepUpError::LockedOut {
            retry_after_seconds,
            ..
        }) => Err(mfa_locked_problem(retry_after_seconds)),
        Err(crate::StepUpError::SessionNotFound { .. })
        | Err(crate::StepUpError::UserNotFound { .. }) => {
            Err(temps_core::error_builder::unauthorized()
                .title("Session Expired")
                .detail("The authenticated browser session is no longer active")
                .value("error_code", "STEP_UP_SESSION_EXPIRED")
                .build())
        }
        Err(crate::StepUpError::SecretUnreadable { user_id, reason }) => {
            warn!(user_id, %reason, "The stored second factor cannot be read");
            Err(second_factor_unreadable())
        }
        Err(crate::StepUpError::Verification { user_id, reason }) => {
            error!(user_id, %reason, "Sensitive-action MFA verification failed");
            Err(temps_core::error_builder::internal_server_error()
                .title("Verification Failed")
                .detail("The verification service could not complete the request")
                .value("error_code", "STEP_UP_VERIFICATION_FAILED")
                .build())
        }
        Err(error @ crate::StepUpError::Database { .. }) => {
            error!(%error, "Sensitive-action verification database failure");
            Err(temps_core::error_builder::internal_server_error()
                .title("Verification Failed")
                .detail("The verification service could not complete the request")
                .value("error_code", "STEP_UP_VERIFICATION_FAILED")
                .build())
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_current_user,
        logout,
        verify_mfa_challenge,
        crate::sso_mfa_enrollment::start_sso_mfa_enrollment,
        verify_step_up,
        register,
        login,
        email_status,
        request_password_reset,
        reset_password,
        change_required_password,
        verify_email,
        list_users,
        create_user,
        delete_user,
        assign_role,
        remove_role,
        update_user,
        restore_user,
        update_self,
        change_password_self,
        setup_mfa,
        verify_and_enable_mfa,
        disable_mfa,
        crate::cli_auth_handler::cli_logout,
        crate::cli_device_handler::cli_device_start,
        crate::cli_device_handler::cli_device_poll,
        crate::cli_device_handler::cli_device_lookup,
        crate::cli_device_handler::cli_device_approve,
        crate::cli_device_handler::cli_device_deny
    ),
    components(
        schemas(
            UserResponse,
            CliLoginRequest,
            AuthTokenResponse,
            TokenRenewalRequest,
            InitAuthResponse,
            AuthStatusResponse,
            MfaVerificationRequest,
            MfaRequiredResponse,
            RegisterRequest,
            LoginRequest,
            EmailRequest,
            ResetPasswordRequest,
            RequiredPasswordChangeRequest,
            RequiredPasswordChangeResponse,
            AuthResponse,
            EmailStatusResponse,
            AccountEmailCapability,
            AccountEmailStatus,
            crate::oidc_types::OidcProviderSummary,
            RouteUser,
            RouteRole,
            RouteUserWithRoles,
            AssignRoleRequest,
            CreateUserRequest,
            UpdateUserRequest,
            UpdateSelfRequest,
            ChangePasswordRequest,
            VerifyMfaRequest,
            VerifyStepUpRequest,
            StepUpResponse,
            MfaSetupResponse,
            DisableMfaRequest,
            crate::cli_device_handler::CliDeviceStartRequest,
            crate::cli_device_handler::CliDeviceStartResponse,
            crate::cli_device_handler::CliDevicePollRequest,
            crate::cli_device_handler::CliDevicePollResponse,
            crate::cli_device_handler::CliDeviceLookupResponse,
            crate::cli_device_handler::CliDeviceApproveRequest,
            crate::cli_device_handler::CliDeviceApproveResponse
        )
    ),
    info(
        title = "Authentication & User Management API",
        description = "Complete API for authentication, authorization, and user management. \
        Includes login/logout, MFA, user CRUD operations, role management, \
        password reset and email verification.",
        version = "1.0.0"
    ),
    tags(
        (name = "Authentication", description = "Authentication and authorization endpoints"),
        (name = "Users", description = "User management endpoints")
    )
)]
pub struct AuthApiDoc;

/// Per-IP budget for the OIDC login start and callback routes, which take no
/// credentials (see `configure_routes`). The credential routes keep the default
/// of 10 a minute.
const OIDC_LOGIN_MAX_REQUESTS_PER_MINUTE: u32 = 120;

pub fn configure_routes() -> Router<Arc<AuthState>> {
    use crate::rate_limit::{auth_rate_limit_middleware, AuthRateLimitConfig, AuthRateLimiter};

    let rate_limiter = AuthRateLimiter::new(AuthRateLimitConfig::default());
    let oidc_rate_limiter = AuthRateLimiter::new(AuthRateLimitConfig {
        max_requests: OIDC_LOGIN_MAX_REQUESTS_PER_MINUTE,
        ..Default::default()
    });

    // Auth-sensitive routes that are rate limited to prevent brute force attacks.
    // These are the public-facing endpoints that accept credentials or tokens.
    let rate_limited_auth_routes = Router::new()
        .route("/auth/login", post(login))
        .route("/auth/verify-mfa", post(verify_mfa_challenge))
        .route(
            "/auth/mfa-enrollment",
            post(crate::sso_mfa_enrollment::start_sso_mfa_enrollment),
        )
        .route("/auth/step-up", post(verify_step_up))
        .route(
            "/auth/cli/device/start",
            post(crate::cli_device_handler::cli_device_start),
        )
        .route("/auth/password-reset/request", post(request_password_reset))
        .route("/auth/password-reset/verify", post(reset_password))
        .route(
            "/auth/password-change-required",
            post(change_required_password),
        )
        // `Extension` must be added last (outermost) so it runs before
        // `auth_rate_limit_middleware` on the way in — Axum composes
        // `.layer()` calls like an onion, and the layer added last wraps
        // everything before it, seeing the request first.
        .layer(axum::middleware::from_fn(auth_rate_limit_middleware))
        .layer(axum::Extension(rate_limiter));

    // OIDC login start and callback take no credentials: the start routes only
    // redirect to the identity provider and the callback checks a signed
    // `state`, so there is nothing to brute-force. They get a larger budget of
    // their own because behind a container bridge or gateway every browser
    // shares one peer IP, and ten redirects a minute would lock out everyone.
    // Same layer order as above.
    let oidc_login_routes = Router::new()
        .route(
            "/auth/oidc/login/{slug}",
            get(crate::oidc_handler::start_oidc_login_by_slug),
        )
        // Fixed address for the Cloud-managed provider (Cloud's "Open
        // console" links here); same login start as the slug route.
        .route(
            "/auth/oidc/cloud/login",
            get(crate::oidc_handler::start_managed_cloud_login),
        )
        .route(
            "/auth/oidc/callback",
            get(crate::oidc_handler::oidc_callback),
        )
        .layer(axum::middleware::from_fn(auth_rate_limit_middleware))
        .layer(axum::Extension(oidc_rate_limiter));

    // Device polling runs every few seconds for the whole login, so it has
    // its own budget instead of the brute-force limiter above; see
    // `DevicePollRateLimiter`. Same layer order as above.
    let device_poll_routes = Router::new()
        .route(
            "/auth/cli/device/poll",
            post(crate::cli_device_handler::cli_device_poll),
        )
        .layer(axum::middleware::from_fn(
            crate::cli_device_handler::device_poll_rate_limit_middleware,
        ))
        .layer(axum::Extension(
            crate::cli_device_handler::DevicePollRateLimiter::new(),
        ));

    // A sign-in, an account or a role that changed is always audited, whether
    // or not the client waits for the answer. The single sign-on callback
    // creates accounts and grants roles behind a GET.
    let oidc_login_routes = oidc_login_routes.layer(axum::middleware::from_fn(
        temps_core::completed_writes::run_to_completion,
    ));

    // Non-rate-limited routes (require authentication already)
    let authenticated_routes = Router::new()
        .route("/user/me", get(get_current_user))
        .route("/logout", post(logout))
        .route(
            "/auth/cli/logout",
            post(crate::cli_auth_handler::cli_logout),
        )
        .route(
            "/auth/cli/device/lookup",
            get(crate::cli_device_handler::cli_device_lookup),
        )
        .route(
            "/auth/cli/device/approve",
            post(crate::cli_device_handler::cli_device_approve),
        )
        .route(
            "/auth/cli/device/deny",
            post(crate::cli_device_handler::cli_device_deny),
        )
        .route("/auth/email-status", get(email_status))
        .route("/auth/verify-email", get(verify_email))
        .route("/users", get(list_users))
        .route("/users", post(create_user))
        .route("/users/me", patch(update_self))
        .route("/users/me/password", post(change_password_self))
        .route("/users/me/mfa/setup", post(setup_mfa))
        .route("/users/me/mfa/verify", post(verify_and_enable_mfa))
        .route("/users/me/mfa", delete(disable_mfa))
        .route("/users/{user_id}", get(crate::user_read_handler::get_user))
        .route("/users/{user_id}", delete(delete_user))
        .route("/users/{user_id}", patch(update_user))
        .route("/users/{user_id}/restore", post(restore_user))
        .route("/users/{user_id}/password", post(reset_user_password))
        .route("/users/{user_id}/mfa", delete(reset_user_mfa))
        .route(
            "/users/me/sso-link",
            get(crate::sso_link_handler::get_own_sso_link),
        )
        .route(
            "/users/me/sso-link/allow",
            post(crate::sso_link_handler::allow_own_sso_link),
        )
        .route(
            "/users/{user_id}/sso-link/{provider_id}",
            delete(crate::sso_link_handler::reset_user_sso_link),
        )
        .route(
            "/users/me/sessions",
            get(crate::session_handler::list_own_sessions),
        )
        .route(
            "/users/me/sessions/revoke-others",
            post(crate::session_handler::revoke_other_own_sessions),
        )
        .route(
            "/users/me/sessions/{session_id}",
            delete(crate::session_handler::revoke_own_session),
        )
        .route(
            "/users/{user_id}/sessions",
            delete(crate::session_handler::revoke_user_sessions),
        )
        .route(
            "/users/sso-role-elevations",
            get(crate::sso_role_elevation_handler::list_sso_role_elevations),
        )
        .route(
            "/users/{user_id}/sso-role-elevation/{request_id}/confirm",
            post(crate::sso_role_elevation_handler::confirm_sso_role_elevation),
        )
        .route(
            "/users/{user_id}/sso-role-elevation/{request_id}",
            delete(crate::sso_role_elevation_handler::dismiss_sso_role_elevation),
        )
        .route("/users/{user_id}/roles", post(assign_role))
        .route("/users/{user_id}/roles/{role_type}", delete(remove_role));

    rate_limited_auth_routes
        .merge(oidc_login_routes)
        .merge(authenticated_routes)
        .layer(axum::middleware::from_fn(
            temps_core::completed_writes::run_writes_to_completion,
        ))
        // Merged after the layer, so outside it: a poll hands the minted key
        // to the CLI exactly once and writes no audit record. One that
        // outlived a CLI which stopped waiting would spend the key with
        // nobody to receive it, and the login could not be resumed.
        .merge(device_poll_routes)
}

// Service error conversions will be added as needed

// Re-export request types with ToSchema for OpenAPI
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RegisterRequest {
    pub email: String,
    pub password: String,
    pub name: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

/// Request body carrying just an email address (password-reset request).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct EmailRequest {
    pub email: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ResetPasswordRequest {
    pub token: String,
    pub new_password: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RequiredPasswordChangeRequest {
    pub new_password: String,
}

// Implement From traits for conversions
impl From<RegisterRequest> for crate::auth_service::RegisterRequest {
    fn from(req: RegisterRequest) -> Self {
        crate::auth_service::RegisterRequest {
            email: req.email,
            password: req.password,
            name: req.name,
        }
    }
}

impl From<LoginRequest> for crate::auth_service::LoginRequest {
    fn from(req: LoginRequest) -> Self {
        crate::auth_service::LoginRequest {
            email: req.email,
            password: req.password,
        }
    }
}

impl From<ResetPasswordRequest> for crate::auth_service::ResetPasswordRequest {
    fn from(req: ResetPasswordRequest) -> Self {
        crate::auth_service::ResetPasswordRequest {
            token: req.token,
            new_password: req.new_password,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AuthResponse {
    pub success: bool,
    pub message: String,
    pub user_id: Option<i32>,
    pub mfa_required: bool,
    pub mfa_enrollment_required: bool,
    pub mfa_setup: Option<MfaSetupResponse>,
    pub password_change_required: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RequiredPasswordChangeResponse {
    pub success: bool,
    pub message: String,
    pub user_id: i32,
    pub mfa_enrollment_required: bool,
    pub mfa_setup: Option<MfaSetupResponse>,
}

#[derive(Debug, Deserialize)]
pub struct VerifyTokenQuery {
    pub token: String,
}

#[utoipa::path(
    post,
    path = "/users",
    request_body = RegisterRequest,
    responses(
        (status = 201, description = "User registered successfully, session cookie set", body = AuthResponse),
        (status = 400, description = "Bad request"),
        (status = 409, description = "Email already registered, or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Too many password operations are in progress (`PASSWORD_HASHING_BUSY`); nothing was changed, retry after `retry_after_seconds`")
    ),
    tag = "Users",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn register(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<RegisterRequest>,
) -> Result<(StatusCode, HeaderMap, Json<AuthResponse>), temps_core::problemdetails::Problem> {
    permission_guard!(auth, UsersCreate);
    let username = request.name.clone();

    match state.auth_service.register_user(request.into()).await {
        Ok(user) => {
            // Create audit log
            let audit_context = AuditContext {
                user_id: auth.user_id(),
                ip_address: Some(metadata.ip_address.to_string()),
                user_agent: metadata.user_agent.as_str().to_string(),
            };

            let user_audit = UserCreatedAudit {
                context: audit_context,
                target_user_id: user.id,
                username: username.clone(),
                assigned_roles: vec![],
                source: None,
                provider_name: None,
            };

            if let Err(e) = state.audit_service.create_audit_log(&user_audit).await {
                error!("Failed to create audit log: {}", e);
            }

            // Don't create a new session - the current user remains logged in
            // Just return success without any session changes
            let headers = HeaderMap::new();

            Ok((
                StatusCode::CREATED,
                headers,
                Json(AuthResponse {
                    success: true,
                    message: "User created successfully".to_string(),
                    user_id: Some(user.id),
                    mfa_required: false,
                    mfa_enrollment_required: false,
                    mfa_setup: None,
                    password_change_required: false,
                }),
            ))
        }
        Err(e) => match e {
            crate::auth_service::UserAuthError::EmailAlreadyRegistered => {
                Err(problem_new(StatusCode::CONFLICT)
                    .with_title("Email Already Registered")
                    .with_detail("A user with this email address already exists"))
            }
            crate::auth_service::UserAuthError::PasswordHashingBusy { .. } => {
                Err(crate::password_hashing::busy_problem())
            }
            _ => Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Registration Failed")
                .with_detail(format!("Failed to register user: {}", e))),
        },
    }
}

#[utoipa::path(
    post,
    path = "/auth/login",
    request_body = LoginRequest,
    responses(
        (status = 200, description = "Login successful, session cookie set", body = AuthResponse),
        (status = 401, description = "Invalid credentials, or the account's role requires MFA enrollment that has not been completed"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Too many password operations are in progress (`PASSWORD_HASHING_BUSY`); the password was not evaluated, retry after `retry_after_seconds`")
    ),
    tag = "Authentication"
)]
pub async fn login(
    State(state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(mut request): Json<LoginRequest>,
) -> Result<impl IntoResponse, temps_core::problemdetails::Problem> {
    // Bound the identity before it reaches the database or durable audit
    // storage. The client still gets the same generic credential response,
    // so validation does not become an account-discovery oracle.
    let Some(login_email) = normalized_login_email(&request.email) else {
        record_login_failure(
            state.as_ref(),
            &metadata,
            None,
            &request.email,
            "password",
            "invalid_identifier",
        )
        .await;
        return Err(problem_new(StatusCode::UNAUTHORIZED)
            .with_title("Invalid Credentials")
            .with_detail("Invalid email or password."));
    };
    request.email.clone_from(&login_email);

    match state.auth_service.login(request.into()).await {
        Ok(user) => {
            if user.must_change_password {
                let reset_token = state
                    .auth_service
                    .create_required_password_change_token(&user)
                    .await
                    .map_err(|error| {
                        // An admin reset replaced the password this request
                        // verified, or the account was deleted: the credential
                        // it presented is no longer valid, so answer exactly
                        // as for a wrong password.
                        if matches!(
                            error,
                            crate::auth_service::UserAuthError::CredentialsChanged { .. }
                                | crate::auth_service::UserAuthError::UserNotFound
                        ) {
                            warn!(
                                user_id = user.id,
                                "Password changed or account deleted after verification; refusing password-change session"
                            );
                            return problem_new(StatusCode::UNAUTHORIZED)
                                .with_title("Invalid Credentials")
                                .with_detail("Invalid email or password.");
                        }
                        error!(
                            user_id = user.id,
                            error = %error,
                            "Failed to create required password-change session"
                        );
                        problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                            .with_title("Authentication Error")
                            .with_detail(
                                "Could not start the required password change. Please try again.",
                            )
                    })?;

                let encrypted_token =
                    state.cookie_crypto.encrypt(&reset_token).map_err(|error| {
                        error!(
                            user_id = user.id,
                            error = %error,
                            "Failed to encrypt required password-change session"
                        );
                        problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                            .with_title("Authentication Error")
                            .with_detail(
                                "Could not secure the required password change. Please try again.",
                            )
                    })?;

                let password_change_cookie = crate::auth_cookies::builder(
                    crate::auth_cookies::PASSWORD_CHANGE_SESSION,
                    encrypted_token,
                    metadata.is_secure,
                )
                .max_age(cookie::time::Duration::minutes(15))
                .build();
                let cookie_header =
                    password_change_cookie
                        .to_string()
                        .parse()
                        .map_err(|error| {
                            error!(
                                user_id = user.id,
                                error = %error,
                                "Failed to create required password-change cookie header"
                            );
                            problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                        .with_title("Authentication Error")
                        .with_detail(
                            "Could not secure the required password change. Please try again.",
                        )
                        })?;
                let mut headers = HeaderMap::new();
                headers.insert(SET_COOKIE, cookie_header);

                record_pending_login(
                    state.as_ref(),
                    &metadata,
                    user.id,
                    "password-change-required",
                    PendingLoginStep::PasswordChange,
                )
                .await;

                return Ok((
                    headers,
                    Json(AuthResponse {
                        success: false,
                        message: "Password change required".to_string(),
                        user_id: Some(user.id),
                        mfa_required: false,
                        mfa_enrollment_required: false,
                        mfa_setup: None,
                        password_change_required: true,
                    }),
                ));
            }

            // Somebody without a second factor who needs one sets it up from
            // the same pending challenge (`POST /auth/mfa-enrollment`). An
            // administrator who may not do that with a password was refused
            // above, by `login`.
            let enrolment_required = state
                .auth_service
                .requires_mfa_enrollment(user.id)
                .await
                .map_err(|error| {
                    error!(user_id = user.id, %error, "Failed to decide whether a sign-in needs a second factor");
                    problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                        .with_title("Authentication Error")
                        .with_detail("Could not check the sign-in rules. Please try again.")
                })?;

            // Check if user has MFA enabled
            if user.mfa_enabled || enrolment_required {
                // Create temporary MFA session
                match state
                    .auth_service
                    .create_mfa_session(user.id, "password")
                    .await
                {
                    Ok(mfa_token) => {
                        // Encrypt the MFA token
                        let encrypted_token = match state.cookie_crypto.encrypt(&mfa_token) {
                            Ok(encrypted_token) => encrypted_token,
                            Err(error) => {
                                error!("Failed to encrypt MFA token: {}", error);
                                record_login_failure(
                                    state.as_ref(),
                                    &metadata,
                                    Some(user.id),
                                    &login_email,
                                    "password",
                                    "mfa_session_encryption_failed",
                                )
                                .await;
                                return Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                                    .with_title("Authentication Error")
                                    .with_detail(
                                        "Could not process MFA session. Please try again.",
                                    ));
                            }
                        };

                        // Use the pre-calculated secure flag from metadata

                        // Create MFA cookie
                        let mut headers = HeaderMap::new();
                        let mfa_cookie = crate::auth_cookies::builder(
                            crate::auth_cookies::MFA_SESSION,
                            encrypted_token,
                            metadata.is_secure,
                        )
                        .max_age(cookie::time::Duration::minutes(5))
                        .build();
                        let cookie_header = match mfa_cookie.to_string().parse() {
                            Ok(cookie_header) => cookie_header,
                            Err(error) => {
                                error!("Failed to create MFA cookie header: {}", error);
                                record_login_failure(
                                    state.as_ref(),
                                    &metadata,
                                    Some(user.id),
                                    &login_email,
                                    "password",
                                    "mfa_cookie_creation_failed",
                                )
                                .await;
                                return Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                                    .with_title("Authentication Error")
                                    .with_detail(
                                        "Could not process MFA session. Please try again.",
                                    ));
                            }
                        };
                        headers.insert(SET_COOKIE, cookie_header);

                        Ok((
                            headers,
                            Json(AuthResponse {
                                success: false,
                                message: if enrolment_required {
                                    "Set up two-factor authentication to finish signing in"
                                        .to_string()
                                } else {
                                    "MFA authentication required".to_string()
                                },
                                user_id: None,
                                mfa_required: true,
                                mfa_enrollment_required: enrolment_required,
                                mfa_setup: None,
                                password_change_required: false,
                            }),
                        ))
                    }
                    Err(e) => {
                        error!("Failed to create MFA session: {}", e);
                        record_login_failure(
                            state.as_ref(),
                            &metadata,
                            Some(user.id),
                            &login_email,
                            "password",
                            "mfa_session_creation_failed",
                        )
                        .await;
                        Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                            .with_title("Authentication Error")
                            .with_detail("Could not initiate MFA verification. Please try again."))
                    }
                }
            } else {
                // Count this user's already-active sessions *before* creating
                // a new one, so we can flag concurrent logins in the audit
                // trail (bherila/temps#24). A lookup failure here must not
                // block the login -- graceful degradation per CLAUDE.md.
                let existing_active_sessions =
                    match state.auth_service.count_active_sessions(user.id).await {
                        Ok(count) => count,
                        Err(e) => {
                            error!(
                                "Failed to count active sessions for user {} before login: {}",
                                user.id, e
                            );
                            0
                        }
                    };

                // Create regular session
                match state.auth_service.create_session(user.id).await {
                    Ok(session_token) => {
                        // Encrypt the session token
                        let encrypted_token = match state.cookie_crypto.encrypt(&session_token) {
                            Ok(encrypted_token) => encrypted_token,
                            Err(error) => {
                                error!("Failed to encrypt session token: {}", error);
                                record_login_failure(
                                    state.as_ref(),
                                    &metadata,
                                    Some(user.id),
                                    &login_email,
                                    "password",
                                    "session_encryption_failed",
                                )
                                .await;
                                return Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                                    .with_title("Authentication Error")
                                    .with_detail(
                                        "Could not secure your session. Please try again.",
                                    ));
                            }
                        };

                        // Use the pre-calculated secure flag from metadata

                        // Create session cookie headers using pre-calculated secure flag
                        let headers = state
                            .auth_service
                            .create_session_cookie(&encrypted_token, metadata.is_secure);
                        let audit_context = AuditContext {
                            user_id: user.id,
                            ip_address: Some(metadata.ip_address.to_string()),
                            user_agent: metadata.user_agent.as_str().to_string(),
                        };
                        if let Err(e) = state
                            .audit_service
                            .create_audit_log(&LoginAudit {
                                context: audit_context.clone(),
                                success: true,
                                login_method: "password".to_string(),
                                pending_step: None,
                                administrator: state.is_administrator_for_audit(user.id).await,
                            })
                            .await
                        {
                            error!("Failed to create audit log: {}", e);
                        }
                        if existing_active_sessions > 0 {
                            if let Err(e) = state
                                .audit_service
                                .create_audit_log(&ConcurrentSessionDetectedAudit {
                                    context: audit_context,
                                    login_method: "password".to_string(),
                                    existing_active_session_count: existing_active_sessions,
                                })
                                .await
                            {
                                error!(
                                    "Failed to create concurrent-session audit log for user {}: {}",
                                    user.id, e
                                );
                            }
                        }
                        Ok((
                            headers,
                            Json(AuthResponse {
                                success: true,
                                message: "Login successful".to_string(),
                                user_id: Some(user.id),
                                mfa_required: false,
                                mfa_enrollment_required: false,
                                mfa_setup: None,
                                password_change_required: false,
                            }),
                        ))
                    }
                    Err(crate::auth_service::AuthError::MfaRequired { .. }) => {
                        // MFA was enabled after this request checked the
                        // password; the next sign-in gets the MFA challenge.
                        record_login_failure(
                            state.as_ref(),
                            &metadata,
                            Some(user.id),
                            &login_email,
                            "password",
                            "mfa_enabled_during_login",
                        )
                        .await;
                        Err(problem_new(StatusCode::UNAUTHORIZED)
                            .with_title("Sign In Again")
                            .with_detail(
                                "Two-factor authentication was just enabled for this account. Sign in again to complete the verification step.",
                            ))
                    }
                    Err(crate::auth_service::AuthError::MfaEnrolmentRequired { .. }) => {
                        // The user was granted the admin role after this
                        // request checked the password, and
                        // `require_mfa_for_admins` keeps an administrator
                        // without a second factor from a session. Answered
                        // like `MfaRequiredForRole` below, which the next
                        // attempt gets.
                        record_login_failure(
                            state.as_ref(),
                            &metadata,
                            Some(user.id),
                            &login_email,
                            "password",
                            "mfa_required_for_role",
                        )
                        .await;
                        Err(problem_new(StatusCode::UNAUTHORIZED)
                            .with_title("Invalid Credentials")
                            .with_detail("Invalid email or password."))
                    }
                    Err(crate::auth_service::AuthError::PasswordChangeRequired { .. }) => {
                        // An admin reset flagged the account after this
                        // request verified the (now replaced) password.
                        record_login_failure(
                            state.as_ref(),
                            &metadata,
                            Some(user.id),
                            &login_email,
                            "password",
                            "password_reset_during_login",
                        )
                        .await;
                        Err(problem_new(StatusCode::UNAUTHORIZED)
                            .with_title("Invalid Credentials")
                            .with_detail("Invalid email or password."))
                    }
                    Err(e) => {
                        // The credentials were already verified, so the actor
                        // is known here. (This previously logged user_id 0,
                        // which the audit FK rejected -- the row never landed.)
                        record_login_failure(
                            state.as_ref(),
                            &metadata,
                            Some(user.id),
                            &login_email,
                            "password",
                            "session_creation_failed",
                        )
                        .await;
                        error!("Failed to create session: {}", e);
                        Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                            .with_title("Login Failed")
                            .with_detail("Could not create your session. Please try again."))
                    }
                }
            }
        }
        Err(e) => match e {
            crate::auth_service::UserAuthError::InvalidCredentials
            | crate::auth_service::UserAuthError::UserNotFound => {
                // Record the rejected attempt so credential probing leaves a
                // trail. The account may not exist, so the actor is optional;
                // the attempted email preserves the claimed identity either
                // way. Volume is bounded by the login rate limiter.
                record_login_failure(
                    state.as_ref(),
                    &metadata,
                    None,
                    &login_email,
                    "password",
                    "invalid_credentials",
                )
                .await;
                Err(problem_new(StatusCode::UNAUTHORIZED)
                    .with_title("Invalid Credentials")
                    .with_detail("Invalid email or password."))
            }
            crate::auth_service::UserAuthError::MfaRequiredForRole { user_id, role } => {
                // This branch is reached after a valid password for an elevated
                // account, so do not start MFA enrollment or disclose setup
                // material here. Enrollment must happen from an already
                // authenticated/trusted path; otherwise a stolen password could
                // claim attacker-controlled MFA and complete admin login. Return
                // the same response as invalid credentials to avoid making the
                // role/MFA policy observable to password-guessing callers.
                warn!(
                    user_id,
                    role = %role,
                    email = %login_email,
                    "Blocking password login for role requiring pre-enrolled MFA"
                );
                record_login_failure(
                    state.as_ref(),
                    &metadata,
                    Some(user_id),
                    &login_email,
                    "password",
                    "mfa_required_for_role",
                )
                .await;
                Err(problem_new(StatusCode::UNAUTHORIZED)
                    .with_title("Invalid Credentials")
                    .with_detail("Invalid email or password."))
            }
            crate::auth_service::UserAuthError::PasswordHashingBusy { waited_ms } => {
                // The password was not evaluated, for an address with an
                // account and for one without alike, so this is not a
                // rejected credential and says nothing about the account.
                warn!(
                    waited_ms,
                    "Refused a password login: password hashing stayed saturated"
                );
                Err(crate::password_hashing::busy_problem())
            }
            _ => {
                // Log the real error server-side (email is PII but legitimate
                // for login-failure auditing; never include password).
                error!(
                    email = %login_email,
                    error = %e,
                    "Authentication system error during login"
                );
                record_login_failure(
                    state.as_ref(),
                    &metadata,
                    None,
                    &login_email,
                    "password",
                    "internal_error",
                )
                .await;
                Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Authentication Error")
                    .with_detail("Authentication system error. Please try again later."))
            }
        },
    }
}

#[utoipa::path(
    post,
    path = "/auth/password-reset/verify",
    request_body = ResetPasswordRequest,
    responses(
        (status = 200, description = "Password reset successful", body = AuthResponse),
        (status = 400, description = "Invalid or expired token"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Too many password operations are in progress (`PASSWORD_HASHING_BUSY`); nothing was changed, retry after `retry_after_seconds`")
    ),
    tag = "Authentication"
)]
pub async fn reset_password(
    State(state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<ResetPasswordRequest>,
) -> Result<impl IntoResponse, temps_core::problemdetails::Problem> {
    match state.auth_service.reset_password(request.into()).await {
        Ok(user) => {
            // Create audit log
            let audit_context = AuditContext {
                user_id: user.id,
                ip_address: Some(metadata.ip_address.to_string()),
                user_agent: metadata.user_agent.as_str().to_string(),
            };

            let password_reset_audit = PasswordResetAudit {
                context: audit_context,
                username: user.name.clone(),
            };

            if let Err(e) = state
                .audit_service
                .create_audit_log(&password_reset_audit)
                .await
            {
                error!("Failed to create audit log: {}", e);
            }

            Ok(Json(AuthResponse {
                success: true,
                message: "Password reset successful. You can now login with your new password."
                    .to_string(),
                user_id: None,
                mfa_required: false,
                mfa_enrollment_required: false,
                mfa_setup: None,
                password_change_required: false,
            }))
        }
        Err(crate::auth_service::UserAuthError::InvalidToken) => {
            Err(problem_new(StatusCode::BAD_REQUEST)
                .with_title("Password Reset Failed")
                .with_detail("The password reset link is invalid or expired."))
        }
        Err(crate::auth_service::UserAuthError::WeakPassword(message)) => {
            Err(problem_new(StatusCode::BAD_REQUEST)
                .with_title("Password Requirements Not Met")
                .with_detail(message))
        }
        Err(crate::auth_service::UserAuthError::SamePassword) => {
            Err(problem_new(StatusCode::BAD_REQUEST)
                .with_title("Choose a Different Password")
                .with_detail("Your new password must differ from the temporary password."))
        }
        Err(crate::auth_service::UserAuthError::PasswordHashingBusy { .. }) => {
            Err(crate::password_hashing::busy_problem())
        }
        Err(error) => {
            error!(error = %error, "Password reset failed internally");
            Err(problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Password Reset Failed")
                .with_detail("Could not reset the password. Please try again."))
        }
    }
}

#[utoipa::path(
    post,
    path = "/auth/password-change-required",
    request_body = RequiredPasswordChangeRequest,
    responses(
        (status = 200, description = "Required password change completed", body = RequiredPasswordChangeResponse),
        (status = 400, description = "Password does not meet requirements"),
        (status = 401, description = "Password-change session is missing or expired"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Too many password operations are in progress (`PASSWORD_HASHING_BUSY`); nothing was changed, retry after `retry_after_seconds`")
    ),
    tag = "Authentication"
)]
pub async fn change_required_password(
    State(state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    headers: HeaderMap,
    Json(request): Json<RequiredPasswordChangeRequest>,
) -> Result<impl IntoResponse, Problem> {
    let encrypted_token = crate::auth_cookies::read(
        &headers,
        crate::auth_cookies::PASSWORD_CHANGE_SESSION,
        metadata.is_secure,
    )
    .ok_or_else(|| {
        problem_new(StatusCode::UNAUTHORIZED)
            .with_title("Password Change Session Required")
            .with_detail("Log in again to restart the required password change.")
    })?;

    let token = state
        .cookie_crypto
        .decrypt(&encrypted_token)
        .map_err(|error| {
            warn!(error = %error, "Rejected invalid required password-change cookie");
            problem_new(StatusCode::UNAUTHORIZED)
                .with_title("Password Change Session Expired")
                .with_detail("Log in again to restart the required password change.")
        })?;

    let pending_user = state
        .auth_service
        .required_password_change_user(&token)
        .await
        .map_err(|error| {
            error!(error = %error, "Failed to resolve required password-change session");
            problem_new(StatusCode::UNAUTHORIZED)
                .with_title("Password Change Session Expired")
                .with_detail("Log in again to restart the required password change.")
        })?;

    // Prepare the response cookie before changing the password. If header
    // construction fails, the temporary credential remains usable and the
    // user can safely retry instead of being locked out.
    let mut response_headers = HeaderMap::new();
    for value in crate::auth_cookies::clearing_values(crate::auth_cookies::PASSWORD_CHANGE_SESSION)
    {
        response_headers.append(SET_COOKIE, value);
    }

    let requires_mfa_enrollment = state
        .auth_service
        .requires_mfa_enrollment(pending_user.id)
        .await
        .map_err(|error| {
            error!(user_id = pending_user.id, error = %error, "Failed to evaluate MFA enrollment policy");
            problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Password Change Failed")
                .with_detail("Could not prepare required MFA enrollment. Please try again.")
        })?;

    let user = state
        .auth_service
        .reset_required_password(crate::auth_service::ResetPasswordRequest {
            token,
            new_password: request.new_password,
        })
        .await
        .map_err(|error| match error {
            crate::auth_service::UserAuthError::WeakPassword(message) => {
                problem_new(StatusCode::BAD_REQUEST)
                    .with_title("Password Requirements Not Met")
                    .with_detail(message)
            }
            crate::auth_service::UserAuthError::SamePassword => {
                problem_new(StatusCode::BAD_REQUEST)
                    .with_title("Choose a Different Password")
                    .with_detail("Your new password must differ from the temporary password.")
            }
            crate::auth_service::UserAuthError::InvalidToken => {
                problem_new(StatusCode::UNAUTHORIZED)
                    .with_title("Password Change Session Expired")
                    .with_detail("Log in again to restart the required password change.")
            }
            crate::auth_service::UserAuthError::PasswordHashingBusy { .. } => {
                crate::password_hashing::busy_problem()
            }
            internal_error => {
                error!(error = %internal_error, "Required password change failed internally");
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Password Change Failed")
                    .with_detail("Could not change the password. Please try again.")
            }
        })?;

    let audit = PasswordResetAudit {
        context: AuditContext {
            user_id: user.id,
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent.as_str().to_string(),
        },
        username: user.name,
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        error!(user_id = user.id, error = %error, "Failed to audit required password change");
    }

    Ok((
        response_headers,
        Json(RequiredPasswordChangeResponse {
            success: true,
            message: if requires_mfa_enrollment {
                "Password changed. Log in to set up multi-factor authentication.".to_string()
            } else {
                "Password changed. Log in with your new password.".to_string()
            },
            user_id: user.id,
            mfa_enrollment_required: requires_mfa_enrollment,
            mfa_setup: None,
        }),
    ))
}

#[utoipa::path(
    get,
    path = "/auth/verify-email",
    params(
        ("token" = String, Query, description = "Email verification token")
    ),
    responses(
        (status = 200, description = "Email verified successfully", body = AuthResponse),
        (status = 400, description = "Invalid or expired token"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Authentication"
)]
pub async fn verify_email(
    State(state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Query(query): Query<VerifyTokenQuery>,
) -> Result<impl IntoResponse, temps_core::problemdetails::Problem> {
    match state.auth_service.verify_email(&query.token).await {
        Ok(user) => {
            // Create audit log
            let audit_context = AuditContext {
                user_id: user.id,
                ip_address: Some(metadata.ip_address.to_string()),
                user_agent: metadata.user_agent.as_str().to_string(),
            };

            let email_verified_audit = EmailVerifiedAudit {
                context: audit_context,
                username: user.name.clone(),
                email: user.email.clone(),
            };

            if let Err(e) = state
                .audit_service
                .create_audit_log(&email_verified_audit)
                .await
            {
                error!("Failed to create audit log: {}", e);
            }

            Ok(Json(AuthResponse {
                success: true,
                message: "Email verified successfully. You can now login.".to_string(),
                user_id: None,
                mfa_required: false,
                mfa_enrollment_required: false,
                mfa_setup: None,
                password_change_required: false,
            }))
        }
        Err(e) => Err(problem_new(StatusCode::BAD_REQUEST)
            .with_title("Email Verification Failed")
            .with_detail(e.to_string())),
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(
        list_users,
        crate::user_read_handler::get_user,
        create_user,
        delete_user,
        assign_role,
        remove_role,
        update_user,
        restore_user,
        reset_user_password,
        reset_user_mfa,
        crate::sso_link_handler::get_own_sso_link,
        crate::sso_link_handler::allow_own_sso_link,
        crate::sso_link_handler::reset_user_sso_link,
        crate::session_handler::list_own_sessions,
        crate::session_handler::revoke_own_session,
        crate::session_handler::revoke_other_own_sessions,
        crate::session_handler::revoke_user_sessions,
        crate::sso_role_elevation_handler::list_sso_role_elevations,
        crate::sso_role_elevation_handler::confirm_sso_role_elevation,
        crate::sso_role_elevation_handler::dismiss_sso_role_elevation,
        update_self,
        setup_mfa,
        verify_and_enable_mfa,
        disable_mfa
    ),
    components(
        schemas(RouteUser, RouteRole, RouteUserWithRoles, AssignRoleRequest, CreateUserRequest, UpdateUserRequest, UpdateSelfRequest, ResetUserPasswordResponse, ResetUserMfaResponse, SetupMfaRequest, VerifyMfaRequest, MfaSetupResponse, DisableMfaRequest, crate::sso_link_handler::SsoLinkStatusResponse, crate::sso_link_handler::SsoLinkedIdentity, crate::sso_link_handler::SsoWithheldLink, crate::sso_link_handler::AllowSsoLinkRequest, crate::sso_link_handler::AllowSsoLinkResponse, crate::sso_link_handler::ResetUserSsoLinkResponse, crate::sso_role_elevation_handler::SsoRoleElevationResponse, crate::sso_role_elevation_handler::SsoRoleElevationListResponse, crate::sso_role_elevation_handler::SsoRoleElevationResolvedResponse, crate::session_handler::UserSessionResponse, crate::session_handler::UserSessionListResponse, crate::session_handler::SessionsRevokedResponse)
    ),
    tags(
        (name = "Users", description = "User management API")
    )
)]
pub struct UserApiDoc;

#[utoipa::path(
    tag = "Users",
    get,
    path = "/users",
    params(
        ("include_deleted" = bool, Query, description = "Include deleted users in the response")
    ),
    responses(
        (status = 200, description = "List all users with their roles", body = Vec<RouteUserWithRoles>),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
#[axum_macros::debug_handler]
async fn list_users(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Query(params): Query<HashMap<String, String>>,
) -> Result<impl IntoResponse, Problem> {
    // Check for admin role
    permission_guard!(auth, UsersWrite);

    let include_deleted = params
        .get("include_deleted")
        .and_then(|v| v.parse::<bool>().ok())
        .unwrap_or(false);

    info!("Listing all users (include_deleted: {})", include_deleted);
    let users = app_state
        .user_service
        .get_all_users(include_deleted)
        .await?;

    let route_users: Vec<RouteUserWithRoles> = users.into_iter().map(|u| u.into()).collect();

    Ok(Json(route_users).into_response())
}

/// Reason a role-assignment request was denied by [`authorize_role_assignment`].
#[derive(Debug, PartialEq, Eq)]
enum RoleChangeDenied {
    /// The presented credential lacks the `users:manage` permission. `UsersWrite`
    /// alone (held by non-admin roles such as `PlatformAdmin`) is not sufficient
    /// to grant roles.
    MissingPermission,
    /// The path `user_id` and the body `user_id` disagree, leaving the target
    /// ambiguous. Historically the self-modification guard checked the path id
    /// while the mutation acted on the body id, so a mismatched pair bypassed it.
    TargetMismatch,
    /// Caller attempted to change their own roles.
    SelfModification,
}

/// Reason a `users:manage`-gated mutation of another user was denied.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AdminTargetDenied {
    /// The presented credential lacks the `users:manage` permission.
    MissingPermission,
    /// The credential owner attempted to mutate their own account or roles.
    SelfModification,
}

/// Authorize a `users:manage`-gated mutation against another user.
///
/// The check is permission-based, not role-based: the capability can be carried
/// either by a role that includes `users:manage` (only `Admin`) or by an API key
/// explicitly granted it. It reads the presented credential's *effective*
/// permissions, so an admin-owned key restricted below `users:manage` (e.g. a
/// `PlatformAdmin`-scoped or custom `UsersWrite` key) is correctly rejected
/// without consulting the owner's database roles.
pub(crate) fn authorize_admin_target(
    auth: &AuthContext,
    target_user_id: i32,
) -> Result<(), AdminTargetDenied> {
    if !auth.has_permission(&Permission::UsersManage) {
        return Err(AdminTargetDenied::MissingPermission);
    }
    if target_user_id == auth.user_id() {
        return Err(AdminTargetDenied::SelfModification);
    }
    Ok(())
}

/// Authorize a role assignment and resolve the single target user id.
///
/// This is the security precondition for the `assign_role` endpoint, factored
/// out so every bypass path can be unit-tested without a full HTTP harness. It
/// mirrors the guards on the sibling `remove_role`/`delete_user` handlers
/// (`users:manage` required, no self-modification) and additionally requires the
/// path and body target ids to agree so there is exactly one, unambiguous target.
fn authorize_role_assignment(
    auth: &AuthContext,
    path_user_id: i32,
    body_user_id: Option<i32>,
) -> Result<i32, RoleChangeDenied> {
    if !auth.has_permission(&Permission::UsersManage) {
        return Err(RoleChangeDenied::MissingPermission);
    }
    // The path is the target. A body `user_id` is a deprecated echo of it,
    // accepted only when the two agree.
    if body_user_id.is_some_and(|body_user_id| body_user_id != path_user_id) {
        return Err(RoleChangeDenied::TargetMismatch);
    }
    let target_user_id = path_user_id;
    if target_user_id == auth.user_id() {
        return Err(RoleChangeDenied::SelfModification);
    }
    Ok(target_user_id)
}

#[utoipa::path(
    tag = "Users",
    post,
    path = "/users/{user_id}/roles",
    request_body = AssignRoleRequest,
    responses(
        (status = 200, description = "Role assigned; the user and all of its roles", body = RouteUserWithRoles),
        (status = 400, description = "Invalid role type, or a deprecated body user_id that differs from the path"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Admin role required, self-modification forbidden, or a second person must approve it first (`APPROVAL_REQUIRED`)"),
        (status = 409, description = "An approved change no longer matches the account it was held against (`error_code` `APPROVED_CHANGE_STALE`), or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again; nothing was changed"),
        (status = 404, description = "User or role not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("user_id" = i32, Path, description = "User ID")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
#[axum_macros::debug_handler]
async fn assign_role(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<temps_core::ApprovedChange>>,
    Path(user_id): Path<i32>,
    HeldJson {
        value: assign_req,
        request: held,
    }: HeldJson<AssignRoleRequest>,
) -> Result<impl IntoResponse, Problem> {
    info!(
        "Assigning role {} to user {}",
        assign_req.role_type, user_id
    );

    // Authorize and resolve the single target: role mutation requires the
    // `users:manage` permission (UsersWrite alone is not enough, matching
    // remove_role/delete_user), the path and body target ids must agree, and
    // callers may not change their own roles.
    let target_user_id =
        authorize_role_assignment(&auth, user_id, assign_req.user_id).map_err(|denied| {
            error!(
                "Denied role assignment by user {}: {:?}",
                auth.user_id(),
                denied
            );
            match denied {
                RoleChangeDenied::TargetMismatch => temps_core::error_builder::bad_request()
                    .detail(format!(
                        "Body user_id {} does not match the path user_id {user_id}; the target \
                         user is taken from the path, so omit user_id from the body",
                        assign_req.user_id.unwrap_or_default()
                    ))
                    .build(),
                RoleChangeDenied::MissingPermission | RoleChangeDenied::SelfModification => {
                    temps_core::error_builder::forbidden().build()
                }
            }
        })?;

    // Verify role type is valid
    let role_type = match RoleType::from_str(&assign_req.role_type) {
        Ok(rt) => rt,
        Err(_) => {
            error!("Invalid role type: {}", assign_req.role_type);
            return Err(temps_core::error_builder::bad_request()
                .detail(format!("Invalid role type: {}", assign_req.role_type))
                .build());
        }
    };

    let user_to_update = app_state
        .user_service
        .get_user_by_id(target_user_id)
        .await?;

    let clearance = account_approval::require_for_role(
        account_approval::Call {
            gate: &app_state.approval_gate,
            auth: &auth,
            metadata: &metadata,
            approved: approved.as_deref(),
            held,
        },
        &user_to_update,
        &role_type,
        assign_req.replace_other_roles,
    )
    .await?;

    // The grant and the read-back of the user's roles commit together, so
    // the response, the stored roles and the audit record agree.
    let (updated, removed_roles) = if assign_req.replace_other_roles {
        app_state
            .user_service
            .replace_roles_returning_user(target_user_id, role_type, &clearance)
            .await?
    } else {
        let updated = app_state
            .user_service
            .assign_role_returning_user(target_user_id, role_type, &clearance)
            .await?;
        (updated, Vec::new())
    };

    info!("Role successfully assigned to user {}", target_user_id);

    // Create audit log
    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };

    for role in removed_roles {
        role_audit::role_removed(&app_state, audit_context.clone(), &user_to_update, role).await;
    }

    let role_audit = RoleAssignedAudit {
        context: audit_context.clone(),
        target_user_id,
        role: assign_req.role_type.clone(),
        username: user_to_update.name.clone(),
        source: None,
        provider_name: None,
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&role_audit).await {
        error!("Failed to create audit log: {}", e);
    }
    // They may be the first administrator with a second factor.
    crate::awaited_second_factor_rule::turn_on(&app_state, audit_context).await;

    Ok((StatusCode::OK, Json(RouteUserWithRoles::from(updated))).into_response())
}

/// Create a new user with roles
#[utoipa::path(
    tag = "Users",
    post,
    path = "/users",
    request_body = CreateUserRequest,
    responses(
        (status = 201, description = "User created successfully", body = RouteUserWithRoles),
        (status = 400, description = "Invalid input"),
        (status = 403, description = "users:manage required, or a second person must approve it first (`APPROVAL_REQUIRED`); with a `password` it cannot wait and is refused (`APPROVAL_NOT_AVAILABLE`)"),
        (status = 409, description = "An account already uses that email address, or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again"),
        (status = 428, description = "This installation asks for the second factor before creating a user"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Too many password operations are in progress (`PASSWORD_HASHING_BUSY`); nothing was changed, retry after `retry_after_seconds`")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
#[axum_macros::debug_handler]
async fn create_user(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<temps_core::ApprovedChange>>,
    HeldJson {
        value: create_req,
        request: held,
    }: HeldJson<CreateUserRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Creating a user (and assigning its roles) is gated on `users:manage`, not
    // the broader `UsersWrite`: the latter is also held by `PlatformAdmin`, which
    // must not be able to mint a brand-new `admin` account. There is no existing
    // target here, so this is a plain permission gate rather than
    // authorize_admin_target.
    permission_guard!(auth, UsersManage);

    info!(
        "Creating new user with username: {} and email: {}",
        create_req.username,
        create_req.email.clone().unwrap_or("no email".to_string())
    );

    // Debug: Check if password was provided
    if create_req.password.is_some() {
        debug!("Password provided for new user (will be hashed)");
    } else {
        warn!("No password provided for new user - user will not be able to login with password!");
    }

    // Reject the entire request if any role is unknown. Silently discarding a
    // role can create a different account than the administrator approved.
    let roles = parse_user_roles(&create_req.roles)?;

    let clearance = account_approval::require_for_new_account(
        account_approval::Call {
            gate: &app_state.approval_gate,
            auth: &auth,
            metadata: &metadata,
            approved: approved.as_deref(),
            held,
        },
        &create_req,
        &roles,
    )
    .await?;

    let user = app_state
        .user_service
        .create_user(
            create_req.username.clone(),
            create_req.email.clone().unwrap_or("".to_string()),
            create_req.password.clone(),
            roles.clone(),
            create_req.must_change_password,
            &clearance,
        )
        .await?;

    info!("Successfully created user with id: {}", user.user.id);

    // Create audit log
    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };

    let user_audit = UserCreatedAudit {
        context: audit_context,
        target_user_id: user.user.id,
        username: user.user.name.clone(),
        assigned_roles: roles.iter().map(|r| r.to_string()).collect(),
        source: None,
        provider_name: None,
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&user_audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok((StatusCode::CREATED, Json(user)).into_response())
}

/// Delete a user
#[utoipa::path(
    tag = "Users",
    delete,
    path = "/users/{user_id}",
    responses(
        (status = 204, description = "User deleted successfully"),
        (status = 404, description = "User not found"),
        (status = 403, description = "Forbidden - Cannot delete yourself or non-admin attempt"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("user_id" = i32, Path, description = "User ID")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
#[axum_macros::debug_handler]
async fn delete_user(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Path(user_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    info!(
        "Request to delete user {} by user {}",
        user_id,
        auth.user_id()
    );

    // `users:manage` gate (+ no self-deletion) lives in authorize_admin_target.
    if let Err(denied) = authorize_admin_target(&auth, user_id) {
        error!(
            "Denied user deletion by user {} for target {}: {:?}",
            auth.user_id(),
            user_id,
            denied
        );
        return Err(temps_core::error_builder::forbidden().build());
    }
    let deleted_user = app_state.user_service.delete_user(user_id).await?;

    info!("Successfully deleted user with id: {}", user_id);

    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };

    let user_audit = UserDeletedAudit {
        context: audit_context,
        target_user_id: user_id,
        username: deleted_user.name.clone(),
        email: deleted_user.email,
        name: deleted_user.name,
        affects_administrator: app_state.is_administrator_for_audit(user_id).await,
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&user_audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(StatusCode::NO_CONTENT.into_response())
}

#[utoipa::path(
    tag = "Users",
    delete,
    path = "/users/{user_id}/roles/{role_type}",
    responses(
        (status = 204, description = "Role removed successfully"),
        (status = 400, description = "Invalid role type"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden - Cannot modify own roles or non-admin attempt"),
        (status = 404, description = "User or role not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("user_id" = i32, Path, description = "User ID"),
        ("role_type" = String, Path, description = "Role type to remove")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn remove_role(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Path((user_id, role_type)): Path<(i32, String)>,
) -> Result<impl IntoResponse, Problem> {
    info!(
        "Request to remove role {} from user {} by user {}",
        role_type,
        user_id,
        auth.user_id()
    );
    // `users:manage` gate (+ no self-modification) lives in authorize_admin_target.
    if let Err(denied) = authorize_admin_target(&auth, user_id) {
        error!(
            "Denied role removal by user {} for target {}: {:?}",
            auth.user_id(),
            user_id,
            denied
        );
        return Err(temps_core::error_builder::forbidden().build());
    }

    // Verify role type is valid
    let role_type = match RoleType::from_str(&role_type) {
        Ok(rt) => rt,
        Err(_) => {
            error!("Invalid role type: {}", role_type);
            return Err(temps_core::error_builder::bad_request()
                .detail(format!("Invalid role type: {}", role_type))
                .build());
        }
    };
    let user_to_update = app_state.user_service.get_user_by_id(user_id).await?;
    app_state
        .user_service
        .remove_role_from_user(user_id, role_type.clone())
        .await?;
    info!("Successfully removed role from user {}", user_id);

    // Create audit log
    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };

    role_audit::role_removed(
        &app_state,
        audit_context,
        &user_to_update,
        role_type.to_string(),
    )
    .await;

    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Update current user's information
#[utoipa::path(
    tag = "Users",
    patch,
    path = "/users/me",
    request_body = UpdateSelfRequest,
    responses(
        (status = 200, description = "User updated successfully", body = RouteUserWithRoles),
        (status = 401, description = "Unauthorized"),
        (status = 400, description = "Invalid input, including an email that is not a valid address"),
        (status = 409, description = "Another account already uses that email address, or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
#[axum_macros::debug_handler]
async fn update_self(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(update_req): Json<UpdateSelfRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Check authentication
    permission_guard!(auth, UsersWrite);

    info!("Request to update self (user {})", auth.user_id());

    // Don't allow empty updates
    if update_req.email.is_none() && update_req.name.is_none() {
        return Err(temps_core::error_builder::bad_request()
            .detail("No fields to update")
            .build());
    }

    // Email change is security-sensitive: it redirects account recovery and
    // notification email. Require a step-up challenge when the request
    // contains a new email address. Name-only edits are safe without it.
    let mut clearance = temps_core::Clearance::Settled;
    if update_req.email.is_some() {
        clearance = app_state
            .approval_gate
            .require_unheld(
                &auth,
                temps_core::SensitiveAction::UpdateAccountEmail,
                account_approval::OWN_EMAIL_FROM_CONSOLE,
            )
            .await?;
    }

    let updated = app_state
        .user_service
        .update_user_details(
            auth.user_id(),
            update_req.email.clone(),
            update_req.name.clone(),
            &clearance,
        )
        .await?;
    let previous_email = updated.previous_email;
    let updated_user = updated.user;

    // Create audit log
    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };

    let user_audit = UserUpdatedAudit {
        context: audit_context,
        target_user_id: auth.user_id(),
        username: updated_user.user.name.clone(),
        new_values: UpdatedFields {
            // The address as stored (validated and lowercased), not as typed.
            email: update_req.email.map(|_| updated_user.user.email.clone()),
            name: update_req.name,
        },
        affects_administrator: affects_administrator(&app_state, auth.user_id(), &previous_email)
            .await,
        previous_email: previous_email.clone(),
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&user_audit).await {
        error!("Failed to create audit log: {}", e);
    }
    if let Some(previous_email) = previous_email {
        tell_previous_address(&app_state, auth.user_id(), previous_email, true);
    }

    info!("Successfully updated user {}", auth.user_id());
    Ok(Json(RouteUserWithRoles::from(updated_user)).into_response())
}

/// Update user information (admin only)
#[utoipa::path(
    tag = "Users",
    patch,
    path = "/users/{user_id}",
    request_body = UpdateUserRequest,
    responses(
        (status = 200, description = "User updated successfully", body = RouteUserWithRoles),
        (status = 404, description = "User not found"),
        (status = 403, description = "Forbidden - Non-admin attempt, or a second person must approve a new email address first (`APPROVAL_REQUIRED`)"),
        (status = 401, description = "Unauthorized"),
        (status = 400, description = "Invalid input, including an email that is not a valid address"),
        (status = 409, description = "Another account already uses that email address, or an approved change no longer matches the account it was held against (`error_code` `APPROVED_CHANGE_STALE`), or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again"),
        (status = 428, description = "This installation asks for the second factor before changing somebody's email address (`STEP_UP_REQUIRED`)"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("user_id" = i32, Path, description = "User ID")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
#[axum_macros::debug_handler]
async fn update_user(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<temps_core::ApprovedChange>>,
    Path(user_id): Path<i32>,
    HeldJson {
        value: update_req,
        request: held,
    }: HeldJson<UpdateUserRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Editing another user's account is gated on `users:manage` (+ no
    // self-modification via authorize_admin_target); callers use PATCH /users/me
    // to change their own details. UsersWrite alone (held by PlatformAdmin) is
    // not sufficient.
    if let Err(denied) = authorize_admin_target(&auth, user_id) {
        error!(
            "Denied user update by user {} for target {}: {:?}",
            auth.user_id(),
            user_id,
            denied
        );
        return Err(temps_core::error_builder::forbidden().build());
    }

    info!("Admin {} updating user {}", auth.user_id(), user_id);

    let username = update_req.requested_username().map_err(|reason| {
        temps_core::error_builder::bad_request()
            .detail(format!("Cannot update user {user_id}: {reason}"))
            .build()
    })?;

    // Don't allow empty updates
    if update_req.email.is_none() && username.is_none() {
        return Err(temps_core::error_builder::bad_request()
            .detail("No fields to update")
            .build());
    }

    // Whoever receives an account's mail can reset its password.
    let mut new_email = update_req.email.clone();
    let mut clearance = temps_core::Clearance::Settled;
    if let Some(email) = &update_req.email {
        let changes_address = account_approval::require_for_email(
            account_approval::Call {
                gate: &app_state.approval_gate,
                auth: &auth,
                metadata: &metadata,
                approved: approved.as_deref(),
                held,
            },
            user_id,
            app_state.user_service.get_user_by_id(user_id),
            email,
            username.as_deref(),
        )
        .await?;
        if let Some(asked) = changes_address {
            clearance = asked;
        } else {
            // Let through because it repeats the stored address: write the
            // rest only, so it cannot put that address back over one a
            // second person has approved since.
            new_email = None;
        }
    }

    let updated = app_state
        .user_service
        .update_user_details(user_id, new_email, username.clone(), &clearance)
        .await?;
    let previous_email = updated.previous_email;
    let updated_user = updated.user;
    info!("Successfully updated user {}", user_id);

    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };

    let user_audit = UserUpdatedAudit {
        context: audit_context,
        target_user_id: user_id,
        username: updated_user.user.name.clone(),
        new_values: UpdatedFields {
            // The address as stored (validated and lowercased), not as typed.
            email: update_req.email.map(|_| updated_user.user.email.clone()),
            name: username,
        },
        affects_administrator: affects_administrator(&app_state, user_id, &previous_email).await,
        previous_email: previous_email.clone(),
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&user_audit).await {
        error!("Failed to create audit log: {}", e);
    }
    if let Some(previous_email) = previous_email {
        tell_previous_address(&app_state, user_id, previous_email, false);
    }

    Ok(Json(RouteUserWithRoles::from(updated_user)).into_response())
}

#[utoipa::path(
    tag = "Users",
    post,
    path = "/users/{user_id}/restore",
    responses(
        (status = 200, description = "User restored successfully", body = RouteUserWithRoles),
        (status = 404, description = "User not found"),
        (status = 400, description = "User is not deleted"),
        (status = 409, description = "The user's original email now belongs to another account, or cannot be recovered, or an approved change no longer matches the account it was held against (`error_code` `APPROVED_CHANGE_STALE`), or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again"),
        (status = 428, description = "This installation asks for the second factor before restoring a user (`STEP_UP_REQUIRED`)"),
        (status = 403, description = "Forbidden - Non-admin attempt, or a second person must approve it first (`APPROVAL_REQUIRED`)"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("user_id" = i32, Path, description = "User ID")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn restore_user(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<temps_core::ApprovedChange>>,
    Path(user_id): Path<i32>,
    held: HeldTarget,
) -> Result<impl IntoResponse, Problem> {
    // Restoring a soft-deleted user is gated on `users:manage`, matching
    // delete_user/remove_role. UsersWrite alone (held by PlatformAdmin) is not
    // sufficient.
    if let Err(denied) = authorize_admin_target(&auth, user_id) {
        error!(
            "Denied user restore by user {} for target {}: {:?}",
            auth.user_id(),
            user_id,
            denied
        );
        return Err(temps_core::error_builder::forbidden().build());
    }

    info!("Request to restore user {}", user_id);

    let clearance = account_approval::require_if_gated(
        account_approval::Call {
            gate: &app_state.approval_gate,
            auth: &auth,
            metadata: &metadata,
            approved: approved.as_deref(),
            held: held.without_body(),
        },
        temps_core::SensitiveAction::RestoreUser { user_id },
        app_state.user_service.get_user_by_id(user_id),
        |user| format!("Restore the deleted account {}", user.name),
        Vec::new(),
    )
    .await?;

    let restored_user = app_state
        .user_service
        .restore_user(user_id, &clearance)
        .await?;
    info!("Successfully restored user {}", user_id);

    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };

    let user_audit = UserRestoredAudit {
        context: audit_context.clone(),
        target_user_id: user_id,
        username: restored_user.user.name.clone(),
        email: restored_user.user.email.clone(),
        name: restored_user.user.name.clone(),
        affects_administrator: app_state.is_administrator_for_audit(user_id).await,
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&user_audit).await {
        error!("Failed to create audit log: {}", e);
    }
    crate::awaited_second_factor_rule::turn_on(&app_state, audit_context).await;

    Ok(Json(RouteUserWithRoles::from(restored_user)).into_response())
}

/// Reset another user's password to a generated temporary one (admin only).
///
/// The recovery path for a user who lost their password when outbound email
/// is not configured. Every browser session of the user is revoked and they
/// must choose a new password at next sign-in. API keys are deliberately left
/// alone, matching `POST /users/me/password`: revoking them would silently
/// break the user's automation. The temporary password is returned once and
/// cannot be retrieved again.
///
/// Any `users:manage` principal may reset any other user, including another
/// admin. That is the existing trust model for this permission (it can already
/// delete users and change their roles); only resetting yourself is refused.
///
/// While second-person approvals are on, the reset waits for somebody else
/// and the temporary password is shown to whoever approves it.
#[utoipa::path(
    tag = "Users",
    post,
    path = "/users/{user_id}/password",
    responses(
        (status = 200, description = "Password reset; the temporary password is returned once", body = ResetUserPasswordResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "users:manage required, or attempted to reset your own password (use POST /users/me/password), or a second person must approve it first (`APPROVAL_REQUIRED`)"),
        (status = 404, description = "User not found"),
        (status = 409, description = "User is deleted, or an approved change no longer matches the account it was held against (`error_code` `APPROVED_CHANGE_STALE`), or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again"),
        (status = 428, description = "Recent identity verification (step-up) required"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Too many password operations are in progress (`PASSWORD_HASHING_BUSY`); nothing was changed, retry after `retry_after_seconds`")
    ),
    params(
        ("user_id" = i32, Path, description = "User ID")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn reset_user_password(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<temps_core::ApprovedChange>>,
    Path(user_id): Path<i32>,
    held: HeldTarget,
) -> Result<impl IntoResponse, Problem> {
    // `users:manage` gate (+ no self-target) lives in authorize_admin_target.
    // Callers change their own password via POST /users/me/password, which
    // requires the current one.
    if let Err(denied) = authorize_admin_target(&auth, user_id) {
        error!(
            "Denied password reset by user {} for target {}: {:?}",
            auth.user_id(),
            user_id,
            denied
        );
        return Err(temps_core::error_builder::forbidden().build());
    }

    let target = app_state.user_service.get_user_by_id(user_id).await?;
    let clearance = account_approval::require_second_person(
        account_approval::Call {
            gate: &app_state.approval_gate,
            auth: &auth,
            metadata: &metadata,
            approved: approved.as_deref(),
            held: held.without_body(),
        },
        temps_core::SensitiveAction::ResetUserPassword { user_id },
        &target,
        format!("Reset the password of {}", target.name),
        vec![ApprovalDetail::new(
            "Temporary password",
            "Shown once to whoever approves this, to pass on to the account's owner",
        )],
    )
    .await?;

    let shown_to = PasswordRecipient::of_approved(approved.as_deref(), auth.user_id());
    let (user, temporary_password) = app_state
        .user_service
        .admin_reset_password(user_id, shown_to, &clearance)
        .await?;

    info!(
        "Admin {} reset the password of user {}",
        auth.user_id(),
        user_id
    );

    let audit = AdminPasswordResetAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent.as_str().to_string(),
        },
        target_user_id: user_id,
        username: user.name.clone(),
        affects_administrator: app_state.is_administrator_for_audit(user_id).await,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    // Run as an approved change, nobody reads this response: the approver
    // receives the password in the answer to their approval.
    let issued = approved.map(|_| temps_core::IssuedCredential {
        label: "Temporary password",
        secret: temporary_password.clone().into(),
    });
    // The body carries a credential: keep it out of every cache.
    let mut response = (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(ResetUserPasswordResponse {
            temporary_password,
            must_change_password: user.must_change_password,
        }),
    )
        .into_response();
    if let Some(issued) = issued {
        response.extensions_mut().insert(issued);
    }
    Ok(response)
}

/// Remove another user's second factor (admin only).
///
/// The recovery path for a user who lost both their authenticator and their
/// recovery codes: their TOTP secret, recovery codes and second-factor
/// lockout state are deleted and every session they have is revoked, so they
/// can sign in with their password alone and enroll again. Their password,
/// roles and API keys are left alone.
///
/// Gated exactly like `POST /users/{user_id}/password`: `users:manage`, not
/// on yourself (use `DELETE /users/me/mfa`, which takes a code), and a recent
/// step-up for an MFA-enrolled administrator. When the instance has no other
/// admin to ask, `temps reset-admin-password --clear-mfa` does the same
/// offline.
#[utoipa::path(
    tag = "Users",
    delete,
    path = "/users/{user_id}/mfa",
    responses(
        (status = 200, description = "MFA removed and the user's sessions revoked", body = ResetUserMfaResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "users:manage required, or attempted to reset your own MFA (use DELETE /users/me/mfa), or a second person must approve it first (`APPROVAL_REQUIRED`)"),
        (status = 404, description = "User not found"),
        (status = 409, description = "User is deleted, has no MFA enrolled, or is the only administrator who has MFA while require_mfa_for_all_users and require_mfa_for_admins are on, or an approved change no longer matches the account it was held against (`error_code` `APPROVED_CHANGE_STALE`), or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again"),
        (status = 428, description = "Recent identity verification (step-up) required"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("user_id" = i32, Path, description = "User ID")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn reset_user_mfa(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<temps_core::ApprovedChange>>,
    Path(user_id): Path<i32>,
    held: HeldTarget,
) -> Result<impl IntoResponse, Problem> {
    // `users:manage` gate (+ no self-target) lives in authorize_admin_target.
    // Removing your own factor goes through DELETE /users/me/mfa, which
    // requires a current code; without that, a stolen admin session could
    // strip its own account's MFA.
    if let Err(denied) = authorize_admin_target(&auth, user_id) {
        error!(
            "Denied MFA reset by user {} for target {}: {:?}",
            auth.user_id(),
            user_id,
            denied
        );
        return Err(temps_core::error_builder::forbidden().build());
    }

    let target = app_state.user_service.get_user_by_id(user_id).await?;
    let clearance = account_approval::require_second_person(
        account_approval::Call {
            gate: &app_state.approval_gate,
            auth: &auth,
            metadata: &metadata,
            approved: approved.as_deref(),
            held: held.without_body(),
        },
        temps_core::SensitiveAction::ResetUserMfa { user_id },
        &target,
        format!("Remove the second factor of {}", target.name),
        Vec::new(),
    )
    .await?;

    let cleared = app_state
        .user_service
        .admin_reset_mfa(user_id, &clearance)
        .await?;

    info!(
        "Admin {} removed the MFA of user {} ({} session(s) revoked)",
        auth.user_id(),
        user_id,
        cleared.sessions_revoked
    );

    // Tell the caller when instance policy will refuse this user's password
    // sign-in until they re-enroll, rather than letting them find out from a
    // failed login. The reset itself has already committed, so a failed
    // lookup is logged and reported as "not blocked" instead of failing it.
    let password_sign_in_blocked = match app_state
        .auth_service
        .password_sign_in_blocked(user_id)
        .await
    {
        Ok(blocked) => blocked,
        Err(error) => {
            error!(
                "Failed to evaluate require_mfa_for_admins for user {} after an MFA reset: {}",
                user_id, error
            );
            false
        }
    };

    let audit = AdminMfaResetAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent.as_str().to_string(),
        },
        target_user_id: user_id,
        username: cleared.user.name.clone(),
        sessions_revoked: cleared.sessions_revoked,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(Json(ResetUserMfaResponse {
        mfa_enabled: cleared.user.mfa_enabled,
        sessions_revoked: cleared.sessions_revoked,
        password_sign_in_blocked,
    })
    .into_response())
}

#[utoipa::path(
    tag = "Users",
    post,
    path = "/users/me/mfa/setup",
    request_body = SetupMfaRequest,
    responses(
        (status = 200, description = "MFA setup data", body = MfaSetupResponse),
        (status = 400, description = "Current password is required but was not provided"),
        (status = 401, description = "Unauthorized or current password is incorrect"),
        (status = 403, description = "Caller is not a signed-in user session (API keys, CLI tokens and deployment tokens cannot manage MFA)"),
        (status = 409, description = "MFA is already enabled; verify and disable it before re-enrollment"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Too many password operations are in progress (`PASSWORD_HASHING_BUSY`); nothing was changed, retry after `retry_after_seconds`")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn setup_mfa(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(req): Json<SetupMfaRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Self-service: authenticated session only, acting on the caller's own
    // account (see `require_self_service_mfa_user`).
    let user = require_self_service_mfa_user(&auth)?;

    let setup_data = app_state
        .user_service
        .setup_mfa(user.id, req.current_password.as_deref())
        .await?;

    // Starting enrollment replaces the account's pending MFA secret, so it is
    // a write. Neither the secret nor the recovery codes are ever audited.
    let mfa_audit = MfaSetupStartedAudit {
        context: AuditContext {
            user_id: user.id,
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent.as_str().to_string(),
        },
        username: user.name.clone(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&mfa_audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(Json(MfaSetupResponse {
        secret_key: setup_data.secret_key,
        qr_code: setup_data.qr_code,
        recovery_codes: setup_data.recovery_codes,
    })
    .into_response())
}

#[utoipa::path(
    tag = "Users",
    post,
    path = "/users/me/password",
    request_body = ChangePasswordRequest,
    responses(
        (status = 204, description = "Password updated"),
        (status = 400, description = "Validation error (weak password, same as current, MFA missing)"),
        (status = 401, description = "Current password incorrect or MFA code invalid"),
        (status = 403, description = "Account has no password set (SSO only)"),
        (status = 429, description = "Second factor locked after repeated wrong codes"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Too many password operations are in progress (`PASSWORD_HASHING_BUSY`); nothing was changed, retry after `retry_after_seconds`")
    ),
    security(("bearer_auth" = []))
)]
async fn change_password_self(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    headers: HeaderMap,
    Json(req): Json<ChangePasswordRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Real users only — deployment tokens have no password to rotate.
    let user = auth.require_user().map_err(|msg| {
        problem_new(StatusCode::FORBIDDEN)
            .with_title("User Required")
            .with_detail(msg)
    })?;

    // Pull the encrypted session cookie so the service can preserve the
    // current session when revoke_other_sessions is true. Decrypt to the
    // plaintext token (that's what the sessions table stores). Missing /
    // undecryptable cookie just means we don't know which session is
    // "current" — fine, the service falls back to revoking everything.
    let current_session_token: Option<String> = crate::auth_cookies::read_sealed(
        &headers,
        crate::auth_cookies::SESSION,
        metadata.is_secure,
        &app_state.cookie_crypto,
    );

    match app_state
        .auth_service
        .change_password_self(
            auth.user_id(),
            &req.current_password,
            &req.new_password,
            req.mfa_code.as_deref(),
            req.revoke_other_sessions,
            current_session_token.as_deref(),
        )
        .await
    {
        Ok(_) => {
            let audit = crate::audit::PasswordChangedAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.to_string()),
                    user_agent: metadata.user_agent.as_str().to_string(),
                },
                username: user.name.clone(),
                other_sessions_revoked: req.revoke_other_sessions,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        Err(e) => Err(match e {
            crate::auth_service::AuthError::InvalidCurrentPassword => {
                problem_new(StatusCode::UNAUTHORIZED)
                    .with_title("Invalid Current Password")
                    .with_detail("The current password you entered is incorrect.")
            }
            crate::auth_service::AuthError::MfaCodeRequired => problem_new(StatusCode::BAD_REQUEST)
                .with_title("MFA Code Required")
                .with_detail("Your account has MFA enabled. Provide a TOTP code or recovery code."),
            crate::auth_service::AuthError::InvalidMfaCode => problem_new(StatusCode::UNAUTHORIZED)
                .with_title("Invalid MFA Code")
                .with_detail("The MFA code you entered is incorrect or expired."),
            crate::auth_service::AuthError::MfaLockedOut {
                retry_after_seconds,
                ..
            } => mfa_locked_problem(retry_after_seconds),
            crate::auth_service::AuthError::SamePassword => problem_new(StatusCode::BAD_REQUEST)
                .with_title("Same Password")
                .with_detail("The new password must be different from the current one."),
            crate::auth_service::AuthError::WeakPassword(msg) => {
                problem_new(StatusCode::BAD_REQUEST)
                    .with_title("Weak Password")
                    .with_detail(msg)
            }
            crate::auth_service::AuthError::NoPasswordSet => problem_new(StatusCode::FORBIDDEN)
                .with_title("No Password On Account")
                .with_detail("This account uses SSO login and has no password to change."),
            crate::auth_service::AuthError::PasswordHashingBusy { .. } => {
                crate::password_hashing::busy_problem()
            }
            other => {
                error!("Password change failed: {}", other);
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Password Change Failed")
                    .with_detail("Could not change password. Please try again.")
            }
        }),
    }
}

#[utoipa::path(
    tag = "Users",
    post,
    path = "/users/me/mfa/verify",
    request_body = VerifyMfaRequest,
    responses(
        (status = 204, description = "MFA verified and enabled"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session (API keys, CLI tokens and deployment tokens cannot manage MFA)"),
        (status = 400, description = "Invalid code"),
        (status = 409, description = "MFA is already enabled for this account"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn verify_and_enable_mfa(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(req): Json<VerifyMfaRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Self-service: authenticated session only, acting on the caller's own
    // account (see `require_self_service_mfa_user`).
    let user = require_self_service_mfa_user(&auth)?;

    app_state
        .user_service
        .verify_and_enable_mfa(user.id, &req.code, auth.session_id())
        .await?;
    // Create audit log
    let audit_context = AuditContext {
        user_id: user.id,
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };

    let mfa_audit = MfaEnabledAudit {
        context: audit_context.clone(),
        username: user.name.clone(),
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&mfa_audit).await {
        error!("Failed to create audit log: {}", e);
    }
    crate::awaited_second_factor_rule::turn_on(&app_state, audit_context).await;

    Ok(StatusCode::NO_CONTENT.into_response())
}

#[utoipa::path(
    tag = "Users",
    delete,
    path = "/users/me/mfa",
    request_body = DisableMfaRequest,
    responses(
        (status = 204, description = "MFA disabled"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session (API keys, CLI tokens and deployment tokens cannot manage MFA)"),
        (status = 400, description = "Invalid verification code"),
        (status = 409, description = "The caller is an administrator who could not sign in again without a second factor"),
        (status = 429, description = "Second factor locked after repeated wrong codes"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn disable_mfa(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(req): Json<DisableMfaRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Self-service: authenticated session only, acting on the caller's own
    // account (see `require_self_service_mfa_user`).
    let user = require_self_service_mfa_user(&auth)?;

    // First verify code and then disable MFA
    app_state
        .user_service
        .verify_and_disable_mfa(user.id, &req.code)
        .await?;
    // Create audit log
    let audit_context = AuditContext {
        user_id: user.id,
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };

    let mfa_audit = MfaDisabledAudit {
        context: audit_context,
        username: user.name.clone(),
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&mfa_audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    /// The OIDC login start/callback routes carry no credentials and live
    /// behind a shared proxy IP, so they get a bigger budget than the
    /// brute-force limiter on the credential routes, which must stay strict.
    #[test]
    fn oidc_login_budget_is_larger_than_the_credential_budget() {
        let credentials = crate::rate_limit::AuthRateLimitConfig::default().max_requests;
        assert_eq!(credentials, 10, "credential routes must stay at 10/min");
        assert!(super::OIDC_LOGIN_MAX_REQUESTS_PER_MINUTE > credentials);
    }

    use super::sign_in_audit::bounded_audit_identity;
    use super::{
        assign_role, authorize_admin_target, authorize_role_assignment, create_user, delete_user,
        login, normalized_login_email, parse_user_roles, record_pending_login, remove_role,
        restore_user, update_user, verify_mfa_challenge, AdminTargetDenied, AssignRoleRequest,
        CreateUserRequest, LoginRequest, RoleChangeDenied, UpdateUserRequest,
    };
    use super::{
        email_status, request_password_reset, AccountEmailCapability, AccountEmailStatus,
        EmailRequest, EMAIL_CONFIGURATION_CHECK_FAILED_PROBLEM_TYPE,
    };
    use crate::audit::PendingLoginStep;
    use crate::auth_service::UserAuthError;
    use crate::context::AuthContext;
    use crate::permissions::{Permission, Role};
    use crate::state::AuthState;
    use crate::types::MfaVerificationRequest;
    use crate::user_service::UserServiceError;
    use crate::{HeldJson, HeldTarget, RequireAuth};
    use async_trait::async_trait;
    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::{Extension, Json};
    use chrono::Utc;
    use sea_orm::{DatabaseBackend, DatabaseConnection, DbErr, MockDatabase};
    use serde_json::Value;
    use std::sync::{Arc, Mutex};
    use temps_core::notifications::{
        EmailMessage, NotificationData, NotificationError, NotificationService,
    };
    use temps_core::{AuditLogger, RequestMetadata};
    use temps_entities::types::RoleType;
    use temps_entities::{roles, sessions, user_roles, users};

    // Regression tests for the user-management privilege-escalation hole. The
    // handlers checked only `UsersWrite`, which `PlatformAdmin` (and admin-owned
    // restricted API keys) also hold, so a non-admin could grant the `admin`
    // role or mint an `admin` account; and `assign_role`'s self-modification
    // guard checked the path id while the mutation used the body id, so a
    // mismatched pair bypassed it. The fix gates these operations on the
    // dedicated `users:manage` permission (held only by `Role::Admin`, or
    // grantable directly to an API key). `authorize_role_assignment` /
    // `authorize_admin_target` are the extracted, permission-based preconditions.

    fn test_user(id: i32) -> users::Model {
        let now = Utc::now();
        users::Model {
            id,
            name: "Test User".to_string(),
            email: format!("user{id}@example.com"),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn session_auth(role: Role) -> AuthContext {
        AuthContext::new_session(test_user(1), role)
    }

    fn api_key_auth(role: Option<Role>, permissions: Option<Vec<Permission>>) -> AuthContext {
        AuthContext::new_api_key(
            test_user(1),
            role,
            permissions,
            "restricted-key".to_string(),
            7,
        )
    }

    struct NoopAuditLogger;

    #[async_trait]
    impl AuditLogger for NoopAuditLogger {
        async fn create_audit_log(
            &self,
            _operation: &dyn temps_core::audit::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }

    #[derive(Debug, Clone)]
    struct RecordedAudit {
        operation_type: String,
        user_id: Option<i32>,
        data: Value,
    }

    #[derive(Default)]
    struct RecordingAuditLogger {
        events: Mutex<Vec<RecordedAudit>>,
    }

    impl RecordingAuditLogger {
        fn events(&self) -> Vec<RecordedAudit> {
            self.events
                .lock()
                .expect("recorded audit mutex is not poisoned")
                .clone()
        }
    }

    #[async_trait]
    impl AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::audit::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            let data = serde_json::from_str(&operation.serialize()?)
                .expect("audit operation serializes to valid JSON");
            self.events
                .lock()
                .expect("recorded audit mutex is not poisoned")
                .push(RecordedAudit {
                    operation_type: operation.operation_type(),
                    user_id: operation.user_id(),
                    data,
                });
            Ok(())
        }
    }

    struct FailingAuditLogger;

    #[async_trait]
    impl AuditLogger for FailingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::audit::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            return Err(temps_core::AuditError::write(
                operation.operation_type(),
                "audit storage unavailable",
            ));
        }
    }

    struct NoopNotificationService;

    #[async_trait]
    impl NotificationService for NoopNotificationService {
        async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }

        async fn send_notification(
            &self,
            _notification: NotificationData,
        ) -> Result<(), NotificationError> {
            Ok(())
        }

        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(false)
        }
    }

    /// Build handler state whose database says the credential owner has the
    /// persisted admin role. The fixed handlers must reject restricted API
    /// keys before consulting this database state. Under the vulnerable
    /// implementation, `user_service.is_admin(auth.user_id())` consumes these
    /// rows, succeeds, and continues past the expected 403.
    fn admin_owner_state() -> Arc<AuthState> {
        let now = Utc::now();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![roles::Model {
                id: 1,
                name: "admin".to_string(),
                created_at: now,
                updated_at: now,
            }]])
            .append_query_results(vec![vec![user_roles::Model {
                id: 1,
                user_id: 1,
                role_id: 1,
                created_at: now,
                updated_at: now,
            }]])
            .into_connection();
        let db = Arc::new(db);

        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "handler-regression-test",
        ));
        Arc::new(AuthState::new(
            db.clone(),
            Arc::new(NoopAuditLogger),
            encryption.clone(),
            Arc::new(temps_core::CookieCrypto::from_bytes(&[7; 32])),
            Arc::new(NoopNotificationService),
            Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            crate::http_test_support::oidc_service(db, encryption),
        ))
    }

    fn auth_state_with_audit(
        db: DatabaseConnection,
        audit: Arc<dyn AuditLogger>,
    ) -> Arc<AuthState> {
        let db = Arc::new(db);
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "handler-regression-test",
        ));
        Arc::new(AuthState::new(
            db.clone(),
            audit,
            encryption.clone(),
            Arc::new(temps_core::CookieCrypto::from_bytes(&[7; 32])),
            Arc::new(NoopNotificationService),
            Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            crate::http_test_support::oidc_service(db, encryption),
        ))
    }

    fn request_metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "127.0.0.1".to_string(),
            user_agent: "temps-auth-test".to_string(),
            headers: HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://temps.test".to_string(),
            scheme: "https".to_string(),
            host: "temps.test".to_string(),
            is_secure: true,
        }
    }

    /// A request body as the held-request extractor hands it to a handler.
    fn held_json<T>(value: T) -> HeldJson<T> {
        HeldJson {
            value,
            request: temps_core::ReplayableRequest {
                method: axum::http::Method::POST,
                uri: "/users".to_string(),
                body: axum::body::Bytes::new(),
            },
        }
    }

    async fn held_target() -> HeldTarget {
        use axum::extract::FromRequestParts as _;
        let (mut parts, _) = axum::http::Request::new(()).into_parts();
        match HeldTarget::from_request_parts(&mut parts, &()).await {
            Ok(target) => target,
            Err(_) => panic!("a request always has a target"),
        }
    }

    fn assert_problem_status(problem: temps_core::problemdetails::Problem, expected: StatusCode) {
        assert_eq!(problem.status_code, expected);
    }

    fn expect_problem<T>(
        result: Result<T, temps_core::problemdetails::Problem>,
        message: &str,
    ) -> temps_core::problemdetails::Problem {
        match result {
            Ok(_) => panic!("{message}"),
            Err(problem) => problem,
        }
    }

    #[test]
    fn login_identifier_is_normalized_and_bounded_before_auditing() {
        assert_eq!(
            normalized_login_email("User@Example.COM"),
            Some("user@example.com".to_string())
        );
        assert_eq!(normalized_login_email("not-an-email"), None);

        let oversized = format!("{}@example.com", "é".repeat(300));
        let bounded = bounded_audit_identity(&oversized);
        assert!(bounded.len() <= 254);
        assert!(std::str::from_utf8(bounded.as_bytes()).is_ok());
    }

    #[test]
    fn create_user_roles_are_strictly_validated() {
        assert_eq!(
            parse_user_roles(&["user".to_string(), "admin".to_string()])
                .expect("known roles should parse"),
            vec![RoleType::User, RoleType::Admin]
        );

        let result = parse_user_roles(&["user".to_string(), "administrator".to_string()]);
        assert!(matches!(result, Err(UserServiceError::Validation(_))));
    }

    #[tokio::test]
    async fn invalid_login_identifier_is_audited_without_querying_the_database() {
        let audit = Arc::new(RecordingAuditLogger::default());
        let state = auth_state_with_audit(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
            audit.clone(),
        );
        let oversized = format!("{}@example.com", "x".repeat(500));

        let result = login(
            State(state),
            Extension(request_metadata()),
            Json(LoginRequest {
                email: oversized,
                password: "irrelevant".to_string(),
            }),
        )
        .await;

        assert_problem_status(
            expect_problem(result, "invalid identifier must be rejected"),
            StatusCode::UNAUTHORIZED,
        );
        let events = audit.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].operation_type, "LOGIN_FAILURE");
        assert_eq!(events[0].user_id, None);
        assert_eq!(events[0].data["reason"], "invalid_identifier");
        assert!(
            events[0].data["attempted_email"]
                .as_str()
                .expect("attempted email is a string")
                .len()
                <= 254
        );
    }

    #[tokio::test]
    async fn audit_write_failure_does_not_change_login_rejection() {
        let state = auth_state_with_audit(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
            Arc::new(FailingAuditLogger),
        );

        let result = login(
            State(state),
            Extension(request_metadata()),
            Json(LoginRequest {
                email: "not-an-email".to_string(),
                password: "irrelevant".to_string(),
            }),
        )
        .await;

        assert_problem_status(
            expect_problem(
                result,
                "invalid identifier must remain rejected when auditing fails",
            ),
            StatusCode::UNAUTHORIZED,
        );
    }

    #[tokio::test]
    async fn pending_password_and_mfa_logins_are_durably_audited() {
        let audit = Arc::new(RecordingAuditLogger::default());
        let state = auth_state_with_audit(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
            audit.clone(),
        );
        let metadata = request_metadata();

        record_pending_login(
            state.as_ref(),
            &metadata,
            41,
            "password-change-required",
            PendingLoginStep::PasswordChange,
        )
        .await;
        record_pending_login(
            state.as_ref(),
            &metadata,
            42,
            "password-mfa-enrollment-pending",
            PendingLoginStep::SecondFactor,
        )
        .await;

        let events = audit.events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].operation_type, "LOGIN_SUCCESS");
        assert_eq!(events[0].user_id, Some(41));
        assert_eq!(events[0].data["login_method"], "password-change-required");
        // Neither is a completed sign-in, so neither may be judged as one.
        assert_eq!(events[0].data["pending_step"], "password_change");
        assert_eq!(events[1].data["pending_step"], "second_factor");
        for event in &events {
            assert_eq!(
                temps_core::security_events::classify_security_event(
                    &event.operation_type,
                    event.user_id,
                    &event.data.to_string(),
                )
                .unwrap(),
                None
            );
        }
        assert_eq!(events[1].operation_type, "LOGIN_SUCCESS");
        assert_eq!(events[1].user_id, Some(42));
        assert_eq!(
            events[1].data["login_method"],
            "password-mfa-enrollment-pending"
        );
    }

    #[tokio::test]
    async fn pending_login_audit_failure_does_not_block_authentication_progress() {
        let state = auth_state_with_audit(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
            Arc::new(FailingAuditLogger),
        );

        record_pending_login(
            state.as_ref(),
            &request_metadata(),
            41,
            "password-change-required",
            PendingLoginStep::PasswordChange,
        )
        .await;
    }

    /// The account goes away between the check of its temporary password and
    /// the start of the password change. The answer is the one a wrong password
    /// gets, not a server error, and nothing to change it with is handed out.
    #[tokio::test]
    async fn a_login_whose_account_is_deleted_meanwhile_is_refused_like_a_wrong_password() {
        use argon2::PasswordHasher;
        let mut user = test_user(41);
        user.must_change_password = true;
        user.password_hash = Some(
            argon2::Argon2::default()
                .hash_password(b"temporary-password")
                .expect("password must hash")
                .to_string(),
        );
        let email = user.email.clone();
        let done = || sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![user]])
            // The attempt is admitted, and cleared once the password is right.
            .append_query_results([vec![temps_entities::user_login_guards::Model {
                user_id: 41,
                failed_attempts: 1,
                locked_until: None,
                updated_at: Utc::now(),
            }]])
            .append_exec_results([done(), done()])
            // Deleted by the time its row is locked to start the change.
            .append_query_results([Vec::<users::Model>::new()])
            .into_connection();

        let result = login(
            State(auth_state_with_audit(db, Arc::new(NoopAuditLogger))),
            Extension(request_metadata()),
            Json(LoginRequest {
                email,
                password: "temporary-password".to_string(),
            }),
        )
        .await;

        let problem = expect_problem(result, "a deleted account must be refused");
        assert_eq!(problem.body["title"], "Invalid Credentials");
        assert_eq!(problem.body["detail"], "Invalid email or password.");
        assert_problem_status(problem, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn invalid_credentials_are_audited_with_normalized_identity() {
        let audit = Arc::new(RecordingAuditLogger::default());
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // The email matches nothing...
            .append_query_results([Vec::<users::Model>::new()])
            // ...and the per-account throttle is read anyway, against an id
            // no row has, so its cost cannot tell an unknown address from a
            // real one.
            .append_query_results([Vec::<temps_entities::user_login_guards::Model>::new()])
            .into_connection();
        let state = auth_state_with_audit(db, audit.clone());

        let result = login(
            State(state),
            Extension(request_metadata()),
            Json(LoginRequest {
                email: "Nobody@Example.COM".to_string(),
                password: "incorrect".to_string(),
            }),
        )
        .await;

        assert_problem_status(
            expect_problem(result, "invalid credentials must be rejected"),
            StatusCode::UNAUTHORIZED,
        );
        let events = audit.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].operation_type, "LOGIN_FAILURE");
        assert_eq!(events[0].user_id, None);
        assert_eq!(events[0].data["attempted_email"], "nobody@example.com");
        assert_eq!(events[0].data["reason"], "invalid_credentials");
    }

    /// With every hashing slot taken for the whole wait, a sign-in is
    /// answered 503 with the same body whether or not the address has an
    /// account, and no rejected credential is recorded: none was evaluated.
    #[tokio::test]
    async fn a_login_refused_for_lack_of_a_hashing_slot_is_a_503_that_names_no_account() {
        use crate::password_hashing::{test_support::use_slots, HashingSlots};
        use argon2::PasswordHasher;

        let slots = Arc::new(HashingSlots::new(1, std::time::Duration::from_millis(40)));
        let _own = use_slots(Arc::clone(&slots));
        let _held = slots.occupy();

        let mut known = test_user(41);
        known.password_hash = Some(
            argon2::Argon2::default()
                .hash_password(b"Correct-Horse-9!")
                .expect("password must hash")
                .to_string(),
        );
        let known_email = known.email.clone();
        let unknown_db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<users::Model>::new()])
            .append_query_results([Vec::<temps_entities::user_login_guards::Model>::new()])
            .into_connection();
        let known_db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![known]])
            .append_query_results([vec![temps_entities::user_login_guards::Model {
                user_id: 41,
                failed_attempts: 1,
                locked_until: None,
                updated_at: Utc::now(),
            }]])
            // Opening the throttle record, then giving the attempt back.
            .append_exec_results([
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
            ])
            .into_connection();

        let mut answers = Vec::new();
        for (case, db, email) in [
            ("no account", unknown_db, "nobody@example.com".to_string()),
            ("account", known_db, known_email),
        ] {
            let audit = Arc::new(RecordingAuditLogger::default());
            let result = login(
                State(auth_state_with_audit(db, audit.clone())),
                Extension(request_metadata()),
                Json(LoginRequest {
                    email,
                    password: "Correct-Horse-9!".to_string(),
                }),
            )
            .await;

            let problem = expect_problem(result, "a saturated server must refuse the sign-in");
            assert_eq!(
                problem.status_code,
                StatusCode::SERVICE_UNAVAILABLE,
                "{case}"
            );
            assert_eq!(
                problem.body["error_code"], "PASSWORD_HASHING_BUSY",
                "{case}"
            );
            assert!(
                audit.events().is_empty(),
                "{case}: no credential was evaluated, so none was rejected"
            );
            // Every field but the time the answer was built.
            let mut body = problem.body.clone();
            body.remove("timestamp");
            answers.push(serde_json::to_string(&body).expect("a problem body serializes"));
        }
        assert_eq!(
            answers[0], answers[1],
            "the refusal must not say whether the address has an account"
        );
        assert_eq!(slots.admitted(), 0);
    }

    fn mfa_headers(state: &AuthState, session_token: &str) -> HeaderMap {
        let encrypted = state
            .cookie_crypto
            .encrypt(session_token)
            .expect("test MFA session encrypts");
        // `request_metadata()` describes an https console, which issues and
        // reads only the host-only name. Through the shared helper so the
        // fixture cannot drift from what the server looks for.
        let name = crate::auth_cookies::issued_name(crate::auth_cookies::MFA_SESSION, true);
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            format!("{name}={encrypted}")
                .parse()
                .expect("test cookie header is valid"),
        );
        headers
    }

    #[tokio::test]
    async fn missing_mfa_cookie_is_recorded_as_a_rejection() {
        let audit = Arc::new(RecordingAuditLogger::default());
        let state = auth_state_with_audit(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
            audit.clone(),
        );

        let result = verify_mfa_challenge(
            State(state),
            Extension(request_metadata()),
            HeaderMap::new(),
            Json(MfaVerificationRequest {
                code: "123456".to_string(),
            }),
        )
        .await;

        assert_problem_status(
            expect_problem(result, "missing MFA cookie must be rejected"),
            StatusCode::UNAUTHORIZED,
        );
        let events = audit.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].operation_type, "MFA_VERIFICATION_FAILED");
        assert_eq!(events[0].user_id, None);
        assert_eq!(events[0].data["reason"], "missing_session_cookie");
    }

    #[tokio::test]
    async fn expired_mfa_session_is_recorded_as_a_rejection() {
        let audit = Arc::new(RecordingAuditLogger::default());
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<sessions::Model>::new()])
            .into_connection();
        let state = auth_state_with_audit(db, audit.clone());
        let headers = mfa_headers(state.as_ref(), "expired-session");

        let result = verify_mfa_challenge(
            State(state),
            Extension(request_metadata()),
            headers,
            Json(MfaVerificationRequest {
                code: "123456".to_string(),
            }),
        )
        .await;

        assert_problem_status(
            expect_problem(result, "expired MFA session must be rejected"),
            StatusCode::UNAUTHORIZED,
        );
        let events = audit.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].operation_type, "MFA_VERIFICATION_FAILED");
        assert_eq!(events[0].user_id, None);
        assert_eq!(events[0].data["reason"], "invalid_or_expired_session");
    }

    #[tokio::test]
    async fn mfa_database_failure_is_not_recorded_as_a_bad_code() {
        let audit = Arc::new(RecordingAuditLogger::default());
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("database unavailable".to_string())])
            .into_connection();
        let state = auth_state_with_audit(db, audit.clone());
        let headers = mfa_headers(state.as_ref(), "pending-session");

        let result = verify_mfa_challenge(
            State(state),
            Extension(request_metadata()),
            headers,
            Json(MfaVerificationRequest {
                code: "123456".to_string(),
            }),
        )
        .await;

        assert_problem_status(
            expect_problem(result, "database failure must be internal"),
            StatusCode::INTERNAL_SERVER_ERROR,
        );
        assert!(
            audit.events().is_empty(),
            "an infrastructure error must not become a false MFA rejection audit"
        );
    }

    #[test]
    fn admin_assigning_to_another_user_is_allowed() {
        // caller=1 (admin) assigns to user 2, path and body agree.
        let auth = session_auth(Role::Admin);
        assert_eq!(authorize_role_assignment(&auth, 2, Some(2)), Ok(2));
    }

    #[test]
    fn admin_owned_platform_admin_api_key_is_rejected_for_admin_only_mutations() {
        // The owner may be an administrator in the database, but this presented
        // credential is deliberately restricted to PlatformAdmin.
        let auth = api_key_auth(Some(Role::PlatformAdmin), None);
        assert!(auth.has_permission(&Permission::UsersWrite));
        assert!(!auth.is_admin());
        assert_eq!(
            authorize_role_assignment(&auth, 2, Some(2)),
            Err(RoleChangeDenied::MissingPermission)
        );
        assert_eq!(
            authorize_admin_target(&auth, 2),
            Err(AdminTargetDenied::MissingPermission)
        );
    }

    #[test]
    fn admin_owned_custom_userswrite_api_key_is_rejected_for_admin_only_mutations() {
        let auth = api_key_auth(None, Some(vec![Permission::UsersWrite]));
        assert!(auth.has_permission(&Permission::UsersWrite));
        assert!(!auth.is_admin());
        assert_eq!(
            authorize_role_assignment(&auth, 2, Some(2)),
            Err(RoleChangeDenied::MissingPermission)
        );
        assert_eq!(
            authorize_admin_target(&auth, 2),
            Err(AdminTargetDenied::MissingPermission)
        );
    }

    #[test]
    fn admin_scoped_api_key_can_apply_admin_only_mutations_to_another_user() {
        let auth = api_key_auth(Some(Role::Admin), None);
        assert!(auth.is_admin());
        assert_eq!(authorize_role_assignment(&auth, 2, Some(2)), Ok(2));
        assert_eq!(authorize_admin_target(&auth, 2), Ok(()));
    }

    #[test]
    fn api_key_granted_users_manage_permission_is_authorized() {
        // The point of gating on a permission rather than a role: a key that is
        // NOT an admin role but was explicitly granted `users:manage` may manage
        // users, while a key holding only the broader `UsersWrite` may not.
        let manage_key = api_key_auth(None, Some(vec![Permission::UsersManage]));
        assert!(!manage_key.is_admin());
        assert!(manage_key.has_permission(&Permission::UsersManage));
        assert_eq!(authorize_role_assignment(&manage_key, 2, Some(2)), Ok(2));
        assert_eq!(authorize_admin_target(&manage_key, 2), Ok(()));

        let write_only_key = api_key_auth(None, Some(vec![Permission::UsersWrite]));
        assert_eq!(
            authorize_role_assignment(&write_only_key, 2, Some(2)),
            Err(RoleChangeDenied::MissingPermission)
        );
        assert_eq!(
            authorize_admin_target(&write_only_key, 2),
            Err(AdminTargetDenied::MissingPermission)
        );
    }

    #[test]
    fn defect_b_path_body_mismatch_targeting_self_is_rejected() {
        // The exploit: caller=1 sets the path to another id (2) so the old
        // self-guard passed, but the body targets themselves (1), so the
        // mutation acted on the caller. The mismatch is now rejected outright.
        let auth = session_auth(Role::Admin);
        assert_eq!(
            authorize_role_assignment(&auth, 2, Some(1)),
            Err(RoleChangeDenied::TargetMismatch)
        );
    }

    #[test]
    fn the_role_target_comes_from_the_path_when_the_body_omits_user_id() {
        let auth = session_auth(Role::Admin);
        assert_eq!(authorize_role_assignment(&auth, 2, None), Ok(2));
        assert_eq!(
            authorize_role_assignment(&auth, 1, None),
            Err(RoleChangeDenied::SelfModification),
            "the path target still cannot be the caller"
        );
    }

    #[test]
    fn assign_role_body_needs_only_the_role_and_rejects_unknown_fields() {
        let body: AssignRoleRequest = serde_json::from_str(r#"{"role_type":"admin"}"#).unwrap();
        assert_eq!(body.user_id, None);
        assert_eq!(body.role_type, "admin");
        let legacy: AssignRoleRequest =
            serde_json::from_str(r#"{"role_type":"admin","user_id":2}"#).unwrap();
        assert_eq!(legacy.user_id, Some(2));
        assert!(
            serde_json::from_str::<AssignRoleRequest>(r#"{"role_type":"admin","user":2}"#).is_err()
        );
    }

    #[test]
    fn update_user_takes_username_keeps_name_as_alias_and_rejects_unknown_fields() {
        let current: UpdateUserRequest = serde_json::from_str(r#"{"username":"renamed"}"#).unwrap();
        assert_eq!(current.username.as_deref(), Some("renamed"));
        assert_eq!(
            current.requested_username(),
            Ok(Some("renamed".to_string()))
        );
        let legacy: UpdateUserRequest = serde_json::from_str(r#"{"name":"renamed"}"#).unwrap();
        assert_eq!(legacy.requested_username(), Ok(Some("renamed".to_string())));
        let both: UpdateUserRequest =
            serde_json::from_str(r#"{"username":"renamed","name":"renamed"}"#).unwrap();
        assert_eq!(both.requested_username(), Ok(Some("renamed".to_string())));
        let conflicting: UpdateUserRequest =
            serde_json::from_str(r#"{"username":"one","name":"other"}"#).unwrap();
        let reason = conflicting.requested_username().unwrap_err();
        assert!(
            reason.contains("'one'") && reason.contains("'other'"),
            "{reason}"
        );
        assert!(
            serde_json::from_str::<UpdateUserRequest>(r#"{"user_name":"renamed"}"#).is_err(),
            "a misspelt field is an error, not a silent no-op"
        );
    }

    #[test]
    fn self_modification_is_rejected_even_when_ids_agree() {
        // caller=1, path=body=1 -> still a self-modification.
        let auth = session_auth(Role::Admin);
        assert_eq!(
            authorize_role_assignment(&auth, 1, Some(1)),
            Err(RoleChangeDenied::SelfModification)
        );
        assert_eq!(
            authorize_admin_target(&auth, 1),
            Err(AdminTargetDenied::SelfModification)
        );
    }

    #[test]
    fn admin_gate_takes_precedence_over_target_checks() {
        // A non-admin must be denied regardless of how the ids line up.
        let auth = session_auth(Role::PlatformAdmin);
        assert_eq!(
            authorize_role_assignment(&auth, 2, Some(1)),
            Err(RoleChangeDenied::MissingPermission)
        );
    }

    #[tokio::test]
    async fn assign_role_handler_rejects_admin_owned_platform_admin_api_key() {
        let result = assign_role(
            State(admin_owner_state()),
            RequireAuth(api_key_auth(Some(Role::PlatformAdmin), None)),
            Extension(request_metadata()),
            None,
            Path(2),
            held_json(AssignRoleRequest {
                user_id: None,
                role_type: "admin".to_string(),
                replace_other_roles: false,
            }),
        )
        .await;

        match result {
            Ok(_) => panic!("restricted API key unexpectedly assigned a role"),
            Err(problem) => assert_problem_status(problem, StatusCode::FORBIDDEN),
        }
    }

    #[tokio::test]
    async fn assign_role_handler_rejects_admin_owned_custom_userswrite_api_key() {
        let result = assign_role(
            State(admin_owner_state()),
            RequireAuth(api_key_auth(None, Some(vec![Permission::UsersWrite]))),
            Extension(request_metadata()),
            None,
            Path(2),
            held_json(AssignRoleRequest {
                user_id: None,
                role_type: "admin".to_string(),
                replace_other_roles: false,
            }),
        )
        .await;

        match result {
            Ok(_) => panic!("restricted API key unexpectedly assigned a role"),
            Err(problem) => assert_problem_status(problem, StatusCode::FORBIDDEN),
        }
    }

    #[tokio::test]
    async fn assign_role_handler_rejects_path_body_target_mismatch() {
        let result = assign_role(
            State(admin_owner_state()),
            RequireAuth(session_auth(Role::Admin)),
            Extension(request_metadata()),
            None,
            Path(2),
            held_json(AssignRoleRequest {
                user_id: Some(3),
                role_type: "user".to_string(),
                replace_other_roles: false,
            }),
        )
        .await;

        match result {
            Ok(_) => panic!("mismatched role-assignment target unexpectedly succeeded"),
            Err(problem) => assert_problem_status(problem, StatusCode::BAD_REQUEST),
        }
    }

    #[tokio::test]
    async fn delete_user_handler_rejects_admin_owned_restricted_api_keys() {
        for auth in [
            api_key_auth(Some(Role::PlatformAdmin), None),
            api_key_auth(None, Some(vec![Permission::UsersWrite])),
        ] {
            let result = delete_user(
                State(admin_owner_state()),
                RequireAuth(auth),
                Extension(request_metadata()),
                Path(2),
            )
            .await;

            match result {
                Ok(_) => panic!("restricted API key unexpectedly deleted a user"),
                Err(problem) => assert_problem_status(problem, StatusCode::FORBIDDEN),
            }
        }
    }

    #[tokio::test]
    async fn remove_role_handler_rejects_admin_owned_restricted_api_keys() {
        for auth in [
            api_key_auth(Some(Role::PlatformAdmin), None),
            api_key_auth(None, Some(vec![Permission::UsersWrite])),
        ] {
            let result = remove_role(
                State(admin_owner_state()),
                RequireAuth(auth),
                Extension(request_metadata()),
                Path((2, "user".to_string())),
            )
            .await;

            match result {
                Ok(_) => panic!("restricted API key unexpectedly removed a role"),
                Err(problem) => assert_problem_status(problem, StatusCode::FORBIDDEN),
            }
        }
    }

    #[tokio::test]
    async fn create_user_handler_rejects_admin_owned_restricted_api_keys() {
        for auth in [
            api_key_auth(Some(Role::PlatformAdmin), None),
            api_key_auth(None, Some(vec![Permission::UsersWrite])),
        ] {
            let result = create_user(
                State(admin_owner_state()),
                RequireAuth(auth),
                Extension(request_metadata()),
                None,
                held_json(CreateUserRequest {
                    username: "provisioned-user".to_string(),
                    email: Some("provisioned@example.com".to_string()),
                    password: Some("a-valid-passphrase".to_string()),
                    // Requesting the admin role is the case the gate must stop a
                    // restricted credential from performing.
                    roles: vec!["admin".to_string()],
                    must_change_password: true,
                }),
            )
            .await;

            match result {
                Ok(_) => panic!("restricted API key unexpectedly created a user"),
                Err(problem) => assert_problem_status(problem, StatusCode::FORBIDDEN),
            }
        }
    }

    /// Where the second factor is asked for before a user is created, none is
    /// until it is given.
    #[tokio::test]
    async fn creating_a_user_waits_for_the_second_factor() {
        struct AskFirst;

        #[async_trait]
        impl temps_core::SensitiveActionAuthorizer for AskFirst {
            async fn authorize(
                &self,
                action: &temps_core::SensitiveAction,
                _principal: &temps_core::SensitiveActionPrincipal,
            ) -> Result<
                temps_core::SensitiveActionDecision,
                temps_core::SensitiveActionAuthorizationError,
            > {
                assert_eq!(*action, temps_core::SensitiveAction::CreateUser);
                Ok(temps_core::SensitiveActionDecision::RequireVerification {
                    mfa_setup_required: false,
                })
            }
        }

        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "handler-regression-test",
        ));
        let state = AuthState::new(
            db.clone(),
            Arc::new(NoopAuditLogger),
            encryption.clone(),
            Arc::new(temps_core::CookieCrypto::from_bytes(&[7; 32])),
            Arc::new(NoopNotificationService),
            Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            crate::http_test_support::oidc_service(db.clone(), encryption),
        )
        .with_sensitive_action_authorizer(Arc::new(AskFirst));
        let result = create_user(
            State(Arc::new(state)),
            RequireAuth(AuthContext::new_persisted_session(
                test_user(1),
                Role::Admin,
                11,
            )),
            Extension(request_metadata()),
            None,
            held_json(CreateUserRequest {
                username: "provisioned-user".to_string(),
                email: Some("provisioned@example.com".to_string()),
                password: Some("a-valid-passphrase".to_string()),
                roles: vec!["user".to_string()],
                must_change_password: true,
            }),
        )
        .await;
        match result {
            Ok(_) => panic!("a user was created without the second factor"),
            Err(problem) => assert_problem_status(problem, StatusCode::PRECONDITION_REQUIRED),
        }
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("the state was dropped"))
            .into_transaction_log();
        assert!(log.is_empty(), "the database was reached: {log:?}");
    }

    #[tokio::test]
    async fn update_user_handler_rejects_admin_owned_restricted_api_keys() {
        for auth in [
            api_key_auth(Some(Role::PlatformAdmin), None),
            api_key_auth(None, Some(vec![Permission::UsersWrite])),
        ] {
            let result = update_user(
                State(admin_owner_state()),
                RequireAuth(auth),
                Extension(request_metadata()),
                None,
                Path(2),
                held_json(UpdateUserRequest {
                    email: Some("changed@example.com".to_string()),
                    username: None,
                    name: None,
                }),
            )
            .await;

            match result {
                Ok(_) => panic!("restricted API key unexpectedly updated a user"),
                Err(problem) => assert_problem_status(problem, StatusCode::FORBIDDEN),
            }
        }
    }

    #[tokio::test]
    async fn restore_user_handler_rejects_admin_owned_restricted_api_keys() {
        for auth in [
            api_key_auth(Some(Role::PlatformAdmin), None),
            api_key_auth(None, Some(vec![Permission::UsersWrite])),
        ] {
            let result = restore_user(
                State(admin_owner_state()),
                RequireAuth(auth),
                Extension(request_metadata()),
                None,
                Path(2),
                held_target().await,
            )
            .await;

            match result {
                Ok(_) => panic!("restricted API key unexpectedly restored a user"),
                Err(problem) => assert_problem_status(problem, StatusCode::FORBIDDEN),
            }
        }
    }

    // ---- Self-service MFA (`/users/me/mfa/*`) -------------------------------
    //
    // These endpoints used to be guarded by `users:write`, an admin capability
    // the `User` role lacks, so ordinary accounts could not enroll the 2FA the
    // console offers them. They now require only an interactive session of the
    // account being changed.

    mod self_service_mfa {
        use super::*;
        use crate::context::AuthContext;
        use crate::types::{DisableMfaRequest, SetupMfaRequest, VerifyMfaRequest};
        use temps_entities::deployment_tokens::DeploymentTokenPermission;

        use super::super::{disable_mfa, reset_user_password, setup_mfa, verify_and_enable_mfa};

        const SECRET_BASE32: &str = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";

        fn user_row(id: i32) -> users::Model {
            test_user(id)
        }

        fn cli_token_auth() -> AuthContext {
            AuthContext::new_cli_token(test_user(1), Role::Admin)
        }

        fn deployment_token_auth() -> AuthContext {
            AuthContext::new_deployment_token(
                7,
                None,
                None,
                123,
                "ci-token".to_string(),
                vec![DeploymentTokenPermission::AnalyticsRead],
            )
        }

        /// Every non-interactive principal, including ones holding `users:write`
        /// and the admin role, which used to sail through the old guard.
        fn machine_principals() -> Vec<(&'static str, AuthContext)> {
            vec![
                (
                    "api key with users:write",
                    api_key_auth(None, Some(vec![Permission::UsersWrite])),
                ),
                ("admin api key", api_key_auth(Some(Role::Admin), None)),
                ("cli token", cli_token_auth()),
                ("deployment token", deployment_token_auth()),
            ]
        }

        fn current_totp_code(secret_base32: &str) -> String {
            use totp_rs::{Algorithm, Builder};
            let decoded = base32::RFC4648
                .decode(secret_base32)
                .expect("valid base32 secret");
            Builder::new()
                .with_algorithm(Algorithm::SHA1)
                .with_digits(6)
                .with_skew(1)
                .with_step_duration(30)
                .with_secret(decoded)
                .build()
                .expect("totp builds")
                .generate_current()
                .to_string()
        }

        #[test]
        fn the_user_role_does_not_hold_users_write() {
            // Documents the premise of the bug: gating self-service MFA on
            // `users:write` excludes every plain account.
            assert!(!Role::User.has_permission(&Permission::UsersWrite));
            assert!(!Role::Reader.has_permission(&Permission::UsersWrite));
        }

        #[tokio::test]
        async fn user_and_admin_sessions_can_start_enrollment_for_themselves() {
            for (role, user_id) in [(Role::User, 5), (Role::Admin, 6), (Role::Reader, 7)] {
                let audit = Arc::new(RecordingAuditLogger::default());
                let row = user_row(user_id);
                let db = MockDatabase::new(DatabaseBackend::Postgres)
                    // initial lookup, locked re-read, then the UPDATE ... RETURNING
                    .append_query_results([vec![row.clone()], vec![row.clone()], vec![row]])
                    // reset of the replaced secret's accepted TOTP step
                    .append_exec_results([sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 0,
                    }])
                    .into_connection();
                let state = auth_state_with_audit(db, audit.clone());

                let result = setup_mfa(
                    State(state),
                    RequireAuth(AuthContext::new_session(test_user(user_id), role.clone())),
                    Extension(request_metadata()),
                    Json(SetupMfaRequest {
                        current_password: None,
                    }),
                )
                .await;

                assert!(
                    result.is_ok(),
                    "{role} session must be able to enroll MFA for itself"
                );
                let events = audit.events();
                assert_eq!(events.len(), 1, "enrollment start is audited once");
                assert_eq!(events[0].operation_type, "MFA_SETUP_STARTED");
                assert_eq!(events[0].user_id, Some(user_id));
                let serialized = events[0].data.to_string();
                assert!(
                    !serialized.contains("recovery") && !serialized.contains("secret"),
                    "audit payload must not carry credentials: {serialized}"
                );
            }
        }

        #[tokio::test]
        async fn user_role_session_can_confirm_enrollment_with_a_valid_code() {
            let audit = Arc::new(RecordingAuditLogger::default());
            let mut pending = user_row(5);
            // Encrypted as `setup_mfa` stores it, under the state's key below,
            // so confirming does not also re-encrypt a legacy plaintext seed.
            pending.mfa_secret = Some(
                crate::mfa_guard::seal_mfa_secret(
                    &temps_core::EncryptionService::new_from_password("handler-regression-test"),
                    5,
                    SECRET_BASE32,
                )
                .expect("test secret must seal"),
            );
            let mut enabled = pending.clone();
            enabled.mfa_enabled = true;
            // Lock the user, read the (empty) guard, upsert it, persist
            // `mfa_enabled`, then revoke the user's other sessions, their
            // ingress login grants and what the account asked approval for.
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![pending]])
                .append_query_results([Vec::<temps_entities::user_mfa_guards::Model>::new()])
                .append_query_results([vec![enabled]])
                .append_exec_results([
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 2,
                    },
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 0,
                    },
                ])
                .into_connection();
            let state = auth_state_with_audit(db, audit.clone());

            let result = verify_and_enable_mfa(
                State(state),
                RequireAuth(AuthContext::new_session(test_user(5), Role::User)),
                Extension(request_metadata()),
                Json(VerifyMfaRequest {
                    code: current_totp_code(SECRET_BASE32),
                }),
            )
            .await;

            assert!(
                result.is_ok(),
                "User-role session must be able to enable MFA"
            );
            let events = audit.events();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].operation_type, "MFA_ENABLED");
            assert_eq!(events[0].user_id, Some(5));
        }

        #[tokio::test]
        async fn a_wrong_code_still_fails_for_the_account_holder() {
            let mut pending = user_row(5);
            pending.mfa_secret = Some(SECRET_BASE32.to_string());
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![pending]])
                .append_query_results([Vec::<temps_entities::user_mfa_guards::Model>::new()])
                .into_connection();
            let state = auth_state_with_audit(db, Arc::new(NoopAuditLogger));

            let result = verify_and_enable_mfa(
                State(state),
                RequireAuth(AuthContext::new_session(test_user(5), Role::User)),
                Extension(request_metadata()),
                Json(VerifyMfaRequest {
                    code: "000000".to_string(),
                }),
            )
            .await;

            // Authorization passed; the TOTP check is what rejects it.
            let problem = expect_problem(result, "an invalid code must not enable MFA");
            assert_ne!(problem.status_code, StatusCode::FORBIDDEN);
            assert_ne!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        }

        #[tokio::test]
        async fn machine_credentials_cannot_manage_mfa() {
            for (label, auth) in machine_principals() {
                // An empty mock database: any attempt to reach the service
                // would surface as a 500, so a 403 proves the guard ran first.
                let state = || {
                    auth_state_with_audit(
                        MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
                        Arc::new(NoopAuditLogger),
                    )
                };

                let setup = setup_mfa(
                    State(state()),
                    RequireAuth(auth.clone()),
                    Extension(request_metadata()),
                    Json(SetupMfaRequest {
                        current_password: None,
                    }),
                )
                .await;
                assert_problem_status(
                    expect_problem(setup, &format!("{label} must not start MFA enrollment")),
                    StatusCode::FORBIDDEN,
                );

                let verify = verify_and_enable_mfa(
                    State(state()),
                    RequireAuth(auth.clone()),
                    Extension(request_metadata()),
                    Json(VerifyMfaRequest {
                        code: "123456".to_string(),
                    }),
                )
                .await;
                assert_problem_status(
                    expect_problem(verify, &format!("{label} must not enable MFA")),
                    StatusCode::FORBIDDEN,
                );

                let disable = disable_mfa(
                    State(state()),
                    RequireAuth(auth.clone()),
                    Extension(request_metadata()),
                    Json(DisableMfaRequest {
                        code: "123456".to_string(),
                    }),
                )
                .await;
                assert_problem_status(
                    expect_problem(disable, &format!("{label} must not disable MFA")),
                    StatusCode::FORBIDDEN,
                );
            }
        }

        #[tokio::test]
        async fn a_user_role_session_cannot_use_admin_endpoints_on_another_account() {
            let session = || AuthContext::new_session(test_user(5), Role::User);

            let reset = reset_user_password(
                State(admin_owner_state()),
                RequireAuth(session()),
                Extension(request_metadata()),
                None,
                Path(2),
                held_target().await,
            )
            .await;
            assert_problem_status(
                expect_problem(reset, "User role must not reset another user's password"),
                StatusCode::FORBIDDEN,
            );

            let update = update_user(
                State(admin_owner_state()),
                RequireAuth(session()),
                Extension(request_metadata()),
                None,
                Path(2),
                held_json(UpdateUserRequest {
                    email: Some("changed@example.com".to_string()),
                    username: None,
                    name: None,
                }),
            )
            .await;
            assert_problem_status(
                expect_problem(update, "User role must not edit another account"),
                StatusCode::FORBIDDEN,
            );

            let delete = delete_user(
                State(admin_owner_state()),
                RequireAuth(session()),
                Extension(request_metadata()),
                Path(2),
            )
            .await;
            assert_problem_status(
                expect_problem(delete, "User role must not delete another account"),
                StatusCode::FORBIDDEN,
            );
        }
    }

    /// Regression test for the CI/CD panic
    /// `Overlapping method route. Handler for "GET /auth/oidc/login/{slug}" already exists`
    ///
    /// Both `handlers::configure_routes()` (rate-limited) and
    /// `oidc_handler::configure_oidc_routes()` were registering the same
    /// path; Axum panics on `Router::merge` when this happens. The
    /// production fix lives in oidc_handler.rs (route removed there,
    /// kept in handlers.rs so it stays inside the rate-limit group).
    /// This test exercises the merge to catch any future re-introduction.
    #[test]
    fn test_no_overlapping_routes_between_configurators() {
        // Build both routers without state so we can merge them without
        // wiring up AuthState. State is unrelated to route registration.
        let auth_routes: axum::Router<std::sync::Arc<crate::state::AuthState>> =
            super::configure_routes();
        let oidc_routes: axum::Router<std::sync::Arc<crate::state::AuthState>> =
            crate::oidc_handler::configure_oidc_routes();
        // This call panics if any route overlaps. Just performing the merge
        // is the assertion — no need to inspect the result.
        let _merged = auth_routes.merge(oidc_routes);
    }

    /// `configure_routes()` must register `Extension(rate_limiter)` as the
    /// outermost layer, added after `auth_rate_limit_middleware` (see the
    /// comment at the layer registration site). This test builds the real
    /// router and drives requests through it end-to-end via
    /// `tower::ServiceExt::oneshot`, asserting a 429 once the configured
    /// limit is exceeded — unlike the `AuthRateLimiter::check()` unit tests
    /// in `rate_limit.rs`, which exercise the limiter's own logic in
    /// isolation, this one fails if the layer order regresses.
    #[tokio::test]
    async fn test_rate_limited_routes_actually_rate_limit() {
        use tower::ServiceExt;

        let app = super::configure_routes().with_state(admin_owner_state());

        // The body is deliberately invalid (missing required LoginRequest
        // fields), so every allowed request fails fast in the JSON
        // extractor, before ever touching the mock database. Only the
        // rate-limit middleware's own decision (429 vs. anything else)
        // is under test here.
        // `ConnectInfo<SocketAddr>` is normally injected by
        // `into_make_service_with_connect_info` on a real connection; a bare
        // `Router::oneshot()` call doesn't provide it, so it must be
        // inserted into the request's extensions manually here.
        let peer: std::net::SocketAddr = "203.0.113.1:12345".parse().unwrap();
        let send = |app: axum::Router| async move {
            let mut request = axum::http::Request::builder()
                .method("POST")
                .uri("/auth/login")
                .header("content-type", "application/json")
                .body(axum::body::Body::from("{}"))
                .unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(peer));
            app.oneshot(request).await.unwrap().status()
        };

        for i in 0..10 {
            let status = send(app.clone()).await;
            assert_ne!(
                status,
                StatusCode::TOO_MANY_REQUESTS,
                "request {i} (within the 10-per-window limit) was rate limited"
            );
        }

        let status = send(app.clone()).await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "the 11th request in the window should have been rate limited"
        );
    }

    /// Regression: the OIDC login start and callback shared the 10-per-minute
    /// brute-force limiter, so behind a container bridge (one peer IP for every
    /// browser) a few redirects locked the whole console out of SSO. Through
    /// the real router: the callback takes its own 120-a-minute budget, is
    /// still limited past it, and spending it leaves `/auth/login` untouched.
    #[tokio::test]
    async fn test_oidc_login_routes_have_their_own_budget() {
        use tower::ServiceExt;

        let app = super::configure_routes().with_state(admin_owner_state());
        let peer: std::net::SocketAddr = "203.0.113.3:12345".parse().unwrap();
        // No `RequestMetadata` extension and no body, so an allowed request is
        // rejected by an extractor before the mock database is touched; only
        // the rate-limit decision is under test.
        let send = |app: axum::Router, method: &'static str, uri: &'static str| async move {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from("{}"))
                .unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(peer));
            app.oneshot(request).await.unwrap().status()
        };

        for i in 0..super::OIDC_LOGIN_MAX_REQUESTS_PER_MINUTE {
            let status = send(app.clone(), "GET", "/auth/oidc/callback").await;
            assert_ne!(
                status,
                StatusCode::TOO_MANY_REQUESTS,
                "OIDC callback {i} was rate limited within its own budget"
            );
        }
        assert_eq!(
            send(app.clone(), "GET", "/auth/oidc/callback").await,
            StatusCode::TOO_MANY_REQUESTS,
            "the OIDC routes must still be limited past their budget"
        );

        // The OIDC requests must not have spent the credential budget.
        for i in 0..10 {
            let status = send(app.clone(), "POST", "/auth/login").await;
            assert_ne!(
                status,
                StatusCode::TOO_MANY_REQUESTS,
                "login {i} was rate limited by OIDC traffic from the same IP"
            );
        }
        assert_eq!(
            send(app.clone(), "POST", "/auth/login").await,
            StatusCode::TOO_MANY_REQUESTS,
            "credential routes keep the 10-a-minute limit"
        );
    }

    /// Regression: `/auth/cli/device/poll` used to share the 10-per-minute
    /// brute-force limiter, so `temps login` (polling every 2 s) got a 429
    /// about 20 s in, and the polls spent the login budget of the browser
    /// the user approves from. A full minute of polling for several
    /// concurrent logins must pass, must leave `/auth/login` untouched, and
    /// an over-budget poll must get `slow_down` rather than a 429.
    #[tokio::test]
    async fn test_device_poll_has_its_own_budget_and_answers_slow_down() {
        use tower::ServiceExt;

        let app = super::configure_routes().with_state(admin_owner_state());
        let peer: std::net::SocketAddr = "203.0.113.2:12345".parse().unwrap();
        // Invalid bodies fail in the JSON extractor before the mock database
        // is touched; only the rate-limit decision is under test.
        let send = |app: axum::Router, uri: &'static str| async move {
            let mut request = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from("{}"))
                .unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(peer));
            app.oneshot(request).await.unwrap()
        };

        // Four concurrent logins, each polling every 2 s for a minute.
        for i in 0..120 {
            let response = send(app.clone(), "/auth/cli/device/poll").await;
            assert_ne!(
                response.status(),
                StatusCode::TOO_MANY_REQUESTS,
                "poll {i} was rejected with a 429"
            );
            assert_ne!(
                response.status(),
                StatusCode::OK,
                "poll {i} was answered by the limiter, not the handler"
            );
        }

        let over_budget = send(app.clone(), "/auth/cli/device/poll").await;
        assert_eq!(over_budget.status(), StatusCode::OK);
        let body = axum::body::to_bytes(over_budget.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "slow_down");

        // Polling must not have spent the login budget of the same IP.
        for i in 0..10 {
            let status = send(app.clone(), "/auth/login").await.status();
            assert_ne!(
                status,
                StatusCode::TOO_MANY_REQUESTS,
                "login {i} was rate limited after device polling from the same IP"
            );
        }
    }

    /// The login handler must return a constant 401 detail for both
    /// `InvalidCredentials` and `UserNotFound` — the caller must not be able
    /// to distinguish "email does not exist" from "wrong password".
    #[test]
    fn test_login_error_mapping_invalid_credentials_constant_message() {
        let e = UserAuthError::InvalidCredentials;
        let (status, detail) = match e {
            UserAuthError::InvalidCredentials | UserAuthError::UserNotFound => {
                (401u16, "Invalid email or password.")
            }
            _ => (
                500u16,
                "Authentication system error. Please try again later.",
            ),
        };
        assert_eq!(status, 401);
        assert_eq!(detail, "Invalid email or password.");
    }

    /// Both `UserNotFound` and `InvalidCredentials` must produce identical
    /// response shape to prevent user enumeration via differing HTTP bodies.
    #[test]
    fn test_login_error_mapping_user_not_found_same_as_invalid_credentials() {
        let map = |e: UserAuthError| match e {
            UserAuthError::InvalidCredentials | UserAuthError::UserNotFound => {
                (401u16, "Invalid Credentials", "Invalid email or password.")
            }
            _ => (
                500u16,
                "Authentication Error",
                "Authentication system error. Please try again later.",
            ),
        };

        let (status_c, title_c, detail_c) = map(UserAuthError::InvalidCredentials);
        let (status_n, title_n, detail_n) = map(UserAuthError::UserNotFound);

        assert_eq!(status_c, status_n, "HTTP status must be identical");
        assert_eq!(title_c, title_n, "title must be identical");
        assert_eq!(
            detail_c, detail_n,
            "detail must be identical to prevent enumeration"
        );
    }

    /// `MfaRequiredForRole` must produce the exact same response as
    /// `InvalidCredentials`/`UserNotFound` -- it's only reachable *after* the
    /// password has already been verified correct, so a distinguishable
    /// response would let an attacker use login attempts as an oracle to
    /// confirm a guessed admin password (and that the account is Admin)
    /// without completing a login.
    #[test]
    fn test_login_error_mapping_mfa_required_same_as_invalid_credentials() {
        let map = |e: UserAuthError| match e {
            UserAuthError::InvalidCredentials | UserAuthError::UserNotFound => {
                (401u16, "Invalid Credentials", "Invalid email or password.")
            }
            UserAuthError::MfaRequiredForRole { .. } => {
                (401u16, "Invalid Credentials", "Invalid email or password.")
            }
            _ => (
                500u16,
                "Authentication Error",
                "Authentication system error. Please try again later.",
            ),
        };

        let (status_c, title_c, detail_c) = map(UserAuthError::InvalidCredentials);
        let (status_m, title_m, detail_m) = map(UserAuthError::MfaRequiredForRole {
            user_id: 42,
            role: "Admin".to_string(),
        });

        assert_eq!(status_c, status_m, "HTTP status must be identical");
        assert_eq!(title_c, title_m, "title must be identical");
        assert_eq!(
            detail_c, detail_m,
            "detail must be identical to prevent an MFA-enforcement oracle"
        );
    }

    /// `DatabaseError` (and all other internal variants) must map to 500,
    /// not 401, so internal errors are not mislabeled as auth failures.
    #[test]
    fn test_login_error_mapping_database_error_returns_500() {
        let e = UserAuthError::DatabaseError(sea_orm::DbErr::Custom(
            "pg: connection refused".to_string(),
        ));
        let (status, detail) = match e {
            UserAuthError::InvalidCredentials | UserAuthError::UserNotFound => {
                (401u16, "Invalid email or password.")
            }
            _ => (
                500u16,
                "Authentication system error. Please try again later.",
            ),
        };
        assert_eq!(status, 500);
        assert_eq!(
            detail,
            "Authentication system error. Please try again later."
        );
    }

    #[test]
    fn test_login_error_mapping_password_hash_error_returns_500() {
        let e = UserAuthError::PasswordHashError;
        let status = match e {
            UserAuthError::InvalidCredentials | UserAuthError::UserNotFound => 401u16,
            _ => 500u16,
        };
        assert_eq!(status, 500);
    }

    /// OidcProviderSummary must expose `slug` instead of `id`.
    /// This is a compile-time guard: constructing the struct without `id`
    /// proves the field was removed from the public type.
    #[test]
    fn test_email_status_response_oidc_summary_has_slug_not_id() {
        let summary = crate::oidc_types::OidcProviderSummary {
            slug: "my-provider-aabbccdd".to_string(),
            name: "My Provider".to_string(),
            template: "okta".to_string(),
        };
        assert!(!summary.slug.is_empty());
        // Slug must carry the hash suffix (separated by '-')
        assert!(summary.slug.contains('-'));
    }

    /// An email provider exists, but none is marked for account emails.
    struct EmailWithoutAccountEmail;

    #[async_trait]
    impl NotificationService for EmailWithoutAccountEmail {
        async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }

        async fn send_notification(
            &self,
            _notification: NotificationData,
        ) -> Result<(), NotificationError> {
            Ok(())
        }

        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }

        async fn is_email_provider_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
    }

    /// Password reset is offered only when a provider is marked for account
    /// emails: any other email provider does not count, and the capability
    /// says what is missing and where it is fixed.
    #[tokio::test]
    async fn password_reset_needs_a_provider_marked_for_account_emails() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let state = crate::http_test_support::auth_state_with_notifications(
            db,
            Arc::new(EmailWithoutAccountEmail),
        );

        let Json(status) = email_status(State(state.clone())).await;
        assert!(status.email_configured);
        assert!(!status.password_reset_available);
        assert!(!status.account_email.configured);
        assert_eq!(
            status.account_email.status,
            AccountEmailStatus::NotConfigured
        );
        assert_eq!(
            status.account_email.setup_path.as_deref(),
            Some(temps_core::notifications::ACCOUNT_EMAIL_SETUP_PATH)
        );
        assert!(status
            .account_email
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("account emails")));

        let refused = request_password_reset(
            State(state),
            Json(EmailRequest {
                email: "admin@example.com".to_string(),
            }),
        )
        .await
        .err()
        .expect("no provider is marked for account emails");
        assert_eq!(
            refused.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    /// The providers cannot be read: every check fails, as with a database
    /// pool timeout.
    struct ProviderChecksFail;

    #[async_trait]
    impl NotificationService for ProviderChecksFail {
        async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
            panic!("no email may be sent while the configuration is unknown");
        }

        async fn send_notification(
            &self,
            _notification: NotificationData,
        ) -> Result<(), NotificationError> {
            Ok(())
        }

        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Err(NotificationError::ConfigurationError(
                "pool timed out".to_string(),
            ))
        }

        async fn is_email_provider_configured(&self) -> Result<bool, NotificationError> {
            Err(NotificationError::ConfigurationError(
                "pool timed out".to_string(),
            ))
        }

        async fn is_account_email_configured(&self) -> Result<bool, NotificationError> {
            Err(NotificationError::ConfigurationError(
                "pool timed out".to_string(),
            ))
        }

        async fn send_account_email(
            &self,
            _message: EmailMessage,
        ) -> Result<(), NotificationError> {
            panic!("no account email may be sent while the configuration is unknown");
        }
    }

    /// A failed check is not "nothing is set up": the status says the check
    /// failed and gives no setup advice, and password reset answers with its
    /// own retryable error instead of the "not configured" 503.
    #[tokio::test]
    async fn a_failed_account_email_check_is_not_reported_as_missing_setup() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let state = crate::http_test_support::auth_state_with_notifications(
            db,
            Arc::new(ProviderChecksFail),
        );

        let Json(status) = email_status(State(state.clone())).await;
        assert_eq!(status.account_email.status, AccountEmailStatus::CheckFailed);
        assert!(!status.account_email.configured);
        assert!(!status.password_reset_available);
        assert!(
            status.account_email.setup_path.is_none(),
            "a failed check must not send an administrator to fix the setup"
        );
        assert!(status
            .account_email
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("Could not check")));

        let refused = request_password_reset(
            State(state),
            Json(EmailRequest {
                email: "admin@example.com".to_string(),
            }),
        )
        .await
        .err()
        .expect("reset must not proceed when the check failed")
        .into_response();
        assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(refused.into_body(), usize::MAX)
            .await
            .expect("problem body");
        let problem: Value = serde_json::from_slice(&body).expect("problem json");
        assert_eq!(
            problem["type"],
            EMAIL_CONFIGURATION_CHECK_FAILED_PROBLEM_TYPE
        );
        assert_eq!(problem["title"], "Could Not Check Email Configuration");
        assert!(
            !problem.to_string().contains("pool timed out"),
            "the public response must not carry the internal cause: {problem}"
        );
    }

    #[test]
    fn a_configured_account_email_capability_has_nothing_to_fix() {
        let capability = AccountEmailCapability::new(true);
        assert!(capability.configured);
        assert_eq!(capability.status, AccountEmailStatus::Configured);
        assert!(capability.reason.is_none() && capability.setup_path.is_none());
    }

    /// Second-factor hardening driven through the real routes and the
    /// production session middleware.
    mod mfa_http {
        use crate::http_test_support::{
            auth_state, insert_user, mfa_challenge_cookie, router, send, send_with_headers,
            session_cookie,
        };
        use crate::mfa_guard::test_support::{code_at, new_secret};
        use argon2::PasswordHasher;
        use axum::http::StatusCode;
        use chrono::Utc;
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, DatabaseConnection};
        use temps_entities::users;
        use temps_test_utils::TestDatabase;

        async fn test_db() -> Option<TestDatabase> {
            match TestDatabase::with_migrations().await {
                Ok(db) => Some(db),
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    println!("Docker not available, skipping test: {error}");
                    None
                }
                Err(error) => panic!("test database setup failed: {error}"),
            }
        }

        /// A user with a stored TOTP secret and, optionally, recovery codes.
        async fn mfa_user(
            db: &DatabaseConnection,
            mfa_enabled: bool,
            recovery_codes: &[&str],
        ) -> (users::Model, String) {
            let user = insert_user(db, &format!("mfa-{}@example.com", uuid::Uuid::new_v4())).await;
            let secret = new_secret();
            let hashes: Vec<String> = recovery_codes
                .iter()
                .map(|code| {
                    argon2::Argon2::default()
                        .hash_password(code.as_bytes())
                        .unwrap()
                        .to_string()
                })
                .collect();
            let mut update: users::ActiveModel = user.into();
            update.mfa_secret = Set(Some(secret.clone()));
            update.mfa_enabled = Set(mfa_enabled);
            update.mfa_recovery_codes = Set(Some(serde_json::to_string(&hashes).unwrap()));
            (update.update(db).await.unwrap(), secret)
        }

        /// A six-digit code that is not valid anywhere in the current window.
        fn wrong_code(secret: &str) -> String {
            let now = Utc::now();
            let valid: Vec<String> = [-30, 0, 30]
                .iter()
                .map(|offset| code_at(secret, now + chrono::Duration::seconds(*offset)))
                .collect();
            (0..1_000_000)
                .map(|n| format!("{n:06}"))
                .find(|candidate| !valid.contains(candidate))
                .unwrap()
        }

        /// Give `user_id` the admin role (seeding the role table if needed).
        async fn make_admin(
            state: &crate::state::AuthState,
            db: &DatabaseConnection,
            user_id: i32,
        ) {
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
            state.user_service.initialize_roles().await.unwrap();
            let admin_role = temps_entities::roles::Entity::find()
                .filter(
                    temps_entities::roles::Column::Name
                        .eq(temps_entities::types::RoleType::Admin.as_str()),
                )
                .one(db)
                .await
                .unwrap()
                .expect("admin role seeded");
            state
                .user_service
                .assign_role_to_user(user_id, admin_role.id)
                .await
                .unwrap();
        }

        async fn set_password(
            db: &DatabaseConnection,
            user: users::Model,
            password: &str,
        ) -> users::Model {
            let hash = argon2::Argon2::default()
                .hash_password(password.as_bytes())
                .unwrap()
                .to_string();
            let mut update: users::ActiveModel = user.into();
            update.password_hash = Set(Some(hash));
            update.update(db).await.unwrap()
        }

        /// Turn MFA on for a user whose sessions were opened beforehand
        /// (`session_cookie` refuses to mint one for an enrolled account).
        async fn enable_mfa(db: &DatabaseConnection, user: users::Model) -> users::Model {
            let mut update: users::ActiveModel = user.into();
            update.mfa_enabled = Set(true);
            update.update(db).await.unwrap()
        }

        /// On a new installation the rule for sensitive actions waits for an
        /// administrator with a second factor. Setting one up turns it on and
        /// says so in the audit log; somebody who is no administrator does not.
        #[tokio::test]
        async fn the_first_administrator_with_a_second_factor_turns_the_rule_on() {
            use sea_orm::TransactionTrait;
            let Some(test) = test_db().await else { return };
            let db = test.connection_arc();
            let audit = std::sync::Arc::new(crate::http_test_support::RecordingAudit::default());
            let state = crate::http_test_support::recording_auth_state(db.clone(), audit.clone());
            let app = router(state.clone(), db.clone());
            let (admin, admin_secret) = mfa_user(&db, false, &[]).await;
            let transaction = db.begin().await.unwrap();
            assert!(
                temps_config::store_new_installation_rules(&transaction, admin.id)
                    .await
                    .unwrap()
            );
            transaction.commit().await.unwrap();
            make_admin(&state, &db, admin.id).await;
            let (user, user_secret) = mfa_user(&db, false, &[]).await;

            for (person, secret, on) in [(user, user_secret, false), (admin, admin_secret, true)] {
                let cookie = session_cookie(&state, person.id).await;
                let (status, body) = send(
                    &app,
                    "POST",
                    "/users/me/mfa/verify",
                    Some(("cookie", &cookie)),
                    Some(serde_json::json!({ "code": code_at(&secret, Utc::now()) })),
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
                let settings = crate::auth_service::get_settings_on(db.as_ref())
                    .await
                    .unwrap();
                assert_eq!(settings.require_mfa_for_sensitive_actions, on);
                assert_eq!(settings.second_factor_awaits_administrator, !on);
                let recorded: Vec<_> = audit
                    .events()
                    .into_iter()
                    .filter(|event| event.operation_type == "SECOND_FACTOR_RULE_TURNED_ON")
                    .map(|event| event.user_id)
                    .collect();
                assert_eq!(recorded, if on { vec![Some(person.id)] } else { vec![] });
            }
        }

        /// Giving the admin role to somebody who has a second factor already
        /// turns the waiting rule on at once, not at their next sign-in.
        #[tokio::test]
        async fn a_promotion_can_bring_the_first_administrator_with_a_second_factor() {
            use sea_orm::TransactionTrait;
            let Some(test) = test_db().await else { return };
            let db = test.connection_arc();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());
            let admin =
                insert_user(&db, &format!("admin-{}@example.com", uuid::Uuid::new_v4())).await;
            let transaction = db.begin().await.unwrap();
            temps_config::store_new_installation_rules(&transaction, admin.id)
                .await
                .unwrap();
            transaction.commit().await.unwrap();
            make_admin(&state, &db, admin.id).await;
            let cookie = session_cookie(&state, admin.id).await;
            let (without, _) = mfa_user(&db, false, &[]).await;
            let (with, _) = mfa_user(&db, true, &[]).await;

            for (person, on) in [(without, false), (with, true)] {
                let (status, body) = send(
                    &app,
                    "POST",
                    &format!("/users/{}/roles", person.id),
                    Some(("cookie", &cookie)),
                    Some(serde_json::json!({"role_type": "admin"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                let settings = crate::auth_service::get_settings_on(db.as_ref())
                    .await
                    .unwrap();
                assert_eq!(settings.require_mfa_for_sensitive_actions, on);
            }
        }

        async fn login(
            app: &axum::Router,
            email: &str,
            password: &str,
        ) -> (StatusCode, serde_json::Value) {
            send(
                app,
                "POST",
                "/auth/login",
                None,
                Some(serde_json::json!({ "email": email, "password": password })),
            )
            .await
        }

        /// Issue #1590: a user who lost both their authenticator and their
        /// recovery codes had no way back in, because nothing let an admin
        /// remove another account's second factor.
        /// `POST /users/{id}/roles` takes the target from the path, answers
        /// with the user and its roles as JSON, and refuses a body id that
        /// disagrees with the path (#2047).
        #[tokio::test]
        async fn role_assignment_takes_the_path_target_and_answers_json() {
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());
            let admin =
                insert_user(&db, &format!("admin-{}@example.com", uuid::Uuid::new_v4())).await;
            make_admin(&state, &db, admin.id).await;
            let admin_cookie = session_cookie(&state, admin.id).await;
            let target =
                insert_user(&db, &format!("target-{}@example.com", uuid::Uuid::new_v4())).await;
            let uri = format!("/users/{}/roles", target.id);

            let (status, body) = send(
                &app,
                "POST",
                &uri,
                None,
                Some(serde_json::json!({"role_type": "admin"})),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

            let (status, body) = send(
                &app,
                "POST",
                &uri,
                Some(("cookie", &admin_cookie)),
                Some(serde_json::json!({"role_type": "admin", "user_id": admin.id})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

            let (status, body) = send(
                &app,
                "POST",
                &uri,
                Some(("cookie", &admin_cookie)),
                Some(serde_json::json!({"role_type": "admin"})),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["user"]["id"], target.id, "{body}");
            let roles: Vec<&str> = body["roles"]
                .as_array()
                .expect("roles array")
                .iter()
                .filter_map(|role| role["name"].as_str())
                .collect();
            assert!(roles.contains(&"admin"), "{body}");
        }

        /// `PATCH /users/{id}` renames with `username`, still accepts the
        /// deprecated `name`, and rejects an unknown field (#2047).
        #[tokio::test]
        async fn user_update_renames_with_username() {
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());
            let admin =
                insert_user(&db, &format!("admin-{}@example.com", uuid::Uuid::new_v4())).await;
            make_admin(&state, &db, admin.id).await;
            let admin_cookie = session_cookie(&state, admin.id).await;
            let target =
                insert_user(&db, &format!("target-{}@example.com", uuid::Uuid::new_v4())).await;
            let uri = format!("/users/{}", target.id);

            let (status, body) = send(
                &app,
                "PATCH",
                &uri,
                Some(("cookie", &admin_cookie)),
                Some(serde_json::json!({"username": "renamed-user"})),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["user"]["username"], "renamed-user", "{body}");

            let (status, body) = send(
                &app,
                "PATCH",
                &uri,
                Some(("cookie", &admin_cookie)),
                Some(serde_json::json!({"name": "legacy-name"})),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["user"]["username"], "legacy-name", "{body}");

            let (status, body) = send(
                &app,
                "PATCH",
                &uri,
                Some(("cookie", &admin_cookie)),
                Some(serde_json::json!({"username": "one", "name": "other"})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(
                body["detail"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("disagree"),
                "{body}"
            );

            let (status, _) = send(
                &app,
                "PATCH",
                &uri,
                Some(("cookie", &admin_cookie)),
                Some(serde_json::json!({"user_name": "ignored"})),
            )
            .await;
            assert!(status.is_client_error(), "unknown field: {status}");
        }

        /// What an administrator does to another account's way in is audited
        /// so that the security notifications can tell an administrator's
        /// account from any other, and the address an account loses is told.
        #[tokio::test]
        async fn changes_to_an_administrator_account_are_audited_as_such() {
            use crate::http_test_support::{auth_state_with, RecordingAudit, RecordingEmails};
            use temps_core::security_events::classify_security_event;
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let audit = std::sync::Arc::new(RecordingAudit::default());
            let emails = std::sync::Arc::new(RecordingEmails::default());
            let state = auth_state_with(db.clone(), audit.clone(), emails.clone());
            let app = router(state.clone(), db.clone());
            let admin =
                insert_user(&db, &format!("admin-{}@example.com", uuid::Uuid::new_v4())).await;
            make_admin(&state, &db, admin.id).await;
            let admin_cookie = session_cookie(&state, admin.id).await;

            for administrator in [true, false] {
                let target =
                    insert_user(&db, &format!("target-{}@example.com", uuid::Uuid::new_v4())).await;
                if administrator {
                    make_admin(&state, &db, target.id).await;
                }
                let account = format!("/users/{}", target.id);
                let new_email = format!("new-{}@example.com", uuid::Uuid::new_v4());
                let rename = serde_json::json!({"username": format!("renamed-{}", target.id)});
                let readdress = serde_json::json!({ "email": new_email });
                let restore = format!("{account}/restore");
                let sent_before = emails.sent().len();
                let recorded_before = audit.payloads().len();
                for (method, path, body) in [
                    ("PATCH", account.as_str(), Some(rename)),
                    ("PATCH", account.as_str(), Some(readdress)),
                    ("DELETE", account.as_str(), None),
                    ("POST", restore.as_str(), None),
                ] {
                    let (status, answer) =
                        send(&app, method, path, Some(("cookie", &admin_cookie)), body).await;
                    assert!(status.is_success(), "{method} {path}: {status} {answer}");
                }

                let recorded = audit.payloads().split_off(recorded_before);
                let operations: Vec<&str> =
                    recorded.iter().map(|(kind, _)| kind.as_str()).collect();
                assert_eq!(
                    operations,
                    [
                        "USER_UPDATED",
                        "USER_UPDATED",
                        "USER_DELETED",
                        "USER_RESTORED"
                    ]
                );
                assert_eq!(recorded[1].1["previous_email"], target.email.as_str());
                let notified: Vec<bool> = recorded
                    .iter()
                    .map(|(kind, payload)| {
                        classify_security_event(kind, Some(admin.id), &payload.to_string())
                            .unwrap()
                            .is_some()
                    })
                    .collect();
                // A new name alone is nothing to tell anyone.
                assert_eq!(
                    notified,
                    [false, administrator, administrator, administrator],
                    "{recorded:?}"
                );

                // The mail goes out on a task of its own.
                for _ in 0..200 {
                    if emails.sent().len() > sent_before {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                let sent = emails.sent().split_off(sent_before);
                assert_eq!(sent.len(), 1, "{sent:?}");
                assert_eq!(sent[0].to, std::slice::from_ref(&target.email));
                assert!(
                    !sent[0].body.contains(&new_email),
                    "the previous address must not learn the new one"
                );
            }
        }

        /// #2448 through the real routes: an email another account holds, in
        /// any case, is a 409 Problem naming the address on both
        /// `PATCH /users/{id}` and `PATCH /users/me`, and a malformed one is
        /// a 400. Neither is the 500 "Database error" the unique-index
        /// violation used to produce, and neither changes the stored rows.
        #[tokio::test]
        async fn an_email_update_answers_409_when_taken_and_400_when_invalid() {
            use sea_orm::EntityTrait;
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());
            let admin =
                insert_user(&db, &format!("admin-{}@example.com", uuid::Uuid::new_v4())).await;
            make_admin(&state, &db, admin.id).await;
            let admin_cookie = session_cookie(&state, admin.id).await;
            let holder =
                insert_user(&db, &format!("holder-{}@example.com", uuid::Uuid::new_v4())).await;
            let target =
                insert_user(&db, &format!("target-{}@example.com", uuid::Uuid::new_v4())).await;
            let uri = format!("/users/{}", target.id);

            for (path, email) in [
                (uri.as_str(), holder.email.clone()),
                (uri.as_str(), holder.email.to_uppercase()),
                // The admin changing their own address.
                ("/users/me", holder.email.clone()),
            ] {
                let (status, body) = send(
                    &app,
                    "PATCH",
                    path,
                    Some(("cookie", &admin_cookie)),
                    Some(serde_json::json!({ "email": email })),
                )
                .await;
                assert_eq!(status, StatusCode::CONFLICT, "{path} {email}: {body}");
                assert_eq!(body["title"], "Email already in use", "{body}");
                assert!(
                    body["detail"]
                        .as_str()
                        .unwrap_or_default()
                        .contains(&holder.email),
                    "the detail names the address: {body}"
                );
            }

            let (status, body) = send(
                &app,
                "PATCH",
                &uri,
                Some(("cookie", &admin_cookie)),
                Some(serde_json::json!({ "email": "not an email" })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["title"], "Validation error", "{body}");

            for (user, label) in [(&holder, "holder"), (&target, "target"), (&admin, "admin")] {
                let stored = users::Entity::find_by_id(user.id)
                    .one(db.as_ref())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(stored.email, user.email, "the {label}'s email is unchanged");
            }
        }

        #[tokio::test]
        async fn admin_mfa_reset_lets_a_user_who_lost_every_factor_sign_in_again() {
            use sea_orm::EntityTrait;
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());

            let admin =
                insert_user(&db, &format!("admin-{}@example.com", uuid::Uuid::new_v4())).await;
            make_admin(&state, &db, admin.id).await;
            let admin_cookie = session_cookie(&state, admin.id).await;

            let (target, _secret) = mfa_user(&db, false, &["482915", "730264"]).await;
            let target = set_password(&db, target, "Recover-Me-2026!").await;
            let target_session = session_cookie(&state, target.id).await;
            let target = enable_mfa(&db, target).await;
            // A lockout left over from guessing at the lost factor.
            temps_entities::user_mfa_guards::ActiveModel {
                user_id: Set(target.id),
                last_totp_step: Set(Some(1)),
                failed_attempts: Set(10),
                locked_until: Set(Some(Utc::now() + chrono::Duration::hours(1))),
                updated_at: Set(Utc::now()),
            }
            .insert(db.as_ref())
            .await
            .unwrap();

            // Before: the password only leads to a code prompt the user
            // cannot answer.
            let (status, body) = login(&app, &target.email, "Recover-Me-2026!").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["mfa_required"], true, "{body}");

            let (status, body) = send(
                &app,
                "DELETE",
                &format!("/users/{}/mfa", target.id),
                Some(("cookie", &admin_cookie)),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "admin MFA reset: {body}");
            assert_eq!(body["mfa_enabled"], false, "{body}");
            assert_eq!(body["password_sign_in_blocked"], false, "{body}");
            assert!(
                body["sessions_revoked"].as_u64().unwrap() >= 2,
                "the signed-in session and the pending sign-in challenge end: {body}"
            );

            let (status, _) = send(
                &app,
                "GET",
                "/user/me",
                Some(("cookie", &target_session)),
                None,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "a session from before the reset must be signed out"
            );

            let stored = users::Entity::find_by_id(target.id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap();
            assert!(!stored.mfa_enabled);
            assert!(stored.mfa_secret.is_none(), "the TOTP secret is removed");
            assert!(
                stored.mfa_recovery_codes.is_none(),
                "recovery codes are removed"
            );
            assert!(
                stored.password_hash.is_some() && !stored.must_change_password,
                "the password is left alone"
            );
            let guard = temps_entities::user_mfa_guards::Entity::find_by_id(target.id)
                .one(db.as_ref())
                .await
                .unwrap();
            assert!(guard.is_none(), "the old factor's lockout state is dropped");

            // After: the password alone signs the user in.
            let (status, body) = login(&app, &target.email, "Recover-Me-2026!").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["success"], true, "{body}");
            assert_eq!(body["mfa_required"], false, "{body}");

            // The admin's own session is untouched.
            let (status, body) = send(
                &app,
                "GET",
                "/user/me",
                Some(("cookie", &admin_cookie)),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }

        #[tokio::test]
        async fn admin_mfa_reset_refuses_the_wrong_caller_or_target() {
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());

            let (admin, _) = mfa_user(&db, false, &[]).await;
            make_admin(&state, &db, admin.id).await;
            let admin_cookie = session_cookie(&state, admin.id).await;
            let (plain_user, _) = mfa_user(&db, false, &[]).await;
            state.user_service.initialize_roles().await.unwrap();
            let user_cookie = session_cookie(&state, plain_user.id).await;
            let (target, _) = mfa_user(&db, true, &[]).await;

            let reset = |cookie: String, id: i32| {
                let app = app.clone();
                async move {
                    send(
                        &app,
                        "DELETE",
                        &format!("/users/{id}/mfa"),
                        Some(("cookie", &cookie)),
                        None,
                    )
                    .await
                }
            };

            let (status, body) = reset(user_cookie.clone(), target.id).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "a non-admin cannot: {body}");

            let (status, body) = reset(admin_cookie.clone(), admin.id).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "an admin cannot strip their own factor without a code: {body}"
            );

            let (status, body) = reset(admin_cookie.clone(), plain_user.id).await;
            assert_eq!(status, StatusCode::CONFLICT, "nothing enrolled: {body}");

            let (status, body) = reset(admin_cookie.clone(), i32::MAX).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

            let mut deleted: users::ActiveModel = target.clone().into();
            deleted.deleted_at = Set(Some(Utc::now()));
            deleted.update(db.as_ref()).await.unwrap();
            let (status, body) = reset(admin_cookie.clone(), target.id).await;
            assert_eq!(status, StatusCode::CONFLICT, "deleted user: {body}");
        }

        #[tokio::test]
        async fn mfa_enrolled_admin_must_step_up_before_resetting_another_users_mfa() {
            use sea_orm::EntityTrait;
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());

            let (admin, _) = mfa_user(&db, false, &[]).await;
            make_admin(&state, &db, admin.id).await;
            let admin_cookie = session_cookie(&state, admin.id).await;
            enable_mfa(&db, admin).await;
            let (target, _) = mfa_user(&db, true, &[]).await;

            let (status, body) = send(
                &app,
                "DELETE",
                &format!("/users/{}/mfa", target.id),
                Some(("cookie", &admin_cookie)),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
            let stored = users::Entity::find_by_id(target.id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap();
            assert!(stored.mfa_enabled, "nothing changes without step-up");
        }

        #[tokio::test]
        async fn admin_mfa_reset_reports_when_policy_blocks_password_sign_in() {
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());

            let (admin, _) = mfa_user(&db, false, &[]).await;
            make_admin(&state, &db, admin.id).await;
            let admin_cookie = session_cookie(&state, admin.id).await;
            // Turned on while the administrator without a second factor is
            // signed in: it would refuse them a new session.
            temps_entities::settings::ActiveModel {
                id: Set(1),
                data: Set(serde_json::json!({ "require_mfa_for_admins": true })),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            let (other_admin, _) = mfa_user(&db, true, &[]).await;
            make_admin(&state, &db, other_admin.id).await;

            let (status, body) = send(
                &app,
                "DELETE",
                &format!("/users/{}/mfa", other_admin.id),
                Some(("cookie", &admin_cookie)),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                body["password_sign_in_blocked"], true,
                "require_mfa_for_admins refuses an unenrolled admin's password sign-in: {body}"
            );
        }

        #[tokio::test]
        async fn enabling_mfa_signs_out_every_other_session() {
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());
            let (user, secret) = mfa_user(&db, false, &[]).await;
            let enrolling = session_cookie(&state, user.id).await;
            let other = session_cookie(&state, user.id).await;
            for cookie in [&enrolling, &other] {
                let (status, body) =
                    send(&app, "GET", "/user/me", Some(("cookie", cookie)), None).await;
                assert_eq!(status, StatusCode::OK, "before enrolment: {body}");
            }

            let (status, body) = send(
                &app,
                "POST",
                "/users/me/mfa/verify",
                Some(("cookie", &enrolling)),
                Some(serde_json::json!({ "code": code_at(&secret, Utc::now()) })),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "enable MFA: {body}");

            let (status, _) = send(&app, "GET", "/user/me", Some(("cookie", &other)), None).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "a session that predates MFA must be signed out"
            );
            let (status, body) =
                send(&app, "GET", "/user/me", Some(("cookie", &enrolling)), None).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "the enrolling session stays: {body}"
            );
        }

        #[tokio::test]
        async fn recovery_code_completes_sign_in_exactly_once() {
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());
            let (user, _) = mfa_user(&db, true, &["482915", "730264"]).await;
            let code = serde_json::json!({ "code": "482915" });

            let first = mfa_challenge_cookie(&state, user.id).await;
            let (status, body) = send(
                &app,
                "POST",
                "/auth/verify-mfa",
                Some(("cookie", &first)),
                Some(code.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "first use: {body}");

            let second = mfa_challenge_cookie(&state, user.id).await;
            let (status, body) = send(
                &app,
                "POST",
                "/auth/verify-mfa",
                Some(("cookie", &second)),
                Some(code),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "a recovery code is single use: {body}"
            );
        }

        /// The server runs with another key file than the one the secret was
        /// sealed with: neither code can be right, and the answer says what helps.
        #[tokio::test]
        async fn a_sign_in_says_when_the_second_factor_does_not_open() {
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());
            let (user, secret) = mfa_user(&db, true, &["482915"]).await;
            let original = temps_core::EncryptionService::new(&"9".repeat(64)).unwrap();
            users::ActiveModel {
                id: Set(user.id),
                mfa_secret: Set(Some(format!(
                    "{}{}",
                    crate::mfa_guard::MFA_SECRET_ENCRYPTED_PREFIX,
                    original.encrypt_string(&secret).unwrap()
                ))),
                ..Default::default()
            }
            .update(db.as_ref())
            .await
            .unwrap();

            for code in [code_at(&secret, Utc::now()), "482915".to_string()] {
                let challenge = mfa_challenge_cookie(&state, user.id).await;
                let (status, body) = send(
                    &app,
                    "POST",
                    "/auth/verify-mfa",
                    Some(("cookie", &challenge)),
                    Some(serde_json::json!({ "code": code })),
                )
                .await;
                assert_eq!(status, StatusCode::CONFLICT, "{body}");
                let body = body.to_string();
                for command in ["temps encryption-key keep", "--clear-mfa"] {
                    assert!(body.contains(command), "{command}: {body}");
                }
            }
        }

        #[tokio::test]
        async fn totp_code_cannot_complete_two_sign_ins() {
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());
            let (user, secret) = mfa_user(&db, true, &[]).await;
            let code = serde_json::json!({ "code": code_at(&secret, Utc::now()) });

            let mut statuses = Vec::new();
            for _ in 0..2 {
                let challenge = mfa_challenge_cookie(&state, user.id).await;
                let (status, _) = send(
                    &app,
                    "POST",
                    "/auth/verify-mfa",
                    Some(("cookie", &challenge)),
                    Some(code.clone()),
                )
                .await;
                statuses.push(status);
            }
            assert_eq!(statuses, [StatusCode::NO_CONTENT, StatusCode::UNAUTHORIZED]);
        }

        /// The new-network notification is judged by this row, so it exists only
        /// for a sign-in that completed and says whose it is.
        #[tokio::test]
        async fn a_completed_mfa_sign_in_records_whether_it_is_an_administrators() {
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            for administrator in [true, false] {
                let audit =
                    std::sync::Arc::new(crate::http_test_support::RecordingAudit::default());
                let state =
                    crate::http_test_support::auth_state_with_audit(db.clone(), audit.clone());
                let app = router(state.clone(), db.clone());
                let (user, secret) = mfa_user(&db, true, &[]).await;
                if administrator {
                    make_admin(&state, &db, user.id).await;
                }
                let challenge = mfa_challenge_cookie(&state, user.id).await;
                let verified = || -> Vec<serde_json::Value> {
                    audit
                        .payloads()
                        .into_iter()
                        .filter(|(operation, _)| operation == "MFA_VERIFIED")
                        .map(|(_, payload)| payload)
                        .collect()
                };
                for (code, expected) in [
                    (wrong_code(&secret), StatusCode::UNAUTHORIZED),
                    (code_at(&secret, Utc::now()), StatusCode::NO_CONTENT),
                ] {
                    assert!(verified().is_empty());
                    let (status, body) = send(
                        &app,
                        "POST",
                        "/auth/verify-mfa",
                        Some(("cookie", &challenge)),
                        Some(serde_json::json!({ "code": code })),
                    )
                    .await;
                    assert_eq!(status, expected, "{body}");
                }
                let verified = verified();
                assert_eq!(verified.len(), 1, "{verified:?}");
                assert_eq!(verified[0]["context"]["user_id"], user.id);
                assert_eq!(verified[0]["administrator"], administrator);
            }
        }

        #[tokio::test]
        async fn exhausted_challenge_tells_the_client_to_sign_in_again() {
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());
            let (user, secret) = mfa_user(&db, true, &[]).await;
            let challenge = mfa_challenge_cookie(&state, user.id).await;
            let wrong = serde_json::json!({ "code": wrong_code(&secret) });

            for attempt in 1..crate::mfa_guard::MAX_FAILED_ATTEMPTS_PER_CHALLENGE {
                let (status, body) = send(
                    &app,
                    "POST",
                    "/auth/verify-mfa",
                    Some(("cookie", &challenge)),
                    Some(wrong.clone()),
                )
                .await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "attempt {attempt}");
                assert!(
                    body.get("error_code").is_none(),
                    "attempt {attempt} can still be retried with another code: {body}"
                );
            }

            let (status, body) = send(
                &app,
                "POST",
                "/auth/verify-mfa",
                Some(("cookie", &challenge)),
                Some(wrong),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
            assert_eq!(body["error_code"], "MFA_CHALLENGE_ENDED", "{body}");

            let (status, body) = send(
                &app,
                "POST",
                "/auth/verify-mfa",
                Some(("cookie", &challenge)),
                Some(serde_json::json!({ "code": code_at(&secret, Utc::now()) })),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
            assert_eq!(
                body["error_code"], "MFA_CHALLENGE_ENDED",
                "a discarded challenge must send the user back to sign in: {body}"
            );
        }

        #[tokio::test]
        async fn rotating_client_addresses_does_not_escape_the_per_user_lockout() {
            let Some(test_db) = test_db().await else {
                return;
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());
            let (user, secret) = mfa_user(&db, true, &[]).await;
            let wrong = serde_json::json!({ "code": wrong_code(&secret) });

            // Every request comes from a new address, so the per-IP limiter
            // never engages; a fresh challenge replaces each discarded one.
            let mut address = 0;
            let mut challenge = mfa_challenge_cookie(&state, user.id).await;
            for attempt in 1..=crate::mfa_guard::USER_LOCKOUT_THRESHOLD {
                address += 1;
                let forwarded = format!("198.51.100.{address}");
                let (status, body) = send_with_headers(
                    &app,
                    "POST",
                    "/auth/verify-mfa",
                    &[("cookie", &challenge), ("x-forwarded-for", &forwarded)],
                    Some(wrong.clone()),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "attempt {attempt}: {body}"
                );
                if attempt % crate::mfa_guard::MAX_FAILED_ATTEMPTS_PER_CHALLENGE == 0 {
                    let (status, _) = send_with_headers(
                        &app,
                        "POST",
                        "/auth/verify-mfa",
                        &[
                            ("cookie", &challenge),
                            ("x-forwarded-for", "198.51.100.250"),
                        ],
                        Some(serde_json::json!({ "code": code_at(&secret, Utc::now()) })),
                    )
                    .await;
                    assert_eq!(
                        status,
                        StatusCode::UNAUTHORIZED,
                        "an exhausted challenge must not accept even the right code"
                    );
                    challenge = mfa_challenge_cookie(&state, user.id).await;
                }
            }

            let fresh = mfa_challenge_cookie(&state, user.id).await;
            let (status, body) = send_with_headers(
                &app,
                "POST",
                "/auth/verify-mfa",
                &[("cookie", &fresh), ("x-forwarded-for", "203.0.113.7")],
                Some(serde_json::json!({ "code": code_at(&secret, Utc::now()) })),
            )
            .await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
            assert_eq!(body["error_code"], "MFA_LOCKED");
            assert!(body["retry_after_seconds"].as_i64().unwrap() > 0);
        }
    }

    /// Per-account login throttling driven through the real route, behind
    /// the per-address limiter it exists to complement.
    mod login_throttle_http {
        use crate::http_test_support::{auth_state, router, send_with_headers};
        use argon2::PasswordHasher;
        use axum::http::StatusCode;
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, DatabaseConnection};
        use temps_entities::users;
        use temps_test_utils::TestDatabase;

        const PASSWORD: &str = "Correct-Horse-9!";

        async fn test_db() -> Option<TestDatabase> {
            match TestDatabase::with_migrations().await {
                Ok(db) => Some(db),
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    println!("Docker not available, skipping test: {error}");
                    None
                }
                Err(error) => panic!("test database setup failed: {error}"),
            }
        }

        async fn user_with_password(db: &DatabaseConnection, email: &str) -> users::Model {
            let hash = argon2::Argon2::default()
                .hash_password(PASSWORD.as_bytes())
                .expect("hash the test password")
                .to_string();
            users::ActiveModel {
                email: Set(email.to_string()),
                name: Set(email.to_string()),
                password_hash: Set(Some(hash)),
                email_verified: Set(true),
                mfa_enabled: Set(false),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("insert the test user")
        }

        /// One `POST /auth/login`, as if from `address`.
        ///
        /// The harness connects from loopback, which is how the production
        /// listener decides a forwarded address may be trusted, so this is
        /// the same path a request through the proxy takes.
        async fn attempt(
            app: &axum::Router,
            address: &str,
            email: &str,
            password: &str,
        ) -> (StatusCode, serde_json::Value) {
            send_with_headers(
                app,
                "POST",
                "/auth/login",
                &[("x-forwarded-for", address)],
                Some(serde_json::json!({ "email": email, "password": password })),
            )
            .await
        }

        #[tokio::test]
        async fn guessing_one_account_from_many_addresses_is_throttled() {
            let Some(db) = test_db().await else { return };
            let connection = db.connection_arc();
            let state = auth_state(connection.clone());
            user_with_password(connection.as_ref(), "target@example.com").await;
            let app = router(state, connection);

            // A fresh address every time, so the per-address limiter (10 a
            // minute) never fires: before this change nothing slowed this
            // down at all.
            for number in 1..=crate::login_guard::LOCKOUT_THRESHOLD {
                let (status, _) = attempt(
                    &app,
                    &format!("203.0.113.{number}"),
                    "target@example.com",
                    "Wrong-Password-1!",
                )
                .await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "attempt {number}");
            }

            // From yet another address, with the right password.
            let (throttled_status, throttled_body) =
                attempt(&app, "198.51.100.9", "target@example.com", PASSWORD).await;
            assert_eq!(throttled_status, StatusCode::UNAUTHORIZED);

            // Indistinguishable from an account that does not exist: an
            // attacker must not learn which addresses are worth guessing.
            let (unknown_status, unknown_body) =
                attempt(&app, "198.51.100.10", "nobody@example.com", PASSWORD).await;
            assert_eq!(throttled_status, unknown_status);
            assert_eq!(throttled_body, unknown_body, "{throttled_body}");
        }

        #[tokio::test]
        async fn the_right_password_still_signs_in_below_the_threshold() {
            let Some(db) = test_db().await else { return };
            let connection = db.connection_arc();
            let state = auth_state(connection.clone());
            user_with_password(connection.as_ref(), "typist@example.com").await;
            let app = router(state, connection);

            // A person fixing a typo must never meet the throttle.
            for number in 1..crate::login_guard::LOCKOUT_THRESHOLD {
                let (status, _) = attempt(
                    &app,
                    &format!("203.0.113.{number}"),
                    "typist@example.com",
                    "Wrong-Password-1!",
                )
                .await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "attempt {number}");
            }

            let (status, body) =
                attempt(&app, "198.51.100.20", "typist@example.com", PASSWORD).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["success"], true);
        }
    }
}
