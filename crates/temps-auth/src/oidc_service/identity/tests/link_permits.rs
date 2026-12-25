// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A decision to allow a link, and a reset, are about one provider.

use super::*;

impl Fixture {
    async fn permits(&self, user_id: i32) -> Vec<i32> {
        let mut providers: Vec<i32> = user_sso_link_permits::Entity::find()
            .filter(user_sso_link_permits::Column::UserId.eq(user_id))
            .all(self.db.db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|permit| permit.provider_id)
            .collect();
        providers.sort_unstable();
        providers
    }

    async fn link_as_admin(
        &self,
        provider: &oidc_providers::Model,
        subject: &str,
    ) -> Result<OidcResolvedUser, OidcError> {
        self.service
            .resolve_user(
                provider.id,
                &claims(subject, "admin@example.test"),
                &admin_role_claim(),
            )
            .await
    }
}

/// Allowing the company directory to link must not let whoever controls the
/// same address at another provider into the account.
#[tokio::test]
async fn a_decision_for_one_provider_does_not_open_the_account_to_another() {
    let Some(fx) = fixture().await else {
        return;
    };
    let directory = fx.confirming_provider("directory").await;
    let contractors = fx.confirming_provider("contractors").await;
    let admin = fx.user("admin@example.test", RoleType::Admin).await;
    let (name, _) = fx
        .service
        .allow_sso_link(admin.id, directory.id)
        .await
        .unwrap();
    assert_eq!(name, "directory");

    let status = fx.service.sso_link_status(admin.id).await.unwrap();
    let open: Vec<(i32, bool)> = status
        .withheld
        .iter()
        .map(|link| (link.provider_id, link.link_allowed_until.is_some()))
        .collect();
    assert_eq!(open, vec![(contractors.id, false), (directory.id, true)]);

    assert!(matches!(
        fx.link_as_admin(&contractors, "subject-elsewhere").await,
        Err(OidcError::PrivilegedLinkNotAllowed { provider_id, .. })
            if provider_id == contractors.id
    ));
    assert_eq!(
        fx.permits(admin.id).await,
        vec![directory.id],
        "the refused sign-in does not spend it"
    );

    let linked = fx.link_as_admin(&directory, "subject-admin").await.unwrap();
    assert_eq!(linked.user.id, admin.id);
    assert_eq!(
        fx.identities(admin.id).await,
        vec![(directory.id, "subject-admin".to_string())]
    );
    assert!(fx.permits(admin.id).await.is_empty());
}

/// Resetting the link at one provider leaves the other's link in place, and
/// only the reset provider may link again.
#[tokio::test]
async fn a_reset_is_about_one_provider() {
    let Some(fx) = fixture().await else {
        return;
    };
    let directory = fx.confirming_provider("directory").await;
    let contractors = fx.confirming_provider("contractors").await;
    let partners = fx.confirming_provider("partners").await;
    let admin = fx.user("admin@example.test", RoleType::Admin).await;
    for (provider, subject) in [(&directory, "subject-d"), (&contractors, "subject-c")] {
        fx.service
            .allow_sso_link(admin.id, provider.id)
            .await
            .unwrap();
        fx.link_as_admin(provider, subject).await.unwrap();
    }

    let reset = fx
        .service
        .reset_user_sso_link(admin.id, directory.id, &Clearance::Settled)
        .await
        .unwrap();
    assert_eq!(reset.identities_removed, 1);
    assert_eq!(reset.provider_name, "directory");
    assert_eq!(
        fx.identities(admin.id).await,
        vec![(contractors.id, "subject-c".to_string())]
    );
    let stored = fx.reload(admin.id).await;
    assert_eq!(
        (stored.oidc_provider_id, stored.oidc_subject.as_deref()),
        (Some(contractors.id), Some("subject-c")),
        "the last sign-in was at the other provider"
    );
    assert_eq!(fx.permits(admin.id).await, vec![directory.id]);

    assert!(matches!(
        fx.link_as_admin(&contractors, "subject-other").await,
        Err(OidcError::IdentityMismatch { .. })
    ));
    assert!(matches!(
        fx.link_as_admin(&partners, "subject-p").await,
        Err(OidcError::PrivilegedLinkNotAllowed { .. })
    ));
    fx.link_as_admin(&directory, "subject-d-new").await.unwrap();
}

/// A decision made for a provider does not carry over to another issuer
/// behind the same row, and goes with the provider.
#[tokio::test]
async fn a_decision_ends_with_the_provider_it_names() {
    let Some(fx) = fixture().await else {
        return;
    };
    let directory = fx.confirming_provider("directory").await;
    let contractors = fx.confirming_provider("contractors").await;
    let admin = fx.user("admin@example.test", RoleType::Admin).await;
    for provider in [&directory, &contractors] {
        fx.service
            .allow_sso_link(admin.id, provider.id)
            .await
            .unwrap();
    }

    fx.service
        .update_provider(
            directory.id,
            serde_json::from_value(serde_json::json!({
                "issuer_url": "https://new-idp.example.test",
            }))
            .unwrap(),
            crate::oidc_service::ProviderEditAuthority::SignInRules,
            &temps_core::Clearance::Settled,
        )
        .await
        .unwrap();
    assert_eq!(fx.permits(admin.id).await, vec![contractors.id]);
    assert!(matches!(
        fx.link_as_admin(&directory, "subject-new-issuer").await,
        Err(OidcError::PrivilegedLinkNotAllowed { .. })
    ));

    fx.service.delete_provider(contractors.id).await.unwrap();
    assert!(fx.permits(admin.id).await.is_empty());
}
