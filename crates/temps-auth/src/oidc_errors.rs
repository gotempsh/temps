// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::http::StatusCode;
use temps_core::problemdetails::{new as problem_new, Problem};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum OidcError {
    #[error("No OIDC provider configured")]
    NoProviderConfigured,

    #[error("OIDC provider with name '{name}' already exists")]
    ProviderAlreadyExists { name: String },

    #[error("OIDC provider {provider_id} not found")]
    ProviderNotFound { provider_id: i32 },

    #[error("OIDC discovery failed for issuer {issuer}: {reason}")]
    DiscoveryFailed { issuer: String, reason: String },

    #[error("OIDC login attempt was not found or was already used")]
    StateNotFound { state: String },

    #[error("OIDC login attempt expired (age {age_secs}s)")]
    StateExpired { state: String, age_secs: i64 },

    #[error("OIDC token exchange failed (HTTP {status}): {body}")]
    TokenExchangeFailed { status: u16, body: String },

    #[error("OIDC ID token invalid: {reason}")]
    IdTokenInvalid { reason: String },

    #[error("User {email} is not provisioned for OIDC login")]
    UserNotProvisioned { email: String },

    #[error(
        "Refusing to use OIDC identity for {email}: the IdP did not assert email_verified=true"
    )]
    EmailNotVerified { email: String },

    #[error("OIDC ID token is missing the email claim")]
    EmailClaimMissing,

    #[error("OIDC provider {provider_id} is disabled")]
    ProviderDisabled { provider_id: i32 },

    /// An administrator reset the user's password between identity
    /// resolution and issuing the forced password-change session. Nothing is
    /// wrong with the provider; the login just has to start again.
    #[error("Password of user {user_id} was reset during OIDC login")]
    CredentialsChanged { user_id: i32 },

    #[error("Invalid issuer URL: {reason}")]
    InvalidIssuer { reason: String },

    #[error("Invalid redirect target")]
    InvalidReturnTo,

    #[error("OIDC role mapping {mapping_id} not found")]
    RoleMappingNotFound { mapping_id: i32 },

    #[error("Invalid SSO role {role}: must be 'admin' or 'user'")]
    InvalidRole { role: String },

    #[error(
        "OIDC provider {provider_id} ('{name}') is managed by Temps Cloud and cannot be edited manually"
    )]
    ManagedByCloudEdit { provider_id: i32, name: String },

    #[error(
        "OIDC provider {provider_id} ('{name}') is managed by Temps Cloud and cannot be deleted manually"
    )]
    ManagedByCloudDelete { provider_id: i32, name: String },

    /// ADR-045 §4 role gate: the provider requires `admin_only_role_required`
    /// and the role resolved from claims was not `admin`. Refused outright
    /// rather than falling through to `default_role`.
    #[error(
        "OIDC provider {provider_id} requires an admin-level role for login, but the resolved role was '{resolved_role}'"
    )]
    InsufficientRole {
        provider_id: i32,
        resolved_role: String,
    },

    /// SECURITY: refuses an ordinary provider create/edit that would point
    /// its `issuer_url` at the same issuer as the Cloud-managed
    /// console-access provider, which would create a second, unguarded
    /// relying-party registration for that IdP -- see
    /// `OidcService::assert_issuer_not_shadowing_managed_cloud_provider`.
    #[error(
        "Issuer URL '{issuer_url}' matches the Temps Cloud managed provider's issuer; a second provider on this issuer would not enforce its admin-only role gate"
    )]
    IssuerMatchesManagedCloudProvider { issuer_url: String },

    /// SECURITY: refuses a hand-made change to the Cloud-managed provider's
    /// role mappings -- those rows *are* the admin-only gate, so adding a
    /// `member -> admin` row (or removing `owner -> admin`) rewrites who may
    /// sign in. Only `OidcService::sync_managed_cloud_role_mappings` writes
    /// them.
    #[error(
        "OIDC provider {provider_id} ('{name}') is managed by Temps Cloud; its role mappings define its admin-only sign-in gate and cannot be changed manually"
    )]
    ManagedByCloudRoleMapping { provider_id: i32, name: String },

    /// SECURITY: refuses to provision the Cloud-managed provider while an
    /// operator-created provider already points at the same issuer -- that
    /// row would be a second, unguarded relying-party registration for the
    /// same IdP, so the admin-only gate could be sidestepped simply by
    /// signing in through it.
    #[error(
        "OIDC provider {provider_id} ('{name}') already uses issuer '{issuer_url}'; remove or repoint it before Temps Cloud can provision console access on that issuer, because a second provider on the same issuer would not enforce the admin-only role gate"
    )]
    ManagedIssuerAlreadyUsed {
        provider_id: i32,
        name: String,
        issuer_url: String,
    },

    /// SECURITY: the provider was revoked, disabled, or given another issuer or
    /// other sign-in rules while this login was in flight, so nothing was linked
    /// (`provider_change::lock_verified_provider`), or the credential it had
    /// just issued (session, MFA challenge or required password change) was
    /// discarded again before the cookie was written -- see
    /// `OidcService::assert_provider_live_for_credential`.
    #[error(
        "OIDC provider {provider_id} was revoked, disabled or changed while this login was in progress; it issued no credential"
    )]
    ProviderRevokedDuringLogin { provider_id: i32 },

    /// What the second-person gate answered no longer holds at the write.
    #[error(transparent)]
    Clearance(#[from] temps_core::ClearanceRefused),

    /// The user's single sign-on link was reset while this sign-in was in
    /// flight, so the credential it had just issued (session, MFA challenge
    /// or required password change) was discarded again before the cookie
    /// was written -- see `OidcService::assert_identity_bound_for_credential`.
    #[error(
        "The single sign-on link of user {user_id} at OIDC provider {provider_id} was reset while this sign-in was in progress; the credential it issued was discarded"
    )]
    LinkResetDuringLogin { user_id: i32, provider_id: i32 },

    /// `require_mfa_for_admins` came to apply to the user while this sign-in
    /// was in flight (a role confirmation granted admin after the callback
    /// decided no second factor was needed), so no session was issued; the
    /// next sign-in asks for the enrolment.
    #[error(
        "User {user_id} was granted the admin role while this single sign-on was in progress, and require_mfa_for_admins needs a second factor first; no session was issued"
    )]
    RoleChangedDuringLogin { user_id: i32 },

    /// The account matched by email is already bound to another subject at
    /// this provider, so the presented identity is not the one that owns it.
    /// Both subjects are carried for the audit record and the server log
    /// only: they are in neither the message nor the HTTP response.
    #[error(
        "User {user_id} is already linked to a different identity at OIDC provider {provider_id}; an administrator must reset the user's single sign-on link before another identity can sign in"
    )]
    IdentityMismatch {
        user_id: i32,
        provider_id: i32,
        linked_subject: String,
        presented_subject: String,
    },

    /// The account matched by email holds a privileged role and has no
    /// identity at this provider. A sign-in does not link one by itself: the
    /// account holder allows it from a signed-in session, or an administrator
    /// resets the user's link.
    #[error(
        "User {user_id} holds a privileged role, so signing in through OIDC provider {provider_id} cannot link an identity to it; the link must be allowed first"
    )]
    PrivilegedLinkNotAllowed { user_id: i32, provider_id: i32 },

    /// The presented identity is bound to an account that has been deleted.
    /// It neither signs in nor provisions a second account.
    #[error(
        "User {user_id}, the account linked to this identity at OIDC provider {provider_id}, is deleted"
    )]
    LinkedAccountDeleted { user_id: i32, provider_id: i32 },

    /// An administrative action on a user's single sign-on link named a
    /// user that does not exist.
    #[error("User {user_id} not found")]
    UserNotFound { user_id: i32 },

    /// An administrative action on a user's single sign-on link named a
    /// deleted user. Restore the user first.
    #[error(
        "User {user_id} is deleted; restore the user before changing their single sign-on link"
    )]
    UserDeleted { user_id: i32 },

    /// No privileged role a sign-in asked for is waiting for this user.
    #[error("No single sign-on role elevation is waiting for user {user_id}")]
    RoleElevationNotFound { user_id: i32 },

    /// The administrator decided a request that a later sign-in has since
    /// replaced with another one. Nothing was decided; the list shows the
    /// request that is open now.
    #[error(
        "Role request {request_id} of user {user_id} was replaced by a later sign-in; review the request that is open now"
    )]
    RoleElevationReplaced {
        user_id: i32,
        request_id: uuid::Uuid,
    },

    /// The provider that asked for the role is disabled, so its word is not
    /// acted on.
    #[error(
        "OIDC provider {provider_id} is disabled, so the role it asked for on behalf of user {user_id} cannot be confirmed"
    )]
    RoleElevationProviderDisabled { user_id: i32, provider_id: i32 },

    /// SECURITY: an edit that decides who can sign in or with what role
    /// needs `users:manage`, as creating that user directly would.
    #[error(
        "Changing {fields} of OIDC provider {provider_id} decides who can sign in or with what role, which requires the users:manage permission"
    )]
    ProviderEditNeedsUsersManage { provider_id: i32, fields: String },

    #[error(
        "OIDC provider {provider_id} would sign in other people after this change, so its \
         {linked_users} linked user(s) would be unlinked and signed out, and link again at their \
         next sign-in.{admins} Nothing was saved. To accept that, set unlink_users \
         (--unlink-users in the CLI).",
        admins = held_admins_note(*.held_admins)
    )]
    ProviderEditUnlinksUsers {
        provider_id: i32,
        linked_users: u64,
        /// Those of them who hold a privileged role on a provider that
        /// confirms privileged access: they do not link again by themselves.
        held_admins: u64,
    },

    #[error(
        "OIDC provider {provider_id} would sign in other people after this change, and no \
         administrator could sign in to Temps any more: the ones there are sign in only through \
         it, and it confirms admin access, so it would not link to their accounts by itself. \
         Nothing was saved. First give an administrator another way in (a password, with a \
         second factor if administrators must have one, or single sign-on through another \
         provider), or turn off confirm_privileged_roles in the same change."
    )]
    ProviderEditLocksOutAdmins { provider_id: i32 },

    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
}

