// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which role a single sign-on grants, and the privileged roles it does not
//! grant by itself.
//!
//! A provider's claims (`role_claim`, `oidc_role_mappings`) resolve to a
//! role. On a provider with `confirm_privileged_roles`, a privileged role the
//! account does not already hold is not granted by the sign-in: the account
//! gets the provider's unprivileged role and an `sso_role_elevations` row
//! records the request until an administrator confirms or dismisses it.
//! The Cloud-managed provider is exempt: its `admin_only_role_required` gate
//! admits nobody but admins, so withholding the role would lock every Cloud
//! sign-in out.

use std::str::FromStr;

use chrono::Utc;
use sea_orm::{
    sea_query::OnConflict, ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use temps_entities::types::RoleType;
use temps_entities::{oidc_providers, roles, sso_role_elevations, user_roles, users};

use super::OidcService;
use crate::oidc_errors::OidcError;

/// Whether `role` administers the instance. Exhaustive so a new role forces a
/// decision here.
pub(crate) fn is_privileged_sso_role(role: &RoleType) -> bool {
    match role {
        RoleType::Admin => true,
        RoleType::User => false,
    }
}

/// Whether a sign-in through `provider` resolving to `claimed` must leave the
/// role to an administrator (when the account does not already hold it).
pub(crate) fn needs_confirmation(provider: &oidc_providers::Model, claimed: &RoleType) -> bool {
    provider.confirm_privileged_roles
        && !provider.managed_by_cloud
        && !provider.admin_only_role_required
        && is_privileged_sso_role(claimed)
}

/// The role a sign-in grants while a privileged one waits: the provider's
/// `default_role`, or `user` when that is itself privileged.
pub(crate) fn unprivileged_role(provider: &oidc_providers::Model) -> RoleType {
    match RoleType::from_str(provider.default_role.trim().to_ascii_lowercase().as_str()) {
        Ok(role) if !is_privileged_sso_role(&role) => role,
        Ok(_) | Err(_) => RoleType::User,
    }
}

/// A privileged role a sign-in asked for and did not grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingElevation {
    pub requested_role: RoleType,
    pub granted_role: RoleType,
}

/// One open request, as an administrator reviews it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleElevationView {
    pub user_id: i32,
    pub user_name: String,
    pub user_email: String,
    pub provider_id: i32,
    pub provider_name: String,
    pub requested_role: String,
    pub granted_role: String,
    pub requested_at: chrono::DateTime<Utc>,
}

/// A request an administrator confirmed or dismissed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedElevation {
    pub user: users::Model,
    pub provider_id: i32,
    pub requested_role: String,
}

