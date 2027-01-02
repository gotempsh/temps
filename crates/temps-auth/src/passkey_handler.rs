// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP surface for passkeys as a second factor.
//!
//! Three groups of endpoints, all thin wrappers over services:
//!
//! - **Managing** a signed-in user's own second factors
//!   (`/users/me/mfa...`): status, adding, renaming and removing passkeys,
//!   and removing the authenticator app while a passkey stays.
//! - **Signing in** with a passkey instead of a code
//!   (`/auth/verify-mfa/...`), authenticated by the pending `mfa_session`
//!   cookie like the code variant.
//! - **Step-up** with a passkey (`/auth/step-up/passkey...`).
//!
//! Every WebAuthn ceremony is two requests: an `options` call that issues a
//! challenge, and a second call carrying what the browser's
//! `navigator.credentials` API returned for it. The WebAuthn payloads are
//! passed through in the JSON shape the WebAuthn specification defines
//! (binary fields as base64url), so they are typed here and opaque objects in
//! the OpenAPI document.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_core::problemdetails::{new as problem_new, Problem};
use temps_core::secret_string::SecretString;
use temps_core::{AuditContext, AuditOperation, RequestMetadata, SensitiveAction};
use tracing::error;
use utoipa::ToSchema;
use webauthn_rs::prelude::{
    CreationChallengeResponse, PublicKeyCredential, RegisterPublicKeyCredential,
    RequestChallengeResponse,
};

use crate::audit::{
    AuthenticatorAppRemovedAudit, MfaEnabledAudit, PasskeyRegisteredAudit,
    PasskeyRegistrationStartedAudit, PasskeyRemovedAudit, PasskeyRenamedAudit,
};
use crate::context::AuthContext;
use crate::handlers::{
    check_step_up_rate_limit, finish_mfa_challenge, finish_step_up, mfa_challenge_error_problem,
    mfa_locked_problem, passkey_challenge_expired_problem, read_mfa_session,
    require_self_service_mfa_user, require_step_up_session, ChallengeMethod,
};
use crate::passkey_service::{
    PasskeyError, PasskeyUnavailable, RelyingParty, MAX_PASSKEYS_PER_USER, PASSKEY_SETUP_PATH,
};
use crate::sensitive_action::require_sensitive_action;
use crate::types::StepUpResponse;
use crate::{AuthState, RequireAuth};

/// Whether this instance can offer passkeys, and what to change when it
/// cannot.
#[derive(Debug, Serialize, ToSchema)]
pub struct PasskeyCapabilityResponse {
    /// Passkeys can be registered and used on this instance.
    pub configured: bool,
    /// Why passkeys are unavailable, when `configured` is false.
    #[schema(example = "This instance has no external URL configured.")]
    pub reason: Option<String>,
    /// Console path where the missing configuration is set, when
    /// `configured` is false.
    #[schema(example = "/settings")]
    pub setup_path: Option<String>,
    /// Hostname passkeys are bound to. The console has to be open on this
    /// host (or a subdomain of it) for the browser to offer them.
    #[schema(example = "console.example.com")]
    pub rp_id: Option<String>,
    /// Page origin passkey prompts must come from.
    #[schema(example = "https://console.example.com")]
    pub origin: Option<String>,
}

impl PasskeyCapabilityResponse {
    fn available(relying_party: &RelyingParty) -> Self {
        Self {
            configured: true,
            reason: None,
            setup_path: None,
            rp_id: Some(relying_party.rp_id().to_string()),
            origin: Some(relying_party.origin().to_string()),
        }
    }

    fn unavailable(reason: &PasskeyUnavailable) -> Self {
        Self {
            configured: false,
            reason: Some(reason.to_string()),
            setup_path: Some(PASSKEY_SETUP_PATH.to_string()),
            rp_id: None,
            origin: None,
        }
    }
}

