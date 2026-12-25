// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which request a role decision applies to, and what withdraws one.

use super::*;

impl Fixture {
    /// Sign `email` in as `subject` at `provider`, asking for the admin role.
    async fn ask_for_admin(
        &self,
        provider: &oidc_providers::Model,
        subject: &str,
        email: &str,
    ) -> i32 {
        let resolved = self
            .service
            .resolve_user(provider.id, &claims(subject, email), &admin_role_claim())
            .await
            .unwrap();
        assert!(resolved.pending_elevation.is_some());
        resolved.user.id
    }
}

/// A decision names the request it is for. A sign-in that asks for the same
/// again leaves it standing; one through another provider replaces it, and a
/// decision made on the old one grants, removes and closes nothing.
#[tokio::test]
async fn a_decision_applies_only_to_the_request_the_administrator_saw() {
    let Some(fx) = fixture().await else {
        return;
    };
    let staff = fx.confirming_provider("staff").await;
    let contractors = fx.confirming_provider("contractors").await;
    let user_id = fx
        .ask_for_admin(&staff, "subject-1", "person@example.test")
        .await;
    let seen = first_request_id(&fx, user_id).await;

    fx.ask_for_admin(&staff, "subject-1", "person@example.test")
        .await;
    assert_eq!(
        first_request_id(&fx, user_id).await,
        seen,
        "the same request again is the one the administrator is reading"
    );

    fx.ask_for_admin(&contractors, "subject-c", "person@example.test")
        .await;
    let replaced_by = first_request_id(&fx, user_id).await;
    assert_ne!(replaced_by, seen);
    for decided in [
        fx.service
            .confirm_role_elevation(user_id, seen, &Clearance::Settled)
            .await,
        fx.service.dismiss_role_elevation(user_id, seen).await,
    ] {
        assert!(matches!(
            decided,
            Err(OidcError::RoleElevationReplaced { user_id: user, request_id })
                if user == user_id && request_id == seen
        ));
    }
    assert_eq!(fx.role_names(user_id).await, vec!["user".to_string()]);
    let open = open_elevation(&fx, user_id).await.expect("still open");
    assert_eq!(open.request_id, replaced_by);
    assert_eq!(open.provider_id, contractors.id);

    fx.service
        .confirm_role_elevation(user_id, replaced_by, &Clearance::Settled)
        .await
        .unwrap();
    assert_eq!(fx.role_names(user_id).await, vec!["admin".to_string()]);
}

/// Resetting a user's link, signing them out as an administrator and deleting
/// them all withdraw their request; the user's own "sign out elsewhere" does
/// not. A neighbour's request is never touched.
#[tokio::test]
async fn ending_a_users_access_withdraws_their_request() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let neighbour = fx
        .ask_for_admin(&provider, "subject-n", "neighbour@example.test")
        .await;
    let user_id = fx
        .ask_for_admin(&provider, "subject-1", "person@example.test")
        .await;
    let users = &fx.service.user_service;

    let kept = fx.session(user_id, None).await;
    users
        .revoke_user_sessions(user_id, Some(kept))
        .await
        .unwrap();
    assert!(open_elevation(&fx, user_id).await.is_some());

    let before = first_request_id(&fx, user_id).await;
    users.revoke_user_sessions(user_id, None).await.unwrap();
    assert!(open_elevation(&fx, user_id).await.is_none());
    assert!(matches!(
        fx.service
            .confirm_role_elevation(user_id, before, &Clearance::Settled)
            .await,
        Err(OidcError::RoleElevationNotFound { .. })
    ));

    fx.ask_for_admin(&provider, "subject-1", "person@example.test")
        .await;
    let reset = fx
        .service
        .reset_user_sso_link(user_id, provider.id, &Clearance::Settled)
        .await
        .unwrap();
    assert!(reset.role_request_withdrawn);
    assert!(open_elevation(&fx, user_id).await.is_none());
    // Nothing was waiting the second time.
    let again = fx
        .service
        .reset_user_sso_link(user_id, provider.id, &Clearance::Settled)
        .await
        .unwrap();
    assert!(!again.role_request_withdrawn);

    fx.ask_for_admin(&provider, "subject-2", "person@example.test")
        .await;
    users.delete_user(user_id).await.unwrap();
    assert!(open_elevation(&fx, user_id).await.is_none());

    assert_eq!(fx.role_names(user_id).await, vec!["user".to_string()]);
    assert!(open_elevation(&fx, neighbour).await.is_some());
}