impl OidcService {
    /// Bring `user_id`'s roles in line with what a sign-in through
    /// `provider` resolved to, withholding a privileged role that needs an
    /// administrator. Returns the request it recorded, if any.
    ///
    /// The role sync replaces every role the claims manage (`admin`, `user`)
    /// with the granted one, as it always has; roles outside that set are
    /// left alone.
    pub(super) async fn apply_sso_role(
        &self,
        provider: &oidc_providers::Model,
        user_id: i32,
        claimed: RoleType,
    ) -> Result<Option<PendingElevation>, OidcError> {
        let user = self
            .user_service
            .get_user_with_roles(user_id)
            .await
            .map_err(|e| OidcError::DiscoveryFailed {
                issuer: "local".into(),
                reason: format!("failed to load roles of user {user_id} for SSO sync: {e}"),
            })?;
        let holds = |role: &RoleType| user.roles.iter().any(|r| r.name == role.as_str());

        let (granted, pending) = if needs_confirmation(provider, &claimed) && !holds(&claimed) {
            let granted = unprivileged_role(provider);
            (
                granted.clone(),
                Some(PendingElevation {
                    requested_role: claimed,
                    granted_role: granted,
                }),
            )
        } else {
            (claimed, None)
        };

        for existing in &user.roles {
            if let Ok(existing_role) = RoleType::from_str(&existing.name) {
                if existing_role != granted {
                    self.user_service
                        .remove_role_from_user(user_id, existing_role.clone())
                        .await
                        .map_err(|e| OidcError::DiscoveryFailed {
                            issuer: "local".into(),
                            reason: format!(
                                "failed to remove role {} from user {user_id} during SSO sync: {e}",
                                existing_role.as_str()
                            ),
                        })?;
                }
            }
        }
        if !holds(&granted) {
            self.user_service
                .assign_role_by_type(user_id, granted.clone())
                .await
                .map_err(|e| OidcError::DiscoveryFailed {
                    issuer: "local".into(),
                    reason: format!(
                        "failed to assign SSO role {} to user {user_id}: {e}",
                        granted.as_str()
                    ),
                })?;
        }

        match &pending {
            Some(request) => {
                sso_role_elevations::Entity::insert(sso_role_elevations::ActiveModel {
                    user_id: Set(user_id),
                    provider_id: Set(provider.id),
                    requested_role: Set(request.requested_role.as_str().to_string()),
                    granted_role: Set(request.granted_role.as_str().to_string()),
                    requested_at: Set(Utc::now()),
                })
                .on_conflict(
                    OnConflict::column(sso_role_elevations::Column::UserId)
                        .update_columns([
                            sso_role_elevations::Column::ProviderId,
                            sso_role_elevations::Column::RequestedRole,
                            sso_role_elevations::Column::GrantedRole,
                            sso_role_elevations::Column::RequestedAt,
                        ])
                        .to_owned(),
                )
                .exec(self.db.as_ref())
                .await?;
                tracing::warn!(
                    target: "temps_auth::oidc",
                    provider_id = provider.id,
                    user_id,
                    requested_role = request.requested_role.as_str(),
                    granted_role = request.granted_role.as_str(),
                    "SSO sign-in asked for a privileged role; it waits for an administrator's confirmation"
                );
            }
            // The sign-in no longer asks for a role it does not grant: a
            // request left from an earlier sign-in is stale.
            None => {
                sso_role_elevations::Entity::delete_by_id(user_id)
                    .exec(self.db.as_ref())
                    .await?;
            }
        }
        Ok(pending)
    }

    /// Open requests, newest first, with the user and provider each names.
    pub async fn list_role_elevations(
        &self,
        page: u64,
        page_size: u64,
    ) -> Result<(Vec<RoleElevationView>, u64), OidcError> {
        let db = self.db.as_ref();
        let total = sso_role_elevations::Entity::find().count(db).await?;
        let rows = sso_role_elevations::Entity::find()
            .find_also_related(users::Entity)
            .order_by_desc(sso_role_elevations::Column::RequestedAt)
            .order_by_desc(sso_role_elevations::Column::UserId)
            .offset(page.saturating_sub(1).saturating_mul(page_size))
            .limit(page_size)
            .all(db)
            .await?;
        let provider_ids: Vec<i32> = rows.iter().map(|(row, _)| row.provider_id).collect();
        let providers: std::collections::HashMap<i32, String> = oidc_providers::Entity::find()
            .filter(oidc_providers::Column::Id.is_in(provider_ids))
            .all(db)
            .await?
            .into_iter()
            .map(|provider| (provider.id, provider.name))
            .collect();
        let views = rows
            .into_iter()
            .filter_map(|(row, user)| {
                let user = user?;
                Some(RoleElevationView {
                    user_id: row.user_id,
                    user_name: user.name,
                    user_email: user.email,
                    provider_id: row.provider_id,
                    provider_name: providers
                        .get(&row.provider_id)
                        .cloned()
                        .unwrap_or_else(|| format!("provider {}", row.provider_id)),
                    requested_role: row.requested_role,
                    granted_role: row.granted_role,
                    requested_at: row.requested_at,
                })
            })
            .collect();
        Ok((views, total))
    }

