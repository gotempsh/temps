// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Account emails (password reset, email verification): whether they can be
//! sent, and asking for a password reset link.

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{AuthResponse, EmailRequest};
use crate::AuthState;

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct EmailStatusResponse {
    /// Whether any enabled email provider exists.
    pub email_configured: bool,
    /// Whether password reset can send its email: the same as
    /// `account_email.configured`.
    pub password_reset_available: bool,
    /// Whether password reset and email verification mail has a provider.
    pub account_email: AccountEmailCapability,
    pub oidc_providers: Vec<crate::oidc_types::OidcProviderSummary>,
}

/// Whether account emails can be sent, as far as the server could tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccountEmailStatus {
    /// An enabled email provider is marked for account emails.
    Configured,
    /// No enabled email provider is marked: an administrator must choose one.
    NotConfigured,
    /// The providers could not be read (a database error, for example).
    /// Nothing is known about the setup, so there is nothing to fix: try
    /// again.
    CheckFailed,
}

/// Whether account emails (password reset, email verification) can be sent,
/// and if not, what is missing and where an administrator fixes it.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AccountEmailCapability {
    /// `true` only when `status` is `configured`.
    pub configured: bool,
    pub status: AccountEmailStatus,
    /// Why account emails are not sent; absent when they are.
    pub reason: Option<String>,
    /// Console path where an administrator chooses the provider; present
    /// only when `status` is `not_configured`.
    pub setup_path: Option<String>,
}

impl AccountEmailCapability {
    pub fn new(configured: bool) -> Self {
        if configured {
            return Self {
                configured,
                status: AccountEmailStatus::Configured,
                reason: None,
                setup_path: None,
            };
        }
        Self {
            configured,
            status: AccountEmailStatus::NotConfigured,
            reason: Some(
                "No provider is set for account emails: an administrator must turn on \
                 \"Use for account emails\" on an enabled email provider"
                    .to_string(),
            ),
            setup_path: Some(temps_core::notifications::ACCOUNT_EMAIL_SETUP_PATH.to_string()),
        }
    }

    /// The check itself failed: account emails are treated as unavailable,
    /// but no setup advice is given, because the setup may well be correct.
    pub fn check_failed() -> Self {
        Self {
            configured: false,
            status: AccountEmailStatus::CheckFailed,
            reason: Some(
                "Could not check whether a provider is set for account emails. Try again shortly."
                    .to_string(),
            ),
            setup_path: None,
        }
    }

    fn from_check(check: Result<bool, crate::auth_service::UserAuthError>) -> Self {
        match check {
            Ok(configured) => Self::new(configured),
            Err(_) => Self::check_failed(),
        }
    }
}

/// Problem type of a password reset refused because no provider is marked
/// for account emails.
pub const ACCOUNT_EMAIL_NOT_CONFIGURED_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/account-email-not-configured";

/// Problem type of a password reset refused because whether a provider is
/// marked could not be checked.
pub const EMAIL_CONFIGURATION_CHECK_FAILED_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/email-configuration-check-failed";

#[utoipa::path(
    get,
    path = "/auth/email-status",
    responses(
        (status = 200, description = "Email configuration status. A check that could not run is reported as `account_email.status = check_failed`, so sign-in options stay available.", body = EmailStatusResponse),
        (status = 500, description = "Internal server error")
    ),
    tag = "Authentication"
)]
pub async fn email_status(State(state): State<Arc<AuthState>>) -> Json<EmailStatusResponse> {
    // A failed check is logged where it happens; here it reads as "not
    // available right now", never as "nothing is set up".
    let email_configured = state
        .auth_service
        .is_email_configured()
        .await
        .unwrap_or(false);
    let account_email =
        AccountEmailCapability::from_check(state.auth_service.is_account_email_configured().await);
    let oidc_providers = state
        .oidc_service
        .list_enabled_providers()
        .await
        .unwrap_or_default();

    Json(EmailStatusResponse {
        email_configured,
        password_reset_available: account_email.configured,
        account_email,
        oidc_providers,
    })
}

#[utoipa::path(
    post,
    path = "/auth/password-reset/request",
    request_body = EmailRequest,
    responses(
        (status = 200, description = "Reset email sent if account exists", body = AuthResponse),
        (status = 500, description = "Whether a provider is set for account emails could not be checked; try again"),
        (status = 503, description = "No email provider is set for account emails")
    ),
    tag = "Authentication"
)]
pub async fn request_password_reset(
    State(state): State<Arc<AuthState>>,
    Json(body): Json<EmailRequest>,
) -> Result<impl IntoResponse, temps_core::problemdetails::Problem> {
    match state.auth_service.is_account_email_configured().await {
        Ok(true) => {}
        Ok(false) => {
            return Err(temps_core::error_builder::ErrorBuilder::new(
                StatusCode::SERVICE_UNAVAILABLE,
            )
            .type_(ACCOUNT_EMAIL_NOT_CONFIGURED_PROBLEM_TYPE)
            .title("Email Service Not Configured")
            .detail(
                "Password reset is not available: no email provider is set for account \
                         emails",
            )
            .build());
        }
        Err(_) => {
            // Logged with its cause where the check failed; this endpoint is
            // public, so the cause stays out of the response.
            return Err(temps_core::error_builder::ErrorBuilder::new(
                StatusCode::INTERNAL_SERVER_ERROR,
            )
            .type_(EMAIL_CONFIGURATION_CHECK_FAILED_PROBLEM_TYPE)
            .title("Could Not Check Email Configuration")
            .detail(
                "Password reset could not check whether an email provider is set for account \
                 emails, so no email was sent. Try again shortly.",
            )
            .build());
        }
    }

    let email = &body.email;

    match state.auth_service.request_password_reset(email).await {
        Ok(_) | Err(_) => {
            // Always return success to prevent email enumeration
            Ok(Json(AuthResponse {
                success: true,
                message:
                    "If an account exists with this email, a password reset link has been sent"
                        .to_string(),
                user_id: None,
                mfa_required: false,
                mfa_enrollment_required: false,
                mfa_setup: None,
                password_change_required: false,
            }))
        }
    }
}
