// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which account a single sign-on is for.
//!
//! An account is bound to the identity it signs in with: one subject per
//! provider, recorded in `user_oidc_identities`. [`OidcService::resolve_user`]
//! decides, for a verified ID token, which account that is:
//!
//! 1. **The subject is already bound**: that account signs in.
//! 2. **An account has the token's email and no identity at this provider**:
//!    the identity is linked to it, once. On a provider with
//!    `confirm_privileged_roles`, an account that holds a privileged role is
//!    not linked by a sign-in alone; see [`OidcError::PrivilegedLinkNotAllowed`].
//! 3. **An account has the token's email and another subject at this
//!    provider**: refused with [`OidcError::IdentityMismatch`]. Matching the
//!    email is what links an identity the first time; it never replaces one.
//! 4. **No account**: one is provisioned when the provider allows it.
//!
//! `users.oidc_provider_id` / `users.oidc_subject` keep the identity the user
//! signed in with last. Provider teardown and the Cloud session re-check read
//! that pair. One decision here does too: a pair with no binding was written
//! by a release that had no bindings (it can still run against the migrated
//! database until it is restarted, or after a rollback), and the migration
//! would have copied it, so the sign-in that presents it is bound then.
//!
//! Every transaction here locks the provider before the user
//! ([`super::provider_change`]).

use chrono::{Duration as ChronoDuration, Utc};
use openidconnect::core::CoreIdTokenClaims;
use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use temps_entities::{oidc_providers, user_oidc_identities, user_sso_link_permits, users};

use super::provider_change::lock_verified_provider;
use super::{
    claim_name_or_default, enforce_admin_only_role, evaluate_role, strict_string_claim,
    string_slice_claim, OidcService,
};
use crate::oidc_errors::OidcError;
use crate::user_service::owner_fingerprint;
use temps_core::Clearance;

/// How long a decision to let the next sign-in link an identity stays open.
/// Long enough to finish a sign-in started right after it, short enough that
/// a forgotten one does not leave the account linkable.
pub const SSO_LINK_PERMIT_MINUTES: i64 = 60;

/// A credential the single sign-on callback hands to the browser. Each one
/// is kept only while the provider is live and the identity that earned it
/// is still bound to the account; otherwise [`SignInCredential::discard`]
/// removes it before the cookie is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInCredential<'a> {
    /// A `sessions` row keyed by this token: a full session or a pending MFA
    /// challenge.
    Session(&'a str),
    /// The first-login password-change credential stored in
    /// `users.password_reset_token`, issued instead of a session to an
    /// account that still has a temporary password. It sets the account's
    /// password, so it is held to the same checks as a session.
    RequiredPasswordChange(&'a str),
}

impl SignInCredential<'_> {
    /// Remove this credential inside the caller's transaction. Selected by
    /// the credential's own stored value, which nobody else holds, so no
    /// other session or token is touched.
    pub(crate) async fn discard<C: ConnectionTrait>(self, conn: &C) -> Result<(), sea_orm::DbErr> {
        match self {
            SignInCredential::Session(token) => {
                temps_entities::sessions::Entity::delete_many()
                    .filter(
                        temps_entities::sessions::Column::SessionToken
                            .eq(crate::auth_service::stored_session_token(token)),
                    )
                    .exec(conn)
                    .await?;
            }
            SignInCredential::RequiredPasswordChange(token) => {
                let stored =
                    crate::auth_service::PasswordTokenPurpose::FirstLogin.stored_value(token);
                users::Entity::update_many()
                    .col_expr(
                        users::Column::PasswordResetToken,
                        Expr::value(Option::<String>::None),
                    )
                    .col_expr(
                        users::Column::PasswordResetExpires,
                        Expr::value(Option::<chrono::DateTime<Utc>>::None),
                    )
                    .filter(users::Column::PasswordResetToken.eq(stored))
                    .exec(conn)
                    .await?;
            }
        }
        Ok(())
    }

    /// Which kind of credential, for logs.
    pub(crate) fn kind(self) -> &'static str {
        match self {
            SignInCredential::Session(_) => "session",
            SignInCredential::RequiredPasswordChange(_) => "required password change",
        }
    }
}

/// How a sign-in reached its account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OidcResolution {
    /// The subject was already bound to the account.
    Returning,
    /// The identity was linked to an existing account matched by email.
    Linked {
        /// An open decision to allow a link was spent by this one.
        permit_used: bool,
        /// The link would have been refused without that decision: the
        /// account is privileged and the provider confirms such access.
        permit_required: bool,
    },
    /// The account was created for this identity.
    Provisioned,
}