/// What an accepted unlink means for the `held_admins` administrators among
/// the linked users.
fn held_admins_note(held_admins: u64) -> String {
    if held_admins == 0 {
        return String::new();
    }
    format!(
        " {held_admins} of them hold an administrator role, and this provider confirms admin \
         access: they are refused there until they sign in another way and allow the next link, or \
         another administrator resets their single sign-on link after the change."
    )
}

/// Problem type of [`OidcError::ProviderEditUnlinksUsers`], which clients
/// recognise to ask before sending the change again.
pub(crate) const PROVIDER_EDIT_UNLINKS_USERS: &str =
    "https://temps.sh/probs/oidc-provider-change-unlinks-users";

/// Detail returned to API clients when discovery fails. The specifics
/// (upstream HTTP status, transport error, response-parse error) are logged
/// server-side only: reflecting them let a caller use discovery as an
/// oracle for what listens on an arbitrary host, port and path.
fn discovery_failed_detail(issuer: &str) -> String {
    format!(
        "OIDC discovery failed for issuer {issuer}. Check that the issuer URL is correct, \
         publicly reachable (or inside a trusted private network), and serves \
         /.well-known/openid-configuration. The server log has the details."
    )
}

impl OidcError {
    /// Message that is safe to return to an API client.
    ///
    /// Identical to the `Display` text except for `DiscoveryFailed`, whose
    /// `reason` carries text produced by a server the caller pointed us at;
    /// that is replaced by a generic detail and must be logged by the caller.
    pub fn client_message(&self) -> String {
        match self {
            OidcError::DiscoveryFailed { issuer, .. } => discovery_failed_detail(issuer),
            other => other.to_string(),
        }
    }
}

