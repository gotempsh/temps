// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What has to hold when a second factor starts to be required from everybody.

use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, JoinType, PaginatorTrait, QueryFilter,
    QuerySelect, RelationTrait,
};
use temps_entities::{roles, types::RoleType, user_roles, users};

use crate::AppSettings;

/// Whether `saved` turns on `require_mfa_for_all_users` while no active
/// administrator has a second factor, which would leave nobody signed in who
/// could turn it off again.
///
/// Called with the settings row locked `FOR UPDATE`. Turning off one's own
/// second factor holds that row `FOR SHARE` until it commits, so of the two at
/// the same time the later one sees the other's result.
pub(super) async fn locks_every_administrator_out<C: ConnectionTrait>(
    conn: &C,
    stored: &AppSettings,
    saved: &AppSettings,
) -> Result<bool, DbErr> {
    if !saved.require_mfa_for_all_users || stored.require_mfa_for_all_users {
        return Ok(false);
    }
    Ok(!administrator_has_mfa(conn, None).await?)
}

/// Whether an active administrator other than `user_id` has a second factor.
pub async fn another_administrator_has_mfa<C: ConnectionTrait>(
    conn: &C,
    user_id: i32,
) -> Result<bool, DbErr> {
    administrator_has_mfa(conn, Some(user_id)).await
}

pub(super) async fn administrator_has_mfa<C: ConnectionTrait>(
    conn: &C,
    except: Option<i32>,
) -> Result<bool, DbErr> {
    let mut administrators = user_roles::Entity::find()
        .join(JoinType::InnerJoin, user_roles::Relation::Role.def())
        .join(JoinType::InnerJoin, user_roles::Relation::User.def())
        .filter(roles::Column::Name.eq(RoleType::Admin.as_str()))
        .filter(users::Column::DeletedAt.is_null())
        .filter(users::Column::MfaEnabled.eq(true));
    if let Some(user_id) = except {
        administrators = administrators.filter(users::Column::Id.ne(user_id));
    }
    Ok(administrators.count(conn).await? > 0)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, Set};
    use temps_test_utils::TestDatabase;

    fn required(required: bool) -> AppSettings {
        AppSettings {
            require_mfa_for_all_users: required,
            ..AppSettings::default()
        }
    }

    /// A migrated database, or `None` (with the reason printed) without Docker.
    pub(in crate::service) async fn database() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                None
            }
            Err(error) => panic!("test database: {error}"),
        }
    }

    /// Creates an account with one role and returns its id.
    pub(in crate::service) async fn person(
        db: &TestDatabase,
        name: &str,
        role: RoleType,
        mfa: bool,
        deleted: bool,
    ) -> i32 {
        let user = users::ActiveModel {
            email: Set(format!("{name}@example.test")),
            name: Set(name.to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(mfa),
            deleted_at: Set(deleted.then(chrono::Utc::now)),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let stored = roles::Entity::find()
            .filter(roles::Column::Name.eq(role.as_str()))
            .one(db.db.as_ref())
            .await
            .unwrap();
        let role_id = match stored {
            Some(role) => role.id,
            None => {
                roles::ActiveModel {
                    name: Set(role.as_str().to_string()),
                    ..Default::default()
                }
                .insert(db.db.as_ref())
                .await
                .unwrap()
                .id
            }
        };
        user_roles::ActiveModel {
            user_id: Set(user.id),
            role_id: Set(role_id),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        user.id
    }

    #[tokio::test]
    async fn only_an_active_administrator_with_a_second_factor_counts() {
        let Some(db) = database().await else { return };
        let locked_out = |stored: bool, saved: bool| {
            let conn = db.db.clone();
            async move {
                locks_every_administrator_out(conn.as_ref(), &required(stored), &required(saved))
                    .await
                    .unwrap()
            }
        };
        person(&db, "admin-without", RoleType::Admin, false, false).await;
        person(&db, "admin-removed", RoleType::Admin, true, true).await;
        person(&db, "user-with", RoleType::User, true, false).await;
        assert!(locked_out(false, true).await);
        assert!(!locked_out(true, true).await, "already on");
        assert!(!locked_out(true, false).await, "turning it off");
        assert!(!locked_out(false, false).await, "an unrelated save");

        person(&db, "admin-with", RoleType::Admin, true, false).await;
        assert!(!locked_out(false, true).await);
    }
}
