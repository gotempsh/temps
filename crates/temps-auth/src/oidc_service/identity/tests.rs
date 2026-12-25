// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sign-in resolution against a real database: which account an identity is
//! for, and what a refusal leaves behind.

use std::sync::Arc;

use chrono::{Duration as ChronoDuration, Utc};
use openidconnect::core::CoreIdTokenClaims;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter,
};
use temps_entities::types::RoleType;
use temps_entities::{
    oidc_providers, sessions, sso_role_elevations, user_oidc_identities, user_sso_link_permits,
    users,
};

use super::*;
use crate::oidc_service::{ManagedCloudOidcConfig, PendingElevation};
use crate::oidc_types::CreateOidcProviderRequest;
use crate::user_service::UserService;

const ISSUER: &str = "https://idp.example.test";

/// A first link that needed no decision and found none open.
const LINKED: OidcResolution = OidcResolution::Linked {
    permit_used: false,
    permit_required: false,
};

mod last_admin;
mod link_permits;
mod provider_edits;
mod role_requests;

struct Fixture {
    db: temps_test_utils::TestDatabase,
    service: OidcService,
}

/// Docker-dependent: skips with a message when no database can be started.
async fn fixture() -> Option<Fixture> {
    let db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker not available, skipping test: {error}");
            return None;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
        "oidc-identity-tests",
    ));
    let user_service = Arc::new(UserService::new(db.db.clone(), encryption.clone()));
    user_service.initialize_roles().await.unwrap();
    let service = OidcService::new(db.db.clone(), encryption, user_service);
    Some(Fixture { db, service })
}

impl Fixture {
    /// A provider as it behaved before `confirm_privileged_roles` existed:
    /// claims grant what they say. The linking tests use it so role sync
    /// stays what they assert about.
    async fn provider(&self, name: &str) -> oidc_providers::Model {
        self.provider_with(name, false, "user").await
    }

    /// A provider that confirms privileged access, as new providers do: a
    /// sign-in neither links into a privileged account nor grants a
    /// privileged role by itself.
    async fn confirming_provider(&self, name: &str) -> oidc_providers::Model {
        self.provider_with(name, true, "user").await
    }

    async fn provider_with(
        &self,
        name: &str,
        confirm_privileged_roles: bool,
        default_role: &str,
    ) -> oidc_providers::Model {
        self.service
            .create_provider(
                CreateOidcProviderRequest {
                    name: name.to_string(),
                    issuer_url: format!("{ISSUER}/{name}"),
                    client_id: "console".to_string(),
                    client_secret: "console-secret".into(),
                    scopes: "openid email profile".to_string(),
                    jit_provisioning: true,
                    enabled: true,
                    template: "generic".to_string(),
                    group_claim: "groups".to_string(),
                    role_claim: "roles".to_string(),
                    default_role: default_role.to_string(),
                    trust_idp_email: false,
                    confirm_privileged_roles,
                },
                &temps_core::Clearance::Settled,
            )
            .await
            .unwrap()
    }

    async fn user(&self, email: &str, role: RoleType) -> users::Model {
        let created = self
            .service
            .user_service
            .create_user(
                "Existing Account".to_string(),
                email.to_string(),
                None,
                vec![role],
                false,
                &temps_core::Clearance::Settled,
            )
            .await
            .unwrap();
        self.reload(created.user.id).await
    }

    async fn reload(&self, user_id: i32) -> users::Model {
        users::Entity::find_by_id(user_id)
            .one(self.db.db.as_ref())
            .await
            .unwrap()
            .unwrap()
    }

    async fn identities(&self, user_id: i32) -> Vec<(i32, String)> {
        let mut rows: Vec<(i32, String)> = user_oidc_identities::Entity::find()
            .filter(user_oidc_identities::Column::UserId.eq(user_id))
            .all(self.db.db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|identity| (identity.provider_id, identity.subject))
            .collect();
        rows.sort();
        rows
    }

    async fn role_names(&self, user_id: i32) -> Vec<String> {
        let mut names: Vec<String> = self
            .service
            .user_service
            .get_user_with_roles(user_id)
            .await
            .unwrap()
            .roles
            .into_iter()
            .map(|role| role.name)
            .collect();
        names.sort();
        names
    }

    async fn session(&self, user_id: i32, origin: Option<&str>) -> i32 {
        sessions::ActiveModel {
            user_id: Set(user_id),
            session_token: Set(uuid::Uuid::new_v4().to_string()),
            expires_at: Set(Utc::now() + ChronoDuration::days(1)),
            mfa_pending: Set(false),
            mfa_pending_origin: Set(origin.map(str::to_owned)),
            ..Default::default()
        }
        .insert(self.db.db.as_ref())
        .await
        .unwrap()
        .id
    }

    async fn session_count(&self, user_id: i32) -> u64 {
        sessions::Entity::find()
            .filter(sessions::Column::UserId.eq(user_id))
            .count(self.db.db.as_ref())
            .await
            .unwrap()
    }

    async fn user_count(&self) -> u64 {
        users::Entity::find()
            .count(self.db.db.as_ref())
            .await
            .unwrap()
    }
}

fn claims(sub: &str, email: &str) -> CoreIdTokenClaims {
    serde_json::from_value(serde_json::json!({
        "iss": ISSUER,
        "sub": sub,
        "aud": "console",
        "iat": Utc::now().timestamp(),
        "exp": (Utc::now() + ChronoDuration::minutes(2)).timestamp(),
        "email": email,
        "email_verified": true,
        "name": "Directory Person",
    }))
    .unwrap()
}

