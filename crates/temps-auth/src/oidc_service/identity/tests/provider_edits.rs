// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What disabling, re-pointing and deleting a provider end, and the races
//! with a sign-in or a role confirmation in progress.

use sea_orm::{QuerySelect, TransactionTrait};
use temps_entities::oidc_login_states;

use super::*;
use crate::ingress_grants::test_support::{is_revoked, live_grant};
use crate::oidc_service::{ProviderAccessEnded, ProviderEditAuthority};
use crate::oidc_types::UpdateOidcProviderRequest;

fn no_change() -> UpdateOidcProviderRequest {
    UpdateOidcProviderRequest {
        name: None,
        issuer_url: None,
        client_id: None,
        client_secret: None,
        scopes: None,
        jit_provisioning: None,
        enabled: None,
        template: None,
        group_claim: None,
        role_claim: None,
        default_role: None,
        trust_idp_email: None,
        confirm_privileged_roles: None,
        unlink_users: None,
    }
}

fn enabled(enabled: bool) -> UpdateOidcProviderRequest {
    UpdateOidcProviderRequest {
        enabled: Some(enabled),
        ..no_change()
    }
}

/// Another spelling of the issuer, or another issuer with the unlink accepted.
fn issuer(issuer_url: &str) -> UpdateOidcProviderRequest {
    UpdateOidcProviderRequest {
        issuer_url: Some(issuer_url.to_string()),
        unlink_users: Some(true),
        ..no_change()
    }
}

impl Fixture {
    async fn edit(&self, provider_id: i32, edit: UpdateOidcProviderRequest) -> ProviderAccessEnded {
        self.service
            .update_provider(
                provider_id,
                edit,
                ProviderEditAuthority::SignInRules,
                &Clearance::Settled,
            )
            .await
            .unwrap()
            .ended
    }

    /// Sign in at `provider`, asking for the admin role it withholds.
    async fn member(&self, provider: &oidc_providers::Model, subject: &str, email: &str) -> i32 {
        self.service
            .resolve_user(provider.id, &claims(subject, email), &admin_role_claim())
            .await
            .unwrap()
            .user
            .id
    }

    async fn login_state(&self, provider_id: i32, state: &str) {
        oidc_login_states::ActiveModel {
            state: Set(state.to_string()),
            nonce: Set("nonce".to_string()),
            pkce_verifier: Set("verifier".to_string()),
            provider_id: Set(provider_id),
            return_to: Set(None),
            expires_at: Set(Utc::now() + ChronoDuration::minutes(10)),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(self.db.db.as_ref())
        .await
        .unwrap();
    }

    async fn login_states(&self, provider_id: i32) -> u64 {
        oidc_login_states::Entity::find()
            .filter(oidc_login_states::Column::ProviderId.eq(provider_id))
            .count(self.db.db.as_ref())
            .await
            .unwrap()
    }
}

/// Disabling a provider withdraws the requests its sign-ins opened, with the
/// sessions they issued. The identities stay, and another provider's users
/// keep everything.
#[tokio::test]
async fn disabling_a_provider_withdraws_its_role_requests() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let other = fx.confirming_provider("other-directory").await;
    let person = fx
        .member(&provider, "subject-1", "person@example.test")
        .await;
    let neighbour = fx
        .member(&other, "subject-n", "neighbour@example.test")
        .await;
    let request_id = first_request_id(&fx, person).await;
    fx.session(person, Some(&format!("oidc:{}", provider.id)))
        .await;
    fx.session(neighbour, Some(&format!("oidc:{}", other.id)))
        .await;

    let ended = fx.edit(provider.id, enabled(false)).await;
    assert_eq!(
        ended,
        ProviderAccessEnded {
            identities_unlinked: 0,
            role_requests_withdrawn: 1,
            sessions_revoked: 1,
        }
    );
    assert!(open_elevation(&fx, person).await.is_none());
    assert_eq!(fx.session_count(person).await, 0);
    assert!(matches!(
        fx.service.confirm_role_elevation(person, request_id, &Clearance::Settled).await,
        Err(OidcError::RoleElevationNotFound { user_id }) if user_id == person
    ));
    assert_eq!(fx.role_names(person).await, vec!["user".to_string()]);
    assert_eq!(fx.identities(person).await.len(), 1, "the link stays");