/// A role an administrator grants or removes by hand is the later decision:
/// a request from before it can no longer be confirmed over it. A
/// neighbour's request stays.
#[tokio::test]
async fn a_manual_role_change_withdraws_the_request() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let neighbour = fx
        .ask_for_admin(&provider, "subject-n", "neighbour@example.test")
        .await;
    let user_id = fx
        .ask_for_admin(&provider, "subject-1", "person@example.test")
        .await;
    let users = &fx.service.user_service;

    let asked = first_request_id(&fx, user_id).await;
    users
        .assign_role_returning_user(user_id, RoleType::Admin, &temps_core::Clearance::Settled)
        .await
        .unwrap();
    assert!(open_elevation(&fx, user_id).await.is_none(), "granted");

    // Asked again, then the administrator takes the role away.
    users
        .remove_role_from_user(user_id, RoleType::Admin)
        .await
        .unwrap();
    fx.ask_for_admin(&provider, "subject-1", "person@example.test")
        .await;
    users
        .remove_role_from_user(user_id, RoleType::User)
        .await
        .unwrap();
    assert!(open_elevation(&fx, user_id).await.is_none(), "removed");
    assert!(matches!(
        fx.service
            .confirm_role_elevation(user_id, asked, &Clearance::Settled)
            .await,
        Err(OidcError::RoleElevationNotFound { .. })
    ));
    assert!(fx.role_names(user_id).await.is_empty());

    // Asked once more, then the administrator settles the role in one request.
    let asked = {
        fx.ask_for_admin(&provider, "subject-1", "person@example.test")
            .await;
        first_request_id(&fx, user_id).await
    };
    users
        .replace_roles_returning_user(user_id, RoleType::User, &temps_core::Clearance::Settled)
        .await
        .unwrap();
    assert!(open_elevation(&fx, user_id).await.is_none(), "replaced");
    assert!(matches!(
        fx.service
            .confirm_role_elevation(user_id, asked, &Clearance::Settled)
            .await,
        Err(OidcError::RoleElevationNotFound { .. })
    ));
    assert_eq!(fx.role_names(user_id).await, ["user"]);

    // A change that fails decides nothing.
    let waiting = first_request_id(&fx, neighbour).await;
    assert!(users
        .remove_role_from_user(neighbour, RoleType::Admin)
        .await
        .is_err());
    assert_eq!(first_request_id(&fx, neighbour).await, waiting);
}

/// An open decision that the link did not need is spent all the same, and
/// the audit record says both.
#[tokio::test]
async fn a_spent_decision_is_reported_even_when_the_link_did_not_need_it() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.confirming_provider("directory").await;
    let account = fx.user("person@example.test", RoleType::User).await;
    fx.service
        .allow_sso_link(account.id, provider.id)
        .await
        .unwrap();

    let linked = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-1", "person@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    assert_eq!(
        linked.resolution,
        OidcResolution::Linked {
            permit_used: true,
            permit_required: false
        }
    );
    assert!(
        user_sso_link_permits::Entity::find_by_id((account.id, provider.id))
            .one(fx.db.db.as_ref())
            .await
            .unwrap()
            .is_none()
    );
}

/// A release without bindings, still running against the migrated database,
/// records a sign-in on `users` only. The next sign-in by that identity binds
/// it, whatever address it now carries, as the migration would have.
#[tokio::test]
async fn an_identity_only_an_earlier_release_recorded_is_bound_at_its_next_sign_in() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let account = fx.user("person@example.test", RoleType::User).await;
    let mut recorded: users::ActiveModel = account.clone().into();
    recorded.oidc_provider_id = Set(Some(provider.id));
    recorded.oidc_subject = Set(Some("subject-1".to_string()));
    recorded.update(fx.db.db.as_ref()).await.unwrap();

    let returning = fx
        .service
        .resolve_user(
            provider.id,
            &claims("subject-1", "renamed@example.test"),
            &no_groups(),
        )
        .await
        .unwrap();
    assert_eq!(returning.user.id, account.id);
    assert_eq!(returning.resolution, OidcResolution::Returning);
    assert_eq!(
        fx.identities(account.id).await,
        vec![(provider.id, "subject-1".to_string())]
    );
    assert_eq!(fx.user_count().await, 1, "no second account");

    // A binding outranks what an earlier release records afterwards: the
    // other identity is not let in by the pair it left on the account.
    let mut overwritten: users::ActiveModel = fx.reload(account.id).await.into();
    overwritten.oidc_subject = Set(Some("subject-2".to_string()));
    overwritten.update(fx.db.db.as_ref()).await.unwrap();
    assert!(matches!(
        fx.service
            .resolve_user(
                provider.id,
                &claims("subject-2", "person@example.test"),
                &no_groups(),
            )
            .await,
        Err(OidcError::IdentityMismatch { user_id, .. }) if user_id == account.id
    ));
    assert_eq!(
        fx.identities(account.id).await,
        vec![(provider.id, "subject-1".to_string())]
    );
}