fn no_groups() -> serde_json::Value {
    serde_json::json!({})
}

fn admin_role_claim() -> serde_json::Value {
    serde_json::json!({ "roles": "admin" })
}

#[tokio::test]
async fn the_first_sign_in_links_an_account_matched_by_email() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let account = fx.user("person@example.test", RoleType::User).await;

    let resolved = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-1", "Person@Example.test"),
            &no_groups(),
        )
        .await
        .unwrap();

    assert_eq!(resolved.user.id, account.id);
    assert_eq!(resolved.resolution, LINKED);
    assert_eq!(
        fx.identities(account.id).await,
        vec![(provider.id, "subject-1".to_string())]
    );
    let stored = fx.reload(account.id).await;
    assert_eq!(stored.oidc_provider_id, Some(provider.id));
    assert_eq!(stored.oidc_subject.as_deref(), Some("subject-1"));
    assert_eq!(fx.user_count().await, 1, "no second account is provisioned");
}

/// A second identity that carries the account's email does not take the
/// account over, and the refusal changes nothing: not the binding, not the
/// last-used pair, and not the roles its claims asked for.
#[tokio::test]
async fn a_different_subject_with_the_same_email_is_refused_and_writes_nothing() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let account = fx.user("person@example.test", RoleType::User).await;
    fx.service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    let before = fx.reload(account.id).await;

    let refused = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-2", "person@example.test"),
            &admin_role_claim(),
        )
        .await;

    match refused {
        Err(OidcError::IdentityMismatch {
            user_id,
            provider_id,
            linked_subject,
            presented_subject,
        }) => {
            assert_eq!(user_id, account.id);
            assert_eq!(provider_id, provider.id);
            assert_eq!(linked_subject, "subject-1");
            assert_eq!(presented_subject, "subject-2");
        }
        other => panic!(
            "expected IdentityMismatch, got {:?}",
            other.map(|r| r.user.id)
        ),
    }
    assert_eq!(
        fx.identities(account.id).await,
        vec![(provider.id, "subject-1".to_string())]
    );
    assert_eq!(
        fx.reload(account.id).await,
        before,
        "the user row is untouched"
    );
    assert_eq!(fx.role_names(account.id).await, vec!["user".to_string()]);
    assert_eq!(fx.user_count().await, 1);

    // The identity that owns the account still signs in.
    let returning = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    assert_eq!(returning.user.id, account.id);
    assert_eq!(returning.resolution, OidcResolution::Returning);
}

/// The subject identifies a returning user; the email in the token does not.
#[tokio::test]
async fn a_bound_subject_signs_in_whatever_email_it_carries() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let account = fx.user("person@example.test", RoleType::User).await;
    let neighbour = fx.user("neighbour@example.test", RoleType::User).await;
    fx.service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();

    // Even the address of another account: the subject decides.
    let returning = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-1", "neighbour@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();

    assert_eq!(returning.user.id, account.id);
    assert_eq!(returning.resolution, OidcResolution::Returning);
    assert!(fx.identities(neighbour.id).await.is_empty());
    assert_eq!(fx.reload(neighbour.id).await.oidc_subject, None);
}

#[tokio::test]
async fn an_account_holds_one_identity_per_provider() {
    let Some(fx) = fixture().await else {
        return;
    };
    let first = fx.provider("directory").await;
    let second = fx.provider("second-directory").await;
    let account = fx.user("person@example.test", RoleType::User).await;

    for (provider, subject) in [(&first, "subject-first"), (&second, "subject-second")] {
        let resolved = fx
            .service
            .resolve_user(
                provider.id,
                &claims(subject, "person@example.test"),
                &no_groups(),
            )
            .await
            .unwrap();
        assert_eq!(resolved.user.id, account.id);
        assert_eq!(resolved.resolution, LINKED);
    }
    let mut expected = vec![
        (first.id, "subject-first".to_string()),
        (second.id, "subject-second".to_string()),
    ];
    expected.sort();
    assert_eq!(fx.identities(account.id).await, expected);

    // Signing in through one provider does not unbind the other.
    for (provider, subject) in [(&first, "subject-first"), (&second, "subject-second")] {
        let resolved = fx
            .service
            .resolve_user(
                provider.id,
                &claims(subject, "person@example.test"),
                &no_groups(),
            )
            .await
            .unwrap();
        assert_eq!(resolved.resolution, OidcResolution::Returning);
        let stored = fx.reload(account.id).await;
        assert_eq!(stored.oidc_provider_id, Some(provider.id));
        assert_eq!(stored.oidc_subject.as_deref(), Some(subject));
    }

    // A subject bound at one provider is not an identity at the other.
    assert!(matches!(
        fx.service
            .resolve_user(
                second.id,
                &claims("subject-first", "person@example.test"),
                &no_groups(),
            )
            .await,
        Err(OidcError::IdentityMismatch { .. })
    ));
}

