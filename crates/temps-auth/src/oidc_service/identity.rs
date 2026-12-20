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
//! that pair; no decision here does.

use chrono::{Duration as ChronoDuration, Utc};
use openidconnect::core::CoreIdTokenClaims;
use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use temps_entities::{oidc_providers, user_oidc_identities, user_sso_link_permits, users};

use super::{
    claim_name_or_default, enforce_admin_only_role, evaluate_role, strict_string_claim,
    string_slice_claim, OidcService,
};
use crate::oidc_errors::OidcError;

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
    /// `permit_used` is true when the link needed, and spent, a deliberate
    /// decision to allow it.
    Linked { permit_used: bool },
    /// The account was created for this identity.
    Provisioned,
}

pub struct OidcResolvedUser {
    pub user: users::Model,
    pub resolution: OidcResolution,
    /// A privileged role the sign-in's claims asked for and did not grant,
    /// left for an administrator to confirm.
    pub pending_elevation: Option<super::role_elevation::PendingElevation>,
}

/// What an administrator's reset of a user's single sign-on link did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsoLinkReset {
    pub user: users::Model,
    /// Identities that were bound to the user and no longer are.
    pub identities_removed: u64,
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
    /// Set while a decision to let the next sign-in link an identity is open.
    pub link_allowed_until: Option<chrono::DateTime<Utc>>,
    /// True when the account holds a privileged role and an enabled provider
    /// that confirms privileged access has no identity bound to it, so a
    /// sign-in through that provider links only under such a decision.
    pub link_requires_permission: bool,
}