    assert!(open_elevation(&fx, neighbour).await.is_some());
    assert_eq!(fx.session_count(neighbour).await, 1);

    // Turned on again, the same person signs in as before.
    assert_eq!(
        fx.edit(provider.id, enabled(true)).await,
        ProviderAccessEnded::default()
    );
    assert_eq!(
        fx.member(&provider, "subject-1", "person@example.test")
            .await,
        person
    );
}

/// Someone linked at two providers may hold a grant from either session, so
/// turning one provider off or removing it ends the grant wherever the last
/// sign-in was.
#[tokio::test]
async fn ending_a_provider_ends_the_grants_of_everyone_linked_there() {
    let Some(fx) = fixture().await else {
        return;
    };
    let db = fx.db.db.clone();
    let other = fx.confirming_provider("other-directory").await;
    let neighbour = fx
        .member(&other, "subject-n", "neighbour@example.test")
        .await;
    let neighbour_grant = live_grant(&db, neighbour).await;

    for (name, delete) in [("disabled", false), ("deleted", true)] {
        let provider = fx.confirming_provider(name).await;
        let email = format!("{name}@example.test");
        let both = fx.member(&provider, "subject-b", &email).await;
        let last_sign_in = fx.member(&other, &format!("subject-{name}"), &email).await;
        assert_eq!(both, last_sign_in);
        assert_eq!(fx.reload(both).await.oidc_provider_id, Some(other.id));
        let grant = live_grant(&db, both).await;

        if delete {
            fx.service.delete_provider(provider.id).await.unwrap();
        } else {
            fx.edit(provider.id, enabled(false)).await;
        }

        assert!(is_revoked(&db, grant).await, "provider {name}");
        assert!(!is_revoked(&db, neighbour_grant).await, "provider {name}");
    }
}

/// A request recorded while the provider is disabled is not confirmable, and
/// a confirmation that starts while the provider is being disabled waits for
/// it and is then refused.
#[tokio::test]
async fn a_confirmation_racing_the_provider_being_disabled_grants_nothing() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let person = fx
        .member(&provider, "subject-1", "person@example.test")
        .await;
    let request_id = first_request_id(&fx, person).await;

    // The edit, up to its commit: the provider row, exclusively. The request
    // is left in place so the refusal below is the provider's state alone.
    let disabling = fx.db.db.begin().await.unwrap();
    let row = oidc_providers::Entity::find_by_id(provider.id)
        .lock_exclusive()
        .one(&disabling)
        .await
        .unwrap()
        .unwrap();
    let mut row: oidc_providers::ActiveModel = row.into();
    row.enabled = Set(false);
    row.update(&disabling).await.unwrap();
    let disabling_pid = crate::test_locks::backend_pid(&disabling).await;

    let (confirmed, ()) = tokio::join!(
        fx.service
            .confirm_role_elevation(person, request_id, &Clearance::Settled),
        async {
            crate::test_locks::wait_until_blocked_by(
                fx.db.db.as_ref(),
                disabling_pid,
                crate::test_locks::REACHES_LOCK_WITHIN,
            )
            .await;
            disabling.commit().await.unwrap();
        }
    );
    assert!(matches!(
        confirmed,
        Err(OidcError::RoleElevationProviderDisabled { user_id, provider_id })
            if user_id == person && provider_id == provider.id
    ));
    assert_eq!(fx.role_names(person).await, vec!["user".to_string()]);
}

/// The other order: a confirmation in progress holds the provider, so the
/// edit waits, and then withdraws what is still open.
#[tokio::test]
async fn disabling_waits_for_a_confirmation_in_progress() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let person = fx
        .member(&provider, "subject-1", "person@example.test")
        .await;

    let confirming = fx.db.db.begin().await.unwrap();
    oidc_providers::Entity::find_by_id(provider.id)
        .lock_shared()
        .one(&confirming)
        .await
        .unwrap();
    let confirming_pid = crate::test_locks::backend_pid(&confirming).await;
    let (ended, ()) = tokio::join!(fx.edit(provider.id, enabled(false)), async {
        crate::test_locks::wait_until_blocked_by(
            fx.db.db.as_ref(),
            confirming_pid,
            crate::test_locks::REACHES_LOCK_WITHIN,
        )
        .await;
        confirming.rollback().await.unwrap();
    });
    assert_eq!(ended.role_requests_withdrawn, 1);
    assert!(open_elevation(&fx, person).await.is_none());
}

