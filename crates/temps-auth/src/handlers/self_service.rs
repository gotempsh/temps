// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may change the second factor of their own account.

use axum::http::StatusCode;
use temps_core::problemdetails::{new as problem_new, Problem};

use crate::context::AuthContext;

/// Authorize a self-service MFA request (`/users/me/mfa/*`) and return the
/// caller's own user row.
///
/// Enrolling, confirming and removing a second factor on your *own* account is
/// not a user-management operation, so it must not depend on `users:write`:
/// that permission is an admin capability, and gating self-service MFA on it
/// locked every `User`-role account out of the 2FA setup the console offers
/// them. The only requirement is that the caller is the account holder, proven
/// by an interactive session.
///
/// Machine credentials are refused even though API keys and CLI tokens carry
/// the owner's user row: MFA enrollment is a human, interactive ceremony
/// (password re-entry, an authenticator app, recovery codes shown once), and a
/// leaked non-interactive credential must not be able to bind an attacker's
/// authenticator to the owner's account or tamper with an existing factor.
///
/// The target account is always the authenticated user's id taken from the
/// session, never from the request, so a caller can only ever touch their own
/// factor. Acting on *other* users stays behind the admin permissions on the
/// `/users/{user_id}/...` routes.
pub(super) fn require_self_service_mfa_user(
    auth: &AuthContext,
) -> Result<&temps_entities::users::Model, Problem> {
    match (&auth.source, auth.user.as_ref()) {
        (crate::context::AuthSource::Session { .. }, Some(user)) => Ok(user),
        (crate::context::AuthSource::Session { .. }, None)
        | (crate::context::AuthSource::CliToken { .. }, _)
        | (crate::context::AuthSource::ApiKey { .. }, _)
        | (crate::context::AuthSource::DeploymentToken { .. }, _) => {
            Err(problem_new(StatusCode::FORBIDDEN)
                .with_title("Interactive Session Required")
                .with_detail(
                    "Managing multi-factor authentication requires a signed-in user session. \
                     API keys, CLI tokens and deployment tokens cannot enroll, confirm or \
                     remove MFA.",
                ))
        }
    }
}