impl From<OidcError> for Problem {
    fn from(err: OidcError) -> Self {
        match err {
            OidcError::NoProviderConfigured => problem_new(StatusCode::NOT_FOUND)
                .with_title("No OIDC Provider")
                .with_detail("No OIDC provider is configured on this Temps instance"),
            OidcError::ProviderAlreadyExists { name } => problem_new(StatusCode::CONFLICT)
                .with_title("OIDC Provider Already Exists")
                .with_detail(format!(
                    "An OIDC provider named '{name}' already exists. Pick a different name."
                )),
            OidcError::ProviderNotFound { provider_id } => problem_new(StatusCode::NOT_FOUND)
                .with_title("OIDC Provider Not Found")
                .with_detail(format!("OIDC provider {provider_id} was not found")),
            OidcError::DiscoveryFailed { issuer, reason } => {
                tracing::warn!(
                    target: "temps_auth::oidc",
                    %issuer,
                    %reason,
                    "OIDC discovery failed"
                );
                problem_new(StatusCode::SERVICE_UNAVAILABLE)
                    .with_title("OIDC Provider Unreachable")
                    .with_detail(discovery_failed_detail(&issuer))
            }
            OidcError::StateNotFound { .. } => problem_new(StatusCode::BAD_REQUEST)
                .with_title("Invalid OIDC State")
                .with_detail("OIDC login attempt was not found or was already used"),
            OidcError::CredentialsChanged { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Sign-in Interrupted")
                .with_detail(
                    "Your password was reset by an administrator while you were signing in. Start sign-in again.",
                ),
            OidcError::StateExpired { age_secs, .. } => problem_new(StatusCode::BAD_REQUEST)
                .with_title("OIDC State Expired")
                .with_detail(format!(
                    "OIDC login attempt expired after {age_secs}s. Please start login again."
                )),
            OidcError::TokenExchangeFailed { status, body } => problem_new(StatusCode::BAD_GATEWAY)
                .with_title("OIDC Token Exchange Failed")
                .with_detail(format!(
                    "OIDC provider returned HTTP {status} during token exchange: {body}"
                )),
            OidcError::IdTokenInvalid { reason } => problem_new(StatusCode::UNAUTHORIZED)
                .with_title("OIDC ID Token Invalid")
                .with_detail(format!("OIDC ID token validation failed: {reason}")),
            OidcError::UserNotProvisioned { email } => problem_new(StatusCode::FORBIDDEN)
                .with_title("User Not Provisioned")
                .with_detail(format!(
                    "No Temps account exists for {email} and just-in-time provisioning is disabled. Ask an administrator to create your account first."
                )),
            OidcError::EmailNotVerified { email } => problem_new(StatusCode::FORBIDDEN)
                .with_title("Email Not Verified")
                .with_detail(format!(
                    "Your identity provider has not confirmed that {email} belongs to you. Verify the email at your IdP and try again, or ask an administrator to provision the account manually."
                )),
            OidcError::EmailClaimMissing => problem_new(StatusCode::BAD_GATEWAY)
                .with_title("OIDC Email Claim Missing")
                .with_detail(
                    "The OIDC provider did not return an email address. Ensure the 'email' scope is granted.",
                ),
            OidcError::ProviderDisabled { provider_id } => problem_new(StatusCode::BAD_REQUEST)
                .with_title("OIDC Provider Disabled")
                .with_detail(format!("OIDC provider {provider_id} is disabled")),
            OidcError::InvalidIssuer { reason } => problem_new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Issuer URL")
                .with_detail(reason),
            OidcError::InvalidReturnTo => problem_new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Return URL")
                .with_detail("return_to must be a same-origin relative path"),
            OidcError::RoleMappingNotFound { mapping_id } => problem_new(StatusCode::NOT_FOUND)
                .with_title("Role Mapping Not Found")
                .with_detail(format!("OIDC role mapping {mapping_id} was not found")),
            OidcError::InvalidRole { role } => problem_new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Role")
                .with_detail(format!(
                    "Role '{role}' is invalid for Temps SSO mapping (use 'admin' or 'user')"
                )),
            OidcError::ManagedByCloudEdit { .. }
            | OidcError::ManagedByCloudDelete { .. }
            | OidcError::ManagedByCloudRoleMapping { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Managed By Temps Cloud")
                .with_detail(err.to_string()),
            OidcError::ManagedIssuerAlreadyUsed { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Issuer Already In Use")
                .with_detail(err.to_string()),
            OidcError::ProviderRevokedDuringLogin { .. } => problem_new(StatusCode::UNAUTHORIZED)
                .with_title("Provider Revoked")
                .with_detail(err.to_string()),
            OidcError::LinkResetDuringLogin { .. } => problem_new(StatusCode::UNAUTHORIZED)
                .with_title("Single Sign-On Link Reset")
                .with_detail(err.to_string()),
            OidcError::RoleChangedDuringLogin { .. } => problem_new(StatusCode::UNAUTHORIZED)
                .with_title("Sign In Again")
                .with_detail(err.to_string()),
            OidcError::InsufficientRole { .. } => problem_new(StatusCode::FORBIDDEN)
                .with_title("Insufficient Role")
                .with_detail(err.to_string()),
            OidcError::IssuerMatchesManagedCloudProvider { .. } => {
                problem_new(StatusCode::CONFLICT)
                    .with_title("Issuer Matches Managed Provider")
                    .with_detail(err.to_string())
            }
            OidcError::Clearance(refused) => refused.into(),
            OidcError::IdentityMismatch {
                user_id,
                provider_id,
                ..
            } => problem_new(StatusCode::CONFLICT)
                .with_title("Sign-in Identity Mismatch")
                .with_detail(format!(
                    "User {user_id} is already linked to a different identity at OIDC provider {provider_id}. An administrator must reset the user's single sign-on link before another identity can sign in."
                )),
            OidcError::PrivilegedLinkNotAllowed { .. } => problem_new(StatusCode::FORBIDDEN)
                .with_title("Single Sign-On Link Not Allowed")
                .with_detail(err.to_string()),
            OidcError::LinkedAccountDeleted { .. } => problem_new(StatusCode::FORBIDDEN)
                .with_title("Account Deleted")
                .with_detail(err.to_string()),
            OidcError::UserNotFound { .. } => problem_new(StatusCode::NOT_FOUND)
                .with_title("User Not Found")
                .with_detail(err.to_string()),
            OidcError::RoleElevationNotFound { .. } => problem_new(StatusCode::NOT_FOUND)
                .with_title("Role Elevation Not Found")
                .with_detail(err.to_string()),
            OidcError::RoleElevationReplaced { .. } => problem_new(StatusCode::CONFLICT)
                .with_type("https://temps.sh/probs/role-request-replaced")
                .with_title("Role Request Replaced")
                .with_detail(err.to_string()),
            OidcError::RoleElevationProviderDisabled { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Provider Disabled")
                .with_detail(err.to_string()),
            OidcError::ProviderEditNeedsUsersManage { .. } => {
                let required = temps_authz::permissions::Permission::UsersManage.to_string();
                problem_new(StatusCode::FORBIDDEN)
                    .with_type("https://temps.sh/probs/insufficient-permissions")
                    .with_title("Insufficient Permissions")
                    .with_detail(err.to_string())
                    .with_value("required_permission", required.clone())
                    .with_permission_denial(
                        temps_core::problemdetails::PermissionDenialKind::InsufficientPermission,
                        Some(required),
                    )
            }
            OidcError::ProviderEditUnlinksUsers {
                linked_users,
                held_admins,
                ..
            } => problem_new(StatusCode::CONFLICT)
                .with_type(PROVIDER_EDIT_UNLINKS_USERS)
                .with_title("Users Would Be Unlinked")
                .with_detail(err.to_string())
                .with_value("linked_users", linked_users)
                .with_value("held_admins", held_admins),
            OidcError::ProviderEditLocksOutAdmins { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("No Administrator Could Sign In")
                .with_detail(err.to_string()),
            OidcError::UserDeleted { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("User Deleted")
                .with_detail(err.to_string()),
            OidcError::Database(err) => {
                // Don't return the raw Sea-ORM error text to the
                // caller: it can include table names, column names,
                // and snippets of failed SQL that help an attacker
                // map the schema. Log the full error server-side
                // and hand the operator a stable, generic message.
                tracing::error!(target: "temps_auth::oidc", "OIDC database error: {err}");
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_detail(
                        "An internal database error occurred while processing the OIDC request. Check the server logs for details.",
                    )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_already_exists_maps_to_409() {
        let problem: Problem = OidcError::ProviderAlreadyExists {
            name: "Keycloak".into(),
        }
        .into();
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
    }

    #[test]
    fn user_not_provisioned_maps_to_403() {
        let problem: Problem = OidcError::UserNotProvisioned {
            email: "user@example.com".into(),
        }
        .into();
        assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
    }

    #[test]
    fn discovery_failed_maps_to_503() {
        let problem: Problem = OidcError::DiscoveryFailed {
            issuer: "https://auth.example.com".into(),
            reason: "timeout".into(),
        }
        .into();
        assert_eq!(problem.status_code, StatusCode::SERVICE_UNAVAILABLE);
    }

    /// The upstream status / transport text must never reach the caller:
    /// it turned discovery into a port/path oracle.
    #[test]
    fn discovery_failed_does_not_reflect_upstream_reason() {
        let reason = "Server returned invalid response: HTTP status code 404 Not Found";
        let err = OidcError::DiscoveryFailed {
            issuer: "https://auth.example.com".into(),
            reason: reason.into(),
        };
        let message = err.client_message();
        assert!(!message.contains("404"), "{message}");
        assert!(message.contains("https://auth.example.com"), "{message}");

        let problem: Problem = err.into();
        let body = serde_json::to_string(&problem.body).unwrap_or_default();
        assert!(!body.contains("404"), "{body}");
        assert!(!body.contains("Not Found"), "{body}");
    }

    #[test]
    fn an_unlink_is_announced_with_the_administrators_it_holds_back() {
        let refusal = |held_admins| OidcError::ProviderEditUnlinksUsers {
            provider_id: 3,
            linked_users: 5,
            held_admins,
        };
        let without = refusal(0).to_string();
        assert!(without.contains("5 linked user(s)"), "{without}");
        assert!(!without.contains("administrator"), "{without}");
        let with = refusal(2).to_string();
        assert!(
            with.contains("2 of them hold an administrator role"),
            "{with}"
        );
        assert!(with.contains("--unlink-users"), "{with}");

        let problem: Problem = refusal(2).into();
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body.get("linked_users"), Some(&5.into()));
        assert_eq!(problem.body.get("held_admins"), Some(&2.into()));

        let lockout: Problem = OidcError::ProviderEditLocksOutAdmins { provider_id: 3 }.into();
        assert_eq!(lockout.status_code, StatusCode::CONFLICT);
        assert_ne!(
            lockout.body.get("type"),
            Some(&PROVIDER_EDIT_UNLINKS_USERS.into()),
            "accepting the unlink does not get past this one"
        );
    }

    /// The subjects identify people at the provider: they belong in the audit
    /// record, never in the message or the response.
    #[test]
    fn identity_mismatch_maps_to_409_without_either_subject() {
        let err = OidcError::IdentityMismatch {
            user_id: 7,
            provider_id: 3,
            linked_subject: "subject-linked".into(),
            presented_subject: "subject-presented".into(),
        };
        let message = err.to_string();
        assert!(message.contains("User 7"), "{message}");
        assert!(message.contains("provider 3"), "{message}");
        assert!(!message.contains("subject-"), "{message}");
        assert_eq!(err.client_message(), message);

        let problem: Problem = err.into();
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        let body = serde_json::to_string(&problem.body).unwrap_or_default();
        assert!(body.contains("Sign-in Identity Mismatch"), "{body}");
        assert!(!body.contains("subject-"), "{body}");
    }

    #[test]
    fn privileged_link_and_deleted_account_map_to_403() {
        let not_allowed: Problem = OidcError::PrivilegedLinkNotAllowed {
            user_id: 7,
            provider_id: 3,
        }
        .into();
        assert_eq!(not_allowed.status_code, StatusCode::FORBIDDEN);
        let body = serde_json::to_string(&not_allowed.body).unwrap_or_default();
        assert!(body.contains("User 7"), "{body}");

        let deleted: Problem = OidcError::LinkedAccountDeleted {
            user_id: 9,
            provider_id: 3,
        }
        .into();
        assert_eq!(deleted.status_code, StatusCode::FORBIDDEN);
    }

    #[test]
    fn client_message_passes_through_other_variants() {
        let err = OidcError::ProviderNotFound { provider_id: 7 };
        assert_eq!(err.client_message(), err.to_string());
    }
}
