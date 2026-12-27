// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may manage the email providers that carry account emails (password
//! reset, email verification), and how those emails are set up.

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::{Deserialize, Serialize};
use temps_authz::{permission_guard, RequireAuth};
use temps_core::{error_builder::ErrorBuilder, problemdetails::Problem};
use tracing::{error, warn};

use super::NotificationState;

/// An email provider marked for account emails.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MarkedAccountEmailProviderResponse {
    pub id: i32,
    pub name: String,
    /// Account emails go only through a marked provider that is enabled.
    pub enabled: bool,
}

/// Whether password reset and email verification mail is sent, and what is
/// missing if not, read from every provider (not one page of the list).
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct AccountEmailSetupResponse {
    /// A marked provider is enabled, so account emails are sent.
    pub configured: bool,
    /// Email providers of any state. Zero means one must be added first.
    pub email_providers: u64,
    /// Providers marked for account emails, enabled ones first. A marked
    /// provider that is disabled only needs enabling.
    pub marked_providers: Vec<MarkedAccountEmailProviderResponse>,
    /// Console path where an administrator chooses the provider.
    pub setup_path: String,
}

impl From<crate::services::AccountEmailSetup> for AccountEmailSetupResponse {
    fn from(setup: crate::services::AccountEmailSetup) -> Self {
        Self {
            configured: setup.configured(),
            email_providers: setup.email_providers,
            marked_providers: setup
                .marked
                .into_iter()
                .map(|provider| MarkedAccountEmailProviderResponse {
                    id: provider.id,
                    name: provider.name,
                    enabled: provider.enabled,
                })
                .collect(),
            setup_path: temps_core::notifications::ACCOUNT_EMAIL_SETUP_PATH.to_string(),
        }
    }
}

/// Account email setup: which providers send password reset and email
/// verification mail, and what is missing when none does
#[utoipa::path(
    get,
    path = "/notification-providers/account-email",
    responses(
        (status = 200, description = "Account email setup", body = AccountEmailSetupResponse),
        (status = 401, description = "Not signed in"),
        (status = 403, description = "Missing notification_providers:read"),
        (status = 500, description = "The providers could not be read; try again")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub(super) async fn get_account_email_setup(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersRead);
    let setup = app_state
        .notification_service
        .account_email_setup()
        .await
        .map_err(|e| {
            error!("Failed to read the account email setup: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Could Not Check Account Email Setup")
                .detail(format!(
                    "The notification providers could not be read to check which one sends \
                     account emails: {e}"
                ))
                .build()
        })?;
    Ok(Json(AccountEmailSetupResponse::from(setup)))
}

/// Problem type of a refused change to an email provider by a principal that
/// does not run the instance.
pub const EMAIL_PROVIDER_ADMIN_REQUIRED_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/insufficient-permissions";

/// Whether `auth` may create, change, test or delete an email provider, or
/// choose which provider sends account emails.
///
/// Password reset and email verification mail goes through email providers,
/// so whoever runs one can read the reset link of any account on the
/// instance. That is an instance administrator's decision, like the weekly
/// digest: an unscoped administrator, never a project-scoped key, a
/// deployment token or a plugin acting for someone.
pub(super) fn can_manage_email_providers(auth: &temps_authz::AuthContext) -> bool {
    !auth.is_deployment_token() && auth.is_instance_admin()
}

fn is_email_provider_type(provider_type: &str) -> bool {
    provider_type.trim().eq_ignore_ascii_case("email")
}

pub(super) fn email_provider_admin_required(
    auth: &temps_authz::AuthContext,
    provider_id: Option<i32>,
    action: &str,
) -> Problem {
    let target = provider_id.map_or_else(
        || "an email notification provider".to_string(),
        |id| format!("email notification provider {id}"),
    );
    let mut problem = ErrorBuilder::new(StatusCode::FORBIDDEN)
        .type_(EMAIL_PROVIDER_ADMIN_REQUIRED_PROBLEM_TYPE)
        .title("Instance Administrator Required")
        .detail(format!(
            "Only an instance administrator can {action} {target}: password reset and email \
             verification mail can go through email providers, so whoever controls one could \
             read those links."
        ))
        .value("user_role", auth.effective_role.to_string());
    if let Some(id) = provider_id {
        problem = problem.value("provider_id", id);
    }
    problem.build()
}

/// Refuse `action` on a new provider of `provider_type`, or a write that sets
/// the account-email flag, unless `auth` may manage email providers.
pub(super) fn require_email_provider_admin(
    auth: &temps_authz::AuthContext,
    provider_type: &str,
    sets_account_email: bool,
    action: &str,
) -> Result<(), Problem> {
    if (is_email_provider_type(provider_type) || sets_account_email)
        && !can_manage_email_providers(auth)
    {
        warn!(
            user_id = auth.user_id(),
            provider_type,
            action,
            "Refused an email notification provider change by a non-administrator"
        );
        return Err(email_provider_admin_required(auth, None, action));
    }
    Ok(())
}

/// [`require_email_provider_admin`] for a stored provider, whose type is read
/// from the database. The type never changes after creation, so the check
/// holds for the write that follows. A missing provider passes, so the
/// handler answers 404 as before.
pub(super) async fn require_stored_email_provider_admin(
    app_state: &NotificationState,
    auth: &temps_authz::AuthContext,
    provider_id: i32,
    sets_account_email: bool,
    action: &str,
) -> Result<(), Problem> {
    if can_manage_email_providers(auth) {
        return Ok(());
    }
    if sets_account_email {
        return Err(email_provider_admin_required(
            auth,
            Some(provider_id),
            action,
        ));
    }
    match app_state
        .notification_service
        .get_provider(provider_id)
        .await
    {
        Ok(Some(provider)) if is_email_provider_type(&provider.provider_type) => {
            warn!(
                user_id = auth.user_id(),
                provider_id,
                action,
                "Refused an email notification provider change by a non-administrator"
            );
            Err(email_provider_admin_required(
                auth,
                Some(provider_id),
                action,
            ))
        }
        Ok(_) => Ok(()),
        Err(e) => {
            error!(
                "Failed to load notification provider {} to check who may {}: {}",
                provider_id, action, e
            );
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to load notification provider")
                .detail(format!(
                    "Notification provider {provider_id} could not be loaded to check who may \
                     {action} it"
                ))
                .build())
        }
    }
}
