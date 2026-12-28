// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Editing a provider, and what an edit ends.
//!
//! A bound identity is a `sub` value, and a `sub` only means something to the
//! party that issued it. Two edits therefore take back what the provider has
//! vouched for so far:
//!
//! - **Disabling it** ends the sessions, challenges and pending role
//!   requests it is responsible for. The identities stay: enabling it again
//!   means the same people sign in again.
//! - **Pointing it at other people** ([`vouches_for_same_people`]) ends the
//!   same things and also removes every identity bound at it: a subject the
//!   new issuer assigns may be anybody's, and must not sign in as whoever
//!   had it at the old one.
//!
//! Which edits point it at other people:
//!
//! - `issuer_url`: yes, the tenant or realm included, since it is part of
//!   the URL. OpenID Connect identifies a user by `(iss, sub)`. A difference
//!   that names the same issuer (letter case of the host, the default port, a
//!   trailing slash) is not a change.
//! - `client_id`: only where the issuer gives each application its own
//!   subjects ([`subjects_are_per_client`]). Elsewhere the same issuer keeps
//!   the same subject for the same person, so the links stay right, and
//!   dropping them would make everyone link by email again for nothing.
//! - `client_secret`, `scopes`: they authenticate Temps and select claims.
//! - `group_claim`, `role_claim`, `default_role`, role mappings: they decide
//!   which role a person gets, not who the person is.
//! - `jit_provisioning`, `trust_idp_email`, `confirm_privileged_roles`: they
//!   decide what a sign-in that has no link yet may do.
//! - `name`, `template`: labels.
//!
//! Every one of these except the labels decides who can sign in or with what
//! role, so changing one takes `users:manage`, as creating the account
//! directly would ([`ProviderEditAuthority`]).
//!
//! Locks: an edit holds the provider row exclusively for its whole
//! transaction. A sign-in ([`lock_verified_provider`]), an MFA completion and
//! a role confirmation hold it shared, before any user row, so each runs
//! wholly before the edit (which then ends what it left) or after it (and
//! finds the provider changed).

use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait, TransactionTrait,
};
use temps_entities::types::RoleType;
use temps_entities::{
    oidc_providers, roles, sso_role_elevations, user_oidc_identities, user_roles,
    user_sso_link_permits, users,
};

use super::{
    normalize_claim_name, normalize_issuer_url, normalize_scopes, normalize_template,
    parse_sso_role, provider_fingerprint, OidcService,
};
use crate::auth_service::get_settings_on;
use crate::oidc_errors::OidcError;
use crate::oidc_types::UpdateOidcProviderRequest;
use crate::user_service::{lock_admin_removals, PRIVILEGED_ROLE_NAMES};
use temps_core::Clearance;

/// What the caller of [`OidcService::update_provider`] may change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderEditAuthority {
    /// Everything: the caller holds `users:manage`.
    SignInRules,
    /// Labels, and turning the provider off: the caller holds
    /// `settings:write` only.
    LabelsOnly,
}

/// What an edit took back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProviderAccessEnded {
    /// Identities no longer bound: those users link again at their next
    /// sign-in through the provider.
    pub identities_unlinked: u64,
    /// Role requests that were waiting for an administrator.
    pub role_requests_withdrawn: u64,
    /// Console sessions, pending sign-in challenges included.
    pub sessions_revoked: u64,
}

/// A saved edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderUpdate {
    pub provider: oidc_providers::Model,
    pub ended: ProviderAccessEnded,
}

/// The issuer `issuer_url` names, for comparison only: discovery needs the
/// URL exactly as the provider publishes it. The scheme stays significant:
/// `http` and `https` are not the same party to an attacker on the network.
fn issuer_key(issuer_url: &str) -> String {
    match openidconnect::url::Url::parse(issuer_url.trim()) {
        Ok(url) => {
            let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
            format!(
                "{}{}{query}",
                url.origin().ascii_serialization(),
                url.path().trim_end_matches('/')
            )
        }
        Err(_) => issuer_url.trim().trim_end_matches('/').to_string(),
    }
}