    /// Grant the role `user_id`'s open request asks for and close it.
    ///
    /// The requested role replaces the user's other roles, as the SSO role
    /// sync does whenever the claims set a role: confirming leaves the user
    /// with the role a sign-in would have given them had it not waited.
    ///
    /// One transaction under the user's row lock: the request is read,
    /// granted and removed together, so a sign-in racing it either recorded
    /// the request first (and it is granted here) or runs after and finds
    /// the role already held.
    pub async fn confirm_role_elevation(
        &self,
        user_id: i32,
    ) -> Result<ResolvedElevation, OidcError> {
        let txn = self.db.begin().await?;
        let user = users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(OidcError::UserNotFound { user_id })?;
        if user.deleted_at.is_some() {
            return Err(OidcError::UserDeleted { user_id });
        }
        let request = sso_role_elevations::Entity::find_by_id(user_id)
            .one(&txn)
            .await?
            .ok_or(OidcError::RoleElevationNotFound { user_id })?;
        let role = roles::Entity::find()
            .filter(roles::Column::Name.eq(request.requested_role.as_str()))
            .one(&txn)
            .await?
            .ok_or_else(|| OidcError::InvalidRole {
                role: request.requested_role.clone(),
            })?;
        let held = user_roles::Entity::find()
            .filter(user_roles::Column::UserId.eq(user_id))
            .filter(user_roles::Column::RoleId.eq(role.id))
            .count(&txn)
            .await?;
        if held == 0 {
            let now = Utc::now();
            user_roles::ActiveModel {
                user_id: Set(user_id),
                role_id: Set(role.id),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&txn)
            .await?;
        }
        user_roles::Entity::delete_many()
            .filter(user_roles::Column::UserId.eq(user_id))
            .filter(user_roles::Column::RoleId.ne(role.id))
            .exec(&txn)
            .await?;
        sso_role_elevations::Entity::delete_by_id(user_id)
            .exec(&txn)
            .await?;
        txn.commit().await?;
        tracing::info!(
            target: "temps_auth::oidc",
            user_id,
            provider_id = request.provider_id,
            role = %request.requested_role,
            "SSO role elevation confirmed"
        );
        Ok(ResolvedElevation {
            user,
            provider_id: request.provider_id,
            requested_role: request.requested_role,
        })
    }

    /// Close `user_id`'s open request without granting it. The user's next
    /// sign-in records a new one if its claims still ask for the role.
    pub async fn dismiss_role_elevation(
        &self,
        user_id: i32,
    ) -> Result<ResolvedElevation, OidcError> {
        let txn = self.db.begin().await?;
        let user = users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(OidcError::UserNotFound { user_id })?;
        let request = sso_role_elevations::Entity::find_by_id(user_id)
            .one(&txn)
            .await?
            .ok_or(OidcError::RoleElevationNotFound { user_id })?;
        sso_role_elevations::Entity::delete_by_id(user_id)
            .exec(&txn)
            .await?;
        txn.commit().await?;
        tracing::info!(
            target: "temps_auth::oidc",
            user_id,
            provider_id = request.provider_id,
            role = %request.requested_role,
            "SSO role elevation dismissed"
        );
        Ok(ResolvedElevation {
            user,
            provider_id: request.provider_id,
            requested_role: request.requested_role,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(confirm: bool, managed: bool, default_role: &str) -> oidc_providers::Model {
        oidc_providers::Model {
            id: 1,
            name: "directory".into(),
            issuer_url: "https://idp.example.test".into(),
            client_id: "client".into(),
            client_secret_encrypted: "sealed".into(),
            scopes: "openid".into(),
            jit_provisioning: true,
            enabled: true,
            template: "generic".into(),
            group_claim: "groups".into(),
            role_claim: "roles".into(),
            default_role: default_role.into(),
            trust_idp_email: false,
            managed_by_cloud: managed,
            admin_only_role_required: managed,
            confirm_privileged_roles: confirm,
            cloud_sessions_confirmed_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn only_a_privileged_role_on_an_opted_in_ordinary_provider_needs_confirmation() {
        assert!(needs_confirmation(
            &provider(true, false, "user"),
            &RoleType::Admin
        ));
        assert!(!needs_confirmation(
            &provider(true, false, "user"),
            &RoleType::User
        ));
        // The legacy default: claims are granted as they say.
        assert!(!needs_confirmation(
            &provider(false, false, "user"),
            &RoleType::Admin
        ));
        // The Cloud-managed provider admits only admins; never withheld.
        assert!(!needs_confirmation(
            &provider(true, true, "user"),
            &RoleType::Admin
        ));
    }

    #[test]
    fn the_withheld_role_falls_back_to_an_unprivileged_default() {
        assert_eq!(
            unprivileged_role(&provider(true, false, "user")),
            RoleType::User
        );
        // A privileged default would grant what is being withheld.
        assert_eq!(
            unprivileged_role(&provider(true, false, "admin")),
            RoleType::User
        );
        assert_eq!(
            unprivileged_role(&provider(true, false, "bogus")),
            RoleType::User
        );
    }
}