pub struct OidcResolvedUser {
    pub user: users::Model,
    /// The `user_oidc_identities` row the sign-in resolved through. The
    /// credential it earns is kept only while this very row exists: a link
    /// removed and made again for the same subject is another row.
    pub identity_id: i32,
    pub resolution: OidcResolution,
    /// The role the claims resolved to, when applying it would have removed
    /// the last active administrator; that role was kept.
    pub last_admin_kept: Option<temps_entities::types::RoleType>,
    /// A privileged role the sign-in's claims asked for and did not grant,
    /// left for an administrator to confirm.
    pub pending_elevation: Option<super::role_elevation::PendingElevation>,
    /// The role this sign-in gave the account: the one a provisioned account
    /// was created with, or one an existing account did not hold.
    pub granted_role: Option<temps_entities::types::RoleType>,
    /// Roles this sign-in took away from an existing account.
    pub removed_roles: Vec<temps_entities::types::RoleType>,
}

/// What an administrator's reset of a user's single sign-on link did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsoLinkReset {
    pub user: users::Model,
    /// Identities that were bound to the user and no longer are.
    pub identities_removed: u64,
    /// The provider whose link was reset.
    pub provider_name: String,
    /// True when a role the user's sign-in had asked for was still waiting
    /// for an administrator, and was withdrawn.
    pub role_request_withdrawn: bool,
    /// Console sessions (full or pending) that ended with them.
    pub sessions_revoked: u64,
    /// Until when the user's next sign-in may link an identity again.
    pub link_allowed_until: chrono::DateTime<Utc>,
}

/// One identity a user signs in with. The subject is deliberately absent: it
/// identifies the person at the provider and no caller of this needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedIdentity {
    pub provider_id: i32,
    pub provider_name: String,
    pub linked_at: chrono::DateTime<Utc>,
}

/// A user's single sign-on link, as [`OidcService::sso_link_status`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsoLinkStatus {
    pub identities: Vec<LinkedIdentity>,
    /// The enabled providers that confirm privileged access and have no
    /// identity bound to this privileged account: a sign-in through one links
    /// only while a decision for that provider is open. Empty for an
    /// account without a privileged role.
    pub withheld: Vec<WithheldLink>,
}

/// A provider whose sign-in does not link to the account by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithheldLink {
    pub provider_id: i32,
    pub provider_name: String,
    /// Set while the next sign-in through it may link an identity.
    pub link_allowed_until: Option<chrono::DateTime<Utc>>,
}

impl OidcService {
    /// [`Self::resolve_verified_user`] against the provider as it is now.
    #[cfg(test)]
    pub async fn resolve_user(
        &self,
        provider_id: i32,
        claims: &CoreIdTokenClaims,
        raw_claims: &serde_json::Value,
    ) -> Result<OidcResolvedUser, OidcError> {
        let provider = self.get_provider(provider_id).await?;
        self.resolve_verified_user(&provider, claims, raw_claims)
            .await
    }

