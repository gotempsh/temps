// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A sign-in never takes the admin role from the last active administrator.

use sea_orm::{QuerySelect, TransactionTrait};

use super::*;

impl Fixture {
    /// Users who hold the admin role and are not deleted.
    async fn active_admins(&self) -> Vec<i32> {
        let mut ids = Vec::new();
        for user in users::Entity::find()
            .filter(users::Column::DeletedAt.is_null())
            .all(self.db.db.as_ref())
            .await
            .unwrap()
        {
            if self.role_names(user.id).await.contains(&"admin".into()) {
                ids.push(user.id);
            }
        }
        ids
    }

    /// Sign `email` in as `subject` with claims that name no role.
    async fn sign_in_without_claims(
        &self,
        provider: &oidc_providers::Model,
        subject: &str,
        email: &str,
    ) -> OidcResolvedUser {
        self.service
            .resolve_user(provider.id, &claims(subject, email), &no_groups())
            .await
            .unwrap()
    }
}

/// Without the check the only administrator would become a user, and on a
/// provider that confirms admin access their next sign-in would only open a
/// request that nobody is left to confirm.
#[tokio::test]
async fn the_last_administrator_keeps_the_role_when_the_claims_drop_it() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let admin = fx.user("admin@example.test", RoleType::Admin).await;
    // A deleted administrator is not one who can step in.
    let deleted = fx.user("former@example.test", RoleType::Admin).await;
    fx.service
        .user_service
        .delete_user(deleted.id)
        .await
        .unwrap();

    let kept = fx
        .sign_in_without_claims(&provider, "subject-admin", "admin@example.test")
        .await;
    assert_eq!(kept.last_admin_kept, Some(RoleType::User));
    assert!(kept.pending_elevation.is_none());
    // Nothing changed, so no role change is reported.
    assert_eq!(kept.granted_role, None);
    assert!(kept.removed_roles.is_empty());
    assert_eq!(fx.role_names(admin.id).await, vec!["admin".to_string()]);

    // With someone else to administer the instance the claims decide again.
    let other = fx.user("other@example.test", RoleType::Admin).await;
    let demoted = fx
        .sign_in_without_claims(&provider, "subject-admin", "admin@example.test")
        .await;
    assert_eq!(demoted.last_admin_kept, None);
    assert_eq!(demoted.granted_role, Some(RoleType::User));
    assert_eq!(demoted.removed_roles, vec![RoleType::Admin]);
    assert_eq!(fx.role_names(admin.id).await, vec!["user".to_string()]);
    assert_eq!(fx.active_admins().await, vec![other.id]);
}

/// Two administrators whose claims both dropped the role sign in at the same
/// moment. The second waits for the first's role change and then sees that
/// nobody else is left.
#[tokio::test]
async fn two_administrators_losing_the_role_together_leave_one() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let first = fx.user("first@example.test", RoleType::Admin).await;
    let second = fx.user("second@example.test", RoleType::Admin).await;
    let admin_role = fx.role_id("admin").await;

    // The first administrator's sign-in, stopped right before it commits:
    // it holds their row and the lock on taking an administrator away, and
    // has removed the role.
    let first_sign_in = fx.db.db.begin().await.unwrap();
    users::Entity::find_by_id(first.id)
        .lock_exclusive()
        .one(&first_sign_in)
        .await
        .unwrap();
    assert!(
        crate::user_service::another_active_admin(&first_sign_in, first.id)
            .await
            .unwrap()
    );
    temps_entities::user_roles::Entity::delete_many()
        .filter(temps_entities::user_roles::Column::UserId.eq(first.id))
        .filter(temps_entities::user_roles::Column::RoleId.eq(admin_role))
        .exec(&first_sign_in)
        .await
        .unwrap();
    let first_pid = crate::test_locks::backend_pid(&first_sign_in).await;

    let (resolved, ()) = tokio::join!(
        fx.sign_in_without_claims(&provider, "subject-second", "second@example.test"),
        async {
            crate::test_locks::wait_until_blocked_by(
                fx.db.db.as_ref(),
                first_pid,
                crate::test_locks::REACHES_LOCK_WITHIN,
            )
            .await;
            first_sign_in.commit().await.unwrap();
        }
    );
    assert_eq!(resolved.last_admin_kept, Some(RoleType::User));
    assert_eq!(fx.active_admins().await, vec![second.id]);

    // And with the two real sign-ins side by side.
    fx.service
        .user_service
        .assign_role_by_type(first.id, RoleType::Admin)
        .await
        .unwrap();
    tokio::join!(
        fx.sign_in_without_claims(&provider, "subject-first", "first@example.test"),
        fx.sign_in_without_claims(&provider, "subject-second", "second@example.test"),
    );
    assert_eq!(fx.active_admins().await.len(), 1);
}

/// An administrator taking the role away, or deleting the user, holds off a
/// sign-in that is about to count on that administrator.
#[tokio::test]
async fn a_sign_in_waits_for_an_administrator_being_removed() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let staying = fx.user("staying@example.test", RoleType::Admin).await;
    let leaving = fx.user("leaving@example.test", RoleType::Admin).await;

    // A sign-in in progress that holds the lock: removing the role from the
    // other administrator waits for it.
    let sign_in = fx.db.db.begin().await.unwrap();
    assert!(
        crate::user_service::another_active_admin(&sign_in, staying.id)
            .await
            .unwrap()
    );
    let sign_in_pid = crate::test_locks::backend_pid(&sign_in).await;
    let (removed, ()) = tokio::join!(
        fx.service
            .user_service
            .remove_role_from_user(leaving.id, RoleType::Admin),
        async {
            crate::test_locks::wait_until_blocked_by(
                fx.db.db.as_ref(),
                sign_in_pid,
                crate::test_locks::REACHES_LOCK_WITHIN,
            )
            .await;
            sign_in.rollback().await.unwrap();
        }
    );
    removed.unwrap();

    let kept = fx
        .sign_in_without_claims(&provider, "subject-staying", "staying@example.test")
        .await;
    assert_eq!(kept.last_admin_kept, Some(RoleType::User));
    assert_eq!(fx.active_admins().await, vec![staying.id]);
}

/// The same when the administrator is given another role instead, in one
/// request.
#[tokio::test]
async fn a_sign_in_waits_for_an_administrator_being_given_another_role() {
    let Some(fx) = fixture().await else {
        return;
    };
    let provider = fx.provider("directory").await;
    let staying = fx.user("staying@example.test", RoleType::Admin).await;
    let leaving = fx.user("leaving@example.test", RoleType::Admin).await;

    // A sign-in in progress that holds the lock: giving the other
    // administrator another role waits for it.
    let sign_in = fx.db.db.begin().await.unwrap();
    assert!(
        crate::user_service::another_active_admin(&sign_in, staying.id)
            .await
            .unwrap()
    );
    let sign_in_pid = crate::test_locks::backend_pid(&sign_in).await;
    let (removed, ()) = tokio::join!(
        fx.service.user_service.replace_roles_returning_user(
            leaving.id,
            RoleType::User,
            &temps_core::Clearance::Settled
        ),
        async {
            crate::test_locks::wait_until_blocked_by(
                fx.db.db.as_ref(),
                sign_in_pid,
                crate::test_locks::REACHES_LOCK_WITHIN,
            )
            .await;
            sign_in.rollback().await.unwrap();
        }
    );
    removed.unwrap();

    let kept = fx
        .sign_in_without_claims(&provider, "subject-staying", "staying@example.test")
        .await;
    assert_eq!(kept.last_admin_kept, Some(RoleType::User));
    assert_eq!(fx.active_admins().await, vec![staying.id]);
}
