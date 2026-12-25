// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An API key that issues, rotates or extends a key is held to the limits it
//! has when that commits: limiting or revoking it at the same time is ordered
//! before or after the issue, never lost between the two (ADR-137).

use super::agent_key_tests::setup;
use super::*;
use chrono::{DateTime, Duration};
use sea_orm::{ConnectionTrait, DatabaseTransaction};
use std::future::Future;
use std::time::Duration as StdDuration;
use temps_entities::api_keys;
use temps_test_utils::TestDatabase;
use tokio::task::JoinHandle;

const WIDE: &str = "203.0.113.0/24";
const NARROW: &str = "203.0.113.16/28";

fn request(name: &str, days: i64) -> CreateApiKeyRequest {
    CreateApiKeyRequest {
        allowed_cidrs: None,
        name: name.into(),
        role_type: "admin".into(),
        permissions: None,
        expires_at: Some(Utc::now() + Duration::days(days)),
        project_id: None,
        environment_id: None,
    }
}

async fn issue(service: &ApiKeyService, user_id: i32, name: &str, networks: &[&str]) -> i32 {
    let mut request = request(name, 30);
    request.allowed_cidrs = Some(networks.iter().map(|n| n.to_string()).collect());
    service.create_api_key(user_id, request).await.unwrap().id
}

fn key_caller(key_id: i32) -> KeyCaller {
    KeyCaller {
        is_admin: true,
        credential: CallerCredential::ApiKey(key_id),
    }
}

async fn stored(db: &TestDatabase, key_id: i32) -> api_keys::Model {
    ApiKeyEntity::find_by_id(key_id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap()
}

/// Starts `operation` and checks that it waits for a lock someone holds.
async fn start_blocked<T: Send + 'static>(
    operation: impl Future<Output = T> + Send + 'static,
) -> JoinHandle<T> {
    let task = tokio::spawn(operation);
    tokio::time::sleep(StdDuration::from_millis(500)).await;
    assert!(!task.is_finished(), "it must wait for the calling key");
    task
}

async fn finish<T>(task: JoinHandle<T>) -> T {
    tokio::time::timeout(StdDuration::from_secs(20), task)
        .await
        .expect("it continues once the lock is released")
        .unwrap()
}

/// Limits `key_id` to `NARROW` and a day, without committing yet.
async fn limit_uncommitted(db: &TestDatabase, key_id: i32) -> (DatabaseTransaction, DateTime<Utc>) {
    let txn = db.db.begin().await.unwrap();
    let limited = api_keys::ActiveModel {
        id: Set(key_id),
        allowed_cidrs: Set(Some(vec![NARROW.into()])),
        expires_at: Set(Some(Utc::now() + Duration::days(1))),
        ..Default::default()
    }
    .update(&txn)
    .await
    .unwrap();
    (txn, limited.expires_at.unwrap())
}

#[tokio::test]
async fn a_key_issued_while_its_caller_is_being_limited_gets_the_new_limits() {
    let (db, service, user, bundle_id) = setup().await;
    let service = Arc::new(service);
    let caller = issue(&service, user.id, "caller", &[WIDE]).await;

    let (limiting, latest) = limit_uncommitted(&db, caller).await;
    let created = start_blocked({
        let service = service.clone();
        let mut request = request("inherits", 1);
        request.expires_at = None;
        async move {
            service
                .create_api_key_as(user.id, request, key_caller(caller))
                .await
        }
    })
    .await;
    // The expiry the caller had before the change allows this one.
    let outliving = start_blocked({
        let service = service.clone();
        async move {
            service
                .create_api_key_as(user.id, request("outlives", 20), key_caller(caller))
                .await
        }
    })
    .await;
    let agent = start_blocked({
        let connection = db.db.clone();
        async move {
            ApiKeyService::insert_agent_key(
                connection.as_ref(),
                &temps_core::CredentialLimits::default(),
                user.id,
                "agent",
                &bundle_id,
                Utc::now() + Duration::hours(1),
                Some(caller),
            )
            .await
        }
    })
    .await;
    limiting.commit().await.unwrap();

    let created = finish(created).await.unwrap();
    assert_eq!(created.allowed_cidrs, Some(vec![NARROW.to_string()]));
    assert_eq!(stored(&db, created.id).await.expires_at, Some(latest));
    let error = finish(outliving).await.map(|key| key.id).unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::ExpiryExceedsCaller { caller_key_id, .. } if caller_key_id == caller),
        "{error}"
    );
    let (agent, _) = finish(agent).await.unwrap();
    assert_eq!(agent.allowed_cidrs, Some(vec![NARROW.to_string()]));
}