impl OidcService {
    pub async fn resolve_user(
        &self,
        provider_id: i32,
        claims: &CoreIdTokenClaims,
        raw_claims: &serde_json::Value,
    ) -> Result<OidcResolvedUser, OidcError> {
        let provider = self.get_provider(provider_id).await?;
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
        let role = evaluate_role(&provider, &mappings, &groups, raw_claims);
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
        if let Some((_, Some(user))) = user_oidc_identities::Entity::find()
            .filter(user_oidc_identities::Column::ProviderId.eq(provider_id))
            .filter(user_oidc_identities::Column::Subject.eq(sub))
            .find_also_related(users::Entity)
            .one(self.db.as_ref())
            .await?
        {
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
            // The lookup above took no lock. Under the user's row lock (the
            // one a link reset holds) the binding is checked again before
            // the identity pair on `users` is written: a reset that landed
            // since cleared that pair, and the same identity may already
            // be bound to another account whose copy this must not clear.
            let txn = self.db.begin().await?;
            let user = users::Entity::find_by_id(user.id)
                .lock_exclusive()
                .one(&txn)
                .await?
                .ok_or(OidcError::UserNotFound { user_id: user.id })?;
            let still_bound = user_oidc_identities::Entity::find()
                .filter(user_oidc_identities::Column::UserId.eq(user.id))
                .filter(user_oidc_identities::Column::ProviderId.eq(provider_id))
                .filter(user_oidc_identities::Column::Subject.eq(sub))
                .one(&txn)
                .await?
                .is_some();
            if !still_bound || user.deleted_at.is_some() {
                return Err(OidcError::LinkResetDuringLogin {
                    user_id: user.id,
                    provider_id,
                });
            }
            let user = record_latest_identity(&txn, user, provider_id, sub).await?;
            let pending_elevation =
                super::role_elevation::apply_sso_role_on(&txn, &provider, user.id, role).await?;
            txn.commit().await?;
            super::role_elevation::log_pending_elevation(
                provider_id,
                user.id,
                pending_elevation.as_ref(),
            );
            return Ok(OidcResolvedUser {
                user,
                resolution: OidcResolution::Returning,
                pending_elevation,
            });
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
            let (linked, resolution, pending_elevation) = self
                .link_identity(&provider, user.id, &email, sub, idp_verified, role)
                .await?;
            return Ok(OidcResolvedUser {
                user: linked,
                resolution,
                pending_elevation,
            });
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

        // A role that needs an administrator's confirmation is not granted
        // at creation either: the account starts with the unprivileged one
        // and `apply_sso_role` below records the request.
        let initial_role = if super::role_elevation::needs_confirmation(&provider, &role) {
            super::role_elevation::unprivileged_role(&provider)
        } else {
            role.clone()
        };
        let created = self
            .user_service
            .create_user(display_name, email.clone(), None, vec![initial_role], false)
            .await
            .map_err(|e| OidcError::DiscoveryFailed {
                issuer: provider.issuer_url.clone(),
                reason: format!("JIT user creation failed: {e}"),
            })?;

        // Same rule as the link path above: only flip
        // `email_verified` to true when the IdP actually asserted it.
        // Under `trust_idp_email=true` the gate is bypassed but the
        // local state should still reflect what the IdP said.
        let idp_verified = claims.email_verified() == Some(true);
        let txn = self.db.begin().await?;
        let user = users::Entity::find_by_id(created.user.id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(OidcError::DiscoveryFailed {
                issuer: provider.issuer_url.clone(),
                reason: format!("JIT user {} not found after creation", created.user.id),
            })?;
        user_oidc_identities::ActiveModel {
            user_id: Set(user.id),
            provider_id: Set(provider_id),
            subject: Set(sub.to_string()),
            ..Default::default()
        }
        .insert(&txn)
        .await?;
        let mut user = record_latest_identity(&txn, user, provider_id, sub).await?;
        if idp_verified && !user.email_verified {
            let mut active: users::ActiveModel = user.into();
            active.email_verified = Set(true);
            user = active.update(&txn).await?;
        }
        let pending_elevation =
            super::role_elevation::apply_sso_role_on(&txn, &provider, user.id, role).await?;
        txn.commit().await?;
        super::role_elevation::log_pending_elevation(
            provider_id,
            user.id,
            pending_elevation.as_ref(),
        );

        Ok(OidcResolvedUser {
            user,
            resolution: OidcResolution::Provisioned,
            pending_elevation,
        })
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
    ) -> Result<
        (
            users::Model,
            OidcResolution,
            Option<super::role_elevation::PendingElevation>,
        ),
        OidcError,
    > {
        let txn = self.db.begin().await?;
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
        let mut resolution = OidcResolution::Returning;
        match bound {
            // A concurrent sign-in by the same identity linked it first.
            Some(identity) if identity.subject == sub => {}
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
                // allows, whoever needed it. Read under the user lock the
                // writers of this row also take.
                let permit = user_sso_link_permits::Entity::find_by_id(user.id)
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
                if provider.confirm_privileged_roles
                    && !provider.managed_by_cloud
                    && crate::user_service::holds_privileged_role(&txn, user.id).await?
                {
                    if !permitted {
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
                    resolution = OidcResolution::Linked { permit_used: true };
                }
                if permit.is_some() {
                    user_sso_link_permits::Entity::delete_by_id(user.id)
                        .exec(&txn)
                        .await?;
                }
                user_oidc_identities::ActiveModel {
                    user_id: Set(user.id),
                    provider_id: Set(provider.id),
                    subject: Set(sub.to_string()),
                    ..Default::default()
                }
                .insert(&txn)
                .await?;
                if resolution == OidcResolution::Returning {
                    resolution = OidcResolution::Linked { permit_used: false };
                }
            }
        }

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
        let pending_elevation =
            super::role_elevation::apply_sso_role_on(&txn, provider, linked.id, role).await?;
        txn.commit().await?;
        super::role_elevation::log_pending_elevation(
            provider.id,
            linked.id,
            pending_elevation.as_ref(),
        );
        Ok((linked, resolution, pending_elevation))
    }

    /// Remove every identity bound to `user_id`, end all of the user's
    /// sessions and any pending first-login password change, and let their
    /// next sign-in link an identity again.
    ///
    /// For an administrator to use when a user's identity at the provider was
    /// replaced (a new directory account for the same person). The user's
    /// sessions end with the link because each was opened by an identity that
    /// no longer signs them in. One transaction under the user's row lock: a
    /// sign-in in flight either linked before it and is undone here, or runs
    /// after it and links under the decision this opens.
    pub async fn reset_user_sso_link(&self, user_id: i32) -> Result<SsoLinkReset, OidcError> {
        let txn = self.db.begin().await?;
        let user = users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(OidcError::UserNotFound { user_id })?;
        if user.deleted_at.is_some() {
            return Err(OidcError::UserDeleted { user_id });
        }

        let identities_removed = user_oidc_identities::Entity::delete_many()
            .filter(user_oidc_identities::Column::UserId.eq(user_id))
            .exec(&txn)
            .await?
            .rows_affected;
        // A first-login password-change credential is a sign-in in progress
        // like a pending session: one an SSO callback issued before this
        // reset would otherwise still set the account's password after it.
        // An email-reset token is the address holder's own and stays.
        let password_change_revoked = user.password_reset_token.as_deref().is_some_and(|stored| {
            crate::auth_service::PasswordTokenPurpose::FirstLogin.is_stored(stored)
        });
        let mut active: users::ActiveModel = user.into();
        active.oidc_provider_id = Set(None);
        active.oidc_subject = Set(None);
        if password_change_revoked {
            active.password_reset_token = Set(None);
            active.password_reset_expires = Set(None);
        }
        let user = active.update(&txn).await?;

        let revoked = crate::user_service::revoke_sessions_except(&txn, user_id, None).await?;
        let link_allowed_until = open_link_permit(&txn, user_id).await?;
        txn.commit().await?;

        tracing::info!(
            target: "temps_auth::oidc",
            user_id,
            identities_removed,
            sessions_revoked = revoked.sessions,
            ingress_grants_revoked = revoked.ingress_grants,
            password_change_revoked,
            "Single sign-on link reset; the user's sessions, ingress login grants and any pending password change were revoked"
        );
        Ok(SsoLinkReset {
            user,
            identities_removed,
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
    pub async fn assert_identity_bound_for_credential(
        &self,
        user_id: i32,
        provider_id: i32,
        subject: &str,
        credential: SignInCredential<'_>,
    ) -> Result<(), OidcError> {
        let txn = self.db.begin().await?;
        let user = users::Entity::find_by_id(user_id);
        let user = match credential {
            SignInCredential::Session(_) => user.lock_shared(),
            SignInCredential::RequiredPasswordChange(_) => user.lock_exclusive(),
        };
        user.one(&txn).await?;
        let bound = user_oidc_identities::Entity::find()
            .filter(user_oidc_identities::Column::UserId.eq(user_id))
            .filter(user_oidc_identities::Column::ProviderId.eq(provider_id))
            .filter(user_oidc_identities::Column::Subject.eq(subject))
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

    /// Let `user_id`'s next sign-in link an identity to their account, until
    /// the returned instant. The account holder's own decision, taken from a
    /// signed-in session: nothing is removed and no session ends.
    pub async fn allow_sso_link(&self, user_id: i32) -> Result<chrono::DateTime<Utc>, OidcError> {
        let txn = self.db.begin().await?;
        let user = users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(OidcError::UserNotFound { user_id })?;
        if user.deleted_at.is_some() {
            return Err(OidcError::UserDeleted { user_id });
        }
        let allowed_until = open_link_permit(&txn, user_id).await?;
        txn.commit().await?;
        tracing::info!(
            target: "temps_auth::oidc",
            user_id,
            "The account holder allowed their next single sign-on to link an identity"
        );
        Ok(allowed_until)
    }

    /// The identities bound to `user_id`, whether a decision to link another
    /// is open, and whether the account needs one. One joined query for the
    /// identities and their provider names.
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
        let link_allowed_until = user_sso_link_permits::Entity::find_by_id(user.id)
            .one(db)
            .await?
            .map(|permit| permit.allowed_until)
            .filter(|allowed_until| *allowed_until > Utc::now());
        // The same conditions `link_identity` refuses on: a privileged
        // account, and a provider that confirms privileged access, is not
        // the Cloud-managed one, and is not already bound to the account.
        let link_requires_permission =
            if crate::user_service::holds_privileged_role(db, user.id).await? {
                let bound: Vec<i32> = identities
                    .iter()
                    .map(|identity| identity.provider_id)
                    .collect();
                oidc_providers::Entity::find()
                    .filter(oidc_providers::Column::Enabled.eq(true))
                    .filter(oidc_providers::Column::ConfirmPrivilegedRoles.eq(true))
                    .filter(oidc_providers::Column::ManagedByCloud.eq(false))
                    .filter(oidc_providers::Column::Id.is_not_in(bound))
                    .count(db)
                    .await?
                    > 0
            } else {
                false
            };
        Ok(SsoLinkStatus {
            identities,
            link_allowed_until,
            link_requires_permission,
        })
    }
}

/// Open (or extend) the decision that lets `user_id`'s next sign-in link an
/// identity. The caller holds the user's row lock.
async fn open_link_permit<C: ConnectionTrait>(
    conn: &C,
    user_id: i32,
) -> Result<chrono::DateTime<Utc>, sea_orm::DbErr> {
    let allowed_until = Utc::now() + ChronoDuration::minutes(SSO_LINK_PERMIT_MINUTES);
    user_sso_link_permits::Entity::delete_by_id(user_id)
        .exec(conn)
        .await?;
    // Answer with the instant as stored (Postgres keeps microseconds), so
    // the deadline this call reports is the one every later read reports.
    let permit = user_sso_link_permits::ActiveModel {
        user_id: Set(user_id),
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