/// Whether the issuer gives each application its own subject for the same
/// person. Microsoft Entra ID does: its `sub` is unique to the application
/// ID, so after a client ID change no bound subject can appear again, and
/// every linked user would be refused as a different identity.
fn subjects_are_per_client(issuer_url: &str) -> bool {
    const PER_APPLICATION: &[&str] = &[
        "login.microsoftonline.com",
        "login.microsoftonline.us",
        "login.partner.microsoftonline.cn",
        "sts.windows.net",
    ];
    openidconnect::url::Url::parse(issuer_url.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| PER_APPLICATION.contains(&host.as_str()))
}

/// Whether a subject bound at `before` names the same person at `after`.
pub(super) fn vouches_for_same_people(
    before: &oidc_providers::Model,
    after: &oidc_providers::Model,
) -> bool {
    issuer_key(&before.issuer_url) == issuer_key(&after.issuer_url)
        && (!subjects_are_per_client(&after.issuer_url)
            || before
                .client_id
                .trim()
                .eq_ignore_ascii_case(after.client_id.trim()))
}

/// The fields changed between `before` and `after` that decide who can sign
/// in or with what role. Turning a provider off is not one: it only takes
/// access away.
fn sign_in_rules_changed(
    before: &oidc_providers::Model,
    after: &oidc_providers::Model,
) -> Vec<&'static str> {
    [
        ("issuer_url", before.issuer_url != after.issuer_url),
        ("client_id", before.client_id != after.client_id),
        // Encrypted with a fresh nonce, so a new secret always differs.
        (
            "client_secret",
            before.client_secret_encrypted != after.client_secret_encrypted,
        ),
        ("scopes", before.scopes != after.scopes),
        (
            "jit_provisioning",
            before.jit_provisioning != after.jit_provisioning,
        ),
        ("enabled", !before.enabled && after.enabled),
        ("group_claim", before.group_claim != after.group_claim),
        ("role_claim", before.role_claim != after.role_claim),
        ("default_role", before.default_role != after.default_role),
        (
            "trust_idp_email",
            before.trust_idp_email != after.trust_idp_email,
        ),
        (
            "confirm_privileged_roles",
            before.confirm_privileged_roles != after.confirm_privileged_roles,
        ),
    ]
    .into_iter()
    .filter_map(|(field, changed)| changed.then_some(field))
    .collect()
}

/// Whether `before` and `after` decide alike about the same token: who may be
/// linked or provisioned, and with what role.
fn judges_sign_ins_alike(before: &oidc_providers::Model, after: &oidc_providers::Model) -> bool {
    before.jit_provisioning == after.jit_provisioning
        && before.trust_idp_email == after.trust_idp_email
        && before.confirm_privileged_roles == after.confirm_privileged_roles
        && before.admin_only_role_required == after.admin_only_role_required
        && before.default_role == after.default_role
        && before.role_claim == after.role_claim
        && before.group_claim == after.group_claim
}

/// Lock the provider a sign-in was verified against, shared, and return the
/// row as it is now. Refused when it was removed or disabled since, now
/// vouches for other people (the identity in hand was asserted by a party the
/// provider no longer stands for), or has other rules than the ones this
/// sign-in was judged by before the lock: starting again applies them.
///
/// Taken before any user row, the order every path that locks both uses.
pub(super) async fn lock_verified_provider<C: ConnectionTrait>(
    txn: &C,
    verified: &oidc_providers::Model,
) -> Result<oidc_providers::Model, OidcError> {
    oidc_providers::Entity::find_by_id(verified.id)
        .lock_shared()
        .one(txn)
        .await?
        .filter(|current| {
            current.enabled
                && vouches_for_same_people(verified, current)
                && judges_sign_ins_alike(verified, current)
        })
        .ok_or(OidcError::ProviderRevokedDuringLogin {
            provider_id: verified.id,
        })
}