/// Both lock orders: a caller older than the key it changes, and a newer one.
#[tokio::test]
async fn a_key_changed_while_its_caller_is_being_limited_gets_the_new_limits() {
    let (db, service, user, _) = setup().await;
    let service = Arc::new(service);
    let older = issue(&service, user.id, "older", &[]).await;
    let caller = issue(&service, user.id, "caller", &[WIDE]).await;
    let newer = issue(&service, user.id, "newer", &[]).await;

    for target in [older, newer] {
        let (limiting, latest) = limit_uncommitted(&db, caller).await;
        let rotated = start_blocked({
            let service = service.clone();
            async move {
                service
                    .rotate_api_key_as(user.id, target, key_caller(caller))
                    .await
            }
        })
        .await;
        limiting.commit().await.unwrap();
        let rotated = finish(rotated).await.unwrap();
        assert_eq!(rotated.allowed_cidrs, Some(vec![NARROW.to_string()]));
        assert_eq!(rotated.expires_at, Some(latest));

        let (limiting, latest) = limit_uncommitted(&db, caller).await;
        let extended = start_blocked({
            let service = service.clone();
            async move {
                let request = UpdateApiKeyRequest {
                    expires_at: Some(Some(latest + Duration::hours(1))),
                    ..Default::default()
                };
                service
                    .update_api_key(user.id, target, request, key_caller(caller))
                    .await
            }
        })
        .await;
        limiting.commit().await.unwrap();
        let error = finish(extended).await.map(|key| key.id).unwrap_err();
        assert!(
            matches!(error, ApiKeyServiceError::ExpiryExceedsCaller { caller_key_id, .. } if caller_key_id == caller),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_key_revoked_while_it_issues_or_rotates_gets_no_secret() {
    let (db, service, user, _) = setup().await;
    let service = Arc::new(service);
    let caller = issue(&service, user.id, "caller", &[]).await;
    let target = issue(&service, user.id, "target", &[]).await;
    let before = stored(&db, target).await;

    let revoking = db.db.begin().await.unwrap();
    api_keys::ActiveModel {
        id: Set(caller),
        is_active: Set(false),
        ..Default::default()
    }
    .update(&revoking)
    .await
    .unwrap();
    let created = start_blocked({
        let service = service.clone();
        async move {
            service
                .create_api_key_as(user.id, request("late", 1), key_caller(caller))
                .await
        }
    })
    .await;
    let rotated = start_blocked({
        let service = service.clone();
        async move {
            service
                .rotate_api_key_as(user.id, target, key_caller(caller))
                .await
        }
    })
    .await;
    // A key acting on itself is refused by the row it locks to change.
    let itself = start_blocked({
        let service = service.clone();
        async move {
            service
                .rotate_api_key_as(user.id, caller, key_caller(caller))
                .await
        }
    })
    .await;
    revoking.commit().await.unwrap();

    for attempt in [created, rotated, itself] {
        let error = finish(attempt).await.map(|key| key.id).unwrap_err();
        assert!(
            matches!(&error, ApiKeyServiceError::Unauthorized(reason) if reason.contains(&format!("API key {caller} is no longer active"))),
            "{error}"
        );
    }
    let names = ApiKeyEntity::find()
        .filter(api_keys::Column::Name.eq("late"))
        .count(db.db.as_ref())
        .await
        .unwrap();
    assert_eq!(names, 0, "nothing was issued");
    assert_eq!(stored(&db, target).await.key_hash, before.key_hash);
}

/// The other order: the issue read the caller first, so limiting it waits
/// until the issued key is committed and visible to whoever limits it.
#[tokio::test]
async fn limiting_a_key_waits_for_the_key_it_is_issuing() {
    let (db, service, user, bundle_id) = setup().await;
    let caller = issue(&service, user.id, "caller", &[WIDE]).await;

    let issuing = db.db.begin().await.unwrap();
    let (agent, _) = ApiKeyService::insert_agent_key(
        &issuing,
        &temps_core::CredentialLimits::default(),
        user.id,
        "agent",
        &bundle_id,
        Utc::now() + Duration::hours(1),
        Some(caller),
    )
    .await
    .unwrap();
    let limiting = start_blocked(async move {
        let request = UpdateApiKeyRequest {
            allowed_cidrs: Some(vec![NARROW.into()]),
            ..Default::default()
        };
        service
            .update_api_key(user.id, caller, request, key_caller(caller))
            .await
    })
    .await;
    issuing.commit().await.unwrap();
    let limited = finish(limiting).await.unwrap();
    assert_eq!(limited.allowed_cidrs, Some(vec![NARROW.to_string()]));
    assert_eq!(
        stored(&db, agent.id).await.allowed_cidrs,
        Some(vec![WIDE.to_string()])
    );
}

/// Each key rotates the other. Locking the rotated key before the calling one
/// would leave each holding the row the other waits for.
#[tokio::test]
async fn two_keys_rotating_each_other_do_not_deadlock() {
    let (db, service, user, _) = setup().await;
    let service = Arc::new(service);
    let first = issue(&service, user.id, "first", &[]).await;
    let second = issue(&service, user.id, "second", &[]).await;

    // Holding the older row lets both start before either can finish; the
    // rotation that takes it for writing is queued first.
    let holder = db.db.begin().await.unwrap();
    holder
        .execute_unprepared(&format!(
            "SELECT 1 FROM api_keys WHERE id = {first} FOR UPDATE"
        ))
        .await
        .unwrap();
    let mut rotations = Vec::new();
    for (target, caller) in [(first, second), (second, first)] {
        let service = service.clone();
        rotations.push(
            start_blocked(async move {
                service
                    .rotate_api_key_as(user.id, target, key_caller(caller))
                    .await
            })
            .await,
        );
    }
    holder.commit().await.unwrap();
    for rotation in rotations {
        let rotated = finish(rotation).await;
        assert!(rotated.is_ok(), "{:?}", rotated.err());
    }
}

#[tokio::test]
async fn a_key_rotates_itself_and_keeps_its_limits() {
    let (db, service, user, _) = setup().await;
    let key = issue(&service, user.id, "itself", &[WIDE]).await;
    let before = stored(&db, key).await;
    let rotated = service
        .rotate_api_key_as(user.id, key, key_caller(key))
        .await
        .unwrap();
    assert_eq!(rotated.warning, None);
    let after = stored(&db, key).await;
    assert_ne!(after.key_hash, before.key_hash);
    assert_eq!(after.allowed_cidrs, before.allowed_cidrs);
    assert_eq!(after.expires_at, before.expires_at);
}
