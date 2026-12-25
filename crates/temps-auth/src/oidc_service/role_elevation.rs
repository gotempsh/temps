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
    sea_query::OnConflict, ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait,
    EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use temps_entities::types::RoleType;
use temps_entities::{oidc_providers, roles, sso_role_elevations, user_roles, users};
use uuid::Uuid;

use super::OidcService;
use crate::oidc_errors::OidcError;
use crate::user_service::{another_active_admin, owner_fingerprint};
use temps_core::Clearance;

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

/// What a sign-in's role sync did beyond the sync itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct AppliedSsoRole {
    /// The privileged role it left for an administrator to confirm.
    pub pending: Option<PendingElevation>,
    /// The role the claims resolved to, when the sync did not apply it
    /// because it would have removed the last active administrator.
    pub last_admin_kept: Option<RoleType>,
    /// The role it gave the account, when the account did not hold it.
    pub granted: Option<RoleType>,
    /// The roles it took away from the account.
    pub removed: Vec<RoleType>,
}

impl AppliedSsoRole {
    /// Log what a committed sign-in left behind, if anything.
    pub(super) fn log(&self, provider_id: i32, user_id: i32) {
        if let Some(request) = &self.pending {
            tracing::warn!(
                target: "temps_auth::oidc",
                provider_id,
                user_id,
                requested_role = request.requested_role.as_str(),
                granted_role = request.granted_role.as_str(),
                "SSO sign-in asked for a privileged role; it waits for an administrator's confirmation"
            );
        }
        if let Some(claimed) = &self.last_admin_kept {
            tracing::warn!(
                target: "temps_auth::oidc",
                provider_id,
                user_id,
                claimed_role = claimed.as_str(),
                "SSO sign-in no longer claims the admin role, but this is the last active administrator; the role was kept"
            );
        }
    }
}

/// One open request, as an administrator reviews it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleElevationView {
    pub user_id: i32,
    /// Names this request when deciding it.
    pub request_id: Uuid,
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
    /// Sessions ended because the decision granted a role the user did not
    /// hold (always 0 for a dismissal).
    pub sessions_revoked: u64,
}