/// The signed-in user's second factors.
#[derive(Debug, Serialize, ToSchema)]
pub struct SecondFactorStatusResponse {
    /// At least one second factor is enabled.
    pub mfa_enabled: bool,
    /// A confirmed authenticator app is one of them.
    pub totp_enabled: bool,
    /// Passkeys registered as a second factor.
    pub passkey_count: u64,
    /// Most passkeys one account can hold.
    pub max_passkeys: u64,
    /// Unused recovery codes left. Zero while no factor is enabled.
    pub recovery_codes_remaining: usize,
    /// The account has a local password, which adding a first second factor
    /// asks for again.
    pub has_password: bool,
    /// Whether this instance can offer passkeys.
    pub passkeys: PasskeyCapabilityResponse,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PasskeyResponse {
    pub id: i32,
    /// Label chosen when the passkey was added.
    #[schema(example = "MacBook Touch ID")]
    pub name: String,
    #[schema(value_type = String, format = DateTime, example = "2026-01-15T09:30:00Z")]
    pub created_at: DateTime<Utc>,
    /// Last time this passkey completed a sign-in or a verification.
    #[schema(value_type = Option<String>, format = DateTime, example = "2026-02-01T18:05:00Z")]
    pub last_used_at: Option<DateTime<Utc>>,
}

impl From<temps_entities::user_passkeys::Model> for PasskeyResponse {
    fn from(row: temps_entities::user_passkeys::Model) -> Self {
        Self {
            id: row.id,
            name: row.name,
            created_at: row.created_at,
            last_used_at: row.last_used_at,
        }
    }
}

/// A user's passkeys, newest first. Never more than `max_passkeys`, so the
/// list is returned whole.
#[derive(Debug, Serialize, ToSchema)]
pub struct PasskeyListResponse {
    pub passkeys: Vec<PasskeyResponse>,
    /// Most passkeys one account can hold.
    pub max_passkeys: u64,
}

#[derive(Deserialize, ToSchema)]
pub struct PasskeyRegistrationOptionsRequest {
    /// Required when this passkey would be the account's first second factor
    /// and the account has a password. Ignored otherwise.
    #[serde(default)]
    pub current_password: Option<SecretString>,
}

#[derive(Serialize, ToSchema)]
pub struct PasskeyRegistrationOptionsResponse {
    /// WebAuthn credential creation options (`{ "publicKey": { ... } }`) in
    /// the specification's JSON form, for `navigator.credentials.create()`.
    #[schema(value_type = Object)]
    pub options: CreationChallengeResponse,
}

#[derive(Deserialize, ToSchema)]
pub struct RegisterPasskeyRequest {
    /// Label to recognise this passkey by later.
    #[schema(example = "MacBook Touch ID")]
    pub name: String,
    /// The credential `navigator.credentials.create()` returned, in the
    /// specification's JSON form.
    #[schema(value_type = Object)]
    pub credential: RegisterPublicKeyCredential,
}

#[derive(Serialize, ToSchema)]
pub struct RegisterPasskeyResponse {
    pub passkey: PasskeyResponse,
    /// Recovery codes, present only when this passkey turned two-factor
    /// authentication on. They are shown exactly once and cannot be read
    /// back.
    pub recovery_codes: Option<Vec<String>>,
}

#[derive(Deserialize, ToSchema)]
pub struct RenamePasskeyRequest {
    #[schema(example = "Work laptop")]
    pub name: String,
}

#[derive(Serialize, ToSchema)]
pub struct PasskeyAuthenticationOptionsResponse {
    /// WebAuthn credential request options (`{ "publicKey": { ... } }`) in
    /// the specification's JSON form, for `navigator.credentials.get()`.
    #[schema(value_type = Object)]
    pub options: RequestChallengeResponse,
}

#[derive(Deserialize, ToSchema)]
pub struct PasskeyAssertionRequest {
    /// The assertion `navigator.credentials.get()` returned, in the
    /// specification's JSON form.
    #[schema(value_type = Object)]
    pub credential: PublicKeyCredential,
}

/// Ways the pending sign-in can be completed.
#[derive(Debug, Serialize, ToSchema)]
pub struct MfaChallengeMethodsResponse {
    /// A code from the authenticator app.
    pub totp: bool,
    /// One of the account's passkeys.
    pub passkey: bool,
    /// A recovery code.
    pub recovery_code: bool,
    /// Set when the account has passkeys but this instance can no longer
    /// accept them (its external URL changed or was removed).
    pub passkey_unavailable_reason: Option<String>,
}

/// Response telling the client that passkeys are not set up on this
/// instance, with the reason and where to fix it.
pub(crate) fn passkeys_unavailable_problem(reason: &PasskeyUnavailable) -> Problem {
    temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
        .type_("https://temps.sh/probs/passkeys-unavailable")
        .title("Passkeys Not Available")
        .detail(reason.to_string())
        .value("error_code", "PASSKEYS_UNAVAILABLE")
        .value("setup_path", PASSKEY_SETUP_PATH)
        .build()
}

fn passkey_internal_problem(error: &PasskeyError) -> Problem {
    error!(%error, "Passkey operation failed");
    problem_new(StatusCode::INTERNAL_SERVER_ERROR)
        .with_title("Passkey Operation Failed")
        .with_detail("The request could not be completed. Please try again.")
}

impl From<PasskeyError> for Problem {
    fn from(error: PasskeyError) -> Self {
        match &error {
            PasskeyError::Unavailable(reason) => passkeys_unavailable_problem(reason),
            PasskeyError::UserNotFound { .. } => problem_new(StatusCode::NOT_FOUND)
                .with_title("User Not Found")
                .with_detail(error.to_string()),
            PasskeyError::NotFound { .. } => problem_new(StatusCode::NOT_FOUND)
                .with_title("Passkey Not Found")
                .with_detail(error.to_string()),
            PasskeyError::LimitReached { limit, .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Passkey Limit Reached")
                .with_detail(format!(
                    "An account can hold at most {limit} passkeys. Remove one before adding another."
                )),
            PasskeyError::InvalidName { .. } => problem_new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Passkey Name")
                .with_detail(error.to_string()),
            PasskeyError::CurrentPasswordRequired { .. } => problem_new(StatusCode::BAD_REQUEST)
                .with_title("Current Password Required")
                .with_detail("Provide your current password to add a second factor."),
            PasskeyError::InvalidCurrentPassword { .. } => problem_new(StatusCode::UNAUTHORIZED)
                .with_title("Invalid Current Password")
                .with_detail("The current password you entered is incorrect."),
            PasskeyError::StepUpRequired { .. } => {
                temps_authz::second_person::verification_required_problem(
                    SensitiveAction::ManageSecondFactors.as_str(),
                    false,
                )
            }
            PasskeyError::CeremonyNotFound { .. } => passkey_challenge_expired_problem(),
            PasskeyError::RegistrationRejected { reason, .. } => {
                temps_core::error_builder::bad_request()
                    .title("Passkey Not Accepted")
                    .detail(format!("The passkey could not be registered: {reason}"))
                    .value("error_code", "PASSKEY_REGISTRATION_REJECTED")
                    .build()
            }
            PasskeyError::AlreadyRegistered { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Passkey Already Registered")
                .with_detail("This passkey is already registered."),
            PasskeyError::NoPasskeys { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("No Passkey On This Account")
                .with_detail("This account has no passkey to verify with."),
            PasskeyError::SecondFactorNotEnabled { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Two-Factor Authentication Is Off")
                .with_detail("This account has no second factor enabled."),
            PasskeyError::AuthenticatorAppNotEnrolled { .. } => problem_new(StatusCode::NOT_FOUND)
                .with_title("Authenticator App Not Set Up")
                .with_detail("This account has no authenticator app to remove."),
            PasskeyError::LastFactor { factor, .. } => {
                temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                    .title("Last Second Factor")
                    .detail(format!(
                        "The {factor} is this account's only second factor. Add another one first, or turn two-factor authentication off."
                    ))
                    .value("error_code", "LAST_SECOND_FACTOR")
                    .build()
            }
            PasskeyError::SecondFactorChanged { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Second Factors Changed")
                .with_detail(
                    "Your second factors changed while this request was in progress. Reload and try again.",
                ),
            PasskeyError::Locked {
                retry_after_seconds,
                ..
            } => mfa_locked_problem(*retry_after_seconds),
            PasskeyError::InvalidStoredState { .. }
            | PasskeyError::ChallengeFailed { .. }
            | PasskeyError::RecoveryCodes { .. }
            | PasskeyError::Guard { .. }
            | PasskeyError::Settings { .. }
            | PasskeyError::Database { .. } => passkey_internal_problem(&error),
        }
    }
}

fn audit_context(user_id: i32, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id,
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

/// Audit failures are logged and never fail the request that succeeded.
async fn record_audit(state: &AuthState, user_id: i32, operation: &dyn AuditOperation) {
    if let Err(error) = state.audit_service.create_audit_log(operation).await {
        error!(
            user_id,
            operation = %operation.operation_type(),
            "Failed to create audit log: {}",
            error
        );
    }
}

/// Challenges and one-time secrets must never be stored by a cache.
fn no_store() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers
}

/// The browser session a passkey ceremony is bound to.
fn require_ceremony_session(auth: &AuthContext) -> Result<i32, Problem> {
    auth.session_id().ok_or_else(|| {
        problem_new(StatusCode::FORBIDDEN)
            .with_title("Interactive Session Required")
            .with_detail("Passkeys can only be managed from a signed-in browser session.")
    })
}

/// Changing the second factors of an account that already has one goes
/// through the instance's sensitive-action policy, which answers with the
/// `STEP_UP_REQUIRED` problem the console turns into a verification prompt.
/// The services re-check the session's verification under the user lock, so
/// this is the policy hook, not the only gate.
pub(crate) async fn require_recent_verification_if_enrolled(
    state: &AuthState,
    auth: &AuthContext,
    user: &temps_entities::users::Model,
) -> Result<(), Problem> {
    if !user.mfa_enabled {
        return Ok(());
    }
    require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        auth,
        SensitiveAction::ManageSecondFactors,
    )
    .await
}

#[utoipa::path(
    tag = "Users",
    get,
    path = "/users/me/mfa",
    responses(
        (status = 200, description = "The caller's second factors and whether this instance can offer passkeys", body = SecondFactorStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn get_mfa_status(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<SecondFactorStatusResponse>, Problem> {
    let user = require_self_service_mfa_user(&auth)?;
    let status = state.passkey_service.status(user.id).await?;
    let passkeys = match state.passkey_service.relying_party().await {
        Ok(relying_party) => PasskeyCapabilityResponse::available(&relying_party),
        Err(PasskeyError::Unavailable(reason)) => PasskeyCapabilityResponse::unavailable(&reason),
        Err(other) => return Err(other.into()),
    };

    Ok(Json(SecondFactorStatusResponse {
        mfa_enabled: status.mfa_enabled,
        totp_enabled: status.totp_enabled,
        passkey_count: status.passkey_count,
        max_passkeys: MAX_PASSKEYS_PER_USER,
        recovery_codes_remaining: status.recovery_codes_remaining,
        has_password: status.has_password,
        passkeys,
    }))
}

#[utoipa::path(
    tag = "Users",
    get,
    path = "/users/me/mfa/passkeys",
    responses(
        (status = 200, description = "The caller's passkeys, newest first", body = PasskeyListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn list_passkeys(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<PasskeyListResponse>, Problem> {
    let user = require_self_service_mfa_user(&auth)?;
    let passkeys = state.passkey_service.list(user.id).await?;
    Ok(Json(PasskeyListResponse {
        passkeys: passkeys.into_iter().map(PasskeyResponse::from).collect(),
        max_passkeys: MAX_PASSKEYS_PER_USER,
    }))
}

#[utoipa::path(
    tag = "Users",
    post,
    path = "/users/me/mfa/passkeys/options",
    request_body = PasskeyRegistrationOptionsRequest,
    responses(
        (status = 200, description = "Challenge to pass to navigator.credentials.create()", body = PasskeyRegistrationOptionsResponse),
        (status = 400, description = "Current password is required but was not provided"),
        (status = 401, description = "Unauthorized or current password is incorrect"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 409, description = "Passkeys are not available on this instance, or the account already holds the maximum"),
        (status = 428, description = "The account already has a second factor: verify it first (STEP_UP_REQUIRED)"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn start_passkey_registration(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<PasskeyRegistrationOptionsRequest>,
) -> Result<impl IntoResponse, Problem> {
    let user = require_self_service_mfa_user(&auth)?;
    let session_id = require_ceremony_session(&auth)?;
    require_recent_verification_if_enrolled(&state, &auth, user).await?;

    let relying_party = state.passkey_service.relying_party().await?;
    let options = state
        .passkey_service
        .start_registration(
            &relying_party,
            user.id,
            session_id,
            request.current_password.as_ref().map(SecretString::expose),
        )
        .await?;

    record_audit(
        &state,
        user.id,
        &PasskeyRegistrationStartedAudit {
            context: audit_context(user.id, &metadata),
            username: user.name.clone(),
        },
    )
    .await;

    Ok((
        no_store(),
        Json(PasskeyRegistrationOptionsResponse { options }),
    ))
}

#[utoipa::path(
    tag = "Users",
    post,
    path = "/users/me/mfa/passkeys",
    request_body = RegisterPasskeyRequest,
    responses(
        (status = 201, description = "Passkey registered. Recovery codes are included once, when it turned two-factor authentication on", body = RegisterPasskeyResponse),
        (status = 400, description = "Invalid name, or the browser's answer was not accepted"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 409, description = "The challenge expired or was already used, the passkey is already registered, or the account holds the maximum"),
        (status = 428, description = "The account already has a second factor: verify it first (STEP_UP_REQUIRED)"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn register_passkey(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<RegisterPasskeyRequest>,
) -> Result<impl IntoResponse, Problem> {
    let user = require_self_service_mfa_user(&auth)?;
    let session_id = require_ceremony_session(&auth)?;
    require_recent_verification_if_enrolled(&state, &auth, user).await?;

    let relying_party = state.passkey_service.relying_party().await?;
    let registered = state
        .passkey_service
        .finish_registration(
            &relying_party,
            user.id,
            session_id,
            &request.name,
            &request.credential,
        )
        .await?;

    // Neither the credential nor the recovery codes are ever audited.
    let first_factor = registered.recovery_codes.is_some();
    record_audit(
        &state,
        user.id,
        &PasskeyRegisteredAudit {
            context: audit_context(user.id, &metadata),
            username: user.name.clone(),
            passkey_id: registered.passkey.id,
            passkey_name: registered.passkey.name.clone(),
            first_factor,
        },
    )
    .await;
    if first_factor {
        record_audit(
            &state,
            user.id,
            &MfaEnabledAudit {
                context: audit_context(user.id, &metadata),
                username: user.name.clone(),
            },
        )
        .await;
        // As when an authenticator app is confirmed: they may be the first
        // administrator with a second factor.
        crate::awaited_second_factor_rule::turn_on(&state, audit_context(user.id, &metadata)).await;
    }

    Ok((
        StatusCode::CREATED,
        no_store(),
        Json(RegisterPasskeyResponse {
            passkey: PasskeyResponse::from(registered.passkey),
            recovery_codes: registered.recovery_codes,
        }),
    ))
}

#[utoipa::path(
    tag = "Users",
    patch,
    path = "/users/me/mfa/passkeys/{passkey_id}",
    params(("passkey_id" = i32, Path, description = "Passkey to rename")),
    request_body = RenamePasskeyRequest,
    responses(
        (status = 200, description = "Passkey renamed", body = PasskeyResponse),
        (status = 400, description = "Invalid name"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 404, description = "The caller has no such passkey"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn rename_passkey(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Path(passkey_id): Path<i32>,
    Json(request): Json<RenamePasskeyRequest>,
) -> Result<Json<PasskeyResponse>, Problem> {
    let user = require_self_service_mfa_user(&auth)?;
    let passkey = state
        .passkey_service
        .rename(user.id, passkey_id, &request.name)
        .await?;

    record_audit(
        &state,
        user.id,
        &PasskeyRenamedAudit {
            context: audit_context(user.id, &metadata),
            username: user.name.clone(),
            passkey_id: passkey.id,
            passkey_name: passkey.name.clone(),
        },
    )
    .await;

    Ok(Json(PasskeyResponse::from(passkey)))
}

#[utoipa::path(
    tag = "Users",
    delete,
    path = "/users/me/mfa/passkeys/{passkey_id}",
    params(("passkey_id" = i32, Path, description = "Passkey to remove")),
    responses(
        (status = 204, description = "Passkey removed"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 404, description = "The caller has no such passkey"),
        (status = 409, description = "It is the account's only second factor (LAST_SECOND_FACTOR)"),
        (status = 428, description = "Verify a second factor first (STEP_UP_REQUIRED)"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn remove_passkey(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Path(passkey_id): Path<i32>,
) -> Result<StatusCode, Problem> {
    let user = require_self_service_mfa_user(&auth)?;
    let session_id = require_ceremony_session(&auth)?;
    require_recent_verification_if_enrolled(&state, &auth, user).await?;

    let removed = state
        .passkey_service
        .remove(user.id, session_id, passkey_id)
        .await?;

    record_audit(
        &state,
        user.id,
        &PasskeyRemovedAudit {
            context: audit_context(user.id, &metadata),
            username: user.name.clone(),
            passkey_id: removed.id,
            passkey_name: removed.name,
        },
    )
    .await;

    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    tag = "Users",
    delete,
    path = "/users/me/mfa/totp",
    responses(
        (status = 204, description = "Authenticator app removed; passkeys and recovery codes are kept"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 404, description = "The account has no authenticator app"),
        (status = 409, description = "It is the account's only second factor (LAST_SECOND_FACTOR)"),
        (status = 428, description = "Verify a second factor first (STEP_UP_REQUIRED)"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn remove_authenticator_app(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<StatusCode, Problem> {
    let user = require_self_service_mfa_user(&auth)?;
    let session_id = require_ceremony_session(&auth)?;
    require_recent_verification_if_enrolled(&state, &auth, user).await?;

    state
        .passkey_service
        .remove_authenticator_app(user.id, session_id)
        .await?;

    record_audit(
        &state,
        user.id,
        &AuthenticatorAppRemovedAudit {
            context: audit_context(user.id, &metadata),
            username: user.name.clone(),
        },
    )
    .await;

    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    tag = "Authentication",
    get,
    path = "/auth/verify-mfa/methods",
    responses(
        (status = 200, description = "Ways the pending sign-in can be completed", body = MfaChallengeMethodsResponse),
        (status = 401, description = "No pending sign-in, or it expired (MFA_CHALLENGE_ENDED)"),
        (status = 500, description = "Internal server error")
    )
)]
pub(crate) async fn mfa_challenge_methods(
    State(state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    headers: HeaderMap,
) -> Result<Json<MfaChallengeMethodsResponse>, Problem> {
    let mfa_session = read_mfa_session(&state, &metadata, &headers).await?;
    let methods = match state.auth_service.mfa_challenge_methods(&mfa_session).await {
        Ok(methods) => methods,
        Err(error) => {
            return Err(mfa_challenge_error_problem(
                &state,
                &metadata,
                ChallengeMethod::Code,
                error,
            )
            .await)
        }
    };

    // An account can hold passkeys this instance no longer accepts (its
    // external URL changed). Say so instead of offering a prompt that fails.
    let (passkey, passkey_unavailable_reason) = if methods.passkey {
        match state.passkey_service.relying_party().await {
            Ok(_) => (true, None),
            Err(PasskeyError::Unavailable(reason)) => (false, Some(reason.to_string())),
            Err(other) => return Err(other.into()),
        }
    } else {
        (false, None)
    };

    Ok(Json(MfaChallengeMethodsResponse {
        totp: methods.totp,
        passkey,
        recovery_code: methods.recovery_code,
        passkey_unavailable_reason,
    }))
}

#[utoipa::path(
    tag = "Authentication",
    post,
    path = "/auth/verify-mfa/passkey/options",
    responses(
        (status = 200, description = "Challenge to pass to navigator.credentials.get()", body = PasskeyAuthenticationOptionsResponse),
        (status = 401, description = "No pending sign-in, or it expired (MFA_CHALLENGE_ENDED)"),
        (status = 409, description = "The account has no passkey, or passkeys are not available on this instance"),
        (status = 429, description = "Second factor locked after repeated failures"),
        (status = 500, description = "Internal server error")
    )
)]
pub(crate) async fn start_mfa_challenge_passkey(
    State(state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Problem> {
    let mfa_session = read_mfa_session(&state, &metadata, &headers).await?;
    let relying_party = state.passkey_service.relying_party().await?;
    match state
        .auth_service
        .start_mfa_challenge_passkey(&mfa_session, &relying_party)
        .await
    {
        Ok(options) => Ok((
            no_store(),
            Json(PasskeyAuthenticationOptionsResponse { options }),
        )),
        Err(error) => {
            Err(
                mfa_challenge_error_problem(&state, &metadata, ChallengeMethod::Passkey, error)
                    .await,
            )
        }
    }
}

#[utoipa::path(
    tag = "Authentication",
    post,
    path = "/auth/verify-mfa/passkey",
    request_body = PasskeyAssertionRequest,
    responses(
        (status = 204, description = "Sign-in completed; the session cookie is set"),
        (status = 401, description = "The passkey was not accepted (MFA_PASSKEY_INVALID), or the sign-in ended (MFA_CHALLENGE_ENDED)"),
        (status = 409, description = "The passkey prompt expired or was already used (PASSKEY_CHALLENGE_EXPIRED)"),
        (status = 429, description = "Second factor locked after repeated failures"),
        (status = 500, description = "Internal server error")
    )
)]
pub(crate) async fn verify_mfa_challenge_passkey(
    State(state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    headers: HeaderMap,
    Json(request): Json<PasskeyAssertionRequest>,
) -> Result<impl IntoResponse, Problem> {
    let mfa_session = read_mfa_session(&state, &metadata, &headers).await?;
    let relying_party = state.passkey_service.relying_party().await?;
    let result = state
        .auth_service
        .complete_mfa_sign_in_with_passkey(&mfa_session, relying_party, request.credential)
        .await;
    finish_mfa_challenge(&state, &metadata, ChallengeMethod::Passkey, result).await
}

#[utoipa::path(
    tag = "Authentication",
    post,
    path = "/auth/step-up/passkey/options",
    responses(
        (status = 200, description = "Challenge to pass to navigator.credentials.get()", body = PasskeyAuthenticationOptionsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Browser session required"),
        (status = 409, description = "The account has no passkey, or passkeys are not available on this instance"),
        (status = 429, description = "Second factor locked after repeated failures"),
        (status = 500, description = "Internal server error")
    ),
    security(("session_token" = []))
)]
pub(crate) async fn start_step_up_passkey(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    let session_id = require_step_up_session(&auth)?;
    let relying_party = state.passkey_service.relying_party().await?;
    let options = state
        .passkey_service
        .start_session_authentication(&relying_party, auth.user_id(), session_id)
        .await?;
    Ok((
        no_store(),
        Json(PasskeyAuthenticationOptionsResponse { options }),
    ))
}

#[utoipa::path(
    tag = "Authentication",
    post,
    path = "/auth/step-up/passkey",
    request_body = PasskeyAssertionRequest,
    responses(
        (status = 200, description = "Session elevated for sensitive actions", body = StepUpResponse),
        (status = 401, description = "The passkey was not accepted, or the session expired"),
        (status = 403, description = "Browser session required"),
        (status = 409, description = "The passkey prompt expired or was already used (PASSKEY_CHALLENGE_EXPIRED)"),
        (status = 428, description = "MFA setup required"),
        (status = 429, description = "Too many verification attempts"),
        (status = 500, description = "Verification infrastructure failed")
    ),
    security(("session_token" = []))
)]
pub(crate) async fn verify_step_up_passkey(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<PasskeyAssertionRequest>,
) -> Result<Json<StepUpResponse>, Problem> {
    let session_id = require_step_up_session(&auth)?;
    let user_id = auth.user_id();
    check_step_up_rate_limit(&state, &metadata, user_id, session_id).await?;

    let relying_party = match state.passkey_service.relying_party().await {
        Ok(relying_party) => relying_party,
        Err(error) => return Err(error.into()),
    };
    let result = state
        .step_up_service
        .verify_passkey_and_elevate(&relying_party, user_id, session_id, &request.credential)
        .await;
    finish_step_up(&state, &metadata, user_id, session_id, result).await
}

#[cfg(test)]
mod tests;