/// Deleting a provider takes its requests with it, and a confirmation that
/// was waiting for the deletion finds nothing to grant.
#[tokio::test]
async fn a_confirmation_racing_the_provider_being_deleted_grants_nothing() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let other = fx.confirming_provider("other-directory").await;
    let person = fx
        .member(&provider, "subject-1", "person@example.test")
        .await;
    let neighbour = fx
        .member(&other, "subject-n", "neighbour@example.test")
        .await;
    let request_id = first_request_id(&fx, person).await;

    let deleting = fx.db.db.begin().await.unwrap();
    oidc_providers::Entity::delete_by_id(provider.id)
        .exec(&deleting)
        .await
        .unwrap();
    let deleting_pid = crate::test_locks::backend_pid(&deleting).await;
    let (confirmed, ()) = tokio::join!(
        fx.service
            .confirm_role_elevation(person, request_id, &Clearance::Settled),
        async {
            crate::test_locks::wait_until_blocked_by(
                fx.db.db.as_ref(),
                deleting_pid,
                crate::test_locks::REACHES_LOCK_WITHIN,
            )
            .await;
            deleting.commit().await.unwrap();
        }
    );
    assert!(matches!(
        confirmed,
        Err(OidcError::RoleElevationNotFound { user_id }) if user_id == person
    ));
    assert_eq!(fx.role_names(person).await, vec!["user".to_string()]);

    // The service's own deletion does the same, for its provider only.
    let third = fx.confirming_provider("third-directory").await;
    let colleague = fx
        .member(&third, "subject-3", "colleague@example.test")
        .await;
    fx.service.delete_provider(third.id).await.unwrap();
    assert!(open_elevation(&fx, colleague).await.is_none());
    assert!(open_elevation(&fx, neighbour).await.is_some());
}

/// Pointing a provider at another issuer ends everything the old one vouched
/// for: a subject the new issuer assigns must not sign in as whoever had it
/// at the old one.
#[tokio::test]
async fn another_issuer_unlinks_the_providers_users() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let other = fx.confirming_provider("other-directory").await;
    let person = fx
        .member(&provider, "subject-1", "person@example.test")
        .await;
    let neighbour = fx
        .member(&other, "subject-n", "neighbour@example.test")
        .await;
    // Linked here, but signed in through the other provider last.
    let both = fx.member(&provider, "subject-b", "both@example.test").await;
    fx.member(&other, "subject-b-other", "both@example.test")
        .await;
    let here = format!("oidc:{}", provider.id);
    let elsewhere = format!("oidc:{}", other.id);
    fx.session(person, Some(&here)).await;
    fx.session(both, Some(&here)).await;
    let both_elsewhere = fx.session(both, Some(&elsewhere)).await;
    fx.session(neighbour, Some(&elsewhere)).await;
    let db = fx.db.db.clone();
    let person_grant = live_grant(&db, person).await;
    let both_grant = live_grant(&db, both).await;
    let neighbour_grant = live_grant(&db, neighbour).await;
    fx.login_state(provider.id, "state-here").await;
    fx.login_state(other.id, "state-elsewhere").await;

    // Not before the administrator accepts it, and then nothing is saved.
    let refused = fx
        .service
        .update_provider(
            provider.id,
            UpdateOidcProviderRequest {
                unlink_users: None,
                ..issuer("https://new-idp.example.test")
            },
            ProviderEditAuthority::SignInRules,
            &Clearance::Settled,
        )
        .await;
    assert!(matches!(
        refused,
        Err(OidcError::ProviderEditUnlinksUsers { provider_id, linked_users: 2, held_admins: 0 })
            if provider_id == provider.id
    ));
    assert_eq!(
        fx.service
            .get_provider(provider.id)
            .await
            .unwrap()
            .issuer_url,
        provider.issuer_url
    );
    assert_eq!(fx.identities(person).await.len(), 1);
    assert_eq!(fx.session_count(person).await, 1);

    let ended = fx
        .edit(provider.id, issuer("https://new-idp.example.test"))
        .await;

    assert_eq!(ended.identities_unlinked, 2);
    assert_eq!(ended.sessions_revoked, 2);
    assert!(fx.identities(person).await.is_empty());
    let stored = fx.reload(person).await;
    assert_eq!(stored.oidc_provider_id, None);
    assert_eq!(stored.oidc_subject, None);
    assert_eq!(fx.session_count(person).await, 0);
    assert!(open_elevation(&fx, person).await.is_none());
    assert!(is_revoked(&db, person_grant).await);
    assert!(
        is_revoked(&db, both_grant).await,
        "it may come from the session that ended here"
    );
    assert_eq!(fx.login_states(provider.id).await, 0);

    // Only what came from this provider.
    assert_eq!(
        fx.identities(both).await,
        vec![(other.id, "subject-b-other".to_string())]
    );
    assert_eq!(fx.session_count(both).await, 1);
    assert!(sessions::Entity::find_by_id(both_elsewhere)
        .one(db.as_ref())
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        fx.reload(both).await.oidc_provider_id,
        Some(other.id),
        "the last sign-in was elsewhere and stays recorded"
    );
    assert_eq!(fx.identities(neighbour).await.len(), 1);
    assert_eq!(fx.session_count(neighbour).await, 1);
    assert!(open_elevation(&fx, neighbour).await.is_some());
    assert!(!is_revoked(&db, neighbour_grant).await);
    assert_eq!(fx.login_states(other.id).await, 1);

    // The same subject from the new issuer is somebody else.
    let stranger = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-1", "stranger@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    assert_ne!(stranger.user.id, person);
    // The person links again, by email, with their new subject.
    let relinked = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-new", "person@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    assert_eq!(relinked.user.id, person);
    assert_eq!(relinked.resolution, LINKED);
}

