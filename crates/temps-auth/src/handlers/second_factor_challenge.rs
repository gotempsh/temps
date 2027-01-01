// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Answering a second-factor challenge: the one that completes a sign-in and
//! the one that verifies a signed-in session before a sensitive action. Each
//! has a code route here and a passkey route in `passkey_handler`, and both
//! routes of a challenge share its cookie handling, audit rows and problems.

use std::sync::Arc;

use axum::extract::State;
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use temps_core::problemdetails::{new as problem_new, Problem};
use temps_core::{AuditContext, RequestMetadata};
use tracing::{error, warn};

use super::sign_in_audit::{
    record_login_failure, record_mfa_rejection, record_step_up_verification_audit,
};
use super::user_problem::{invalid_mfa_problem, mfa_challenge_ended_problem, mfa_locked_problem};
use crate::audit::{ConcurrentSessionDetectedAudit, MfaVerifiedAudit};
use crate::context::AuthContext;
use crate::types::{MfaVerificationRequest, StepUpResponse, VerifyStepUpRequest};
use crate::{AuthState, RequireAuth};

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
    let mfa_session = read_mfa_session(&auth_state, &metadata, &headers).await?;
    let result = auth_state
        .auth_service
        .complete_mfa_sign_in(&mfa_session, &verification.code)
        .await;
    finish_mfa_challenge(&auth_state, &metadata, ChallengeMethod::Code, result).await
}

/// Response for a passkey answer that arrived without an outstanding
/// challenge (expired, already used, or never started). Retryable: the
/// browser asks for new options and prompts again.
pub(crate) fn passkey_challenge_expired_problem() -> Problem {
    temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
        .type_("https://temps.sh/probs/passkey-challenge-expired")
        .title("Passkey Challenge Expired")
        .detail("The passkey prompt expired or was already used. Start it again.")
        .value("error_code", "PASSKEY_CHALLENGE_EXPIRED")
        .build()
}