#[tokio::test]
async fn a_provisioned_account_is_bound_to_the_identity_it_was_created_for() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;

    let created = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-new", "new@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    assert_eq!(created.resolution, OidcResolution::Provisioned);
    assert!(created.user.email_verified);
    assert_eq!(
        fx.identities(created.user.id).await,
        vec![(provider.id, "subject-new".to_string())]
    );
    assert_eq!(
        fx.role_names(created.user.id).await,
        vec!["user".to_string()]
    );

    assert!(matches!(
        fx.service
            .resolve_user(
                provider.id,
                &claims("subject-other", "new@example.test"),
                &no_groups(),
            )
            .await,
        Err(OidcError::IdentityMismatch { .. })
    ));
    assert_eq!(fx.user_count().await, 1);
}

/// Deleting an account does not free its identity for a second account.
#[tokio::test]
async fn the_identity_of_a_deleted_account_neither_signs_in_nor_provisions_another() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let created = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-new", "new@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    fx.service
        .user_service
        .delete_user(created.user.id)
        .await
        .unwrap();

    let refused = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-new", "new@example.test"),
            &no_groups(),
        )
        .await;

    assert!(
        matches!(
            refused,
            Err(OidcError::LinkedAccountDeleted { user_id, provider_id })
                if user_id == created.user.id && provider_id == provider.id
        ),
        "a deleted account's identity must be refused"
    );
    assert_eq!(fx.user_count().await, 1, "no second account is provisioned");
}

/// On a provider that confirms privileged access, a sign-in alone never links
/// an identity to an account that administers the instance: holding the
/// account's email at the provider is not enough.
#[tokio::test]
async fn signing_in_does_not_link_an_identity_to_a_privileged_account() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let admin = fx.user("admin@example.test", RoleType::Admin).await;

    let refused = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-admin", "admin@example.test"),
            &admin_role_claim(),
        )
        .await;

    assert!(
        matches!(
            refused,
            Err(OidcError::PrivilegedLinkNotAllowed { user_id, provider_id })
                if user_id == admin.id && provider_id == provider.id
        ),
        "the link must be refused"
    );
    assert!(fx.identities(admin.id).await.is_empty());
    let stored = fx.reload(admin.id).await;
    assert_eq!(stored.oidc_provider_id, None);
    assert_eq!(stored.oidc_subject, None);
    assert_eq!(fx.user_count().await, 1);
}

#[tokio::test]
async fn a_privileged_account_links_once_its_holder_allows_it() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let admin = fx.user("admin@example.test", RoleType::Admin).await;

    let (_, allowed_until) = fx
        .service
        .allow_sso_link(admin.id, provider.id)
        .await
        .unwrap();
    assert!(allowed_until > Utc::now());
    assert!(allowed_until <= Utc::now() + ChronoDuration::minutes(SSO_LINK_PERMIT_MINUTES));

    let linked = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-admin", "admin@example.test"),
            &admin_role_claim(),
        )
        .await
        .unwrap();
    assert_eq!(linked.user.id, admin.id);
    assert_eq!(
        linked.resolution,
        OidcResolution::Linked {
            permit_used: true,
            permit_required: true
        }
    );
    assert_eq!(
        fx.identities(admin.id).await,
        vec![(provider.id, "subject-admin".to_string())]
    );
    assert!(
        user_sso_link_permits::Entity::find_by_id((admin.id, provider.id))
            .one(fx.db.db.as_ref())
            .await
            .unwrap()
            .is_none(),
        "the decision is spent by the link it allowed"
    );

    // Spent: it does not let a second identity in, at this or another provider.
    assert!(matches!(
        fx.service
            .resolve_user(
                provider.id,
                &claims("subject-other", "admin@example.test"),
                &admin_role_claim(),
            )
            .await,
        Err(OidcError::IdentityMismatch { .. })
    ));
    let second = fx.confirming_provider("second-directory").await;
    assert!(matches!(
        fx.service
            .resolve_user(
                second.id,
                &claims("subject-elsewhere", "admin@example.test"),
                &admin_role_claim(),
            )
            .await,
        Err(OidcError::PrivilegedLinkNotAllowed { .. })
    ));
}

#[tokio::test]
async fn an_expired_decision_does_not_allow_the_link() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let admin = fx.user("admin@example.test", RoleType::Admin).await;
    user_sso_link_permits::ActiveModel {
        user_id: Set(admin.id),
        provider_id: Set(provider.id),
        allowed_until: Set(Utc::now() - ChronoDuration::seconds(1)),
        ..Default::default()
    }
    .insert(fx.db.db.as_ref())
    .await
    .unwrap();

    assert!(matches!(
        fx.service
            .resolve_user(
                provider.id,
                &claims("subject-admin", "admin@example.test"),
                &admin_role_claim(),
            )
            .await,
        Err(OidcError::PrivilegedLinkNotAllowed { .. })
    ));
    assert!(fx.identities(admin.id).await.is_empty());
}

/// A provider without `confirm_privileged_roles` (every provider that existed
/// before the switch) links a privileged account by email as it always did.
/// This is the upgrade case: an administrator bound at one provider, whose
/// link at a second one was overwritten by the single pair `users` kept, signs
/// in through the second provider again and is let in.
#[tokio::test]
async fn a_provider_without_the_switch_links_a_privileged_account_as_before() {
    let Some(fx) = fixture().await else {
        return;
    };
    let first = fx.provider("first-directory").await;
    let second = fx.provider("second-directory").await;
    let admin = fx.user("admin@example.test", RoleType::Admin).await;
    user_oidc_identities::ActiveModel {
        user_id: Set(admin.id),
        provider_id: Set(first.id),
        subject: Set("subject-first".to_string()),
        ..Default::default()
    }
    .insert(fx.db.db.as_ref())
    .await
    .unwrap();

    let linked = fx
        .service
        .resolve_user(
            second.id,
            &claims("subject-second", "admin@example.test"),
            &admin_role_claim(),
        )
        .await
        .unwrap();

    assert_eq!(linked.user.id, admin.id);
    assert_eq!(linked.resolution, LINKED);
    let mut expected = vec![
        (first.id, "subject-first".to_string()),
        (second.id, "subject-second".to_string()),
    ];
    expected.sort();
    assert_eq!(fx.identities(admin.id).await, expected);
}

