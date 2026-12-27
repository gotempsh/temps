// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which users ordinary notification emails go to besides the addresses an
//! email provider lists.

use super::tests::user_with_email;
use super::*;
use sea_orm::{DatabaseBackend, MockDatabase};
use temps_test_utils::TestDatabase;

const WITHIN: std::time::Duration = std::time::Duration::from_secs(30);

async fn store_user(
    db: &DatabaseConnection,
    email: &str,
    role_id: i32,
    deleted_at: Option<DateTime<Utc>>,
) {
    let now = Utc::now();
    let user = users::ActiveModel {
        name: Set("Someone".to_string()),
        email: Set(email.to_string()),
        email_verified: Set(true),
        must_change_password: Set(false),
        mfa_enabled: Set(false),
        deleted_at: Set(deleted_at),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    user_roles::ActiveModel {
        user_id: Set(user.id),
        role_id: Set(role_id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
}

async fn role_id(db: &DatabaseConnection, name: &str) -> i32 {
    if let Some(role) = roles::Entity::find()
        .filter(roles::Column::Name.eq(name))
        .one(db)
        .await
        .unwrap()
    {
        return role.id;
    }
    let now = Utc::now();
    roles::ActiveModel {
        name: Set(name.to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

/// A deleted account keeps its role, so that restoring it gives the role
/// back. Until then it is not an administrator to write to.
#[tokio::test]
async fn only_current_administrators_are_written_to() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(test_db) => test_db,
        Err(error) => {
            let message = format!("{error:#}");
            if temps_test_utils::is_container_runtime_unavailable(&message) {
                eprintln!("Skipping Docker-dependent notification test: {message}");
                return;
            }
            panic!("Failed to set up notification test database: {message}");
        }
    };
    let db = test_db.connection_arc();
    let admin = role_id(&db, RoleType::Admin.as_str()).await;
    let user = role_id(&db, RoleType::User.as_str()).await;
    store_user(&db, "current@example.test", admin, None).await;
    store_user(&db, "deleted@example.test", admin, Some(Utc::now())).await;
    store_user(&db, "member@example.test", user, None).await;

    assert_eq!(
        admin_addresses(&db, WITHIN).await,
        vec!["current@example.test"]
    );
}

/// The same condition where no database can be started.
#[tokio::test]
async fn the_administrators_are_read_without_deleted_accounts() {
    let now = Utc::now();
    let admin = roles::Model {
        id: 1,
        name: RoleType::Admin.as_str().to_string(),
        created_at: now,
        updated_at: now,
    };
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([[admin]])
        .append_query_results([[user_with_email("current@example.test")]])
        .into_connection();

    assert_eq!(
        admin_addresses(&db, WITHIN).await,
        vec!["current@example.test"]
    );
    let log = db.into_transaction_log();
    let query = log.last().unwrap().statements()[0].to_string();
    assert!(query.contains(r#""users"."deleted_at" IS NULL"#), "{query}");
}