/// Bring `user_id`'s roles in line with what a sign-in through
/// `provider` resolved to, withholding a privileged role that needs an
/// administrator. Returns what it did beyond the sync.
///
/// The role sync replaces every role the claims manage (`admin`, `user`)
/// with the granted one, as it always has; roles outside that set are
/// left alone. The exception is the last active administrator, who keeps
/// that role whatever the claims say: with nobody left to confirm a request
/// or assign a role, one changed group at the provider would lock everyone
/// out of administering the instance.
///
/// A request for what is already waiting (same provider, same roles) keeps
/// its id, so an administrator reading it can still decide it after the
/// user signs in again; anything else is a new request with a new id.
///
/// Runs in the caller's transaction, under the user's row lock (taken
/// here, if the caller does not hold it already), the lock
/// [`OidcService::confirm_role_elevation`] takes: the roles are read,
/// changed and the request recorded or withdrawn together, so a
/// confirmation and a sign-in racing it end as one of them ran first. A
/// confirmation can never grant a request this sign-in withdrew. The
/// sign-in commits it with the identity it resolved, so a failure leaves
/// neither (and no link without its audit record).
pub(super) async fn apply_sso_role_on<C: ConnectionTrait>(
    txn: &C,
    provider: &oidc_providers::Model,
    user_id: i32,
    claimed: RoleType,
) -> Result<AppliedSsoRole, OidcError> {
    users::Entity::find_by_id(user_id)
        .lock_exclusive()
        .one(txn)
        .await?
        .ok_or(OidcError::UserNotFound { user_id })?;
    let held_role_ids: Vec<i32> = user_roles::Entity::find()
        .filter(user_roles::Column::UserId.eq(user_id))
        .all(txn)
        .await?
        .into_iter()
        .map(|row| row.role_id)
        .collect();
    let held_roles = roles::Entity::find()
        .filter(roles::Column::Id.is_in(held_role_ids))
        .all(txn)
        .await?;
    let holds = |role: &RoleType| held_roles.iter().any(|r| r.name == role.as_str());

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

    if granted != RoleType::Admin
        && holds(&RoleType::Admin)
        && !another_active_admin(txn, user_id).await?
    {
        // Nothing waits either: the user holds the only privileged role
        // there is to ask for.
        withdraw_role_request(txn, user_id).await?;
        return Ok(AppliedSsoRole {
            last_admin_kept: Some(granted),
            ..Default::default()
        });
    }

    // The roles the claims manage that the sign-in does not grant.
    let (removed_ids, removed): (Vec<i32>, Vec<RoleType>) = held_roles
        .iter()
        .filter_map(|role| Some((role.id, RoleType::from_str(&role.name).ok()?)))
        .filter(|(_, held)| *held != granted)
        .unzip();
    if !removed.is_empty() {
        user_roles::Entity::delete_many()
            .filter(user_roles::Column::UserId.eq(user_id))
            .filter(user_roles::Column::RoleId.is_in(removed_ids))
            .exec(txn)
            .await?;
        // Losing a role can take away the permission a Temps-login
        // ingress grant was minted on, as `remove_role_from_user` does.
        crate::ingress_grants::revoke_for_user(txn, user_id).await?;
    }
    let newly_granted = !holds(&granted);
    if newly_granted {
        let role = roles::Entity::find()
            .filter(roles::Column::Name.eq(granted.as_str()))
            .one(txn)
            .await?
            .ok_or_else(|| OidcError::InvalidRole {
                role: granted.as_str().to_string(),
            })?;
        let now = Utc::now();
        user_roles::ActiveModel {
            user_id: Set(user_id),
            role_id: Set(role.id),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(txn)
        .await?;
    }

    match &pending {
        Some(request) => {
            let (requested_role, granted_role) = (
                request.requested_role.as_str(),
                request.granted_role.as_str(),
            );
            let request_id = sso_role_elevations::Entity::find_by_id(user_id)
                .one(txn)
                .await?
                .filter(|open| {
                    open.provider_id == provider.id
                        && open.requested_role == requested_role
                        && open.granted_role == granted_role
                })
                .map_or_else(Uuid::new_v4, |open| open.request_id);
            sso_role_elevations::Entity::insert(sso_role_elevations::ActiveModel {
                user_id: Set(user_id),
                request_id: Set(request_id),
                provider_id: Set(provider.id),
                requested_role: Set(requested_role.to_string()),
                granted_role: Set(granted_role.to_string()),
                requested_at: Set(Utc::now()),
            })
            .on_conflict(
                OnConflict::column(sso_role_elevations::Column::UserId)
                    .update_columns([
                        sso_role_elevations::Column::RequestId,
                        sso_role_elevations::Column::ProviderId,
                        sso_role_elevations::Column::RequestedRole,
                        sso_role_elevations::Column::GrantedRole,
                        sso_role_elevations::Column::RequestedAt,
                    ])
                    .to_owned(),
            )
            .exec(txn)
            .await?;
        }
        // The sign-in no longer asks for a role it does not grant: a
        // request left from an earlier sign-in is stale.
        None => {
            withdraw_role_request(txn, user_id).await?;
        }
    }
    Ok(AppliedSsoRole {
        pending,
        last_admin_kept: None,
        granted: newly_granted.then_some(granted),
        removed,
    })
}

/// Close `user_id`'s open request without a decision, because what it stood
/// on is gone: the identity that asked was unlinked, the user was signed out
/// by an administrator or deleted, or a sign-in no longer asks. Selected by
/// the user's primary key; the caller holds the user's row lock. Returns
/// whether one was open.
pub(crate) async fn withdraw_role_request<C: ConnectionTrait>(
    txn: &C,
    user_id: i32,
) -> Result<bool, sea_orm::DbErr> {
    Ok(sso_role_elevations::Entity::delete_by_id(user_id)
        .exec(txn)
        .await?
        .rows_affected
        > 0)
}

impl OidcService {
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
                    request_id: row.request_id,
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

    /// `user_id`, their open request `request_id` and the provider that asked,
    /// as an approver reads them before the role is confirmed.
    pub(crate) async fn role_elevation(
        &self,
        user_id: i32,
        request_id: Uuid,
    ) -> Result<
        (
            users::Model,
            sso_role_elevations::Model,
            oidc_providers::Model,
        ),
        OidcError,
    > {
        let user = users::Entity::find_by_id(user_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(OidcError::UserNotFound { user_id })?;
        let request = sso_role_elevations::Entity::find_by_id(user_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(OidcError::RoleElevationNotFound { user_id })?;
        if request.request_id != request_id {
            return Err(OidcError::RoleElevationReplaced {
                user_id,
                request_id,
            });
        }
        let provider = self.get_provider(request.provider_id).await?;
        Ok((user, request, provider))
    }

    /// Grant the role `user_id`'s open request `request_id` asks for and
    /// close it.
    ///
    /// Confirming leaves the user with exactly the requested role: every
    /// other role is removed, including roles outside the set the SSO role
    /// sync manages (which a sign-in leaves alone). The administrator
    /// confirms one role, so the account keeps none the confirmation did not
    /// show.
    ///
    /// The decision is for the request the administrator saw: one a later
    /// sign-in replaced it with is refused
    /// ([`OidcError::RoleElevationReplaced`]) and stays open.
    ///
    /// One transaction under the provider's shared lock and the user's
    /// exclusive one, in that order. Disabling, re-pointing or deleting the
    /// provider takes the first exclusively and withdraws its requests, so
    /// it either ran first, and there is nothing left to confirm, or runs
    /// after a confirmation that was made while the provider was still in
    /// use. [`apply_sso_role_on`] takes the second: a sign-in racing this
    /// either recorded or withdrew the request first or runs after and syncs
    /// the roles from the confirmed state.
    ///
    /// `clearance` is what the second-person gate answered, confirmed under
    /// the user's lock: an approval given for one person's account does not
    /// make an administrator of whoever it belongs to by now.
    pub async fn confirm_role_elevation(
        &self,
        user_id: i32,
        request_id: Uuid,
        clearance: &Clearance,
    ) -> Result<ResolvedElevation, OidcError> {
        let txn = self.db.begin().await?;
        // Which provider to lock, read before any lock. A request keeps its
        // provider for as long as it keeps its id, so if this is out of date
        // the check under the locks refuses.
        let asked_by = sso_role_elevations::Entity::find_by_id(user_id)
            .one(&txn)
            .await?
            .map(|request| request.provider_id);
        if let Some(provider_id) = asked_by {
            let provider = oidc_providers::Entity::find_by_id(provider_id)
                .lock_shared()
                .one(&txn)
                .await?;
            if provider.is_some_and(|provider| !provider.enabled) {
                return Err(OidcError::RoleElevationProviderDisabled {
                    user_id,
                    provider_id,
                });
            }
        }
        let (user, request) = open_request(&txn, user_id, request_id).await?;
        if user.deleted_at.is_some() {
            return Err(OidcError::UserDeleted { user_id });
        }
        temps_entities::approval_settings::confirm::<_, OidcError>(clearance, &txn, || {
            owner_fingerprint(&user)
        })
        .await?;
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
        let removed = user_roles::Entity::delete_many()
            .filter(user_roles::Column::UserId.eq(user_id))
            .filter(user_roles::Column::RoleId.ne(role.id))
            .exec(&txn)
            .await?
            .rows_affected;
        // A privileged role newly granted ends the user's sessions (and with
        // them their ingress login grants). Their sessions were issued
        // without it, through sign-in requirements for a user without it:
        // with `require_mfa_for_admins` on, an unenrolled user signs in
        // without a second factor, and without this that same session would
        // carry the new role. The next sign-in is held to the requirements
        // for the role.
        let sessions_revoked = if held == 0 {
            crate::user_service::revoke_sessions_except(&txn, user_id, None)
                .await?
                .sessions
        } else {
            if removed > 0 {
                // As `remove_role_from_user`: a role taken away can take the
                // permission an ingress login grant was minted on with it.
                crate::ingress_grants::revoke_for_user(&txn, user_id).await?;
            }
            0
        };
        sso_role_elevations::Entity::delete_by_id(user_id)
            .exec(&txn)
            .await?;
        txn.commit().await?;
        tracing::info!(
            target: "temps_auth::oidc",
            user_id,
            provider_id = request.provider_id,
            role = %request.requested_role,
            sessions_revoked,
            "SSO role elevation confirmed"
        );
        Ok(ResolvedElevation {
            user,
            provider_id: request.provider_id,
            requested_role: request.requested_role,
            sessions_revoked,
        })
    }

    /// Close `user_id`'s open request `request_id` without granting it. The
    /// user's next sign-in records a new one if its claims still ask for the
    /// role. Like [`Self::confirm_role_elevation`], it decides only the
    /// request the administrator saw.
    pub async fn dismiss_role_elevation(
        &self,
        user_id: i32,
        request_id: Uuid,
    ) -> Result<ResolvedElevation, OidcError> {
        let txn = self.db.begin().await?;
        let (user, request) = open_request(&txn, user_id, request_id).await?;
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
            sessions_revoked: 0,
        })
    }
}

/// The user and their open request, under the user's row lock, when that
/// request is still `request_id`.
async fn open_request<C: ConnectionTrait>(
    txn: &C,
    user_id: i32,
    request_id: Uuid,
) -> Result<(users::Model, sso_role_elevations::Model), OidcError> {
    let user = users::Entity::find_by_id(user_id)
        .lock_exclusive()
        .one(txn)
        .await?
        .ok_or(OidcError::UserNotFound { user_id })?;
    let request = sso_role_elevations::Entity::find_by_id(user_id)
        .one(txn)
        .await?
        .ok_or(OidcError::RoleElevationNotFound { user_id })?;
    if request.request_id != request_id {
        return Err(OidcError::RoleElevationReplaced {
            user_id,
            request_id,
        });
    }
    Ok((user, request))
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