/// The Cloud-managed provider only admits identities Temps Cloud asserts are
/// an owner or admin of this instance, so it keeps linking by email.
#[tokio::test]
async fn the_cloud_managed_provider_still_links_a_privileged_account() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx
        .service
        .upsert_managed_cloud_provider(ManagedCloudOidcConfig {
            issuer: ISSUER.to_string(),
            client_id: "console".to_string(),
            client_secret: "console-secret".to_string(),
        })
        .await
        .unwrap();
    let admin = fx.user("owner@example.test", RoleType::Admin).await;

    let linked = fx
        .service
        .resolve_user(
            provider.id,
            &claims("cloud-subject", "owner@example.test"),
            &serde_json::json!({ crate::oidc_service::CLOUD_MANAGED_OIDC_ROLE_CLAIM: "owner" }),
        )
        .await
        .unwrap();

    assert_eq!(linked.user.id, admin.id);
    assert_eq!(linked.resolution, LINKED);
}

/// The reset is selected by the user's primary key: it removes that user's
/// identities and sessions and nobody else's, then lets the user link again.
#[tokio::test]
async fn resetting_the_link_unbinds_the_user_ends_their_sessions_and_lets_them_link_again() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let account = fx.user("admin@example.test", RoleType::Admin).await;
    let neighbour = fx.user("neighbour@example.test", RoleType::User).await;
    fx.service
        .allow_sso_link(account.id, provider.id)
        .await
        .unwrap();
    for (subject, email) in [
        ("subject-old", "admin@example.test"),
        ("subject-neighbour", "neighbour@example.test"),
    ] {
        fx.service
            .resolve_user(provider.id, &claims(subject, email), &no_groups())
            .await
            .unwrap();
    }
    let origin = format!("oidc:{}", provider.id);
    fx.session(account.id, Some(&origin)).await;
    fx.session(account.id, None).await;
    let neighbour_session = fx.session(neighbour.id, Some(&origin)).await;
    // The sign-in above claimed no role, and the only administrator keeps
    // theirs, so the relink below needs the reset's decision.
    assert_eq!(fx.role_names(account.id).await, vec!["admin".to_string()]);

    let reset = fx
        .service
        .reset_user_sso_link(account.id, provider.id, &Clearance::Settled)
        .await
        .unwrap();

    assert_eq!(reset.identities_removed, 1);
    assert_eq!(reset.sessions_revoked, 2);
    assert!(reset.link_allowed_until > Utc::now());
    assert_eq!(reset.user.oidc_provider_id, None);
    assert_eq!(reset.user.oidc_subject, None);
    assert!(fx.identities(account.id).await.is_empty());
    assert_eq!(fx.session_count(account.id).await, 0);

    assert_eq!(
        fx.identities(neighbour.id).await,
        vec![(provider.id, "subject-neighbour".to_string())],
        "another user's identity survives"
    );
    assert!(
        sessions::Entity::find_by_id(neighbour_session)
            .one(fx.db.db.as_ref())
            .await
            .unwrap()
            .is_some(),
        "another user's session survives"
    );
    let stored_neighbour = fx.reload(neighbour.id).await;
    assert_eq!(
        stored_neighbour.oidc_subject.as_deref(),
        Some("subject-neighbour")
    );

    // The replaced identity links, even onto the privileged account.
    let relinked = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-new", "admin@example.test"),
            &admin_role_claim(),
        )
        .await
        .unwrap();
    assert_eq!(relinked.user.id, account.id);
    assert_eq!(
        relinked.resolution,
        OidcResolution::Linked {
            permit_used: true,
            permit_required: true
        }
    );
    // The identity that was removed no longer signs the account in.
    assert!(matches!(
        fx.service
            .resolve_user(
                provider.id,
                &claims("subject-old", "admin@example.test"),
                &no_groups(),
            )
            .await,
        Err(OidcError::IdentityMismatch { .. })
    ));
}

#[tokio::test]
async fn link_decisions_refuse_a_missing_or_deleted_user_or_provider() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let active = fx.user("active@example.test", RoleType::User).await;
    let account = fx.user("person@example.test", RoleType::User).await;
    fx.service
        .user_service
        .delete_user(account.id)
        .await
        .unwrap();

    assert!(matches!(
        fx.service.reset_user_sso_link(i32::MAX, provider.id, &Clearance::Settled).await,
        Err(OidcError::UserNotFound { user_id }) if user_id == i32::MAX
    ));
    assert!(matches!(
        fx.service.allow_sso_link(i32::MAX, provider.id).await,
        Err(OidcError::UserNotFound { user_id }) if user_id == i32::MAX
    ));
    assert!(matches!(
        fx.service.reset_user_sso_link(account.id, provider.id, &Clearance::Settled).await,
        Err(OidcError::UserDeleted { user_id }) if user_id == account.id
    ));
    assert!(matches!(
        fx.service.allow_sso_link(account.id, provider.id).await,
        Err(OidcError::UserDeleted { user_id }) if user_id == account.id
    ));
    assert!(matches!(
        fx.service.reset_user_sso_link(active.id, i32::MAX, &Clearance::Settled).await,
        Err(OidcError::ProviderNotFound { provider_id }) if provider_id == i32::MAX
    ));
    assert!(matches!(
        fx.service.allow_sso_link(active.id, i32::MAX).await,
        Err(OidcError::ProviderNotFound { provider_id }) if provider_id == i32::MAX
    ));
    assert_eq!(
        user_sso_link_permits::Entity::find()
            .count(fx.db.db.as_ref())
            .await
            .unwrap(),
        0
    );
}

