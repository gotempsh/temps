// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::avatar::generate_avatar_data_url;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UserResponse {
    pub id: i32,
    pub username: String,
    pub name: String,
    pub email: Option<String>,
    pub avatar_url: String,
    pub mfa_enabled: bool,
    /// User's role (e.g., "admin", "user", "demo")
    pub role: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CliLoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AuthTokenResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct TokenRenewalRequest {
    pub refresh_token: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InitAuthResponse {
    pub auth_url: String,
    pub session_token: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AuthStatusResponse {
    pub status: String,
    pub cli_token: Option<String>,
}
impl From<crate::auth_service::AuthStatusResponse> for AuthStatusResponse {
    fn from(status: crate::auth_service::AuthStatusResponse) -> Self {
        AuthStatusResponse {
            status: status.status,
            cli_token: status.cli_token.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct MfaVerificationRequest {
    pub code: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct MfaRequiredResponse {
    pub requires_mfa: bool,
    pub session_token: String,
}

// Add OpenAPI types
#[derive(Serialize, utoipa::ToSchema)]
pub struct RouteUser {
    pub id: i32,
    pub name: String,
    pub username: String,
    pub email: String,
    pub image: String,
    pub mfa_enabled: bool,
    pub email_verified: bool,
    pub must_change_password: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct RouteRole {
    pub id: i32,
    pub name: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct RouteUserWithRoles {
    pub user: RouteUser,
    pub roles: Vec<RouteRole>,
}

/// Body of `POST /users/{user_id}/roles`. The target user comes from the
/// path; the body names only the role.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AssignRoleRequest {
    /// Deprecated: the target is the path's `user_id`. Still accepted for
    /// older clients, but only when it equals the path id (otherwise 400).
    #[serde(default)]
    #[schema(deprecated)]
    pub user_id: Option<i32>,
    #[schema(example = "admin")]
    pub role_type: String,
    /// Take every other role away in the same step, so that this is the only
    /// one the user has. A change that waits for a second person's approval
    /// then waits whole: the user keeps the roles they have until it runs.
    #[serde(default)]
    pub replace_other_roles: bool,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct CreateUserRequest {
    pub username: String,
    pub email: Option<String>,
    pub password: Option<String>,
    pub roles: Vec<String>,
    #[serde(default)]
    pub must_change_password: bool,
}

/// Body of `PATCH /users/{user_id}`. Unknown fields are rejected so a
/// misspelt field is an error instead of a silent no-op.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateUserRequest {
    #[schema(example = "john.doe@example.com")]
    pub email: Option<String>,
    /// The new username, as in `CreateUserRequest`.
    #[serde(default)]
    #[schema(example = "john.doe")]
    pub username: Option<String>,
    /// Deprecated: the old name of `username`, still accepted. Sending both
    /// with different values is refused.
    #[serde(default)]
    #[schema(deprecated, example = "john.doe")]
    pub name: Option<String>,
}

impl UpdateUserRequest {
    /// The username the request asks for: `username`, or the deprecated
    /// `name`. Both set to different values is an error naming the two.
    pub fn requested_username(&self) -> Result<Option<String>, String> {
        match (&self.username, &self.name) {
            (Some(username), Some(name)) if username != name => Err(format!(
                "username '{username}' and the deprecated name '{name}' disagree; \
                 send only username"
            )),
            (Some(username), _) => Ok(Some(username.clone())),
            (None, name) => Ok(name.clone()),
        }
    }
}

// Add a new route for self-modification
#[derive(Deserialize, utoipa::ToSchema)]
pub struct UpdateSelfRequest {
    #[schema(example = "john.doe@example.com")]
    pub email: Option<String>,
    #[schema(example = "John Doe")]
    pub name: Option<String>,
}

/// Returned once when an administrator resets another user's password. The
/// temporary password is not stored in retrievable form, so this response is
/// the only place it ever appears. The user must replace it at next sign-in.
#[derive(Serialize, utoipa::ToSchema)]
pub struct ResetUserPasswordResponse {
    #[schema(example = "Kp7#mW2qRz9!vN4xT8b$")]
    pub temporary_password: String,
    /// Always true: the user must choose a new password at next sign-in.
    pub must_change_password: bool,
}

/// Returned when an administrator removes another user's second factor.
#[derive(Serialize, utoipa::ToSchema)]
pub struct ResetUserMfaResponse {
    /// Always false: the user's TOTP secret and recovery codes are gone.
    pub mfa_enabled: bool,
    /// How many of the user's sessions were signed out by the reset.
    #[schema(example = 2)]
    pub sessions_revoked: u64,
    /// True when this instance requires MFA for admins
    /// (`require_mfa_for_admins`) and the user is an admin: until they enroll
    /// again they cannot sign in with a password, so they must sign in
    /// through SSO (which has them enrol before it issues a session), or the
    /// setting must be turned off while they re-enroll.
    pub password_sign_in_blocked: bool,
}

// In-app password change for the authenticated user. Distinct from the
// out-of-band password-reset flow because it requires the current
// password as a re-auth gate and runs while the user is logged in. When
// the user has a second factor, the request must either carry `mfa_code`
// (a TOTP value or a recovery code, same gate as login) or come from a
// session that was verified recently.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct ChangePasswordRequest {
    #[schema(example = "current_password_value")]
    pub current_password: String,
    #[schema(example = "new_password_value")]
    pub new_password: String,
    /// TOTP code (or recovery code). Needed when the account has a second
    /// factor and the session was not verified recently; without either the
    /// request is answered with a `STEP_UP_REQUIRED` challenge.
    #[schema(example = "123456")]
    pub mfa_code: Option<String>,
    /// When true, every session OTHER than the one making this request is
    /// revoked. Defaults to false; the UI surfaces this as a checkbox.
    #[serde(default)]
    pub revoke_other_sessions: bool,
}

// Add new request/response types
#[derive(Deserialize, utoipa::ToSchema)]
pub struct SetupMfaRequest {
    /// Required to enroll MFA on an account that has a password set.
    /// Omit (or leave empty) for SSO-only accounts with no local password.
    #[schema(example = "current_password_value")]
    pub current_password: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct VerifyMfaRequest {
    pub code: String,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct VerifyStepUpRequest {
    /// Current TOTP value or an unused recovery code.
    pub code: String,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct StepUpResponse {
    /// ISO 8601 timestamp after which sensitive actions require verification
    /// again.
    #[schema(value_type = String, format = DateTime)]
    pub expires_at: String,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MfaSetupResponse {
    pub secret_key: String,
    pub qr_code: String,
    pub recovery_codes: Vec<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct DisableMfaRequest {
    /// A TOTP code or an unused recovery code. Optional: omit it when the
    /// session was verified recently (`POST /auth/step-up` or its passkey
    /// variant), which is the only way for an account whose second factors
    /// are all passkeys.
    #[serde(default)]
    pub code: Option<String>,
}

// Add mapping functions
impl From<temps_entities::users::Model> for RouteUser {
    fn from(db_user: temps_entities::users::Model) -> Self {
        Self {
            id: db_user.id,
            name: db_user.name.clone(),
            username: db_user.name.clone(),
            email: db_user.email.clone(),
            image: generate_avatar_data_url(&db_user.name),
            mfa_enabled: db_user.mfa_enabled,
            email_verified: db_user.email_verified,
            must_change_password: db_user.must_change_password,
            created_at: db_user.created_at,
            updated_at: db_user.updated_at,
            deleted_at: db_user.deleted_at,
        }
    }
}

impl From<temps_entities::roles::Model> for RouteRole {
    fn from(db_role: temps_entities::roles::Model) -> Self {
        Self {
            id: db_role.id,
            name: db_role.name,
            created_at: db_role.created_at,
            updated_at: db_role.updated_at,
        }
    }
}

impl From<crate::user_service::ServiceUser> for RouteUser {
    fn from(service_user: crate::user_service::ServiceUser) -> Self {
        Self {
            id: service_user.id,
            name: service_user.name.clone(),
            username: service_user.name.clone(),
            email: service_user.email,
            image: service_user.image,
            mfa_enabled: service_user.mfa_enabled,
            email_verified: service_user.email_verified,
            must_change_password: service_user.must_change_password,
            created_at: service_user.created_at,
            updated_at: service_user.updated_at,
            deleted_at: service_user.deleted_at,
        }
    }
}

impl From<crate::user_service::ServiceRole> for RouteRole {
    fn from(service_role: crate::user_service::ServiceRole) -> Self {
        Self {
            id: service_role.id,
            name: service_role.name,
            created_at: service_role.created_at,
            updated_at: service_role.updated_at,
        }
    }
}

impl From<crate::user_service::UserWithRoles> for RouteUserWithRoles {
    fn from(service_user: crate::user_service::UserWithRoles) -> Self {
        Self {
            user: service_user.user.into(),
            roles: service_user.roles.into_iter().map(|r| r.into()).collect(),
        }
    }
}

/// A page of a list whose order is fixed, newest first. Unlike
/// `temps_core::PaginationParams` it has no sort parameters, so the API does
/// not advertise a sort the list ignores.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PageParams {
    /// Page number (1-indexed)
    #[param(example = 1)]
    pub page: Option<u64>,
    /// Number of items per page (max 100)
    #[param(example = 20)]
    pub page_size: Option<u64>,
}

impl PageParams {
    /// The page and page size, defaulted and clamped as every list is.
    pub fn normalize(self) -> (u64, u64) {
        temps_core::PaginationParams {
            page: self.page,
            page_size: self.page_size,
            sort_by: None,
            sort_order: None,
        }
        .normalize()
    }
}

#[cfg(test)]
mod page_params_tests {
    use super::PageParams;
    use utoipa::IntoParams;

    #[test]
    fn page_params_default_and_clamp_like_every_list() {
        assert_eq!(PageParams::default().normalize(), (1, 20));
        let params = PageParams {
            page: Some(0),
            page_size: Some(1_000),
        };
        assert_eq!(params.normalize(), (1, 100));
    }

    /// The fixed-order lists must not advertise a sort they ignore.
    #[test]
    fn page_params_document_only_page_and_page_size() {
        let names: Vec<String> = PageParams::into_params(|| None)
            .into_iter()
            .map(|parameter| parameter.name)
            .collect();
        assert_eq!(names, ["page", "page_size"]);
    }
}
