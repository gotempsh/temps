// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit records for the link between an account and the identity it signs
//! in with through single sign-on.

use serde::Serialize;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use tracing::error;

use crate::oidc_errors::OidcError;
use crate::oidc_service::{OidcResolution, OidcResolvedUser};
use crate::state::AuthState;

/// A sign-in presented an identity other than the one the account matched by
/// email is linked to at that provider. Records both subjects, which appear
/// nowhere else: not in the response and not in the error message.
///
/// The actor is unknown (whoever holds the presented identity is not the
/// account holder as far as the instance can tell), so the account is
/// recorded as the target, following the actor-less precedent of
/// [`crate::audit::OidcLoginDeniedAudit`].
#[derive(Debug, Clone, Serialize)]
pub struct SsoIdentityMismatchAudit {
    pub ip_address: Option<String>,
    pub user_agent: String,
    pub target_user_id: i32,
    pub provider_id: i32,
    pub provider_name: String,
    pub linked_subject: String,
    pub presented_subject: String,
}

impl AuditOperation for SsoIdentityMismatchAudit {
    fn operation_type(&self) -> String {
        "SSO_IDENTITY_MISMATCH".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        self.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// A sign-in was refused before any identity was linked: the account holds a
/// privileged role and the link was not allowed (`"privileged_account"`), or
/// the identity belongs to a deleted account (`"account_deleted"`).
#[derive(Debug, Clone, Serialize)]
pub struct SsoLinkRefusedAudit {
    pub ip_address: Option<String>,
    pub user_agent: String,
    pub target_user_id: i32,
    pub provider_id: i32,
    pub provider_name: String,
    pub reason: &'static str,
}

impl AuditOperation for SsoLinkRefusedAudit {
    fn operation_type(&self) -> String {
        "SSO_LINK_REFUSED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        self.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// A sign-in linked an identity to an existing account matched by email.
/// `permit_used` is true when the link spent an open decision to allow one,
/// and `permit_required` when it would have been refused without it (the
/// account holds a privileged role and the provider confirms such access).
#[derive(Debug, Clone, Serialize)]
pub struct SsoIdentityLinkedAudit {
    pub context: AuditContext,
    pub provider_id: i32,
    pub provider_name: String,
    pub subject: String,
    pub permit_used: bool,
    pub permit_required: bool,
}

impl AuditOperation for SsoIdentityLinkedAudit {
    fn operation_type(&self) -> String {
        "SSO_IDENTITY_LINKED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// An administrator removed the identity another user signs in with at a
/// provider.
#[derive(Debug, Clone, Serialize)]
pub struct SsoLinkResetAudit {
    pub context: AuditContext,
    pub target_user_id: i32,
    pub username: String,
    pub provider_id: i32,
    pub provider_name: String,
    pub identities_removed: u64,
    pub role_request_withdrawn: bool,
    pub sessions_revoked: u64,
    pub link_allowed_until: chrono::DateTime<chrono::Utc>,
}

impl AuditOperation for SsoLinkResetAudit {
    fn operation_type(&self) -> String {
        "SSO_LINK_RESET".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// The account holder allowed their own next sign-in through a provider to
/// link an identity.
#[derive(Debug, Clone, Serialize)]
pub struct SsoLinkAllowedAudit {
    pub context: AuditContext,
    pub username: String,
    pub provider_id: i32,
    pub provider_name: String,
    pub link_allowed_until: chrono::DateTime<chrono::Utc>,
}

impl AuditOperation for SsoLinkAllowedAudit {
    fn operation_type(&self) -> String {
        "SSO_LINK_ALLOWED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Record a sign-in that was refused because of the account's link: an
/// identity mismatch, a privileged account whose link was not allowed, or a
/// deleted account. Any other error is not this module's and records nothing.
///
/// A failed audit write is logged and the refusal stands either way.
pub(crate) async fn record_refused_sign_in(
    state: &AuthState,
    metadata: &RequestMetadata,
    err: &OidcError,
) {
    let (target_user_id, provider_id) = match err {
        OidcError::IdentityMismatch {
            user_id,
            provider_id,
            ..
        }
        | OidcError::PrivilegedLinkNotAllowed {
            user_id,
            provider_id,
        }
        | OidcError::LinkedAccountDeleted {
            user_id,
            provider_id,
        } => (*user_id, *provider_id),
        _ => return,
    };
    let provider_name = state
        .oidc_service
        .get_provider(provider_id)
        .await
        .map(|provider| provider.name)
        .unwrap_or_else(|_| format!("provider {provider_id}"));
    let ip_address = Some(metadata.ip_address.to_string());
    let user_agent = metadata.user_agent.as_str().to_string();

    let written = match err {
        OidcError::IdentityMismatch {
            linked_subject,
            presented_subject,
            ..
        } => {
            state
                .audit_service
                .create_audit_log(&SsoIdentityMismatchAudit {
                    ip_address,
                    user_agent,
                    target_user_id,
                    provider_id,
                    provider_name,
                    linked_subject: linked_subject.clone(),
                    presented_subject: presented_subject.clone(),
                })
                .await
        }
        _ => {
            let reason = if matches!(err, OidcError::LinkedAccountDeleted { .. }) {
                "account_deleted"
            } else {
                "privileged_account"
            };
            state
                .audit_service
                .create_audit_log(&SsoLinkRefusedAudit {
                    ip_address,
                    user_agent,
                    target_user_id,
                    provider_id,
                    provider_name,
                    reason,
                })
                .await
        }
    };
    if let Err(audit_error) = written {
        error!(
            target_user_id,
            provider_id,
            %audit_error,
            "Failed to create the audit log of a refused single sign-on"
        );
    }
}

/// Record that a sign-in linked an identity to an existing account. A
/// returning or newly provisioned user records nothing here.
pub(crate) async fn record_linked_sign_in(
    state: &AuthState,
    metadata: &RequestMetadata,
    provider: &temps_entities::oidc_providers::Model,
    resolved: &OidcResolvedUser,
) {
    let OidcResolution::Linked {
        permit_used,
        permit_required,
    } = resolved.resolution
    else {
        return;
    };
    let audit = SsoIdentityLinkedAudit {
        context: AuditContext {
            user_id: resolved.user.id,
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent.as_str().to_string(),
        },
        provider_id: provider.id,
        provider_name: provider.name.clone(),
        subject: resolved.user.oidc_subject.clone().unwrap_or_default(),
        permit_used,
        permit_required,
    };
    if let Err(audit_error) = state.audit_service.create_audit_log(&audit).await {
        error!(
            user_id = resolved.user.id,
            provider_id = provider.id,
            %audit_error,
            "Failed to create the audit log of a linked single sign-on identity"
        );
    }
}

macro_rules! actor_audit_operation {
    ($ty:ty, $op:literal) => {
        impl AuditOperation for $ty {
            fn operation_type(&self) -> String {
                $op.to_string()
            }

            fn user_id(&self) -> Option<i32> {
                Some(self.context.user_id)
            }

            fn ip_address(&self) -> Option<String> {
                self.context.ip_address.clone()
            }

            fn user_agent(&self) -> &str {
                &self.context.user_agent
            }

            fn serialize(&self) -> temps_core::AuditResult<String> {
                temps_core::serialize_audit_operation(self)
            }
        }
    };
}

/// A sign-in's claims asked for a privileged role the provider does not
/// grant by itself: the user got `granted_role` and the request waits for an
/// administrator. The actor is the signed-in user.
#[derive(Debug, Clone, Serialize)]
pub struct SsoRoleElevationRequestedAudit {
    pub context: AuditContext,
    pub provider_id: i32,
    pub provider_name: String,
    pub requested_role: String,
    pub granted_role: String,
}
actor_audit_operation!(
    SsoRoleElevationRequestedAudit,
    "SSO_ROLE_ELEVATION_REQUESTED"
);

/// An administrator granted the privileged role a user's sign-in asked for.
#[derive(Debug, Clone, Serialize)]
pub struct SsoRoleElevationConfirmedAudit {
    pub context: AuditContext,
    pub target_user_id: i32,
    pub username: String,
    /// The request that was decided, as the administrator was shown it.
    pub request_id: uuid::Uuid,
    pub provider_id: i32,
    pub role: String,
    /// The user's sessions the newly granted role ended.
    pub sessions_revoked: u64,
}
actor_audit_operation!(
    SsoRoleElevationConfirmedAudit,
    "SSO_ROLE_ELEVATION_CONFIRMED"
);

/// An administrator dismissed the privileged role a user's sign-in asked for.
#[derive(Debug, Clone, Serialize)]
pub struct SsoRoleElevationDismissedAudit {
    pub context: AuditContext,
    pub target_user_id: i32,
    pub username: String,
    /// The request that was decided, as the administrator was shown it.
    pub request_id: uuid::Uuid,
    pub provider_id: i32,
    pub role: String,
}
actor_audit_operation!(
    SsoRoleElevationDismissedAudit,
    "SSO_ROLE_ELEVATION_DISMISSED"
);

/// A sign-in's claims no longer resolved to `admin`, but the user is the last
/// active administrator, so the role sync left their roles alone. The actor
/// is the signed-in user.
#[derive(Debug, Clone, Serialize)]
pub struct SsoLastAdminKeptAudit {
    pub context: AuditContext,
    pub provider_id: i32,
    pub provider_name: String,
    /// The role the claims resolved to, which was not applied.
    pub claimed_role: String,
}
actor_audit_operation!(SsoLastAdminKeptAudit, "SSO_LAST_ADMIN_ROLE_KEPT");

/// Record that a sign-in did not take the last administrator's role away.
pub(crate) async fn record_last_admin_kept(
    state: &AuthState,
    metadata: &RequestMetadata,
    provider: &temps_entities::oidc_providers::Model,
    resolved: &OidcResolvedUser,
) {
    let Some(claimed) = &resolved.last_admin_kept else {
        return;
    };
    let audit = SsoLastAdminKeptAudit {
        context: AuditContext {
            user_id: resolved.user.id,
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent.as_str().to_string(),
        },
        provider_id: provider.id,
        provider_name: provider.name.clone(),
        claimed_role: claimed.as_str().to_string(),
    };
    if let Err(audit_error) = state.audit_service.create_audit_log(&audit).await {
        error!(
            user_id = resolved.user.id,
            provider_id = provider.id,
            %audit_error,
            "Failed to create the audit log of a kept administrator role"
        );
    }
}

/// Record that a sign-in left a privileged role for an administrator.
pub(crate) async fn record_pending_elevation(
    state: &AuthState,
    metadata: &RequestMetadata,
    provider: &temps_entities::oidc_providers::Model,
    resolved: &OidcResolvedUser,
) {
    let Some(pending) = &resolved.pending_elevation else {
        return;
    };
    let audit = SsoRoleElevationRequestedAudit {
        context: AuditContext {
            user_id: resolved.user.id,
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent.as_str().to_string(),
        },
        provider_id: provider.id,
        provider_name: provider.name.clone(),
        requested_role: pending.requested_role.as_str().to_string(),
        granted_role: pending.granted_role.as_str().to_string(),
    };
    if let Err(audit_error) = state.audit_service.create_audit_log(&audit).await {
        error!(
            user_id = resolved.user.id,
            provider_id = provider.id,
            %audit_error,
            "Failed to create the audit log of a withheld SSO role"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_core::security_events::classify_security_event;

    fn confirmed(role: &str) -> SsoRoleElevationConfirmedAudit {
        SsoRoleElevationConfirmedAudit {
            context: AuditContext {
                user_id: 1,
                ip_address: Some("203.0.113.9".to_string()),
                user_agent: "console".to_string(),
            },
            target_user_id: 7,
            username: "sam".to_string(),
            request_id: uuid::Uuid::nil(),
            provider_id: 3,
            role: role.to_string(),
            sessions_revoked: 1,
        }
    }

    /// Single sign-on no longer gives an administrator role by itself: the
    /// role waits for an administrator, and their confirmation is what makes
    /// the user one. That record, as it is written, is the security event
    /// "administrator created or promoted"; a confirmed role that is not an
    /// administrator's is not.
    #[test]
    fn a_confirmed_administrator_role_request_is_an_administrator_promotion() {
        let audit = confirmed("admin");
        let payload = AuditOperation::serialize(&audit).unwrap();
        let matched = classify_security_event(&audit.operation_type(), Some(1), &payload)
            .unwrap()
            .expect("a confirmed administrator role is a security event");
        assert_eq!(matched.rule.key, "administrator_granted");
        assert_eq!(
            matched.operation.action,
            "confirmed the administrator role a user's sign-in asked for"
        );
        let details: Vec<(&str, &str)> = matched
            .details
            .iter()
            .map(|(label, value)| (*label, value.as_str()))
            .collect();
        assert_eq!(
            details,
            [("User", "sam"), ("User ID", "7"), ("Role", "admin")]
        );

        let audit = confirmed("user");
        let payload = AuditOperation::serialize(&audit).unwrap();
        assert_eq!(
            classify_security_event(&audit.operation_type(), Some(1), &payload).unwrap(),
            None
        );
    }

    /// Asking for the role and having it dismissed give nobody access, and a
    /// link between an account and the identity it signs in with is not one
    /// of the changes these notifications report.
    #[test]
    fn requests_dismissals_and_identity_links_are_not_security_events() {
        for operation in [
            "SSO_ROLE_ELEVATION_REQUESTED",
            "SSO_ROLE_ELEVATION_DISMISSED",
            "SSO_LAST_ADMIN_ROLE_KEPT",
            "SSO_IDENTITY_LINKED",
            "SSO_LINK_ALLOWED",
            "SSO_LINK_RESET",
            "SSO_LINK_REFUSED",
            "SSO_IDENTITY_MISMATCH",
        ] {
            assert!(
                !temps_core::security_events::is_security_operation(operation),
                "{operation}"
            );
        }
    }
}