/// Lock every user the provider signs in, or only those it knows by one of
/// `subjects`, in id order, and return their ids.
/// Everything that ends one user's access locks that user and then deletes
/// their sessions and role request; doing the same here first means the two
/// queue instead of each holding a row the other needs.
pub(super) async fn lock_provider_users<C: ConnectionTrait>(
    txn: &C,
    provider_id: i32,
    subjects: Option<&[String]>,
) -> Result<Vec<i32>, sea_orm::DbErr> {
    users::Entity::find()
        .select_only()
        .column(users::Column::Id)
        .filter(provider_users(provider_id, subjects))
        .order_by_asc(users::Column::Id)
        .lock_exclusive()
        .into_tuple::<i32>()
        .all(txn)
        .await
}

/// The users `provider_id` signs in: those with an identity bound there, and
/// those whose last sign-in there only `users` records. With `subjects`, only
/// those the provider knows by one of them.
pub(crate) fn provider_users(provider_id: i32, subjects: Option<&[String]>) -> Condition {
    let mut last_used = Condition::all().add(users::Column::OidcProviderId.eq(provider_id));
    if let Some(subjects) = subjects {
        last_used = last_used.add(users::Column::OidcSubject.is_in(subjects));
    }
    Condition::any()
        .add(last_used)
        .add(users::Column::Id.in_subquery(linked_user_ids(provider_id, subjects)))
}

/// The users with an identity bound at `provider_id`, or only those bound by
/// one of `subjects`.
fn linked_user_ids(
    provider_id: i32,
    subjects: Option<&[String]>,
) -> sea_orm::sea_query::SelectStatement {
    let mut linked = user_oidc_identities::Entity::find()
        .select_only()
        .column(user_oidc_identities::Column::UserId)
        .filter(user_oidc_identities::Column::ProviderId.eq(provider_id));
    if let Some(subjects) = subjects {
        linked = linked.filter(user_oidc_identities::Column::Subject.is_in(subjects));
    }
    linked.into_query()
}

/// The users holding any of `role_names`.
fn holders_of(role_names: &[&str]) -> sea_orm::sea_query::SelectStatement {
    let role_ids = roles::Entity::find()
        .select_only()
        .column(roles::Column::Id)
        .filter(roles::Column::Name.is_in(role_names.iter().copied()))
        .into_query();
    user_roles::Entity::find()
        .select_only()
        .column(user_roles::Column::UserId)
        .filter(user_roles::Column::RoleId.in_subquery(role_ids))
        .into_query()
}

/// Whether an active administrator has a way to sign in that does not go
/// through `provider_id`: a password the sign-in rules accept, or an identity
/// at another enabled provider. With none, an edit that unbinds everybody at
/// a provider that holds admin accounts for confirmation leaves nobody to
/// allow a link: every way to do that needs an administrator signed in.
///
/// Takes [`lock_admin_removals`] first, so the administrator found stays one
/// until the transaction ends.
async fn an_admin_signs_in_without<C: ConnectionTrait>(
    txn: &C,
    provider_id: i32,
) -> Result<bool, sea_orm::DbErr> {
    lock_admin_removals(txn).await?;
    let other_providers = || {
        oidc_providers::Entity::find()
            .select_only()
            .column(oidc_providers::Column::Id)
            .filter(oidc_providers::Column::Id.ne(provider_id))
            .filter(oidc_providers::Column::Enabled.eq(true))
            .into_query()
    };
    let bound_elsewhere = user_oidc_identities::Entity::find()
        .select_only()
        .column(user_oidc_identities::Column::UserId)
        .filter(user_oidc_identities::Column::ProviderId.in_subquery(other_providers()))
        .into_query();
    let mut password = Condition::all().add(users::Column::PasswordHash.is_not_null());
    if get_settings_on(txn).await?.require_mfa_for_admins {
        // Without a factor the password alone is refused.
        password = password.add(users::Column::MfaEnabled.eq(true));
    }
    let admins = users::Entity::find()
        .filter(users::Column::DeletedAt.is_null())
        .filter(users::Column::Id.in_subquery(holders_of(&[RoleType::Admin.as_str()])))
        .filter(
            Condition::any()
                .add(password)
                .add(users::Column::Id.in_subquery(bound_elsewhere))
                .add(users::Column::OidcProviderId.in_subquery(other_providers())),
        )
        .count(txn)
        .await?;
    Ok(admins > 0)
}