    /// The account a verified ID token signs in, linked or provisioned when
    /// the module's rules allow it, with its roles synced to the claims.
    ///
    /// `provider` is the row the token was verified against. If the provider
    /// was disabled, removed, pointed at another issuer or given other sign-in
    /// rules since, nothing is written and the sign-in is refused.
    pub async fn resolve_verified_user(
        &self,
        provider: &oidc_providers::Model,
        claims: &CoreIdTokenClaims,
        raw_claims: &serde_json::Value,
    ) -> Result<OidcResolvedUser, OidcError> {
        let provider_id = provider.id;
        // A persisted older managed row may still carry the former trust
        // exception until reconnect. Enforce this at use, before the bound
        // subject path, role mutation, linking or JIT provisioning.
        if provider.managed_by_cloud && claims.email_verified() != Some(true) {
            return Err(OidcError::EmailNotVerified {
                email: "<redacted>".into(),
            });
        }
        let mappings = self.load_role_mappings(provider_id).await?;
        let group_claim_name = claim_name_or_default(&provider.group_claim, "groups");
        // SECURITY (fixed post-audit): `admin_only_role_required` providers
        // extract their group/role claim strictly -- see
        // `strict_string_claim`'s doc comment for why an ordinary provider's
        // multi-value `groups` semantics must not apply to Cloud's
        // single-string `temps_cloud_instance_role` claim.
        let groups = if provider.admin_only_role_required {
            strict_string_claim(raw_claims, group_claim_name)
        } else {
            string_slice_claim(raw_claims, group_claim_name)
        };
        let role = evaluate_role(provider, &mappings, &groups, raw_claims);
        enforce_admin_only_role(provider_id, provider.admin_only_role_required, &role)?;

        let sub = claims.subject().as_str();
        let email = claims
            .email()
            .ok_or(OidcError::EmailClaimMissing)?
            .as_str()
            .trim()
            .to_lowercase();

        // The subject, not the email, is what identifies a returning user:
        // an email can be reassigned or edited at the provider, a subject
        // cannot.
        if let Some(user) = self.account_of_identity(provider_id, sub).await? {
            // Deleting an account does not free its identity: the same
            // person signing in again must not get a second account while
            // the first can still be restored.
            if user.deleted_at.is_some() {
                tracing::warn!(
                    target: "temps_auth::oidc",
                    provider_id,
                    user_id = user.id,
                    "Refusing OIDC sign-in: the account bound to this identity is deleted"
                );
                return Err(OidcError::LinkedAccountDeleted {
                    user_id: user.id,
                    provider_id,
                });
            }
            if let Some(resolved) = self
                .sign_in_known_identity(provider, user.id, sub, role.clone())
                .await?
            {
                return Ok(resolved);
            }
        }

        if let Some(user) = users::Entity::find()
            .filter(users::Column::Email.eq(email.clone()))
            .filter(users::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await?
        {
            // SECURITY: only link an IdP identity onto an existing
            // local account if the IdP asserts the email is verified.
            // Without this, an attacker who can sign up at a
            // configured IdP with `victim@example.com` (unverified)
            // could take over the victim's pre-existing Temps account
            // (password-based account) on first SSO login.
            // The OIDC spec's `email_verified` claim is exactly the
            // signal we need; if the IdP doesn't set it (or sets
            // false), refuse to link and fall through to the
            // not-provisioned path so the admin can resolve manually.
            //
            // `trust_idp_email` lets an admin opt out per-provider
            // when the IdP is corporate (admin-controlled
            // provisioning, no self-signup) and the gate is purely
            // noise — e.g. Okta Org AS, which doesn't emit
            // `email_verified` at all. We still warn-log every bypass
            // so it's visible in operations and reviewable from logs.
            if claims.email_verified() != Some(true) {
                if provider.trust_idp_email {
                    tracing::warn!(
                        target: "temps_auth::oidc::trust_bypass",
                        provider_id = provider_id,
                        email = %email,
                        sub = %sub,
                        "Linking OIDC identity without verified email (trust_idp_email=true)"
                    );
                } else {
                    tracing::warn!(
                        target: "temps_auth::oidc::abuse",
                        provider_id = provider_id,
                        email = %email,
                        sub = %sub,
                        "Refusing to link OIDC identity to existing account: email_verified is not true"
                    );
                    return Err(OidcError::EmailNotVerified { email });
                }
            }

            // Only mark the local user as email-verified when the IdP
            // actually asserted it. Under `trust_idp_email=true` we
            // accept the login without the claim, but we should not
            // silently elevate the user's verification state — leave
            // `email_verified` untouched so the DB still records the
            // truth as we observed it from the IdP.
            let idp_verified = claims.email_verified() == Some(true);
            return self
                .link_identity(provider, user.id, &email, sub, idp_verified, role)
                .await;
        }

        if !provider.jit_provisioning {
            return Err(OidcError::UserNotProvisioned { email });
        }

        // SECURITY: JIT-provisioning also requires a verified email.
        // The DB has a UNIQUE(email) constraint, so a JIT-created
        // unverified account would otherwise squat on an email the
        // real owner might later try to register or use for SSO. Same
        // attacker scenario as the link path above.
        //
        // `trust_idp_email` lets an admin opt out per-provider for
        // corporate IdPs — same rationale as the linking gate above.
        if claims.email_verified() != Some(true) {
            if provider.trust_idp_email {
                tracing::warn!(
                    target: "temps_auth::oidc::trust_bypass",
                    provider_id = provider_id,
                    email = %email,
                    sub = %sub,
                    "JIT-provisioning account without verified email (trust_idp_email=true)"
                );
            } else {
                tracing::warn!(
                    target: "temps_auth::oidc::abuse",
                    provider_id = provider_id,
                    email = %email,
                    sub = %sub,
                    "Refusing to JIT-provision account: email_verified is not true"
                );
                return Err(OidcError::EmailNotVerified { email });
            }
        }

        let display_name = claims
            .name()
            .and_then(|n| n.get(None))
            .map(|s| s.to_string())
            .unwrap_or_else(|| email.split('@').next().unwrap_or("user").to_string());

        // Same rule as the link path above: only flip
        // `email_verified` to true when the IdP actually asserted it.
        // Under `trust_idp_email=true` the gate is bypassed but the
        // local state should still reflect what the IdP said.
        let idp_verified = claims.email_verified() == Some(true);
        // The account, its identity and its role commit together, decided by
        // the provider as it is under the lock: an account that existed
        // before the lock would hold its first role whatever the provider
        // says by then, and stay behind if the sign-in is refused.
        let txn = self.db.begin().await?;
        let provider = lock_verified_provider(&txn, provider).await?;
        // A role that needs an administrator's confirmation is not granted
        // at creation either: the account starts with the unprivileged one
        // and `apply_sso_role_on` below records the request.
        let initial_role = if super::role_elevation::needs_confirmation(&provider, &role) {
            super::role_elevation::unprivileged_role(&provider)
        } else {
            role.clone()
        };
        let user = self
            .user_service
            .create_passwordless_user_on(&txn, display_name, email, initial_role.clone())
            .await
            .map_err(|e| OidcError::DiscoveryFailed {
                issuer: provider.issuer_url.clone(),
                reason: format!("JIT user creation failed: {e}"),
            })?;
        let identity_id = bind_identity(&txn, user.id, provider_id, sub).await?;
        let mut user = record_latest_identity(&txn, user, provider_id, sub).await?;
        if idp_verified && !user.email_verified {
            let mut active: users::ActiveModel = user.into();
            active.email_verified = Set(true);
            user = active.update(&txn).await?;
        }
        let applied =
            super::role_elevation::apply_sso_role_on(&txn, &provider, user.id, role).await?;
        txn.commit().await?;
        applied.log(provider_id, user.id);

        Ok(OidcResolvedUser {
            user,
            identity_id,
            resolution: OidcResolution::Provisioned,
            last_admin_kept: applied.last_admin_kept,
            pending_elevation: applied.pending,
            granted_role: Some(initial_role),
            removed_roles: applied.removed,
        })
    }

    /// The account `sub` at `provider_id` belongs to: the one it is bound to,
    /// or else the one whose last sign-in it was. Read without a lock, so
    /// [`Self::sign_in_known_identity`] decides again under one.
    async fn account_of_identity(
        &self,
        provider_id: i32,
        sub: &str,
    ) -> Result<Option<users::Model>, OidcError> {
        let bound = user_oidc_identities::Entity::find()
            .filter(user_oidc_identities::Column::ProviderId.eq(provider_id))
            .filter(user_oidc_identities::Column::Subject.eq(sub))
            .find_also_related(users::Entity)
            .one(self.db.as_ref())
            .await?;
        if let Some((_, Some(user))) = bound {
            return Ok(Some(user));
        }
        Ok(users::Entity::find()
            .filter(users::Column::OidcProviderId.eq(provider_id))
            .filter(users::Column::OidcSubject.eq(sub))
            .one(self.db.as_ref())
            .await?)
    }

    /// Sign `user_id` in with `sub`, an identity already known to be theirs.
    ///
    /// Under the provider's and the user's row locks (a link reset holds the
    /// user's, a provider edit the provider's) it is checked again before
    /// anything is written:
    /// - bound to this subject: signs in;
    /// - bound to no subject here, with `sub` as the user's last sign-in: a
    ///   release without bindings recorded it, so it is bound now, as the
    ///   migration would have;
    /// - bound to another subject here: `None`. The stale last sign-in says
    ///   nothing, and the caller goes on as for an unknown identity;
    /// - neither: the link was reset meanwhile, and the sign-in is refused.
    async fn sign_in_known_identity(
        &self,
        provider: &oidc_providers::Model,
        user_id: i32,
        sub: &str,
        role: temps_entities::types::RoleType,
    ) -> Result<Option<OidcResolvedUser>, OidcError> {
        let provider_id = provider.id;
        let txn = self.db.begin().await?;
        let provider = lock_verified_provider(&txn, provider).await?;
        let user = users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(OidcError::UserNotFound { user_id })?;
        let link_reset = OidcError::LinkResetDuringLogin {
            user_id,
            provider_id,
        };
        if user.deleted_at.is_some() {
            return Err(link_reset);
        }
        let bound = user_oidc_identities::Entity::find()
            .filter(user_oidc_identities::Column::UserId.eq(user_id))
            .filter(user_oidc_identities::Column::ProviderId.eq(provider_id))
            .one(&txn)
            .await?;
        let identity_id = match bound {
            Some(identity) if identity.subject == sub => identity.id,
            Some(_) => return Ok(None),
            None if user.oidc_provider_id == Some(provider_id)
                && user.oidc_subject.as_deref() == Some(sub) =>
            {
                tracing::info!(
                    target: "temps_auth::oidc",
                    provider_id,
                    user_id,
                    "Bound the identity an earlier release recorded as the user's last sign-in"
                );
                bind_identity(&txn, user_id, provider_id, sub).await?
            }
            None => return Err(link_reset),
        };
        let user = record_latest_identity(&txn, user, provider_id, sub).await?;
        let applied =
            super::role_elevation::apply_sso_role_on(&txn, &provider, user_id, role).await?;
        txn.commit().await?;
        applied.log(provider_id, user_id);
        Ok(Some(OidcResolvedUser {
            user,
            identity_id,
            resolution: OidcResolution::Returning,
            last_admin_kept: applied.last_admin_kept,
            pending_elevation: applied.pending,
            granted_role: applied.granted,
            removed_roles: applied.removed,
        }))
    }

    /// Bind `sub` at `provider` to the account `user_id`, which was matched
    /// by `email`.
    ///
    /// Everything runs under the user's exclusive row lock, so two sign-ins
    /// racing to claim the account are decided one after the other, and a
    /// refusal writes nothing: the transaction is dropped. The role sync for
    /// `role` commits in the same transaction.
    async fn link_identity(
        &self,
        provider: &oidc_providers::Model,
        user_id: i32,
        email: &str,
        sub: &str,
        idp_verified: bool,
        role: temps_entities::types::RoleType,
    ) -> Result<OidcResolvedUser, OidcError> {
        let txn = self.db.begin().await?;
        let provider = &lock_verified_provider(&txn, provider).await?;
        // Re-read under the lock: the account the caller matched may have
        // been deleted or given another address since.
        let user = users::Entity::find_by_id(user_id)
            .filter(users::Column::DeletedAt.is_null())
            .filter(users::Column::Email.eq(email))
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| OidcError::UserNotProvisioned {
                email: email.to_string(),
            })?;

        let bound = user_oidc_identities::Entity::find()
            .filter(user_oidc_identities::Column::UserId.eq(user.id))
            .filter(user_oidc_identities::Column::ProviderId.eq(provider.id))
            .one(&txn)
            .await?;

        // `Linked` only when this transaction binds the identity: a concurrent
        // first sign-in by the same identity that bound it first makes this
        // one a returning sign-in, so the link is recorded (and audited) once.
        let (identity_id, resolution) = match bound {
            // A concurrent sign-in by the same identity linked it first.
            Some(identity) if identity.subject == sub => (identity.id, OidcResolution::Returning),
            Some(identity) => {
                tracing::warn!(
                    target: "temps_auth::oidc::abuse",
                    provider_id = provider.id,
                    user_id = user.id,
                    linked_subject = %identity.subject,
                    presented_subject = %sub,
                    "Refusing OIDC sign-in: the account is linked to a different identity at this provider"
                );
                return Err(OidcError::IdentityMismatch {
                    user_id: user.id,
                    provider_id: provider.id,
                    linked_subject: identity.subject,
                    presented_subject: sub.to_string(),
                });
            }
            None => {
                // A decision to allow the link is spent by the link it
                // allows, whoever needed it, and only at the provider it
                // names. Read under the user lock the writers of this row
                // also take.
                let permit = user_sso_link_permits::Entity::find_by_id((user.id, provider.id))
                    .one(&txn)
                    .await?;
                let permitted = permit
                    .as_ref()
                    .is_some_and(|permit| permit.allowed_until > Utc::now());
                // Only on a provider that confirms privileged access
                // (`confirm_privileged_roles`): linking into an account that
                // administers the instance hands the sign-in that access, so
                // it waits for a person just as a privileged role from claims
                // does. A provider without the switch (every provider that
                // existed before it) links by email as it always did. The
                // Cloud-managed provider is exempt: it only admits an
                // identity Temps Cloud itself asserts is an owner or admin of
                // this instance, with a verified email, so the link adds
                // nothing that identity would not get from provisioning.
                let permit_required = provider.confirm_privileged_roles
                    && !provider.managed_by_cloud
                    && crate::user_service::holds_privileged_role(&txn, user.id).await?;
                if permit_required && !permitted {
                    tracing::warn!(
                        target: "temps_auth::oidc::abuse",
                        provider_id = provider.id,
                        user_id = user.id,
                        "Refusing to link an OIDC identity to an account that holds a privileged role: the link has not been allowed"
                    );
                    return Err(OidcError::PrivilegedLinkNotAllowed {
                        user_id: user.id,
                        provider_id: provider.id,
                    });
                }
                if permit.is_some() {
                    user_sso_link_permits::Entity::delete_by_id((user.id, provider.id))
                        .exec(&txn)
                        .await?;
                }
                (
                    bind_identity(&txn, user.id, provider.id, sub).await?,
                    OidcResolution::Linked {
                        permit_used: permitted,
                        permit_required,
                    },
                )
            }
        };

        let mut linked = record_latest_identity(&txn, user, provider.id, sub).await?;
        if idp_verified && !linked.email_verified {
            let mut active: users::ActiveModel = linked.into();
            active.email_verified = Set(true);
            linked = active.update(&txn).await?;
        }
        // The roles the sign-in resolved to commit with the binding, so a
        // failed role sync leaves no link behind (one that would be
        // committed without its audit record, and read as a returning
        // sign-in by the retry).
        let applied =
            super::role_elevation::apply_sso_role_on(&txn, provider, linked.id, role).await?;
        txn.commit().await?;
        applied.log(provider.id, linked.id);
        Ok(OidcResolvedUser {
            user: linked,
            identity_id,
            resolution,
            last_admin_kept: applied.last_admin_kept,
            pending_elevation: applied.pending,
            granted_role: applied.granted,
            removed_roles: applied.removed,
        })
    }