/// An administrator unlinked at a provider that confirms admin access does not
/// link again by themselves. The refusal says how many there are, and when
/// nobody would be left to allow a link the edit is not saved at all.
#[tokio::test]
async fn an_issuer_change_never_leaves_the_instance_without_an_administrator() {
    let Some(fx) = fixture().await else {
        return;
    };
    let db = fx.db.db.clone();
    let provider = fx.confirming_provider("directory").await;
    let other = fx.confirming_provider("other-directory").await;
    let member = fx
        .member(&provider, "subject-m", "member@example.test")
        .await;
    let admin = fx.user("admin@example.test", RoleType::Admin).await.id;
    bind_identity(db.as_ref(), admin, provider.id, "subject-a")
        .await
        .unwrap();
    fx.session(admin, Some(&format!("oidc:{}", provider.id)))
        .await;
    let attempt = |edit: UpdateOidcProviderRequest| {
        fx.service.update_provider(
            provider.id,
            edit,
            ProviderEditAuthority::SignInRules,
            &Clearance::Settled,
        )
    };
    let new_issuer = || issuer("https://new-idp.example.test");
    let locked_out = |outcome: Result<crate::oidc_service::ProviderUpdate, OidcError>| {
        matches!(
            outcome,
            Err(OidcError::ProviderEditLocksOutAdmins { provider_id }) if provider_id == provider.id
        )
    };
    // Asks first and names the administrator, so somebody can still sign in.
    let asks = |outcome: Result<crate::oidc_service::ProviderUpdate, OidcError>| {
        matches!(
            outcome,
            Err(OidcError::ProviderEditUnlinksUsers {
                linked_users: 2,
                held_admins: 1,
                ..
            })
        )
    };
    let unasked = || UpdateOidcProviderRequest {
        unlink_users: None,
        ..new_issuer()
    };
    let set_account = |password: bool, mfa: bool| {
        let db = db.clone();
        async move {
            users::ActiveModel {
                id: Set(admin),
                password_hash: Set(password.then(|| "hash".to_string())),
                mfa_enabled: Set(mfa),
                ..Default::default()
            }
            .update(db.as_ref())
            .await
            .unwrap();
        }
    };

    // The only administrator signs in only here: refused even when accepted.
    assert!(locked_out(attempt(new_issuer()).await));
    assert_eq!(
        fx.service
            .get_provider(provider.id)
            .await
            .unwrap()
            .issuer_url,
        provider.issuer_url
    );
    assert_eq!(fx.identities(admin).await.len(), 1);
    assert_eq!(fx.identities(member).await.len(), 1);
    assert_eq!(fx.session_count(admin).await, 1);

    // An identity at another provider is a way in while that one is enabled.
    bind_identity(db.as_ref(), admin, other.id, "subject-a")
        .await
        .unwrap();
    assert!(asks(attempt(unasked()).await));
    fx.edit(other.id, enabled(false)).await;
    assert!(locked_out(attempt(unasked()).await));

    // So is a password, with a second factor when administrators need one.
    set_account(true, false).await;
    assert!(asks(attempt(unasked()).await));
    temps_entities::settings::Entity::delete_many()
        .exec(db.as_ref())
        .await
        .unwrap();
    temps_entities::settings::ActiveModel {
        id: Set(1),
        data: Set(serde_json::json!({ "require_mfa_for_admins": true })),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    assert!(locked_out(attempt(unasked()).await));
    set_account(true, true).await;
    assert!(asks(attempt(unasked()).await));

    // Turning confirmation off in the same change is the other way out: the
    // administrator then links again like everybody else.
    set_account(false, false).await;
    assert!(matches!(
        attempt(UpdateOidcProviderRequest {
            confirm_privileged_roles: Some(false),
            ..unasked()
        })
        .await,
        Err(OidcError::ProviderEditUnlinksUsers {
            linked_users: 2,
            held_admins: 0,
            ..
        })
    ));

    // What the question says is what happens.
    set_account(true, true).await;
    assert_eq!(
        attempt(new_issuer())
            .await
            .unwrap()
            .ended
            .identities_unlinked,
        2
    );
    let refused = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-a", "admin@example.test"),
            &no_groups(),
        )
        .await;
    assert!(matches!(
        refused,
        Err(OidcError::PrivilegedLinkNotAllowed { user_id, .. }) if user_id == admin
    ));
    assert_eq!(fx.role_names(admin).await, vec!["admin".to_string()]);
}