/// End everything `provider_id` is responsible for: sign-ins in progress,
/// sessions and challenges, ingress login grants, and role requests waiting
/// for an administrator. Bound identities stay. The caller holds the provider
/// row exclusively.
pub(super) async fn end_provider_access<C: ConnectionTrait>(
    txn: &C,
    provider_id: i32,
) -> Result<ProviderAccessEnded, OidcError> {
    let users = lock_provider_users(txn, provider_id, None).await?;
    OidcService::purge_provider_login_states(txn, provider_id).await?;
    let sessions_revoked = OidcService::revoke_sessions_for_provider(txn, provider_id).await?;
    // A grant does not record which provider's session it came from, so
    // everyone linked here loses theirs, also when their last sign-in was at
    // another provider. Whoever still has access signs in again.
    crate::ingress_grants::revoke_for_users(txn, &users).await?;
    let role_requests_withdrawn = sso_role_elevations::Entity::delete_many()
        .filter(sso_role_elevations::Column::ProviderId.eq(provider_id))
        .exec(txn)
        .await?
        .rows_affected;
    Ok(ProviderAccessEnded {
        identities_unlinked: 0,
        role_requests_withdrawn,
        sessions_revoked,
    })
}

/// [`end_provider_access`], and unbind every identity at the provider. The
/// copy on `users` goes too: a sign-in adopts it when there is no binding.
pub(super) async fn unlink_provider<C: ConnectionTrait>(
    txn: &C,
    provider_id: i32,
) -> Result<ProviderAccessEnded, OidcError> {
    // First: which sessions and grants end depends on the links.
    let mut ended = end_provider_access(txn, provider_id).await?;
    ended.identities_unlinked = user_oidc_identities::Entity::delete_many()
        .filter(user_oidc_identities::Column::ProviderId.eq(provider_id))
        .exec(txn)
        .await?
        .rows_affected;
    // Allowed for the people the provider vouched for before.
    user_sso_link_permits::Entity::delete_many()
        .filter(user_sso_link_permits::Column::ProviderId.eq(provider_id))
        .exec(txn)
        .await?;
    users::Entity::update_many()
        .col_expr(users::Column::OidcProviderId, Expr::value(None::<i32>))
        .col_expr(users::Column::OidcSubject, Expr::value(None::<String>))
        .filter(users::Column::OidcProviderId.eq(provider_id))
        .exec(txn)
        .await?;
    Ok(ended)
}

/// SECURITY: an edit that decides who can sign in or with what role needs
/// [`ProviderEditAuthority::SignInRules`].
fn refuse_beyond_authority(
    before: &oidc_providers::Model,
    after: &oidc_providers::Model,
    authority: ProviderEditAuthority,
) -> Result<(), OidcError> {
    let rules = sign_in_rules_changed(before, after);
    if authority == ProviderEditAuthority::LabelsOnly && !rules.is_empty() {
        return Err(OidcError::ProviderEditNeedsUsersManage {
            provider_id: before.id,
            fields: rules.join(", "),
        });
    }
    Ok(())
}

/// Refuse an edit after which `after` vouches for other people when it would
/// leave no administrator able to sign in, or unlinks `linked_users` that the
/// request did not accept.
async fn refuse_unlinking<C: ConnectionTrait>(
    conn: &C,
    after: &oidc_providers::Model,
    linked_users: u64,
    unlink_accepted: bool,
) -> Result<(), OidcError> {
    let provider_id = after.id;
    let held_admins = if after.confirm_privileged_roles {
        users::Entity::find()
            .filter(provider_users(provider_id, None))
            .filter(users::Column::DeletedAt.is_null())
            .filter(users::Column::Id.in_subquery(holders_of(&PRIVILEGED_ROLE_NAMES)))
            .count(conn)
            .await?
    } else {
        0
    };
    if held_admins > 0 && !an_admin_signs_in_without(conn, provider_id).await? {
        return Err(OidcError::ProviderEditLocksOutAdmins { provider_id });
    }
    if linked_users > 0 && !unlink_accepted {
        return Err(OidcError::ProviderEditUnlinksUsers {
            provider_id,
            linked_users,
            held_admins,
        });
    }
    Ok(())
}

