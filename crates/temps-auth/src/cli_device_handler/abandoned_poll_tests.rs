// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A device poll whose CLI stopped waiting must stop with it: the poll hands
//! the minted key over exactly once, so one that finished alone would spend
//! the key with nobody to receive it.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait, QuerySelect, Statement,
    TransactionTrait,
};
use temps_entities::cli_login_sessions;
use temps_entities::types::RoleType;
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

use crate::http_test_support::{auth_state, insert_user, router, send, session_cookie};

/// How many backends are queued for a row of this test's sessions table.
async fn polls_waiting_for_the_row(db: &DatabaseConnection) -> i64 {
    db.query_one(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT count(*) AS waiting FROM pg_locks \
         WHERE locktype = 'tuple' \
           AND relation = 'cli_login_sessions'::regclass \
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    ))
    .await
    .expect("read the lock table")
    .expect("a count row")
    .try_get::<i64>("", "waiting")
    .expect("a count")
}

async fn stored_key(db: &DatabaseConnection, session_id: i32) -> Option<String> {
    cli_login_sessions::Entity::find_by_id(session_id)
        .one(db)
        .await
        .expect("read the device session")
        .expect("the device session exists")
        .api_key_plaintext
}

/// The CLI bounds every poll with a deadline and keeps the device code to
/// resume with. A poll that was still waiting for the database when that
/// deadline passed is dropped, and must leave the key for the next one.
#[tokio::test]
async fn a_poll_whose_client_left_leaves_the_key_for_the_next_poll() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker not available, skipping test: {error}");
            return;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let db = test_db.db.clone();
    let state = auth_state(db.clone());
    let app = router(state.clone(), db.clone());
    state.user_service.initialize_roles().await.unwrap();
    let approver = insert_user(
        &db,
        &format!("approver-{}@example.com", uuid::Uuid::new_v4()),
    )
    .await;
    state
        .user_service
        .assign_role_by_type(approver.id, RoleType::Admin)
        .await
        .unwrap();
    let cookie = session_cookie(&state, approver.id).await;

    let (status, started) = send(
        &app,
        "POST",
        "/auth/cli/device/start",
        None,
        Some(serde_json::json!({ "client_name": "test-host" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "device start: {started}");
    let (status, approved) = send(
        &app,
        "POST",
        "/auth/cli/device/approve",
        Some(("cookie", &cookie)),
        Some(serde_json::json!({ "user_code": started["user_code"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "device approve: {approved}");
    let session = cli_login_sessions::Entity::find()
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("the approved device session");
    assert!(
        session.api_key_plaintext.is_some(),
        "the key waits for the poll"
    );

    // Something else holds the row, as a slow database would.
    let holder = db.begin().await.unwrap();
    cli_login_sessions::Entity::find_by_id(session.id)
        .lock_exclusive()
        .one(&holder)
        .await
        .unwrap();

    let poll = Request::builder()
        .method("POST")
        .uri("/auth/cli/device/poll")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "device_code": started["device_code"] }).to_string(),
        ))
        .unwrap();
    let mut answer = Box::pin(app.clone().oneshot(poll));
    let waiting = async {
        while polls_waiting_for_the_row(&db).await == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        answer = &mut answer => panic!("the poll answered while its row was held: {answer:?}"),
        waited = tokio::time::timeout(Duration::from_secs(30), waiting) => {
            waited.expect("the poll reaches the held row");
        }
    }

    // The CLI's deadline passes: it drops the request and keeps the code.
    drop(answer);
    holder.rollback().await.unwrap();

    // A poll that kept running alone would now take the key within moments.
    for _ in 0..20 {
        assert!(
            stored_key(&db, session.id).await.is_some(),
            "an abandoned poll spent the one-time key with nobody to receive it"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Resuming the login gets the key the first poll left behind.
    let (status, resumed) = send(
        &app,
        "POST",
        "/auth/cli/device/poll",
        None,
        Some(serde_json::json!({ "device_code": started["device_code"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "resumed poll: {resumed}");
    assert_eq!(resumed["status"], "approved", "{resumed}");
    assert!(resumed["api_key"]
        .as_str()
        .is_some_and(|key| !key.is_empty()));
    assert!(
        stored_key(&db, session.id).await.is_none(),
        "delivered once"
    );
}