async fn open_elevation(fx: &Fixture, user_id: i32) -> Option<sso_role_elevations::Model> {
    sso_role_elevations::Entity::find_by_id(user_id)
        .one(fx.db.db.as_ref())
        .await
        .unwrap()
}

/// The id of the request `user_id` has open.
async fn first_request_id(fx: &Fixture, user_id: i32) -> uuid::Uuid {
    open_elevation(fx, user_id)
        .await
        .expect("a request is open")
        .request_id
}

/// A provider that confirms privileged roles provisions an account whose
/// claims say admin as an ordinary user, and leaves the role for an
/// administrator.
#[tokio::test]
async fn a_provisioned_account_does_not_get_a_privileged_role_by_itself() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider_with("directory", true, "user").await;

    let resolved = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-new", "new@example.test"),
            &admin_role_claim(),
        )
        .await
        .unwrap();

    assert_eq!(resolved.resolution, OidcResolution::Provisioned);
    assert_eq!(
        fx.role_names(resolved.user.id).await,
        vec!["user".to_string()]
    );
    assert_eq!(
        resolved.pending_elevation,
        Some(PendingElevation {
            requested_role: RoleType::Admin,
            granted_role: RoleType::User,
        })
    );
    // The role reported for the audit record is the one it has, not the one
    // it asked for.
    assert_eq!(resolved.granted_role, Some(RoleType::User));
    assert!(resolved.removed_roles.is_empty());
    let request = open_elevation(&fx, resolved.user.id)
        .await
        .expect("a request");
    assert_eq!(request.provider_id, provider.id);
    assert_eq!(request.requested_role, "admin");
    assert_eq!(request.granted_role, "user");
}

/// A privileged `default_role` would grant what is being withheld, so the
/// lowest role is used instead.
#[tokio::test]
async fn a_privileged_default_role_is_not_the_fallback() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider_with("directory", true, "admin").await;
    let resolved = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-new", "new@example.test"),
            &admin_role_claim(),
        )
        .await
        .unwrap();
    assert_eq!(
        fx.role_names(resolved.user.id).await,
        vec!["user".to_string()]
    );
    assert!(open_elevation(&fx, resolved.user.id).await.is_some());
}

/// An existing user whose claims would raise them keeps their role until an
/// administrator confirms; after that the claims keep the role and no request
/// is opened again. When the claims stop asking, a stale request closes.
#[tokio::test]
async fn role_sync_does_not_raise_an_existing_user_until_an_admin_confirms() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider_with("directory", true, "user").await;
    let account = fx.user("person@example.test", RoleType::User).await;
    let neighbour = fx.user("neighbour@example.test", RoleType::User).await;

    let first = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &admin_role_claim(),
        )
        .await
        .unwrap();
    assert_eq!(first.user.id, account.id);
    assert_eq!(fx.role_names(account.id).await, vec!["user".to_string()]);
    assert!(first.pending_elevation.is_some());
    assert_eq!(first.granted_role, None);
    assert!(open_elevation(&fx, account.id).await.is_some());

    // The session the sign-in issued without the role (it passed the sign-in
    // requirements for a user without it) does not carry the role once
    // granted: confirming ends it, and the neighbour's session stays.
    fx.session(account.id, None).await;
    fx.session(neighbour.id, None).await;
    let request_id = first_request_id(&fx, account.id).await;
    let confirmed = fx
        .service
        .confirm_role_elevation(account.id, request_id, &Clearance::Settled)
        .await
        .unwrap();
    assert_eq!(confirmed.sessions_revoked, 1);
    assert_eq!(fx.session_count(account.id).await, 0);
    assert_eq!(fx.session_count(neighbour.id).await, 1);
    assert_eq!(fx.role_names(account.id).await, vec!["admin".to_string()]);
    assert!(open_elevation(&fx, account.id).await.is_none());
    assert_eq!(
        fx.role_names(neighbour.id).await,
        vec!["user".to_string()],
        "confirming one user's request touches nobody else"
    );

    // Once held, the claims keep it.
    let again = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &admin_role_claim(),
        )
        .await
        .unwrap();
    assert!(again.pending_elevation.is_none());
    assert_eq!(fx.role_names(account.id).await, vec!["admin".to_string()]);

    // Claims that drop the role still demote, as they always have, while
    // someone else administers the instance.
    fx.user("another-admin@example.test", RoleType::Admin).await;
    fx.service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    assert_eq!(fx.role_names(account.id).await, vec!["user".to_string()]);

    // A request a later sign-in no longer makes is closed by it.
    fx.service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &admin_role_claim(),
        )
        .await
        .unwrap();
    assert!(open_elevation(&fx, account.id).await.is_some());
    fx.service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    assert!(open_elevation(&fx, account.id).await.is_none());
}