impl OidcService {
    /// Save an edit and end what it takes back, in one transaction holding
    /// the provider row exclusively: a sign-in or a role confirmation racing
    /// it either finished first, and is undone here, or sees the edit.
    ///
    /// `clearance` is what the second-person gate answered, confirmed on the
    /// locked row: an approved edit is refused when the provider is not the
    /// one the approver read about, so it never undoes a change made since,
    /// above all a disable; one nobody was asked about is refused when
    /// approvals are on by now.
    pub async fn update_provider(
        &self,
        provider_id: i32,
        request: UpdateOidcProviderRequest,
        authority: ProviderEditAuthority,
        clearance: &Clearance,
    ) -> Result<ProviderUpdate, OidcError> {
        let txn = self.db.begin().await?;
        let before = oidc_providers::Entity::find_by_id(provider_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(OidcError::ProviderNotFound { provider_id })?;
        // ADR-045 §4: the Cloud-managed console-access provider's credentials
        // are rotated by Cloud's own provisioning path
        // (`ConsoleOidcConfig`/`upsert_managed_cloud_provider`), not by an
        // operator editing this row by hand — mirrors
        // `s3_sources.managed_by_cloud`'s edit guard in `temps-backup`.
        if before.managed_by_cloud {
            return Err(OidcError::ManagedByCloudEdit {
                provider_id: before.id,
                name: before.name,
            });
        }

        let unlink_accepted = request.unlink_users == Some(true);
        let after = self.apply_edit(&before, request)?;
        if after.issuer_url != before.issuer_url {
            // SECURITY: same guard as `create_provider` -- an ordinary
            // provider's issuer must never be edited to shadow the
            // Cloud-managed provider's issuer either.
            Self::assert_issuer_not_shadowing_managed_cloud_provider(&txn, &after.issuer_url)
                .await?;
        }
        // Decided on the locked row, so what counts as a change is what this
        // edit really changes, whatever the client sent along.
        refuse_beyond_authority(&before, &after, authority)?;

        let ended = if !vouches_for_same_people(&before, &after) {
            // Counted under the exclusive lock, which every sign-in that
            // links an identity takes shared: nobody links in between. The
            // users' own locks come before the one on the admin role, the
            // order every path that takes an administrator away uses.
            let linked_users = lock_provider_users(&txn, provider_id, None).await?.len() as u64;
            refuse_unlinking(&txn, &after, linked_users, unlink_accepted).await?;
            unlink_provider(&txn, provider_id).await?
        } else if before.enabled && !after.enabled {
            // An administrator disabling a provider in an incident expects
            // the people it signed in to lose access right away, not at
            // session-cookie expiry.
            end_provider_access(&txn, provider_id).await?
        } else {
            ProviderAccessEnded::default()
        };
        temps_entities::approval_settings::confirm::<_, OidcError>(clearance, &txn, || {
            provider_fingerprint(&before)
        })
        .await?;
        let active: oidc_providers::ActiveModel = after.into();
        let provider = active.reset_all().update(&txn).await?;
        txn.commit().await?;
        self.invalidate_discovery(provider_id).await;

        if ended != ProviderAccessEnded::default() {
            tracing::info!(
                target: "temps_auth::oidc",
                provider_id,
                identities_unlinked = ended.identities_unlinked,
                role_requests_withdrawn = ended.role_requests_withdrawn,
                sessions_revoked = ended.sessions_revoked,
                "The edit of an OIDC provider ended access it had given"
            );
        }
        Ok(ProviderUpdate { provider, ended })
    }

    /// Refuse now what [`Self::update_provider`] would refuse about this edit
    /// of `before`. An edit that waits for a second person is checked before
    /// it is recorded: otherwise whoever asked would never be told that it
    /// unlinks people, and the approver would approve a request that fails.
    /// The write checks everything again under its locks.
    pub async fn check_update(
        &self,
        before: &oidc_providers::Model,
        request: UpdateOidcProviderRequest,
        authority: ProviderEditAuthority,
    ) -> Result<(), OidcError> {
        if before.managed_by_cloud {
            return Err(OidcError::ManagedByCloudEdit {
                provider_id: before.id,
                name: before.name.clone(),
            });
        }
        let unlink_accepted = request.unlink_users == Some(true);
        let after = self.apply_edit(before, request)?;
        refuse_beyond_authority(before, &after, authority)?;
        let db = self.db.as_ref();
        if after.issuer_url != before.issuer_url {
            Self::assert_issuer_not_shadowing_managed_cloud_provider(db, &after.issuer_url).await?;
        }
        if !vouches_for_same_people(before, &after) {
            let linked_users = users::Entity::find()
                .filter(provider_users(before.id, None))
                .count(db)
                .await?;
            refuse_unlinking(db, &after, linked_users, unlink_accepted).await?;
        }
        Ok(())
    }

    /// `before` with `request` applied, normalized the way
    /// [`Self::create_provider`] normalizes.
    fn apply_edit(
        &self,
        before: &oidc_providers::Model,
        request: UpdateOidcProviderRequest,
    ) -> Result<oidc_providers::Model, OidcError> {
        let mut after = before.clone();
        if let Some(name) = request.name {
            after.name = name.trim().to_string();
        }
        if let Some(issuer_url) = request.issuer_url {
            after.issuer_url = normalize_issuer_url(&issuer_url)?;
        }
        if let Some(client_id) = request.client_id {
            after.client_id = client_id.trim().to_string();
        }
        if let Some(client_secret) = request.client_secret {
            after.client_secret_encrypted = self
                .encryption_service
                .encrypt_string_in(
                    "oidc_providers.client_secret_encrypted",
                    client_secret.expose(),
                )
                .map_err(|e| OidcError::DiscoveryFailed {
                    issuer: "local".into(),
                    reason: format!("failed to encrypt client secret: {e}"),
                })?;
        }
        if let Some(scopes) = request.scopes {
            // Mirror create_provider: a PATCH that sets scopes to "" or
            // whitespace gets the OIDC-minimum default instead of silently
            // persisting an empty string (which then makes start_login send
            // an empty scopes vector and breaks login on strict IdPs).
            after.scopes = normalize_scopes(&scopes);
        }
        if let Some(jit_provisioning) = request.jit_provisioning {
            after.jit_provisioning = jit_provisioning;
        }
        if let Some(enabled) = request.enabled {
            after.enabled = enabled;
        }
        if let Some(template) = request.template {
            after.template = normalize_template(&template);
        }
        if let Some(group_claim) = request.group_claim {
            after.group_claim = normalize_claim_name(&group_claim, "groups");
        }
        if let Some(role_claim) = request.role_claim {
            after.role_claim = normalize_claim_name(&role_claim, "roles");
        }
        if let Some(default_role) = request.default_role {
            after.default_role = parse_sso_role(&default_role)?.as_str().to_string();
        }
        if let Some(trust_idp_email) = request.trust_idp_email {
            after.trust_idp_email = trust_idp_email;
        }
        if let Some(confirm_privileged_roles) = request.confirm_privileged_roles {
            after.confirm_privileged_roles = confirm_privileged_roles;
        }
        Ok(after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(issuer_url: &str, client_id: &str) -> oidc_providers::Model {
        oidc_providers::Model {
            id: 1,
            name: "directory".into(),
            issuer_url: issuer_url.into(),
            client_id: client_id.into(),
            client_secret_encrypted: "sealed".into(),
            scopes: "openid email profile".into(),
            jit_provisioning: true,
            enabled: true,
            template: "generic".into(),
            group_claim: "groups".into(),
            role_claim: "roles".into(),
            default_role: "user".into(),
            trust_idp_email: false,
            managed_by_cloud: false,
            admin_only_role_required: false,
            confirm_privileged_roles: true,
            cloud_sessions_confirmed_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn a_cosmetic_issuer_change_vouches_for_the_same_people() {
        let before = provider("https://idp.example.test/realms/staff", "console");
        for same in [
            "https://idp.example.test/realms/staff",
            "https://idp.example.test/realms/staff/",
            "https://IDP.example.test/realms/staff",
            "https://idp.example.test:443/realms/staff",
            "  https://idp.example.test/realms/staff  ",
        ] {
            assert!(
                vouches_for_same_people(&before, &provider(same, "console")),
                "{same} names the same issuer"
            );
        }
    }

    #[test]
    fn another_issuer_tenant_or_realm_vouches_for_other_people() {
        let before = provider("https://idp.example.test/realms/staff", "console");
        for other in [
            "https://other.example.test/realms/staff",
            "https://idp.example.test/realms/customers",
            // Paths are case-sensitive.
            "https://idp.example.test/realms/Staff",
            "https://idp.example.test:8443/realms/staff",
            "http://idp.example.test/realms/staff",
            "https://idp.example.test/",
        ] {
            assert!(
                !vouches_for_same_people(&before, &provider(other, "console")),
                "{other} is another issuer"
            );
        }
    }

    /// The same issuer names a person by the same subject for every client,
    /// except where it scopes subjects to the application.
    #[test]
    fn a_client_id_change_matters_only_where_subjects_are_per_application() {
        let issuer = "https://idp.example.test";
        assert!(vouches_for_same_people(
            &provider(issuer, "console"),
            &provider(issuer, "console-v2")
        ));

        let entra = "https://login.microsoftonline.com/00000000-0000-0000-0000-00000000000a/v2.0";
        assert!(!vouches_for_same_people(
            &provider(entra, "00000000-0000-0000-0000-0000000000aa"),
            &provider(entra, "00000000-0000-0000-0000-0000000000bb")
        ));
        assert!(
            vouches_for_same_people(
                &provider(entra, "00000000-0000-0000-0000-0000000000aa"),
                &provider(entra, " 00000000-0000-0000-0000-0000000000AA ")
            ),
            "the same application ID in another case is not another application"
        );
    }

    /// Every field that decides who signs in or with what role is guarded,
    /// one at a time; labels and turning the provider off are not.
    #[test]
    fn every_sign_in_rule_is_a_guarded_change_and_labels_are_not() {
        let before = provider("https://idp.example.test", "console");
        type Edit = fn(&mut oidc_providers::Model);
        let rules: [(&str, Edit); 10] = [
            ("issuer_url", |p| p.issuer_url.push('x')),
            ("client_id", |p| p.client_id.push('x')),
            ("client_secret", |p| p.client_secret_encrypted.push('x')),
            ("scopes", |p| p.scopes.push_str(" groups")),
            ("jit_provisioning", |p| p.jit_provisioning = false),
            ("group_claim", |p| p.group_claim.push('x')),
            ("role_claim", |p| p.role_claim.push('x')),
            ("default_role", |p| p.default_role = "admin".into()),
            ("trust_idp_email", |p| p.trust_idp_email = true),
            ("confirm_privileged_roles", |p| {
                p.confirm_privileged_roles = false
            }),
        ];
        for (field, edit) in rules {
            let mut after = before.clone();
            edit(&mut after);
            assert_eq!(sign_in_rules_changed(&before, &after), vec![field]);
        }

        let mut labels = before.clone();
        labels.name = "Renamed".into();
        labels.template = "okta".into();
        assert!(sign_in_rules_changed(&before, &labels).is_empty());

        let mut off = before.clone();
        off.enabled = false;
        assert!(
            sign_in_rules_changed(&before, &off).is_empty(),
            "turning a provider off only takes access away"
        );
        assert_eq!(
            sign_in_rules_changed(&off, &before),
            vec!["enabled"],
            "turning it on lets people sign in"
        );
    }
}