    /// The account and the provider [`Self::reset_user_sso_link`] is about to
    /// open to each other, as an approver reads them.
    pub(crate) async fn link_to_reset(
        &self,
        user_id: i32,
        provider_id: i32,
    ) -> Result<(users::Model, oidc_providers::Model), OidcError> {
        let provider = self.get_provider(provider_id).await?;
        let user = users::Entity::find_by_id(user_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(OidcError::UserNotFound { user_id })?;
        if user.deleted_at.is_some() {
            return Err(OidcError::UserDeleted { user_id });
        }
        Ok((user, provider))
    }

    /// Remove the identity `user_id` signs in with at `provider_id`, end all
    /// of the user's sessions, any pending first-login password change and
    /// any role request waiting for an administrator, and let their next
    /// sign-in through that provider link an identity again. Their links at
    /// other providers stay, and no other provider may use the decision.
    ///
    /// For an administrator to use when a user's identity at the provider was
    /// replaced (a new directory account for the same person). The user's
    /// sessions end with the link because each was opened by an identity that
    /// no longer signs them in. One transaction under the user's row lock: a
    /// sign-in in flight either linked before it and is undone here, or runs
    /// after it and links under the decision this opens.
    ///
    /// `clearance` is what the second-person gate answered, confirmed under
    /// both locks: the account and the provider an approver read about are
    /// the ones this opens to each other.
    pub async fn reset_user_sso_link(
        &self,
        user_id: i32,
        provider_id: i32,
        clearance: &Clearance,
    ) -> Result<SsoLinkReset, OidcError> {
        let txn = self.db.begin().await?;
        let provider = lock_provider(&txn, provider_id).await?;
        let user = users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(OidcError::UserNotFound { user_id })?;
        if user.deleted_at.is_some() {
            return Err(OidcError::UserDeleted { user_id });
        }
        temps_entities::approval_settings::confirm::<_, OidcError>(clearance, &txn, || {
            link_reset_fingerprint(&user, &provider)
        })
        .await?;

        let identities_removed = user_oidc_identities::Entity::delete_many()
            .filter(user_oidc_identities::Column::UserId.eq(user_id))
            .filter(user_oidc_identities::Column::ProviderId.eq(provider_id))
            .exec(&txn)
            .await?
            .rows_affected;
        let role_request_withdrawn =
            super::role_elevation::withdraw_role_request(&txn, user_id).await?;
        // A first-login password-change credential is a sign-in in progress
        // like a pending session: one an SSO callback issued before this
        // reset would otherwise still set the account's password after it.
        // An email-reset token is the address holder's own and stays.
        let password_change_revoked = user.password_reset_token.as_deref().is_some_and(|stored| {
            crate::auth_service::PasswordTokenPurpose::FirstLogin.is_stored(stored)
        });
        let last_signed_in_there = user.oidc_provider_id == Some(provider_id);
        let mut active: users::ActiveModel = user.into();
        if last_signed_in_there {
            active.oidc_provider_id = Set(None);
            active.oidc_subject = Set(None);
        }
        if password_change_revoked {
            active.password_reset_token = Set(None);
            active.password_reset_expires = Set(None);
        }
        let user = active.update(&txn).await?;

        let revoked = crate::user_service::revoke_sessions_except(&txn, user_id, None).await?;
        let link_allowed_until = open_link_permit(&txn, user_id, provider_id).await?;
        txn.commit().await?;

        tracing::info!(
            target: "temps_auth::oidc",
            user_id,
            provider_id,
            identities_removed,
            role_request_withdrawn,
            sessions_revoked = revoked.sessions,
            ingress_grants_revoked = revoked.ingress_grants,
            password_change_revoked,
            "Single sign-on link reset; the user's sessions, ingress login grants and any pending password change were revoked"
        );
        Ok(SsoLinkReset {
            user,
            identities_removed,
            provider_name: provider.name,
            role_request_withdrawn,
            sessions_revoked: revoked.sessions,
            link_allowed_until,
        })
    }

    /// Keep a credential a sign-in just issued (a session, a pending MFA
    /// challenge, or a required password change) only if the identity it
    /// signed in with is still bound to the account.
    ///
    /// [`Self::reset_user_sso_link`] holds the user's row lock exclusively
    /// for its whole transaction; this takes it too. Either the reset commits
    /// first, and the binding is gone, so the credential is discarded here,
    /// or this check commits first, and the reset then sees and revokes the
    /// committed credential (it deletes every session and clears a pending
    /// first-login password change). A sign-in that resolved its account
    /// before a reset therefore never keeps a credential past it.
    ///
    /// Sessions take the lock shared, so concurrent sign-ins do not queue
    /// behind each other. A password change takes it exclusively, because
    /// discarding it writes the user row this transaction already locked.
    ///
    /// The identity is named by its row, not its subject: after a reset the
    /// same subject may already be bound again by a newer sign-in, and that
    /// link did not earn this credential.
    pub async fn assert_identity_bound_for_credential(
        &self,
        user_id: i32,
        provider_id: i32,
        identity_id: i32,
        credential: SignInCredential<'_>,
    ) -> Result<(), OidcError> {
        let txn = self.db.begin().await?;
        let user = users::Entity::find_by_id(user_id);
        let user = match credential {
            SignInCredential::Session(_) => user.lock_shared(),
            SignInCredential::RequiredPasswordChange(_) => user.lock_exclusive(),
        };
        user.one(&txn).await?;
        let bound = user_oidc_identities::Entity::find_by_id(identity_id)
            .filter(user_oidc_identities::Column::UserId.eq(user_id))
            .filter(user_oidc_identities::Column::ProviderId.eq(provider_id))
            .one(&txn)
            .await?
            .is_some();
        if bound {
            txn.commit().await?;
            return Ok(());
        }

        credential.discard(&txn).await?;
        txn.commit().await?;
        tracing::warn!(
            target: "temps_auth::oidc::abuse",
            user_id,
            provider_id,
            credential = credential.kind(),
            "Discarded a credential issued by a sign-in that completed while the user's single sign-on link was being reset"
        );
        Err(OidcError::LinkResetDuringLogin {
            user_id,
            provider_id,
        })
    }

    /// Let `user_id`'s next sign-in through `provider_id` link an identity to
    /// their account, until the returned instant. The account holder's own
    /// decision, taken from a signed-in session: nothing is removed and no
    /// session ends. Returns the provider's name with the instant.
    pub async fn allow_sso_link(
        &self,
        user_id: i32,
        provider_id: i32,
    ) -> Result<(String, chrono::DateTime<Utc>), OidcError> {
        let txn = self.db.begin().await?;
        let provider = lock_provider(&txn, provider_id).await?;
        let user = users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(OidcError::UserNotFound { user_id })?;
        if user.deleted_at.is_some() {
            return Err(OidcError::UserDeleted { user_id });
        }
        let allowed_until = open_link_permit(&txn, user_id, provider_id).await?;
        txn.commit().await?;
        tracing::info!(
            target: "temps_auth::oidc",
            user_id,
            provider_id,
            "The account holder allowed their next single sign-on through the provider to link an identity"
        );
        Ok((provider.name, allowed_until))
    }

    /// The identities bound to `user_id`, and the providers whose sign-in
    /// needs a decision to link another, with the decisions that are open.
    pub async fn sso_link_status(&self, user_id: i32) -> Result<SsoLinkStatus, OidcError> {
        let db = self.db.as_ref();
        let user = users::Entity::find_by_id(user_id)
            .filter(users::Column::DeletedAt.is_null())
            .one(db)
            .await?
            .ok_or(OidcError::UserNotFound { user_id })?;
        let identities: Vec<LinkedIdentity> = user_oidc_identities::Entity::find()
            .filter(user_oidc_identities::Column::UserId.eq(user.id))
            .find_also_related(oidc_providers::Entity)
            .order_by_asc(user_oidc_identities::Column::CreatedAt)
            .order_by_asc(user_oidc_identities::Column::Id)
            .all(db)
            .await?
            .into_iter()
            .filter_map(|(identity, provider)| {
                provider.map(|provider| LinkedIdentity {
                    provider_id: provider.id,
                    provider_name: provider.name,
                    linked_at: identity.created_at,
                })
            })
            .collect();
        // The same conditions `link_identity` refuses on: a privileged
        // account, and a provider that confirms privileged access, is not
        // the Cloud-managed one, and is not already bound to the account.
        if !crate::user_service::holds_privileged_role(db, user.id).await? {
            return Ok(SsoLinkStatus {
                identities,
                withheld: Vec::new(),
            });
        }
        let bound: Vec<i32> = identities
            .iter()
            .map(|identity| identity.provider_id)
            .collect();
        let providers = oidc_providers::Entity::find()
            .filter(oidc_providers::Column::Enabled.eq(true))
            .filter(oidc_providers::Column::ConfirmPrivilegedRoles.eq(true))
            .filter(oidc_providers::Column::ManagedByCloud.eq(false))
            .filter(oidc_providers::Column::Id.is_not_in(bound))
            .order_by_asc(oidc_providers::Column::Name)
            .order_by_asc(oidc_providers::Column::Id)
            .all(db)
            .await?;
        let open: std::collections::HashMap<i32, chrono::DateTime<Utc>> =
            user_sso_link_permits::Entity::find()
                .filter(user_sso_link_permits::Column::UserId.eq(user.id))
                .filter(user_sso_link_permits::Column::AllowedUntil.gt(Utc::now()))
                .all(db)
                .await?
                .into_iter()
                .map(|permit| (permit.provider_id, permit.allowed_until))
                .collect();
        let withheld = providers
            .into_iter()
            .map(|provider| WithheldLink {
                link_allowed_until: open.get(&provider.id).copied(),
                provider_id: provider.id,
                provider_name: provider.name,
            })
            .collect();
        Ok(SsoLinkStatus {
            identities,
            withheld,
        })
    }
}

/// Lock the provider a link decision names, shared, before the user's row:
/// the order a provider edit takes them in, which removes the decisions made
/// for the provider as it was.
async fn lock_provider<C: ConnectionTrait>(
    txn: &C,
    provider_id: i32,
) -> Result<oidc_providers::Model, OidcError> {
    oidc_providers::Entity::find_by_id(provider_id)
        .lock_shared()
        .one(txn)
        .await?
        .ok_or(OidcError::ProviderNotFound { provider_id })
}

/// What an approver reads about before the link of `user` at `provider` is
/// reset: the next sign-in there may take the account over, so both have to
/// be the ones it was approved for. Not the provider's client secret, which
/// decides nothing about who signs in: Temps Cloud delivers its own again at
/// every reconnect, and it is sealed anew each time.
pub(crate) fn link_reset_fingerprint(
    user: &users::Model,
    provider: &oidc_providers::Model,
) -> String {
    temps_core::state_fingerprint(&(
        owner_fingerprint(user),
        super::provider_configuration(provider),
    ))
}

/// Bind `sub` at `provider_id` to `user_id` and return the new row's id. The
/// caller holds the user's row lock.
async fn bind_identity<C: ConnectionTrait>(
    txn: &C,
    user_id: i32,
    provider_id: i32,
    sub: &str,
) -> Result<i32, sea_orm::DbErr> {
    Ok(user_oidc_identities::ActiveModel {
        user_id: Set(user_id),
        provider_id: Set(provider_id),
        subject: Set(sub.to_string()),
        ..Default::default()
    }
    .insert(txn)
    .await?
    .id)
}

/// Open (or extend) the decision that lets `user_id`'s next sign-in through
/// `provider_id` link an identity. The caller holds the user's row lock.
async fn open_link_permit<C: ConnectionTrait>(
    conn: &C,
    user_id: i32,
    provider_id: i32,
) -> Result<chrono::DateTime<Utc>, sea_orm::DbErr> {
    let allowed_until = Utc::now() + ChronoDuration::minutes(SSO_LINK_PERMIT_MINUTES);
    user_sso_link_permits::Entity::delete_by_id((user_id, provider_id))
        .exec(conn)
        .await?;
    // Answer with the instant as stored (Postgres keeps microseconds), so
    // the deadline this call reports is the one every later read reports.
    let permit = user_sso_link_permits::ActiveModel {
        user_id: Set(user_id),
        provider_id: Set(provider_id),
        allowed_until: Set(allowed_until),
        ..Default::default()
    }
    .insert(conn)
    .await?;
    Ok(permit.allowed_until)
}

/// Keep `users.oidc_provider_id` / `users.oidc_subject` on the identity the
/// user signed in with last, which is what provider teardown and the Cloud
/// session re-check read.
///
/// The pair is unique across users, and `user_oidc_identities` is what says
/// whose identity this is, so a copy of the pair left on any other row is
/// stale and is cleared first rather than allowed to fail the sign-in.
async fn record_latest_identity<C: ConnectionTrait>(
    conn: &C,
    user: users::Model,
    provider_id: i32,
    sub: &str,
) -> Result<users::Model, sea_orm::DbErr> {
    if user.oidc_provider_id == Some(provider_id) && user.oidc_subject.as_deref() == Some(sub) {
        return Ok(user);
    }
    users::Entity::update_many()
        .col_expr(users::Column::OidcProviderId, Expr::value(None::<i32>))
        .col_expr(users::Column::OidcSubject, Expr::value(None::<String>))
        .filter(users::Column::OidcProviderId.eq(provider_id))
        .filter(users::Column::OidcSubject.eq(sub))
        .filter(users::Column::Id.ne(user.id))
        .exec(conn)
        .await?;
    let mut active: users::ActiveModel = user.into();
    active.oidc_provider_id = Set(Some(provider_id));
    active.oidc_subject = Set(Some(sub.to_string()));
    active.update(conn).await
}

#[cfg(test)]
mod tests;