/// A provider that existed before the column (false) grants what its
/// claims say, as before: no request is recorded.
#[tokio::test]
async fn the_legacy_default_grants_claimed_roles_as_before() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider_with("directory", false, "user").await;
    let provisioned = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-new", "new@example.test"),
            &admin_role_claim(),
        )
        .await
        .unwrap();
    assert_eq!(
        fx.role_names(provisioned.user.id).await,
        vec!["admin".to_string()]
    );
    assert!(provisioned.pending_elevation.is_none());
    assert_eq!(provisioned.granted_role, Some(RoleType::Admin));
    assert!(open_elevation(&fx, provisioned.user.id).await.is_none());

    let existing = fx.user("person@example.test", RoleType::User).await;
    fx.service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &admin_role_claim(),
        )
        .await
        .unwrap();
    assert_eq!(fx.role_names(existing.id).await, vec!["admin".to_string()]);
    assert!(open_elevation(&fx, existing.id).await.is_none());
}

impl Fixture {
    async fn role_id(&self, name: &str) -> i32 {
        temps_entities::roles::Entity::find()
            .filter(temps_entities::roles::Column::Name.eq(name))
            .one(self.db.db.as_ref())
            .await
            .unwrap()
            .unwrap()
            .id
    }

    /// A session row for `token`, stored as `create_session` stores it.
    async fn session_for_token(&self, user_id: i32, token: &str) {
        sessions::ActiveModel {
            user_id: Set(user_id),
            session_token: Set(crate::auth_service::stored_session_token(token)),
            expires_at: Set(Utc::now() + ChronoDuration::days(1)),
            mfa_pending: Set(false),
            ..Default::default()
        }
        .insert(self.db.db.as_ref())
        .await
        .unwrap();
    }

    async fn token_exists(&self, token: &str) -> bool {
        sessions::Entity::find()
            .filter(
                sessions::Column::SessionToken.eq(crate::auth_service::stored_session_token(token)),
            )
            .one(self.db.db.as_ref())
            .await
            .unwrap()
            .is_some()
    }
}

/// A sign-in that resolved its account before an administrator reset the
/// link must not keep the session it creates after the reset, even once the
/// same identity is bound again; a sign-in whose identity is still bound
/// keeps its session.
#[tokio::test]
async fn a_sign_in_racing_a_link_reset_keeps_no_session() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let account = fx.user("person@example.test", RoleType::User).await;
    let old = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-old", "person@example.test"),
            &no_groups(),
        )
        .await
        .unwrap()
        .identity_id;

    fx.session_for_token(account.id, "bound-token").await;
    fx.service
        .assert_identity_bound_for_credential(
            account.id,
            provider.id,
            old,
            SignInCredential::Session("bound-token"),
        )
        .await
        .expect("a sign-in whose identity is still bound keeps its session");
    assert!(fx.token_exists("bound-token").await);

    fx.service
        .reset_user_sso_link(account.id, provider.id, &Clearance::Settled)
        .await
        .unwrap();
    // The very same identity links again under the decision the reset
    // opened: a new link, which did not earn the old sign-in's session.
    fx.service
        .resolve_user(
            provider.id,
            &claims("subject-old", "person@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();

    // The old sign-in's session lands after the reset deleted every session
    // it could see.
    fx.session_for_token(account.id, "raced-token").await;
    let err = fx
        .service
        .assert_identity_bound_for_credential(
            account.id,
            provider.id,
            old,
            SignInCredential::Session("raced-token"),
        )
        .await
        .expect_err("a sign-in through an identity the reset removed must fail closed");
    assert!(matches!(
        err,
        OidcError::LinkResetDuringLogin { user_id, provider_id }
            if user_id == account.id && provider_id == provider.id
    ));
    assert!(
        !fx.token_exists("raced-token").await,
        "the session the losing sign-in created is deleted again"
    );
}

/// A sign-in that withdraws a role request while an administrator is
/// confirming it waits for the confirmation, then syncs from the confirmed
/// state: claims that no longer name the privileged role leave the user
/// without it, never with a role the latest sign-in withdrew.
#[tokio::test]
async fn a_sign_in_racing_a_confirmation_syncs_from_the_confirmed_roles() {
    use sea_orm::{QuerySelect, TransactionTrait};
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider_with("directory", true, "user").await;
    fx.user("another-admin@example.test", RoleType::Admin).await;
    let account = fx.user("person@example.test", RoleType::User).await;
    fx.service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &admin_role_claim(),
        )
        .await
        .unwrap();
    assert!(open_elevation(&fx, account.id).await.is_some());

    // A confirmation in progress: it holds the user's row lock, the lock
    // `confirm_role_elevation` takes, and grants the request under it.
    let confirmation = fx.db.db.begin().await.unwrap();
    users::Entity::find_by_id(account.id)
        .lock_exclusive()
        .one(&confirmation)
        .await
        .unwrap()
        .unwrap();
    let admin_id = fx.role_id("admin").await;
    let user_id = fx.role_id("user").await;
    let confirmation_pid = crate::test_locks::backend_pid(&confirmation).await;
    let withdrawn = claims("subject-1", "person@example.test");
    let no_role = no_groups();

    let (signed_in, ()) = tokio::join!(
        // The IdP no longer claims the privileged role.
        fx.service.resolve_user(provider.id, &withdrawn, &no_role),
        async {
            crate::test_locks::wait_until_blocked_by(
                fx.db.db.as_ref(),
                confirmation_pid,
                crate::test_locks::REACHES_LOCK_WITHIN,
            )
            .await;
            let now = Utc::now();
            temps_entities::user_roles::ActiveModel {
                user_id: Set(account.id),
                role_id: Set(admin_id),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&confirmation)
            .await
            .unwrap();
            temps_entities::user_roles::Entity::delete_many()
                .filter(temps_entities::user_roles::Column::UserId.eq(account.id))
                .filter(temps_entities::user_roles::Column::RoleId.eq(user_id))
                .exec(&confirmation)
                .await
                .unwrap();
            sso_role_elevations::Entity::delete_by_id(account.id)
                .exec(&confirmation)
                .await
                .unwrap();
            confirmation.commit().await.unwrap();
        }
    );

    assert!(signed_in.unwrap().pending_elevation.is_none());
    assert_eq!(
        fx.role_names(account.id).await,
        vec!["user".to_string()],
        "the sign-in ran after the confirmation and dropped the role its claims no longer name"
    );
    assert!(open_elevation(&fx, account.id).await.is_none());
}