/// The same issuer written another way, and every other setting, leave the
/// links and sessions alone.
#[tokio::test]
async fn an_edit_that_keeps_the_issuer_ends_nothing() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let person = fx
        .member(&provider, "subject-1", "person@example.test")
        .await;
    fx.session(person, Some(&format!("oidc:{}", provider.id)))
        .await;

    for edit in [
        UpdateOidcProviderRequest {
            unlink_users: None,
            ..issuer(&format!("{ISSUER}/directory/"))
        },
        issuer("https://IDP.example.test:443/directory"),
        UpdateOidcProviderRequest {
            name: Some("Company directory".to_string()),
            client_id: Some("console-v2".to_string()),
            client_secret: Some("rotated".into()),
            scopes: Some("openid email profile groups".to_string()),
            group_claim: Some("teams".to_string()),
            jit_provisioning: Some(false),
            trust_idp_email: Some(true),
            ..no_change()
        },
    ] {
        assert_eq!(
            fx.edit(provider.id, edit).await,
            ProviderAccessEnded::default()
        );
    }
    assert_eq!(fx.identities(person).await.len(), 1);
    assert_eq!(fx.session_count(person).await, 1);
    assert!(open_elevation(&fx, person).await.is_some());
}

/// A sign-in whose token was verified before the provider changed writes
/// nothing after it: no account, no link, no role request.
#[tokio::test]
async fn a_sign_in_verified_before_the_provider_changed_is_refused() {
    let Some(fx) = fixture().await else {
        return;
    };
    let verified = fx.confirming_provider("directory").await;
    let returning = fx
        .member(&verified, "subject-1", "person@example.test")
        .await;
    let unlinked = fx.user("unlinked@example.test", RoleType::User).await;
    let accounts = fx.user_count().await;
    let changes = [
        issuer("https://new-idp.example.test"),
        // Back to the issuer the token came from, but disabled.
        UpdateOidcProviderRequest {
            enabled: Some(false),
            ..issuer(&verified.issuer_url)
        },
    ];
    for change in changes {
        fx.edit(verified.id, change).await;
        for (subject, email) in [
            ("subject-1", "person@example.test"),
            ("subject-2", "unlinked@example.test"),
            ("subject-3", "stranger@example.test"),
        ] {
            assert!(
                matches!(
                    fx.service
                        .resolve_verified_user(
                            &verified,
                            &claims(subject, email),
                            &admin_role_claim(),
                        )
                        .await,
                    Err(OidcError::ProviderRevokedDuringLogin { provider_id })
                        if provider_id == verified.id
                ),
                "{email}"
            );
        }
    }
    assert!(fx.identities(returning).await.is_empty());
    assert!(fx.identities(unlinked.id).await.is_empty());
    assert!(open_elevation(&fx, returning).await.is_none());
    assert!(open_elevation(&fx, unlinked.id).await.is_none());
    assert_eq!(fx.user_count().await, accounts, "no account was left");
}