/// Reads the pending sign-in token out of the encrypted `mfa_session`
/// cookie. Every way of answering the sign-in challenge starts here.
pub(crate) async fn read_mfa_session(
    auth_state: &Arc<AuthState>,
    metadata: &RequestMetadata,
    headers: &HeaderMap,
) -> Result<String, Problem> {
    // Extract and decrypt MFA session from cookie, host-only name first.
    let encrypted_mfa_session = crate::auth_cookies::read(
        headers,
        crate::auth_cookies::MFA_SESSION,
        metadata.is_secure,
    );
    let encrypted_mfa_session = match encrypted_mfa_session {
        Some(session) => session,
        None => {
            record_mfa_rejection(
                auth_state.as_ref(),
                metadata,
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
                metadata,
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

    Ok(mfa_session)
}

/// Completes a sign-in once its second-factor challenge has been answered and
/// its session issued: audits the outcome and swaps the cookies. Shared by the
/// code and passkey answers so both leave the same trail.
pub(crate) async fn finish_mfa_challenge(
    auth_state: &Arc<AuthState>,
    metadata: &RequestMetadata,
    method: ChallengeMethod,
    result: Result<(temps_entities::users::Model, String), crate::auth_service::MfaChallengeError>,
) -> Result<(StatusCode, HeaderMap), Problem> {
    match result {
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
                        metadata,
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
                        metadata,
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
            crate::awaited_second_factor_rule::turn_on(auth_state, audit_context).await;

            Ok((StatusCode::NO_CONTENT, response_headers))
        }
        Err(error) => Err(mfa_challenge_error_problem(auth_state, metadata, method, error).await),
    }
}

/// How a second-factor challenge was answered. Only changes the wording of a
/// rejection: both kinds are throttled and audited identically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChallengeMethod {
    Code,
    Passkey,
}

/// Audits a sign-in challenge that was not completed and builds its response.
pub(crate) async fn mfa_challenge_error_problem(
    auth_state: &Arc<AuthState>,
    metadata: &RequestMetadata,
    method: ChallengeMethod,
    error: crate::auth_service::MfaChallengeError,
) -> Problem {
    use crate::auth_service::MfaChallengeError;

    match error {
        MfaChallengeError::InvalidOrExpiredSession => {
            record_mfa_rejection(
                auth_state.as_ref(),
                metadata,
                None,
                "invalid_or_expired_session",
            )
            .await;
            mfa_challenge_ended_problem(
                "MFA Session Expired",
                "Your MFA session has expired or is invalid. Please log in again.",
            )
        }
        MfaChallengeError::ChallengeExhausted { user_id } => {
            record_mfa_rejection(
                auth_state.as_ref(),
                metadata,
                Some(user_id),
                "challenge_exhausted",
            )
            .await;
            mfa_challenge_ended_problem(
                "Too Many Failed Attempts",
                "Too many incorrect verification attempts for this sign-in. Sign in again to get a new verification step.",
            )
        }
        MfaChallengeError::InvalidCode { user_id } => match method {
            ChallengeMethod::Code => {
                record_mfa_rejection(auth_state.as_ref(), metadata, Some(user_id), "invalid_code")
                    .await;
                invalid_mfa_problem()
            }
            ChallengeMethod::Passkey => {
                record_mfa_rejection(
                    auth_state.as_ref(),
                    metadata,
                    Some(user_id),
                    "invalid_passkey",
                )
                .await;
                temps_core::error_builder::unauthorized()
                    .title("Passkey Not Accepted")
                    .detail("The passkey could not be verified. Try again or use another method.")
                    .value("error_code", "MFA_PASSKEY_INVALID")
                    .build()
            }
        },
        MfaChallengeError::LockedOut {
            user_id,
            retry_after_seconds,
        } => {
            record_mfa_rejection(auth_state.as_ref(), metadata, Some(user_id), "locked_out").await;
            mfa_locked_problem(retry_after_seconds)
        }
        MfaChallengeError::PasskeyChallengeMissing { user_id } => {
            // Not a wrong answer: there was nothing to answer. The sign-in
            // stays open so the browser can ask for a fresh prompt.
            record_mfa_rejection(
                auth_state.as_ref(),
                metadata,
                Some(user_id),
                "passkey_challenge_missing",
            )
            .await;
            passkey_challenge_expired_problem()
        }
        MfaChallengeError::PasskeyNotEnrolled { user_id } => {
            record_mfa_rejection(
                auth_state.as_ref(),
                metadata,
                Some(user_id),
                "passkey_not_enrolled",
            )
            .await;
            problem_new(StatusCode::CONFLICT)
                .with_title("No Passkey On This Account")
                .with_detail(
                    "This account has no passkey. Use a code from your authenticator app or a recovery code.",
                )
        }
        MfaChallengeError::PasskeysUnavailable(reason) => {
            crate::passkey_handler::passkeys_unavailable_problem(&reason)
        }
        MfaChallengeError::SessionCreation {
            user_id,
            email,
            source,
        } => {
            if let crate::auth_service::AuthError::Unauthorized(detail) = *source {
                record_login_failure(
                    auth_state.as_ref(),
                    metadata,
                    Some(user_id),
                    &email,
                    "oidc-mfa",
                    "oidc_provider_revoked",
                )
                .await;
                return problem_new(StatusCode::UNAUTHORIZED)
                    .with_title("OIDC Provider Revoked")
                    .with_detail(detail);
            }
            error!(
                user_id,
                error = %source,
                "Failed to create session after MFA verification"
            );
            record_login_failure(
                auth_state.as_ref(),
                metadata,
                Some(user_id),
                &email,
                "password-mfa",
                "session_creation_failed",
            )
            .await;
            problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Session Creation Failed")
                .with_detail("Could not create session. Please try logging in again.")
        }
        error @ MfaChallengeError::SecretUnreadable { .. } => {
            error!(%error, "A sign-in cannot be completed");
            second_factor_unreadable()
        }
        error @ (MfaChallengeError::UserNotFound { .. }
        | MfaChallengeError::VerifierConfiguration { .. }
        | MfaChallengeError::VerificationClock { .. }
        | MfaChallengeError::VerifierUnavailable { .. }
        | MfaChallengeError::Database { .. }) => {
            error!("MFA verification infrastructure failed: {}", error);
            problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("MFA Verification Error")
                .with_detail("MFA verification could not be completed. Please try again.")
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

    let session_id = require_step_up_session(&auth)?;
    let user_id = auth.user_id();
    check_step_up_rate_limit(&auth_state, &metadata, user_id, session_id).await?;

    let result = auth_state
        .step_up_service
        .verify_and_elevate(user_id, session_id, code)
        .await;

    finish_step_up(&auth_state, &metadata, user_id, session_id, result).await
}

/// The browser session a step-up request elevates, or the 403 for callers
/// that are not one.
pub(crate) fn require_step_up_session(auth: &AuthContext) -> Result<i32, Problem> {
    auth.session_id().ok_or_else(|| {
        temps_core::error_builder::forbidden()
            .title("Browser Session Required")
            .detail("Sensitive-action verification is available only to browser sessions")
            .value("error_code", "STEP_UP_SESSION_REQUIRED")
            .build()
    })
}

/// Per-session budget for step-up attempts, layered on the route's IP limit.
/// A refusal is audited like any other failed attempt.
pub(crate) async fn check_step_up_rate_limit(
    auth_state: &AuthState,
    metadata: &RequestMetadata,
    user_id: i32,
    session_id: i32,
) -> Result<(), Problem> {
    let rate_limit_key = format!("user:{user_id}:session:{session_id}");
    if auth_state
        .step_up_rate_limiter
        .check(&rate_limit_key)
        .await
        .is_ok()
    {
        return Ok(());
    }
    record_step_up_verification_audit(
        auth_state,
        metadata,
        user_id,
        session_id,
        false,
        Some("rate_limited"),
    )
    .await;
    Err(
        temps_core::error_builder::ErrorBuilder::new(StatusCode::TOO_MANY_REQUESTS)
            .title("Too Many Verification Attempts")
            .detail("Wait before trying another verification")
            .value("error_code", "STEP_UP_RATE_LIMITED")
            .build(),
    )
}

/// Audit reason for a step-up attempt that failed.
fn step_up_failure_reason(error: &crate::StepUpError) -> &'static str {
    match error {
        crate::StepUpError::SessionRequired => "session_required",
        crate::StepUpError::MfaNotConfigured { .. } => "mfa_not_configured",
        crate::StepUpError::InvalidCode { .. } => "invalid_code",
        crate::StepUpError::InvalidPasskey { .. } => "invalid_passkey",
        crate::StepUpError::PasskeyChallengeMissing { .. } => "passkey_challenge_missing",
        crate::StepUpError::LockedOut { .. } => "locked_out",
        crate::StepUpError::UserNotFound { .. } => "user_not_found",
        crate::StepUpError::SessionNotFound { .. } => "session_not_found",
        crate::StepUpError::SecretUnreadable { .. } => "secret_unreadable",
        crate::StepUpError::Verification { .. } => "verification_failed",
        crate::StepUpError::Database { .. } => "database_failed",
    }
}

fn step_up_error_problem(error: crate::StepUpError) -> Problem {
    match error {
        crate::StepUpError::SessionRequired => temps_core::error_builder::forbidden()
            .title("Browser Session Required")
            .detail("Sensitive-action verification is available only to browser sessions")
            .value("error_code", "STEP_UP_SESSION_REQUIRED")
            .build(),
        crate::StepUpError::MfaNotConfigured { .. } => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::PRECONDITION_REQUIRED)
                .type_("https://temps.sh/probs/mfa-setup-required")
                .title("MFA Setup Required")
                .detail("Configure MFA before performing sensitive actions")
                .value("error_code", "MFA_SETUP_REQUIRED")
                .build()
        }
        crate::StepUpError::InvalidCode { .. } => temps_core::error_builder::unauthorized()
            .title("Invalid Verification Code")
            .detail("The TOTP or recovery code is invalid")
            .value("error_code", "STEP_UP_CODE_INVALID")
            .build(),
        crate::StepUpError::InvalidPasskey { .. } => temps_core::error_builder::unauthorized()
            .title("Passkey Not Accepted")
            .detail("The passkey could not be verified. Try again or use another method.")
            .value("error_code", "STEP_UP_PASSKEY_INVALID")
            .build(),
        crate::StepUpError::PasskeyChallengeMissing { .. } => passkey_challenge_expired_problem(),
        crate::StepUpError::LockedOut {
            retry_after_seconds,
            ..
        } => mfa_locked_problem(retry_after_seconds),
        crate::StepUpError::SessionNotFound { .. } | crate::StepUpError::UserNotFound { .. } => {
            temps_core::error_builder::unauthorized()
                .title("Session Expired")
                .detail("The authenticated browser session is no longer active")
                .value("error_code", "STEP_UP_SESSION_EXPIRED")
                .build()
        }
        crate::StepUpError::SecretUnreadable { user_id, reason } => {
            warn!(user_id, %reason, "The stored second factor cannot be read");
            second_factor_unreadable()
        }
        crate::StepUpError::Verification { user_id, reason } => {
            error!(user_id, %reason, "Sensitive-action MFA verification failed");
            temps_core::error_builder::internal_server_error()
                .title("Verification Failed")
                .detail("The verification service could not complete the request")
                .value("error_code", "STEP_UP_VERIFICATION_FAILED")
                .build()
        }
        error @ crate::StepUpError::Database { .. } => {
            error!(%error, "Sensitive-action verification database failure");
            temps_core::error_builder::internal_server_error()
                .title("Verification Failed")
                .detail("The verification service could not complete the request")
                .value("error_code", "STEP_UP_VERIFICATION_FAILED")
                .build()
        }
    }
}

/// Audits a step-up attempt and turns its outcome into the HTTP response.
/// Shared by every way of answering the challenge (code or passkey).
pub(crate) async fn finish_step_up(
    auth_state: &Arc<AuthState>,
    metadata: &RequestMetadata,
    user_id: i32,
    session_id: i32,
    result: Result<chrono::DateTime<chrono::Utc>, crate::StepUpError>,
) -> Result<Json<StepUpResponse>, Problem> {
    let reason = result.as_ref().err().map(step_up_failure_reason);
    record_step_up_verification_audit(
        auth_state,
        metadata,
        user_id,
        session_id,
        result.is_ok(),
        reason,
    )
    .await;

    match result {
        Ok(expires_at) => Ok(Json(StepUpResponse {
            expires_at: expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        })),
        Err(error) => Err(step_up_error_problem(error)),
    }
}