impl Fixture {
    /// Store a password credential on `user_id` as the auth service does.
    async fn set_password_token(
        &self,
        user_id: i32,
        purpose: crate::auth_service::PasswordTokenPurpose,
        token: &str,
    ) {
        let mut user: users::ActiveModel = self.reload(user_id).await.into();
        user.must_change_password = Set(true);
        user.password_reset_token = Set(Some(purpose.stored_value(token)));
        user.password_reset_expires = Set(Some(Utc::now() + ChronoDuration::minutes(15)));
        user.update(self.db.db.as_ref()).await.unwrap();
    }

    async fn password_token(&self, user_id: i32) -> Option<String> {
        self.reload(user_id).await.password_reset_token
    }
}

/// The first-login password change an SSO callback issues to an account that
/// still has a temporary password sets that account's password, so a link
/// reset ends it like a session, in either order: a credential checked
/// before the reset is cleared by the reset, and one issued after it is
/// discarded by the check. A credential whose identity is still bound stays.
#[tokio::test]
async fn a_password_change_racing_a_link_reset_does_not_survive_it() {
    use crate::auth_service::PasswordTokenPurpose::FirstLogin;

    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let account = fx.user("temporary@example.test", RoleType::User).await;
    let old = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-old", "temporary@example.test"),
            &no_groups(),
        )
        .await
        .unwrap()
        .identity_id;

    // Still bound: the credential is kept.
    fx.set_password_token(account.id, FirstLogin, "checked-first")
        .await;
    fx.service
        .assert_identity_bound_for_credential(
            account.id,
            provider.id,
            old,
            SignInCredential::RequiredPasswordChange("checked-first"),
        )
        .await
        .expect("a sign-in whose identity is still bound keeps its password change");
    assert_eq!(
        fx.password_token(account.id).await,
        Some(FirstLogin.stored_value("checked-first"))
    );

    // The check committed first: the reset clears what it let through.
    fx.service
        .reset_user_sso_link(account.id, provider.id, &Clearance::Settled)
        .await
        .unwrap();
    let after_reset = fx.reload(account.id).await;
    assert_eq!(after_reset.password_reset_token, None);
    assert_eq!(after_reset.password_reset_expires, None);
    assert!(after_reset.must_change_password);

    // The reset committed first: the credential issued after it is
    // discarded, even once a replacement identity is bound.
    fx.service
        .resolve_user(
            provider.id,
            &claims("subject-new", "temporary@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    fx.set_password_token(account.id, FirstLogin, "issued-after")
        .await;
    let err = fx
        .service
        .assert_identity_bound_for_credential(
            account.id,
            provider.id,
            old,
            SignInCredential::RequiredPasswordChange("issued-after"),
        )
        .await
        .expect_err("a password change through an identity the reset removed must fail closed");
    assert!(matches!(
        err,
        OidcError::LinkResetDuringLogin { user_id, provider_id }
            if user_id == account.id && provider_id == provider.id
    ));
    assert_eq!(fx.password_token(account.id).await, None);
}

/// A reset clears only a first-login credential. An email-reset token on the
/// same account is the address holder's own and stays, and a neighbour's
/// first-login credential is not touched.
#[tokio::test]
async fn a_link_reset_leaves_other_password_tokens_alone() {
    use crate::auth_service::PasswordTokenPurpose::{EmailReset, FirstLogin};

    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let account = fx.user("person@example.test", RoleType::User).await;
    let neighbour = fx.user("neighbour@example.test", RoleType::User).await;
    fx.service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    fx.set_password_token(account.id, EmailReset, "emailed")
        .await;
    fx.set_password_token(neighbour.id, FirstLogin, "neighbour")
        .await;

    fx.service
        .reset_user_sso_link(account.id, provider.id, &Clearance::Settled)
        .await
        .unwrap();

    assert_eq!(
        fx.password_token(account.id).await,
        Some(EmailReset.stored_value("emailed"))
    );
    assert_eq!(
        fx.password_token(neighbour.id).await,
        Some(FirstLogin.stored_value("neighbour"))
    );
}

/// Two first sign-ins by the same identity race to link the account: the one
/// that binds it is `Linked`, and the one that finds the binding already in
/// place is `Returning`, so the link is audited once.
#[tokio::test]
async fn a_concurrent_first_sign_in_that_finds_the_binding_is_returning() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let account = fx.user("person@example.test", RoleType::User).await;

    let first = fx
        .service
        .link_identity(
            &provider,
            account.id,
            "person@example.test",
            "subject-1",
            true,
            RoleType::User,
        )
        .await
        .unwrap();
    assert_eq!(first.resolution, LINKED);

    // The second request matched the account by email before the first one
    // committed, so it reaches the link step with the binding already there.
    let second = fx
        .service
        .link_identity(
            &provider,
            account.id,
            "person@example.test",
            "subject-1",
            true,
            RoleType::User,
        )
        .await
        .unwrap();
    assert_eq!(second.resolution, OidcResolution::Returning);
    assert_eq!(second.identity_id, first.identity_id);
    assert_eq!(
        fx.identities(account.id).await,
        vec![(provider.id, "subject-1".to_string())]
    );
}