/// A sign-in judged by rules the provider no longer has starts again under
/// the new ones. Above all a first sign-in: the account it creates must not
/// hold admin because confirmation was switched on a moment too late.
#[tokio::test]
async fn a_sign_in_judged_by_rules_that_changed_since_is_refused() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider_with("directory", false, "user").await;
    let provider_id = provider.id;
    let person = fx
        .member(&provider, "subject-1", "person@example.test")
        .await;
    let accounts = fx.user_count().await;
    let edits = [
        UpdateOidcProviderRequest {
            confirm_privileged_roles: Some(true),
            ..no_change()
        },
        UpdateOidcProviderRequest {
            trust_idp_email: Some(true),
            ..no_change()
        },
        UpdateOidcProviderRequest {
            role_claim: Some("groups".to_string()),
            ..no_change()
        },
        UpdateOidcProviderRequest {
            group_claim: Some("teams".to_string()),
            ..no_change()
        },
        UpdateOidcProviderRequest {
            jit_provisioning: Some(false),
            ..no_change()
        },
    ];
    for edit in edits {
        let verified = fx.service.get_provider(provider_id).await.unwrap();
        fx.edit(provider_id, edit.clone()).await;
        for (subject, email) in [
            ("subject-new", "new@example.test"),
            ("subject-1", "person@example.test"),
        ] {
            let judged_before = fx
                .service
                .resolve_verified_user(&verified, &claims(subject, email), &admin_role_claim())
                .await
                .map(|resolved| resolved.user.id);
            assert!(
                matches!(
                    judged_before,
                    Err(OidcError::ProviderRevokedDuringLogin { provider_id: id }) if id == provider_id
                ),
                "{email} after {edit:?}: {judged_before:?}"
            );
        }
        assert_eq!(fx.user_count().await, accounts, "{edit:?}");
    }

    // What does not judge a sign-in does not interrupt one.
    let verified = fx.service.get_provider(provider_id).await.unwrap();
    fx.edit(
        provider_id,
        UpdateOidcProviderRequest {
            name: Some("Company directory".to_string()),
            client_secret: Some("rotated".into()),
            ..no_change()
        },
    )
    .await;
    let signed_in = fx
        .service
        .resolve_verified_user(
            &verified,
            &claims("subject-1", "person@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    assert_eq!(signed_in.user.id, person);
}

/// A provider nobody is linked at has nobody to warn about.
#[tokio::test]
async fn another_issuer_needs_no_acceptance_while_nobody_is_linked() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let other = fx.confirming_provider("other-directory").await;
    fx.member(&other, "subject-n", "neighbour@example.test")
        .await;
    let ended = fx
        .edit(
            provider.id,
            UpdateOidcProviderRequest {
                unlink_users: None,
                ..issuer("https://new-idp.example.test")
            },
        )
        .await;
    assert_eq!(ended, ProviderAccessEnded::default());
}

/// Temps Cloud moving console access to another issuer unlinks it the same
/// way; a credential rotation does not.
#[tokio::test]
async fn the_cloud_managed_provider_unlinks_when_its_issuer_moves() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provision = |issuer: &str, client_id: &str| {
        fx.service
            .upsert_managed_cloud_provider(ManagedCloudOidcConfig {
                issuer: issuer.to_string(),
                client_id: client_id.to_string(),
                client_secret: "console-secret".to_string(),
            })
    };
    let provider = provision(ISSUER, "console").await.unwrap();
    let owner = fx
        .service
        .resolve_user(
            provider.id,
            &claims("cloud-subject", "owner@example.test"),
            &serde_json::json!({ crate::oidc_service::CLOUD_MANAGED_OIDC_ROLE_CLAIM: "owner" }),
        )
        .await
        .unwrap()
        .user;

    provision(ISSUER, "console-rotated").await.unwrap();
    assert_eq!(fx.identities(owner.id).await.len(), 1);

    let moved = provision("https://moved.example.test", "console-rotated")
        .await
        .unwrap();
    assert_eq!(moved.id, provider.id);
    assert!(fx.identities(owner.id).await.is_empty());
    assert_eq!(fx.reload(owner.id).await.oidc_subject, None);
}