/// A returning sign-in looks its identity up without a lock. If a link reset
/// lands before it writes, and the same identity is then bound to another
/// account, the returning sign-in re-checks the binding under the user lock
/// and writes nothing: the other account keeps its copy of the identity on
/// `users`, which provider teardown reads to find its sessions.
#[tokio::test]
async fn a_returning_sign_in_overtaken_by_a_reset_leaves_the_new_owner_alone() {
    use sea_orm::{QuerySelect, TransactionTrait};
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let first = fx.user("first@example.test", RoleType::User).await;
    let second = fx.user("second@example.test", RoleType::User).await;
    fx.service
        .resolve_user(
            provider.id,
            &claims("subject-1", "first@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();

    // The reset and the identity's move to the second account, held open
    // while the returning sign-in runs.
    let moved = fx.db.db.begin().await.unwrap();
    users::Entity::find_by_id(first.id)
        .lock_exclusive()
        .one(&moved)
        .await
        .unwrap();
    user_oidc_identities::Entity::delete_many()
        .filter(user_oidc_identities::Column::UserId.eq(first.id))
        .exec(&moved)
        .await
        .unwrap();
    let mut cleared: users::ActiveModel = users::Entity::find_by_id(first.id)
        .one(&moved)
        .await
        .unwrap()
        .unwrap()
        .into();
    cleared.oidc_provider_id = Set(None);
    cleared.oidc_subject = Set(None);
    cleared.update(&moved).await.unwrap();
    user_oidc_identities::ActiveModel {
        user_id: Set(second.id),
        provider_id: Set(provider.id),
        subject: Set("subject-1".to_string()),
        ..Default::default()
    }
    .insert(&moved)
    .await
    .unwrap();
    let mut owner: users::ActiveModel = second.clone().into();
    owner.oidc_provider_id = Set(Some(provider.id));
    owner.oidc_subject = Set(Some("subject-1".to_string()));
    owner.update(&moved).await.unwrap();

    let moved_pid = crate::test_locks::backend_pid(&moved).await;
    let returning_claims = claims("subject-1", "first@example.test");
    let groups = no_groups();
    let (returning, ()) = tokio::join!(
        fx.service
            .resolve_user(provider.id, &returning_claims, &groups),
        async {
            // Only once the unlocked lookup is behind it, and it waits on the
            // user lock: committing earlier would show it the new owner.
            crate::test_locks::wait_until_blocked_by(
                fx.db.db.as_ref(),
                moved_pid,
                crate::test_locks::REACHES_LOCK_WITHIN,
            )
            .await;
            moved.commit().await.unwrap();
        }
    );
    assert!(
        matches!(
            returning,
            Err(OidcError::LinkResetDuringLogin { user_id, provider_id })
                if user_id == first.id && provider_id == provider.id
        ),
        "{:?}",
        returning.as_ref().err()
    );
    let reload = |id: i32| {
        let db = fx.db.db.clone();
        async move {
            users::Entity::find_by_id(id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
        }
    };
    let second_now = reload(second.id).await;
    assert_eq!(second_now.oidc_provider_id, Some(provider.id));
    assert_eq!(second_now.oidc_subject.as_deref(), Some("subject-1"));
    let first_now = reload(first.id).await;
    assert_eq!(first_now.oidc_provider_id, None);
    assert_eq!(first_now.oidc_subject, None);
}

/// Linking an identity and syncing the roles its sign-in resolved to commit
/// together: a role sync that fails leaves no binding, so no link exists
/// without the audit record the callback writes after a successful
/// resolution, and a retry links (and is audited) as a first sign-in.
#[tokio::test]
async fn a_failed_role_sync_leaves_no_link() {
    use sea_orm::ConnectionTrait;
    let Some(fx) = fixture().await else {
        return;
    };
    // Confirmation on and `admin` as the default role: the sign-in records
    // a request, which the dropped table makes fail.
    let provider = fx.provider_with("directory", true, "admin").await;
    let account = fx.user("person@example.test", RoleType::User).await;
    fx.db
        .db
        .execute_unprepared("DROP TABLE sso_role_elevations")
        .await
        .unwrap();

    let failed = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &no_groups(),
        )
        .await;
    assert!(
        matches!(failed, Err(OidcError::Database(_))),
        "{:?}",
        failed.as_ref().err()
    );
    assert!(fx.identities(account.id).await.is_empty());
    let user = users::Entity::find_by_id(account.id)
        .one(fx.db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user.oidc_provider_id, None);
    assert_eq!(user.oidc_subject, None);
}
