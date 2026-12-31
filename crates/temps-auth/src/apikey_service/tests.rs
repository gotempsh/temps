// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use chrono::{Duration, Utc};
use sea_orm::{sea_query::Expr, ActiveModelTrait, ConnectionTrait, Set};
use temps_entities::{api_keys, users};
use temps_test_utils::TestDatabase;

async fn setup_test_env() -> (TestDatabase, ApiKeyService, users::Model) {
    let db = TestDatabase::with_migrations().await.unwrap();

    // Generate unique email to avoid conflicts in parallel tests
    let test_id = uuid::Uuid::new_v4();
    let email = format!("test_{}@example.com", test_id);

    // Create a test user with unique email
    let user = users::ActiveModel {
        email: Set(email),
        name: Set("Test User".to_string()),
        email_verified: Set(true),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        mfa_enabled: Set(false),
        ..Default::default()
    };
    let user = user.insert(db.db.as_ref()).await.unwrap();

    // Keys are capped by their owner's current role, so the fixture owner
    // must actually hold the admin role the tests mint keys for.
    let user_service = crate::user_service::UserService::new(
        db.db.clone(),
        crate::mfa_guard::test_support::encryption(),
    );
    user_service.initialize_roles().await.unwrap();
    user_service
        .assign_role_by_type(user.id, temps_entities::types::RoleType::Admin)
        .await
        .unwrap();

    let api_key_service = ApiKeyService::new(db.db.clone());
    (db, api_key_service, user)
}

async fn create_test_api_key(
    db: &Arc<DbConnection>,
    user_id: i32,
    name: &str,
    role_type: &str,
) -> api_keys::Model {
    // Generate unique key_hash and key_prefix to avoid conflicts
    let unique_id = uuid::Uuid::new_v4();
    let api_key = api_keys::ActiveModel {
        name: Set(name.to_string()),
        key_hash: Set(format!("test_hash_{}", unique_id)),
        key_prefix: Set(format!("tk_{}", &unique_id.to_string()[..8])),
        user_id: Set(user_id),
        role_type: Set(role_type.to_string()),
        permissions: Set(None),
        is_active: Set(true),
        expires_at: Set(Some(Utc::now() + Duration::days(365))),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    api_key.insert(db.as_ref()).await.unwrap()
}

#[tokio::test]
async fn api_key_scope_validation_precedes_database_and_retains_database_errors() {
    let service = ApiKeyService::new(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
    ));
    for (project_id, environment_id) in [(None, Some(9)), (Some(0), None)] {
        let error = service
            .create_api_key(
                1,
                CreateApiKeyRequest {
                    allowed_cidrs: None,
                    name: "invalid-scope".into(),
                    role_type: "reader".into(),
                    permissions: None,
                    expires_at: None,
                    project_id,
                    environment_id,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ApiKeyServiceError::ValidationError(_)));
    }
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_errors([sea_orm::DbErr::Custom("project lookup failed".into())])
        .into_connection();
    let service = ApiKeyService::new(Arc::new(db));
    let error = service
        .create_api_key(
            1,
            CreateApiKeyRequest {
                allowed_cidrs: None,
                name: "project-scope".into(),
                role_type: "reader".into(),
                permissions: None,
                expires_at: None,
                project_id: Some(7),
                environment_id: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, ApiKeyServiceError::DatabaseError(_)));
}

#[tokio::test]
async fn scoped_api_key_lifecycle_preserves_scope_and_permissions() {
    let (db, service, user) = setup_test_env().await;
    db.db.execute_unprepared("INSERT INTO projects(id,name,slug,repo_name,repo_owner,directory,main_branch,preset,created_at,updated_at) VALUES(7001,'scope-fixture','scope-fixture','app','example','.','main','static',now(),now()),(7003,'other-fixture','other-fixture','app','example','.','main','static',now(),now()); INSERT INTO environments(id,name,slug,subdomain,host,project_id,created_at,updated_at,upstreams) VALUES(9001,'preview','preview','scope-preview','scope.example',7001,now(),now(),'[]')").await.unwrap();
    let make_request = |name: &str, project_id, environment_id| CreateApiKeyRequest {
        allowed_cidrs: None,
        name: name.into(),
        role_type: "custom".into(),
        permissions: Some(vec!["deployments:create".into()]),
        expires_at: Some(Utc::now() + Duration::days(1)),
        project_id,
        environment_id,
    };
    let key = service
        .create_api_key(user.id, make_request("scoped", Some(7001), Some(9001)))
        .await
        .unwrap();
    assert!(key.api_key.starts_with("tkp_"));
    assert!(service.validate_api_key(&key.api_key).await.is_err());
    let auth = service
        .validate_api_key_with_scope(&key.api_key, None)
        .await
        .unwrap()
        .into_auth_context();
    assert_eq!(auth.project_id(), Some(7001));
    assert_eq!(auth.api_key_scope().unwrap().environment_id, Some(9001));
    assert!(auth.has_permission(&Permission::DeploymentsCreate));
    assert!(!auth.has_permission(&Permission::ProjectsWrite));
    assert!(!auth.is_instance_admin());
    let scoped_admin = crate::AuthContext::new_api_key(
        auth.user.clone().unwrap(),
        Some(Role::Admin),
        None,
        "scoped-admin".into(),
        99,
    )
    .with_api_key_scope(auth.api_key_scope().copied());
    assert!(scoped_admin.is_admin());
    assert!(!scoped_admin.is_instance_admin());
    let serialized = serde_json::to_string(&auth).unwrap();
    let restored: crate::AuthContext = serde_json::from_str(&serialized).unwrap();
    assert_eq!(restored.api_key_scope(), auth.api_key_scope());

    assert!(temps_authz::enforce_api_key_request(
        &auth,
        &axum::http::Method::POST,
        "/api/projects/7001/trigger-pipeline"
    )
    .is_ok());
    assert!(temps_authz::enforce_api_key_request(
        &auth,
        &axum::http::Method::POST,
        "/api/projects/7002/trigger-pipeline"
    )
    .is_err());
    use axum::extract::FromRequestParts;
    let mut parts = axum::http::Request::builder()
        .uri("/projects/7001/trigger-pipeline")
        .body(())
        .unwrap()
        .into_parts()
        .0;
    parts.extensions.insert(auth.clone());
    assert!(
        temps_authz::RequireAuth::from_request_parts(&mut parts, &())
            .await
            .is_ok()
    );
    parts
        .extensions
        .insert(axum::extract::OriginalUri("/api/settings".parse().unwrap()));
    assert_eq!(
        temps_authz::RequireAuth::from_request_parts(&mut parts, &())
            .await
            .err()
            .unwrap()
            .status_code,
        StatusCode::FORBIDDEN
    );
    let rotated = service.rotate_api_key(user.id, key.id).await.unwrap();
    assert!(rotated.api_key.starts_with("tkp_"));
    assert_eq!(
        (rotated.project_id, rotated.environment_id),
        (Some(7001), Some(9001))
    );
    assert!(service
        .validate_api_key_with_scope(&key.api_key, None)
        .await
        .is_err());
    assert!(service
        .validate_api_key_with_scope(&rotated.api_key, None)
        .await
        .is_ok());
    for (name, project, env) in [
        ("no-project", None, Some(9001)),
        ("missing", Some(7002), None),
        ("missing-environment", Some(7001), Some(9002)),
        // Environment 9001 exists, in project 7001, not 7003.
        ("wrong-project", Some(7003), Some(9001)),
        ("invalid", Some(0), None),
    ] {
        assert!(
            service
                .create_api_key(user.id, make_request(name, project, env))
                .await
                .is_err(),
            "{name}"
        );
    }
    db.db
        .execute_unprepared("UPDATE environments SET deleted_at=now() WHERE id=9001")
        .await
        .unwrap();
    assert!(service
        .validate_api_key_with_scope(&rotated.api_key, None)
        .await
        .is_err());
    assert!(service
        .create_api_key(user.id, make_request("deleted", Some(7001), Some(9001)))
        .await
        .is_err());
}

// API Key Creation Tests

#[tokio::test]
async fn test_create_api_key_with_admin_role() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let request = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Admin API Key".to_string(),
        role_type: "admin".to_string(),
        permissions: None,
        expires_at: Some(Utc::now() + Duration::days(30)),
    };

    let response = api_key_service
        .create_api_key(user.id, request)
        .await
        .unwrap();

    assert_eq!(response.name, "Admin API Key");
    assert_eq!(response.role_type, "admin");
    assert!(response.api_key.starts_with("tk_"));
    assert_eq!(response.api_key.len(), 43); // tk_ + 40 chars
    assert!(response.permissions.is_none());
}

#[tokio::test]
async fn test_create_api_key_with_custom_role() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let request = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Custom API Key".to_string(),
        role_type: "custom".to_string(),
        permissions: Some(vec![
            "projects:read".to_string(),
            "deployments:read".to_string(),
        ]),
        expires_at: None,
    };

    let response = api_key_service
        .create_api_key(user.id, request)
        .await
        .unwrap();

    assert_eq!(response.name, "Custom API Key");
    assert_eq!(response.role_type, "custom");
    assert!(response.permissions.is_some());
    let perms = response.permissions.unwrap();
    assert_eq!(perms.len(), 2);
    assert!(perms.contains(&"projects:read".to_string()));
}

#[tokio::test]
async fn test_create_api_key_custom_without_permissions_fails() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let request = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Invalid Custom Key".to_string(),
        role_type: "custom".to_string(),
        permissions: None,
        expires_at: None,
    };

    let result = api_key_service.create_api_key(user.id, request).await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::ValidationError(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_create_api_key_with_invalid_role() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let request = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Invalid Role Key".to_string(),
        role_type: "invalid_role".to_string(),
        permissions: None,
        expires_at: None,
    };

    let result = api_key_service.create_api_key(user.id, request).await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::ValidationError(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_create_api_key_duplicate_name_fails() {
    let (_db, api_key_service, user) = setup_test_env().await;

    // Create first key
    let request1 = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Duplicate Name".to_string(),
        role_type: "reader".to_string(),
        permissions: None,
        expires_at: None,
    };

    api_key_service
        .create_api_key(user.id, request1)
        .await
        .unwrap();

    // Try to create second key with same name
    let request2 = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Duplicate Name".to_string(),
        role_type: "admin".to_string(),
        permissions: None,
        expires_at: None,
    };

    let result = api_key_service.create_api_key(user.id, request2).await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::Conflict(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_create_api_key_with_invalid_permission() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let request = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Invalid Permission Key".to_string(),
        role_type: "custom".to_string(),
        permissions: Some(vec!["invalid:permission".to_string()]),
        expires_at: None,
    };

    let result = api_key_service.create_api_key(user.id, request).await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::ValidationError(_)),
        "{error:?}"
    );
}

// API Key Listing Tests

#[tokio::test]
async fn test_list_api_keys() {
    let (db, api_key_service, user) = setup_test_env().await;

    // Create multiple API keys
    create_test_api_key(&db.db, user.id, "Key 1", "admin").await;
    create_test_api_key(&db.db, user.id, "Key 2", "reader").await;
    create_test_api_key(&db.db, user.id, "Key 3", "user").await;

    let response = api_key_service.list_api_keys(user.id, 1, 10).await.unwrap();

    assert_eq!(response.total, 3);
    assert_eq!(response.api_keys.len(), 3);
    // Should be ordered by created_at DESC
    assert_eq!(response.api_keys[0].name, "Key 3");
    assert_eq!(response.api_keys[1].name, "Key 2");
    assert_eq!(response.api_keys[2].name, "Key 1");
}

#[tokio::test]
async fn test_list_api_keys_pagination() {
    let (db, api_key_service, user) = setup_test_env().await;

    // Create 5 API keys
    for i in 1..=5 {
        create_test_api_key(&db.db, user.id, &format!("Key {}", i), "reader").await;
    }

    // Get first page
    let page1 = api_key_service.list_api_keys(user.id, 1, 2).await.unwrap();
    assert_eq!(page1.total, 5);
    assert_eq!(page1.api_keys.len(), 2);

    // Get second page
    let page2 = api_key_service.list_api_keys(user.id, 2, 2).await.unwrap();
    assert_eq!(page2.total, 5);
    assert_eq!(page2.api_keys.len(), 2);

    // Get third page
    let page3 = api_key_service.list_api_keys(user.id, 3, 2).await.unwrap();
    assert_eq!(page3.total, 5);
    assert_eq!(page3.api_keys.len(), 1);
}

#[tokio::test]
async fn test_list_api_keys_empty() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let response = api_key_service.list_api_keys(user.id, 1, 10).await.unwrap();

    assert_eq!(response.total, 0);
    assert_eq!(response.api_keys.len(), 0);
    assert_eq!(
        response.summary,
        ApiKeySummary {
            expiring_soon_days: API_KEY_EXPIRING_SOON_DAYS,
            ..ApiKeySummary::default()
        }
    );
}

async fn insert_api_key_with_state(
    db: &Arc<DbConnection>,
    user_id: i32,
    name: &str,
    is_active: bool,
    expires_at: Option<UtcDateTime>,
) -> api_keys::Model {
    let key = create_test_api_key(db, user_id, name, "reader").await;
    let mut active: api_keys::ActiveModel = key.into();
    active.is_active = Set(is_active);
    active.expires_at = Set(expires_at);
    active.update(db.as_ref()).await.unwrap()
}

#[test]
fn api_key_summary_total_is_the_sum_of_its_statuses() {
    let summary = ApiKeySummary {
        active: 4,
        expired: 2,
        inactive: 1,
        expiring_soon: 3,
        expiring_soon_days: API_KEY_EXPIRING_SOON_DAYS,
    };
    // `expiring_soon` is part of `active`, so it is not added again.
    assert_eq!(summary.total(), 7);
    let saturated = ApiKeySummary {
        active: u64::MAX,
        expired: 1,
        ..ApiKeySummary::default()
    };
    assert_eq!(saturated.total(), u64::MAX);
}

#[test]
fn api_key_status_follows_expiry_before_the_active_flag() {
    let now = Utc::now();
    let past = Some(now - Duration::days(1));
    let soon = Some(now + Duration::days(2));
    let later = Some(now + Duration::days(API_KEY_EXPIRING_SOON_DAYS + 1));

    assert_eq!(ApiKeyStatus::at(true, past, now), ApiKeyStatus::Expired);
    assert_eq!(ApiKeyStatus::at(false, past, now), ApiKeyStatus::Expired);
    // Validation accepts only `expires_at > now`, so the instant itself is expired.
    assert_eq!(
        ApiKeyStatus::at(true, Some(now), now),
        ApiKeyStatus::Expired
    );
    assert_eq!(ApiKeyStatus::at(true, soon, now), ApiKeyStatus::Active);
    assert_eq!(ApiKeyStatus::at(true, None, now), ApiKeyStatus::Active);
    assert_eq!(ApiKeyStatus::at(false, later, now), ApiKeyStatus::Inactive);

    assert!(api_key_expiring_soon(ApiKeyStatus::Active, soon, now));
    assert!(!api_key_expiring_soon(ApiKeyStatus::Active, later, now));
    assert!(!api_key_expiring_soon(ApiKeyStatus::Active, None, now));
    // Expired and deactivated keys are not "expiring soon".
    assert!(!api_key_expiring_soon(ApiKeyStatus::Expired, past, now));
    assert!(!api_key_expiring_soon(ApiKeyStatus::Inactive, soon, now));
}

#[tokio::test]
async fn test_list_api_keys_reports_status_and_summary_across_all_pages() {
    let (db, api_key_service, user) = setup_test_env().await;
    let now = Utc::now();

    // Oldest first, so the newest-first page 1 holds the last two.
    insert_api_key_with_state(
        &db.db,
        user.id,
        "expired-1",
        true,
        Some(now - Duration::days(2)),
    )
    .await;
    insert_api_key_with_state(
        &db.db,
        user.id,
        "expired-2",
        true,
        Some(now - Duration::days(1)),
    )
    .await;
    insert_api_key_with_state(
        &db.db,
        user.id,
        "inactive-1",
        false,
        Some(now + Duration::days(200)),
    )
    .await;
    insert_api_key_with_state(
        &db.db,
        user.id,
        "active-1",
        true,
        Some(now + Duration::days(200)),
    )
    .await;
    insert_api_key_with_state(
        &db.db,
        user.id,
        "soon-1",
        true,
        Some(now + Duration::days(2)),
    )
    .await;

    // Another user's keys never reach the counts.
    let other = users::ActiveModel {
        email: Set(format!("other_{}@example.com", uuid::Uuid::new_v4())),
        name: Set("Other User".to_string()),
        email_verified: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        mfa_enabled: Set(false),
        ..Default::default()
    }
    .insert(db.db.as_ref())
    .await
    .unwrap();
    insert_api_key_with_state(
        &db.db,
        other.id,
        "other-expired",
        true,
        Some(now - Duration::days(1)),
    )
    .await;

    let page1 = api_key_service.list_api_keys(user.id, 1, 2).await.unwrap();
    assert_eq!(page1.total, 5);
    assert_eq!(page1.api_keys.len(), 2);
    assert_eq!(
        page1.summary,
        ApiKeySummary {
            active: 2,
            expired: 2,
            inactive: 1,
            expiring_soon: 1,
            expiring_soon_days: API_KEY_EXPIRING_SOON_DAYS,
        },
        "the summary counts every key, not the returned page"
    );
    assert_eq!(page1.api_keys[0].name, "soon-1");
    assert_eq!(page1.api_keys[0].status, ApiKeyStatus::Active);
    assert!(page1.api_keys[0].expiring_soon);
    assert_eq!(page1.api_keys[1].name, "active-1");
    assert!(!page1.api_keys[1].expiring_soon);

    let page3 = api_key_service.list_api_keys(user.id, 3, 2).await.unwrap();
    assert_eq!(page3.api_keys.len(), 1);
    assert_eq!(page3.api_keys[0].name, "expired-1");
    assert_eq!(page3.api_keys[0].status, ApiKeyStatus::Expired);
    assert!(page3.api_keys[0].is_active, "still enabled, but expired");
    assert!(!page3.api_keys[0].expiring_soon);
    assert_eq!(page3.summary, page1.summary);

    let page2 = api_key_service.list_api_keys(user.id, 2, 2).await.unwrap();
    assert_eq!(page2.api_keys[0].name, "inactive-1");
    assert_eq!(page2.api_keys[0].status, ApiKeyStatus::Inactive);
}

// API Key Retrieval Tests

#[tokio::test]
async fn test_get_api_key() {
    let (db, api_key_service, user) = setup_test_env().await;

    let api_key = create_test_api_key(&db.db, user.id, "Test Key", "admin").await;

    let response = api_key_service
        .get_api_key(user.id, api_key.id)
        .await
        .unwrap();

    assert_eq!(response.id, api_key.id);
    assert_eq!(response.name, "Test Key");
    assert_eq!(response.role_type, "admin");
}

#[tokio::test]
async fn test_get_api_key_not_found() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let result = api_key_service.get_api_key(user.id, 999999).await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::NotFound(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_get_api_key_wrong_user() {
    let (db, api_key_service, user) = setup_test_env().await;

    let api_key = create_test_api_key(&db.db, user.id, "Test Key", "admin").await;

    // Try to get key with different user ID
    let result = api_key_service.get_api_key(user.id + 1, api_key.id).await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::NotFound(_)),
        "{error:?}"
    );
}

// API Key Update Tests

#[tokio::test]
async fn test_update_api_key_name() {
    let (db, api_key_service, user) = setup_test_env().await;

    let api_key = create_test_api_key(&db.db, user.id, "Old Name", "admin").await;

    let request = UpdateApiKeyRequest {
        allowed_cidrs: None,
        name: Some("New Name".to_string()),
        is_active: None,
        permissions: None,
        expires_at: None,
    };

    let response = api_key_service
        .update_api_key(
            user.id,
            api_key.id,
            request,
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();

    assert_eq!(response.name, "New Name");
    assert!(response.is_active);
}

#[tokio::test]
async fn test_update_api_key_deactivate() {
    let (db, api_key_service, user) = setup_test_env().await;

    let api_key = create_test_api_key(&db.db, user.id, "Test Key", "admin").await;

    let request = UpdateApiKeyRequest {
        allowed_cidrs: None,
        name: None,
        is_active: Some(false),
        permissions: None,
        expires_at: None,
    };

    let response = api_key_service
        .update_api_key(
            user.id,
            api_key.id,
            request,
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();

    assert!(!response.is_active);
}

#[tokio::test]
async fn test_update_api_key_expiration() {
    let (db, api_key_service, user) = setup_test_env().await;

    let api_key = create_test_api_key(&db.db, user.id, "Test Key", "admin").await;

    let new_expiry = Utc::now() + Duration::days(7);
    let request = UpdateApiKeyRequest {
        allowed_cidrs: None,
        name: None,
        is_active: None,
        permissions: None,
        expires_at: Some(Some(new_expiry)),
    };

    let response = api_key_service
        .update_api_key(
            user.id,
            api_key.id,
            request,
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();

    assert!(response.expires_at.is_some());
    let expires_at = response.expires_at.unwrap();
    assert!((expires_at.timestamp() - new_expiry.timestamp()).abs() < 2);
}

#[tokio::test]
async fn test_update_api_key_duplicate_name_fails() {
    let (db, api_key_service, user) = setup_test_env().await;

    let api_key1 = create_test_api_key(&db.db, user.id, "Key 1", "admin").await;
    let _api_key2 = create_test_api_key(&db.db, user.id, "Key 2", "reader").await;

    let request = UpdateApiKeyRequest {
        allowed_cidrs: None,
        name: Some("Key 2".to_string()), // Try to rename to existing name
        is_active: None,
        permissions: None,
        expires_at: None,
    };

    let result = api_key_service
        .update_api_key(
            user.id,
            api_key1.id,
            request,
            crate::KeyCaller::confirmed_session(false),
        )
        .await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::Conflict(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_update_api_key_not_found() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let request = UpdateApiKeyRequest {
        allowed_cidrs: None,
        name: Some("New Name".to_string()),
        is_active: None,
        permissions: None,
        expires_at: None,
    };

    let result = api_key_service
        .update_api_key(
            user.id,
            999999,
            request,
            crate::KeyCaller::confirmed_session(false),
        )
        .await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::NotFound(_)),
        "{error:?}"
    );
}

// API Key Deletion Tests

#[tokio::test]
async fn test_delete_api_key() {
    let (db, api_key_service, user) = setup_test_env().await;

    let api_key = create_test_api_key(&db.db, user.id, "Test Key", "admin").await;

    api_key_service
        .delete_api_key(user.id, api_key.id)
        .await
        .unwrap();

    // Verify key is deleted
    let result = api_key_service.get_api_key(user.id, api_key.id).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn test_delete_api_key_not_found() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let result = api_key_service.delete_api_key(user.id, 999999).await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::NotFound(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_delete_api_key_wrong_user() {
    let (db, api_key_service, user) = setup_test_env().await;

    let api_key = create_test_api_key(&db.db, user.id, "Test Key", "admin").await;

    let result = api_key_service
        .delete_api_key(user.id + 1, api_key.id)
        .await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::NotFound(_)),
        "{error:?}"
    );
}

// API Key Rotation Tests

#[tokio::test]
async fn test_rotate_api_key_invalidates_old_secret_and_issues_new_one() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let create_response = api_key_service
        .create_api_key(
            user.id,
            CreateApiKeyRequest {
                allowed_cidrs: None,
                project_id: None,
                environment_id: None,
                name: "Rotate Me".to_string(),
                role_type: "admin".to_string(),
                permissions: None,
                expires_at: Some(Utc::now() + Duration::days(30)),
            },
        )
        .await
        .unwrap();

    // Old secret works before rotation.
    assert!(api_key_service
        .validate_api_key(&create_response.api_key)
        .await
        .is_ok());

    let rotated = api_key_service
        .rotate_api_key(user.id, create_response.id)
        .await
        .unwrap();

    // Same key record: id, name, role, and expiry policy unchanged.
    assert_eq!(rotated.id, create_response.id);
    assert_eq!(rotated.name, create_response.name);
    assert_eq!(rotated.role_type, create_response.role_type);
    assert_eq!(rotated.expires_at, create_response.expires_at);

    // A brand new plaintext secret was minted.
    assert_ne!(rotated.api_key, create_response.api_key);
    assert!(rotated.api_key.starts_with("tk_"));

    // The old secret must no longer authenticate ...
    let old_result = api_key_service
        .validate_api_key(&create_response.api_key)
        .await;
    assert!(old_result.is_err());
    assert!(matches!(
        old_result.unwrap_err(),
        ApiKeyServiceError::Unauthorized(_)
    ));

    // ... while the new secret does.
    let (validated_user, role, _, _, key_id) = api_key_service
        .validate_api_key(&rotated.api_key)
        .await
        .unwrap();
    assert_eq!(validated_user.id, user.id);
    assert_eq!(role, Some(Role::Admin));
    assert_eq!(key_id, create_response.id);
}

#[tokio::test]
async fn test_rotate_api_key_not_found() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let result = api_key_service.rotate_api_key(user.id, 999999).await;

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        ApiKeyServiceError::NotFound(_)
    ));
}

#[tokio::test]
async fn test_rotate_api_key_wrong_user_is_not_found() {
    let (db, api_key_service, user) = setup_test_env().await;

    let api_key = create_test_api_key(&db.db, user.id, "Test Key", "admin").await;

    let result = api_key_service
        .rotate_api_key(user.id + 1, api_key.id)
        .await;

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        ApiKeyServiceError::NotFound(_)
    ));
}

// API Key Validation Tests

#[tokio::test]
async fn test_validate_api_key_success() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let request = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Valid Key".to_string(),
        role_type: "admin".to_string(),
        permissions: None,
        expires_at: Some(Utc::now() + Duration::days(30)),
    };

    let create_response = api_key_service
        .create_api_key(user.id, request)
        .await
        .unwrap();

    let (validated_user, role, permissions, key_name, key_id) = api_key_service
        .validate_api_key(&create_response.api_key)
        .await
        .unwrap();

    assert_eq!(validated_user.id, user.id);
    assert!(role.is_some());
    assert_eq!(role.unwrap(), Role::Admin);
    assert!(permissions.is_none());
    assert_eq!(key_name, "Valid Key");
    assert_eq!(key_id, create_response.id);
}

#[tokio::test]
async fn test_validate_api_key_custom_permissions() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let request = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Custom Key".to_string(),
        role_type: "custom".to_string(),
        permissions: Some(vec!["projects:read".to_string()]),
        expires_at: None,
    };

    let create_response = api_key_service
        .create_api_key(user.id, request)
        .await
        .unwrap();

    let (validated_user, role, permissions, _, _) = api_key_service
        .validate_api_key(&create_response.api_key)
        .await
        .unwrap();

    assert_eq!(validated_user.id, user.id);
    assert!(role.is_none());
    assert!(permissions.is_some());
    let perms = permissions.unwrap();
    assert_eq!(perms.len(), 1);
    assert_eq!(perms[0], Permission::ProjectsRead);
}

#[tokio::test]
async fn test_validate_api_key_invalid() {
    let (_db, api_key_service, _user) = setup_test_env().await;

    let result = api_key_service
        .validate_api_key("tk_invalidkey123456")
        .await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::Unauthorized(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_validate_api_key_expired() {
    let (_db, api_key_service, user) = setup_test_env().await;

    let request = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Expired Key".to_string(),
        role_type: "admin".to_string(),
        permissions: None,
        expires_at: Some(Utc::now() + Duration::hours(1)),
    };

    let create_response = api_key_service
        .create_api_key(user.id, request)
        .await
        .unwrap();
    // A past expiry is refused on create, so let the stored one lapse.
    let stored = ApiKeyEntity::find_by_id(create_response.id)
        .one(_db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let mut stored: ApiKeyActiveModel = stored.into();
    stored.expires_at = Set(Some(Utc::now() - Duration::days(1)));
    stored.update(_db.db.as_ref()).await.unwrap();

    let result = api_key_service
        .validate_api_key(&create_response.api_key)
        .await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::Unauthorized(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_validate_api_key_inactive() {
    let (_db, api_key_service, user) = setup_test_env().await;

    // Create and then deactivate key
    let request = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Inactive Key".to_string(),
        role_type: "admin".to_string(),
        permissions: None,
        expires_at: None,
    };

    let create_response = api_key_service
        .create_api_key(user.id, request)
        .await
        .unwrap();

    api_key_service
        .deactivate_api_key(user.id, create_response.id)
        .await
        .unwrap();

    let result = api_key_service
        .validate_api_key(&create_response.api_key)
        .await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::Unauthorized(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_validate_api_key_updates_last_used() {
    let (db, api_key_service, user) = setup_test_env().await;

    let request = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Track Usage Key".to_string(),
        role_type: "admin".to_string(),
        permissions: None,
        expires_at: None,
    };

    let create_response = api_key_service
        .create_api_key(user.id, request)
        .await
        .unwrap();

    // Validate the key
    api_key_service
        .validate_api_key(&create_response.api_key)
        .await
        .unwrap();

    // Check that last_used_at was updated
    let api_key = api_keys::Entity::find_by_id(create_response.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();

    assert!(api_key.last_used_at.is_some());
}

#[tokio::test]
async fn test_validate_api_key_repeat_call_skips_last_used_update() {
    let (db, api_key_service, user) = setup_test_env().await;

    let request = CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: "Throttled Usage Key".to_string(),
        role_type: "admin".to_string(),
        permissions: None,
        expires_at: None,
    };

    let create_response = api_key_service
        .create_api_key(user.id, request)
        .await
        .unwrap();

    api_key_service
        .validate_api_key(&create_response.api_key)
        .await
        .unwrap();

    let after_first_call = api_keys::Entity::find_by_id(create_response.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .last_used_at
        .expect("first validation should write last_used_at");

    // Immediately validate again — within LAST_USED_UPDATE_INTERVAL, the
    // throttle should skip the write entirely, so last_used_at must be
    // byte-identical to what the first call wrote.
    api_key_service
        .validate_api_key(&create_response.api_key)
        .await
        .unwrap();

    let after_second_call = api_keys::Entity::find_by_id(create_response.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .last_used_at
        .expect("last_used_at should still be set");

    assert_eq!(
        after_first_call, after_second_call,
        "second validate_api_key call within the throttle window must not rewrite last_used_at"
    );
}

/// Rotation keeps the key id and resets `last_used_at`. When the old
/// secret was used moments before, the per-id throttle was already
/// primed, and before the first-use bypass the new secret's first request
/// was never recorded: the AI harness onboarding then waited forever.
#[tokio::test]
async fn first_use_of_a_rotated_secret_is_recorded_inside_the_throttle_window() {
    let (db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(user.id, admin_key_request("Rotated harness key"))
        .await
        .unwrap();
    service.validate_api_key(&created.api_key).await.unwrap();

    let rotated = service.rotate_api_key(user.id, created.id).await.unwrap();
    let reset = api_keys::Entity::find_by_id(created.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reset.last_used_at, None, "rotation resets last_used_at");

    service.validate_api_key(&rotated.api_key).await.unwrap();
    let after = api_keys::Entity::find_by_id(created.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(
        after.last_used_at.is_some(),
        "the new secret's first use must be written even though the throttle window is open"
    );
}

/// Validation read the old secret; the key was rotated before the usage
/// write ran. The write must not mark the replacement secret as used.
#[tokio::test]
async fn usage_write_racing_a_rotation_does_not_stamp_the_new_secret() {
    let (db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(user.id, admin_key_request("Interleaved rotation key"))
        .await
        .unwrap();
    let validated_row = api_keys::Entity::find_by_id(created.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(validated_row.last_used_at, None);

    service.rotate_api_key(user.id, created.id).await.unwrap();
    service.record_last_used(&validated_row).await;

    let after = api_keys::Entity::find_by_id(created.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(after.key_hash, validated_row.key_hash);
    assert_eq!(
        after.last_used_at, None,
        "a request that sent the rotated-out secret must not mark the new one used"
    );
}

/// A failed bookkeeping write must not fail authentication, and must not
/// leave the throttle primed: the next request retries the write.
#[tokio::test]
async fn failed_last_used_write_is_retried_on_the_next_request() {
    // No results queued: every statement, including the UPDATE, errors.
    let service = ApiKeyService::new(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
    ));
    let now = Utc::now();
    let key = api_keys::Model {
        allowed_cidrs: None,
        id: 41,
        name: "write-fails".to_string(),
        key_hash: "hash".to_string(),
        key_prefix: "tk_abcde".to_string(),
        user_id: 3,
        created_by_user_id: None,
        role_type: "admin".to_string(),
        permissions: None,
        is_active: true,
        expires_at: None,
        rotated_at: None,
        last_used_at: Some(now),
        created_at: now,
        updated_at: now,
        service_id: None,
        project_id: None,
        environment_id: None,
        bundle_id: None,
    };

    service.record_last_used(&key).await;

    assert!(
        service.last_used_throttle.should_update(key.id),
        "a failed write must clear the throttle entry so the next request retries"
    );
}

fn admin_key_request(name: &str) -> CreateApiKeyRequest {
    CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: name.to_string(),
        role_type: "admin".to_string(),
        permissions: None,
        expires_at: None,
    }
}

async fn set_created_at(db: &Arc<DbConnection>, key_id: i32, created_at: chrono::DateTime<Utc>) {
    let key = api_keys::Entity::find_by_id(key_id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let mut active: api_keys::ActiveModel = key.into();
    active.created_at = Set(created_at);
    active.update(db.as_ref()).await.unwrap();
}

#[tokio::test]
async fn ai_harness_status_is_missing_without_a_dedicated_key() {
    let (_db, service, user) = setup_test_env().await;
    let status = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(status.status, crate::ai_harness::AiHarnessState::Missing);
    assert_eq!(status.key_id, None);
}

#[tokio::test]
async fn ai_harness_status_waits_then_connects_when_the_dedicated_key_is_used() {
    let (_db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(
            user.id,
            admin_key_request(crate::ai_harness::AI_HARNESS_KEY_NAME),
        )
        .await
        .unwrap();

    let waiting = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(waiting.status, crate::ai_harness::AiHarnessState::Waiting);
    assert_eq!(waiting.key_id, Some(created.id));

    service.validate_api_key(&created.api_key).await.unwrap();

    let connected = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(
        connected.status,
        crate::ai_harness::AiHarnessState::Connected
    );
    let via = connected.connected_via.unwrap();
    assert_eq!(via.id, created.id);
    assert_eq!(
        via.kind,
        crate::ai_harness::AiHarnessCredentialKind::DedicatedKey
    );
}

/// The reported case: the copied connect command fell through to the
/// browser device login, which mints its own key. The harness works with
/// that key and never sends the dedicated one.
#[tokio::test]
async fn ai_harness_status_connects_through_a_later_device_login() {
    let (db, service, user) = setup_test_env().await;
    let harness = service
        .create_api_key(
            user.id,
            admin_key_request(crate::ai_harness::AI_HARNESS_KEY_NAME),
        )
        .await
        .unwrap();
    set_created_at(&db.db, harness.id, Utc::now() - Duration::minutes(10)).await;
    let cli = service
        .create_api_key(user.id, admin_key_request("cli-device:laptop-1767225600"))
        .await
        .unwrap();

    // Minted but not used yet: still waiting.
    let before = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(before.status, crate::ai_harness::AiHarnessState::Waiting);

    service.validate_api_key(&cli.api_key).await.unwrap();

    let status = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(status.status, crate::ai_harness::AiHarnessState::Connected);
    let via = status.connected_via.unwrap();
    assert_eq!(via.id, cli.id);
    assert_eq!(
        via.kind,
        crate::ai_harness::AiHarnessCredentialKind::CliLogin
    );
    assert_eq!(status.key_id, Some(harness.id));
}

/// The welcome step never creates the dedicated key: a device login, or
/// the Claude app's MCP key, connecting is what it waits for.
#[tokio::test]
async fn ai_harness_status_connects_without_a_dedicated_key_once_an_agent_key_is_used() {
    let (_db, service, user) = setup_test_env().await;
    let mut request = admin_key_request("mcp-claude-app-2026-11-25T10-00-00Z");
    request.role_type = "reader".to_string();
    let mcp = service.create_api_key(user.id, request).await.unwrap();
    // A hand-made key in use proves nothing.
    let manual = service
        .create_api_key(user.id, admin_key_request("deploy from CI"))
        .await
        .unwrap();
    service.validate_api_key(&manual.api_key).await.unwrap();

    let before = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(before.status, crate::ai_harness::AiHarnessState::Missing);

    service.validate_api_key(&mcp.api_key).await.unwrap();

    let status = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(status.status, crate::ai_harness::AiHarnessState::Connected);
    let via = status.connected_via.unwrap();
    assert_eq!(via.id, mcp.id);
    assert_eq!(
        via.kind,
        crate::ai_harness::AiHarnessCredentialKind::McpClient
    );
    assert_eq!(status.key_id, None);
}

/// A dedicated key the agent once used has expired, and the agent now
/// connects with a newer MCP key: that key is found and shown, not a
/// request to create another key.
#[tokio::test]
async fn ai_harness_status_connects_through_a_newer_key_after_the_dedicated_one_expired() {
    let (db, service, user) = setup_test_env().await;
    let harness = create_test_api_key(
        &db.db,
        user.id,
        crate::ai_harness::AI_HARNESS_KEY_NAME,
        "admin",
    )
    .await;
    set_created_at(&db.db, harness.id, Utc::now() - Duration::days(2)).await;
    let mut expired: api_keys::ActiveModel = harness.clone().into();
    expired.last_used_at = Set(Some(Utc::now() - Duration::days(1)));
    expired.expires_at = Set(Some(Utc::now() - Duration::hours(1)));
    expired.update(db.db.as_ref()).await.unwrap();

    let before = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(before.status, crate::ai_harness::AiHarnessState::Missing);

    let mut request = admin_key_request("mcp-claude-code-2026-11-26-a1b2c3");
    request.role_type = "reader".to_string();
    let mcp = service.create_api_key(user.id, request).await.unwrap();
    service.validate_api_key(&mcp.api_key).await.unwrap();

    let status = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(status.status, crate::ai_harness::AiHarnessState::Connected);
    assert_eq!(status.connected_via.map(|via| via.id), Some(mcp.id));
}

#[tokio::test]
async fn ai_harness_status_ignores_earlier_and_other_users_device_logins() {
    let (db, service, user) = setup_test_env().await;
    // A device login from before onboarding started, in active use.
    let earlier = service
        .create_api_key(user.id, admin_key_request("cli-device:desktop-1700000000"))
        .await
        .unwrap();
    set_created_at(&db.db, earlier.id, Utc::now() - Duration::days(2)).await;
    service.validate_api_key(&earlier.api_key).await.unwrap();

    service
        .create_api_key(
            user.id,
            admin_key_request(crate::ai_harness::AI_HARNESS_KEY_NAME),
        )
        .await
        .unwrap();

    // Another user's fresh device login, also in use.
    let other = users::ActiveModel {
        email: Set(format!("other_{}@example.com", uuid::Uuid::new_v4())),
        name: Set("Other User".to_string()),
        email_verified: Set(true),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        mfa_enabled: Set(false),
        ..Default::default()
    }
    .insert(db.db.as_ref())
    .await
    .unwrap();
    let foreign = create_test_api_key(&db.db, other.id, "cli-device:other-1", "admin").await;
    let mut foreign: api_keys::ActiveModel = foreign.into();
    foreign.last_used_at = Set(Some(Utc::now()));
    foreign.update(db.db.as_ref()).await.unwrap();

    let status = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(status.status, crate::ai_harness::AiHarnessState::Waiting);
}

/// The console used to look for the dedicated key in the first 100 keys
/// (newest first); every `temps login` mints a key, so it fell off that
/// page. The status lookup does not paginate.
#[tokio::test]
async fn ai_harness_status_finds_the_dedicated_key_behind_a_full_page_of_newer_keys() {
    let (db, service, user) = setup_test_env().await;
    let harness = create_test_api_key(
        &db.db,
        user.id,
        crate::ai_harness::AI_HARNESS_KEY_NAME,
        "admin",
    )
    .await;
    set_created_at(&db.db, harness.id, Utc::now() - Duration::days(1)).await;
    let mut used: api_keys::ActiveModel = harness.clone().into();
    used.last_used_at = Set(Some(Utc::now()));
    used.update(db.db.as_ref()).await.unwrap();
    for index in 0..100 {
        create_test_api_key(&db.db, user.id, &format!("newer key {index}"), "admin").await;
    }

    let first_page = service.list_api_keys(user.id, 1, 100).await.unwrap();
    assert!(
        first_page.api_keys.iter().all(|key| key.id != harness.id),
        "precondition: the dedicated key is not on the first page of 100"
    );

    let status = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(status.status, crate::ai_harness::AiHarnessState::Connected);
    assert_eq!(status.key_id, Some(harness.id));
}

#[tokio::test]
async fn ai_harness_status_reports_a_deactivated_key_instead_of_offering_a_conflicting_create() {
    let (_db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(
            user.id,
            admin_key_request(crate::ai_harness::AI_HARNESS_KEY_NAME),
        )
        .await
        .unwrap();
    service
        .deactivate_api_key(user.id, created.id)
        .await
        .unwrap();

    let status = service.ai_harness_status(user.id).await.unwrap();
    assert_eq!(status.status, crate::ai_harness::AiHarnessState::Missing);
    assert_eq!(status.key_id, Some(created.id));
    assert_eq!(
        status.setup_path,
        Some(format!("/settings/keys/{}", created.id))
    );
}

#[tokio::test]
async fn ai_harness_status_surfaces_database_errors() {
    let service = ApiKeyService::new(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("api_keys lookup failed".into())])
            .into_connection(),
    ));
    let error = service.ai_harness_status(5).await.unwrap_err();
    assert!(matches!(error, ApiKeyServiceError::DatabaseError(_)));
}

#[tokio::test]
async fn delete_returns_the_deleted_key_and_names_the_missing_id() {
    let (_db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(user.id, admin_key_request("Delete and describe"))
        .await
        .unwrap();
    let deleted = service.delete_api_key(user.id, created.id).await.unwrap();
    assert_eq!(deleted.id, created.id);
    assert_eq!(deleted.name, "Delete and describe");

    let error = service
        .delete_api_key(user.id, created.id)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ApiKeyServiceError::NotFound(message) if message.contains(&created.id.to_string())),
        "{error}"
    );
}

// Activation/Deactivation Tests

#[tokio::test]
async fn test_deactivate_api_key() {
    let (db, api_key_service, user) = setup_test_env().await;

    let api_key = create_test_api_key(&db.db, user.id, "Test Key", "admin").await;

    let response = api_key_service
        .deactivate_api_key(user.id, api_key.id)
        .await
        .unwrap();

    assert!(!response.is_active);
}

#[tokio::test]
async fn test_activate_api_key() {
    let (db, api_key_service, user) = setup_test_env().await;

    // Create inactive key
    let unique_id = uuid::Uuid::new_v4();
    let api_key = api_keys::ActiveModel {
        name: Set("Inactive Key".to_string()),
        key_hash: Set(format!("test_hash_{}", unique_id)),
        key_prefix: Set(format!("tk_{}", &unique_id.to_string()[..8])),
        user_id: Set(user.id),
        role_type: Set("admin".to_string()),
        is_active: Set(false), // Start as inactive
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let api_key = api_key.insert(db.db.as_ref()).await.unwrap();

    let response = api_key_service
        .activate_api_key(user.id, api_key.id)
        .await
        .unwrap();

    assert!(response.is_active);
}

// Helper Method Tests

#[tokio::test]
async fn test_generate_api_key_format() {
    let (_db, api_key_service, _user) = setup_test_env().await;

    let key = api_key_service.generate_api_key();

    assert!(key.starts_with("tk_"));
    assert_eq!(key.len(), 43); // tk_ + 40 random chars

    // Check that it only contains valid characters
    let valid_chars = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    for c in key[3..].chars() {
        assert!(valid_chars.contains(c));
    }
}

#[tokio::test]
async fn test_hash_api_key_consistency() {
    let (_db, api_key_service, _user) = setup_test_env().await;

    let api_key = "tk_testkey123456";

    let hash1 = api_key_service.hash_api_key(api_key);
    let hash2 = api_key_service.hash_api_key(api_key);

    // Same input should produce same hash
    assert_eq!(hash1, hash2);

    // Hash should be 64 chars (SHA256 hex)
    assert_eq!(hash1.len(), 64);
}

#[tokio::test]
async fn test_hash_api_key_different_inputs() {
    let (_db, api_key_service, _user) = setup_test_env().await;

    let hash1 = api_key_service.hash_api_key("tk_key1");
    let hash2 = api_key_service.hash_api_key("tk_key2");

    // Different inputs should produce different hashes
    assert_ne!(hash1, hash2);
}

// ── Service ingest key ───────────────────────────────────────────────────────

#[test]
fn test_si_token_has_correct_prefix() {
    // Verify the prefix used for service ingest tokens
    let token = "si_ABCDEFGHIJ1234567890abcdefghij12345678901234567890";
    assert!(token.starts_with("si_"));
    assert!(token.len() > 40);
}

#[test]
fn test_service_ingest_key_name_format() {
    let service_name = "my-rustfs";
    let key_name = format!("metrics-ingest-{}", service_name);
    assert_eq!(key_name, "metrics-ingest-my-rustfs");
}

#[test]
fn test_service_ingest_role_type_string() {
    // The role_type stored in DB for service keys
    use crate::permissions::Role;
    let role = Role::MetricsIngest;
    assert_eq!(role.to_string(), "metrics_ingest");
    assert!(Role::from_str("metrics_ingest").is_some());
}

#[test]
fn test_metrics_ingest_role_has_no_permissions() {
    use crate::permissions::Role;
    let perms = Role::MetricsIngest.permissions();
    assert!(
        perms.is_empty(),
        "MetricsIngest role should have no UI permissions"
    );
}

// Owner-role ceiling tests

#[test]
fn admin_role_holds_every_other_predefined_role_permission() {
    // The cap keeps a predefined role intact only while the owner's role
    // covers it. Admin-owned keys of any predefined role must therefore
    // survive the cap unchanged, or every admin's restricted keys would
    // silently degrade to custom grants. An agent key's role is the
    // exception: it is never capped, and its key works only while its
    // issuer is an admin (`agent_key_tests`), so Admin need not hold its
    // session permission, which no person uses.
    for role in Role::all() {
        if role == Role::VaultLauncher {
            continue;
        }
        for permission in role.permissions() {
            assert!(
                Role::Admin.has_permission(permission),
                "Admin must hold {permission:?} (granted by {role:?})"
            );
        }
    }
}

#[test]
fn cap_keeps_a_role_the_owner_still_covers() {
    let (role, permissions) = cap_api_key_grant(Some(Role::Admin), None, &Role::Admin);
    assert_eq!(role, Some(Role::Admin));
    assert!(permissions.is_none());

    let (role, permissions) = cap_api_key_grant(Some(Role::PlatformAdmin), None, &Role::Admin);
    assert_eq!(role, Some(Role::PlatformAdmin));
    assert!(permissions.is_none());
}

#[test]
fn cap_degrades_an_admin_key_owned_by_a_demoted_user() {
    let (role, permissions) = cap_api_key_grant(Some(Role::Admin), None, &Role::User);
    assert_eq!(role, None, "an admin key must lose its admin role");
    let permissions = permissions.expect("a capped key carries an explicit grant");
    for permission in &permissions {
        assert!(Role::User.has_permission(permission));
    }
    assert!(!permissions.contains(&Permission::UsersManage));
    assert!(!permissions.contains(&Permission::SettingsWrite));

    let ctx = crate::context::AuthContext::new_api_key(
        users::Model {
            id: 1,
            name: "demoted".into(),
            email: "demoted@example.com".into(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        },
        role,
        Some(permissions),
        "demoted-key".into(),
        1,
    );
    assert!(!ctx.is_admin());
    assert!(!ctx.is_instance_admin());
    assert!(!ctx.has_permission(&Permission::UsersManage));
}

#[test]
fn cap_filters_custom_permissions_to_the_owner() {
    let (role, permissions) = cap_api_key_grant(
        None,
        Some(vec![Permission::ProjectsRead, Permission::UsersManage]),
        &Role::User,
    );
    assert_eq!(role, None);
    assert_eq!(permissions, Some(vec![Permission::ProjectsRead]));
}

#[test]
fn cap_leaves_service_ingest_keys_unchanged() {
    // metrics_ingest keys carry no permission set; any owner covers them.
    let (role, permissions) = cap_api_key_grant(Some(Role::MetricsIngest), None, &Role::User);
    assert_eq!(role, Some(Role::MetricsIngest));
    assert!(permissions.is_none());
}

async fn mint_key(service: &ApiKeyService, user_id: i32, name: &str, role: &str) -> String {
    service
        .create_api_key(
            user_id,
            CreateApiKeyRequest {
                allowed_cidrs: None,
                project_id: None,
                environment_id: None,
                name: name.to_string(),
                role_type: role.to_string(),
                permissions: None,
                expires_at: Some(Utc::now() + Duration::days(30)),
            },
        )
        .await
        .unwrap()
        .api_key
}

#[tokio::test]
async fn admin_key_loses_admin_grant_when_owner_is_demoted() {
    let (db, api_key_service, user) = setup_test_env().await;
    let admin_key = mint_key(&api_key_service, user.id, "admin-key", "admin").await;
    let user_key = mint_key(&api_key_service, user.id, "user-key", "user").await;

    let (_, role, permissions, _, _) = api_key_service.validate_api_key(&admin_key).await.unwrap();
    assert_eq!(role, Some(Role::Admin));
    assert!(permissions.is_none());

    crate::user_service::UserService::new(
        db.db.clone(),
        crate::mfa_guard::test_support::encryption(),
    )
    .remove_role_from_user(user.id, temps_entities::types::RoleType::Admin)
    .await
    .unwrap();

    let (_, role, permissions, _, _) = api_key_service.validate_api_key(&admin_key).await.unwrap();
    assert_eq!(role, None, "the demoted owner's admin key keeps no role");
    let permissions = permissions.unwrap();
    assert!(!permissions.contains(&Permission::UsersManage));
    assert!(permissions
        .iter()
        .all(|permission| Role::User.has_permission(permission)));

    // A key that never exceeded the owner keeps working unchanged.
    let (_, role, permissions, _, _) = api_key_service.validate_api_key(&user_key).await.unwrap();
    assert_eq!(role, Some(Role::User));
    assert!(permissions.is_none());

    // Re-promotion restores the stored grant: nothing was rewritten.
    crate::user_service::UserService::new(
        db.db.clone(),
        crate::mfa_guard::test_support::encryption(),
    )
    .assign_role_by_type(user.id, temps_entities::types::RoleType::Admin)
    .await
    .unwrap();
    let (_, role, _, _, _) = api_key_service.validate_api_key(&admin_key).await.unwrap();
    assert_eq!(role, Some(Role::Admin));
}

// Error Conversion Tests

#[tokio::test]
async fn test_error_to_problem_conversion() {
    let db_error =
        ApiKeyServiceError::DatabaseError(sea_orm::DbErr::RecordNotFound("test".to_string()));
    let problem = db_error.to_problem();
    assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);

    let not_found = ApiKeyServiceError::NotFound("Key not found".to_string());
    let problem = not_found.to_problem();
    assert_eq!(problem.status_code, StatusCode::NOT_FOUND);

    let validation = ApiKeyServiceError::ValidationError("Invalid input".to_string());
    let problem = validation.to_problem();
    assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);

    let unauthorized = ApiKeyServiceError::Unauthorized("Invalid key".to_string());
    let problem = unauthorized.to_problem();
    assert_eq!(problem.status_code, StatusCode::UNAUTHORIZED);

    let conflict = ApiKeyServiceError::Conflict("Name exists".to_string());
    let problem = conflict.to_problem();
    assert_eq!(problem.status_code, StatusCode::CONFLICT);
}

// ---- input validation ----------------------------------------------------

fn key_request(name: &str, role_type: &str) -> CreateApiKeyRequest {
    CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: name.to_string(),
        role_type: role_type.to_string(),
        permissions: None,
        expires_at: None,
    }
}

async fn key_count(db: &TestDatabase, user_id: i32) -> u64 {
    ApiKeyEntity::find()
        .filter(temps_entities::api_keys::Column::UserId.eq(user_id))
        .count(db.db.as_ref())
        .await
        .unwrap()
}

#[tokio::test]
async fn create_refuses_an_expiry_in_the_past_for_every_key() {
    let (db, service, user) = setup_test_env().await;
    let past = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let error = service
        .create_api_key(
            user.id,
            CreateApiKeyRequest {
                expires_at: Some(past),
                ..key_request("b", "reader")
            },
        )
        .await
        .expect_err("a key that is already expired must be refused");

    assert!(
        matches!(&error, ApiKeyServiceError::ExpiryInPast { expires_at, .. } if *expires_at == past),
        "{error:?}"
    );
    assert!(
        error
            .to_string()
            .contains("expires_at 2020-01-01T00:00:00Z is in the past"),
        "{error}"
    );
    assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);
    assert_eq!(key_count(&db, user.id).await, 0);
}

#[tokio::test]
async fn create_without_an_expiry_expires_after_the_default_lifetime() {
    let (_db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(user.id, key_request("defaulted", "reader"))
        .await
        .unwrap();
    let expires_at = created.expires_at.expect("API keys always expire");
    assert_eq!(DEFAULT_API_KEY_LIFETIME_DAYS, 90);
    let by_default = Utc::now() + chrono::Duration::days(DEFAULT_API_KEY_LIFETIME_DAYS);
    assert!(
        (expires_at - by_default).num_minutes().abs() < 5,
        "{expires_at}"
    );
}

#[tokio::test]
async fn an_explicit_expiry_outlives_the_default_lifetime() {
    let (_db, service, user) = setup_test_env().await;
    let in_two_years = Utc::now() + chrono::Duration::days(730);
    let created = service
        .create_api_key(
            user.id,
            CreateApiKeyRequest {
                expires_at: Some(in_two_years),
                ..key_request("long-lived", "reader")
            },
        )
        .await
        .unwrap();
    let expires_at = created.expires_at.expect("the requested expiry");
    assert!(
        (expires_at - in_two_years).num_seconds().abs() < 5,
        "{expires_at}"
    );
}

#[tokio::test]
async fn a_key_from_before_the_shorter_default_keeps_its_expiry() {
    let (db, service, user) = setup_test_env().await;
    // `create_test_api_key` writes the row directly with a one-year expiry,
    // as a key created before the default changed has.
    let stored = create_test_api_key(&db.db, user.id, "older key", "admin").await;
    let listed = service.get_api_key(user.id, stored.id).await.unwrap();
    assert_eq!(listed.expires_at, stored.expires_at);
    assert_eq!(listed.allowed_cidrs, None);
}

fn sources(entries: &[&str]) -> Option<Vec<String>> {
    Some(entries.iter().map(|entry| entry.to_string()).collect())
}

fn from(address: &str) -> Option<std::net::IpAddr> {
    Some(address.parse().unwrap())
}

async fn last_used_at(db: &TestDatabase, api_key_id: i32) -> Option<chrono::DateTime<Utc>> {
    use sea_orm::EntityTrait;
    api_keys::Entity::find_by_id(api_key_id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .expect("the key row")
        .last_used_at
}

#[tokio::test]
async fn a_key_is_accepted_only_from_its_allowed_networks() {
    let (db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(
            user.id,
            CreateApiKeyRequest {
                allowed_cidrs: sources(&["203.0.113.77/24", "2001:DB8::/32", "198.51.100.4"]),
                ..key_request("office only", "reader")
            },
        )
        .await
        .unwrap();
    // Stored, and returned, in the canonical form that is enforced.
    assert_eq!(
        created.allowed_cidrs,
        sources(&["198.51.100.4/32", "203.0.113.0/24", "2001:db8::/32"])
    );

    for outside in [
        from("192.0.2.10"),
        from("198.51.100.5"),
        from("2001:db9::1"),
        None,
    ] {
        let error = match service
            .validate_api_key_with_scope(&created.api_key, outside)
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("{outside:?} is outside the list and must be refused"),
        };
        assert!(
            matches!(error, ApiKeyServiceError::SourceNotAllowed { api_key_id } if api_key_id == created.id),
            "{outside:?}: {error:?}"
        );
        let problem = error.to_problem();
        assert_eq!(problem.status_code, StatusCode::UNAUTHORIZED);
        // The same answer an unknown key gets, naming neither key nor list.
        let body = serde_json::to_string(&problem.body).unwrap();
        assert!(!body.contains("203.0.113"), "{body}");
        assert!(!body.contains("source"), "{body}");
    }
    assert_eq!(
        last_used_at(&db, created.id).await,
        None,
        "a refused source does not count as a use of the key"
    );

    for inside in [
        from("203.0.113.9"),
        from("198.51.100.4"),
        from("2001:db8:12::7"),
        // An IPv4 client seen through a dual-stack listener.
        from("::ffff:203.0.113.9"),
    ] {
        let validated = service
            .validate_api_key_with_scope(&created.api_key, inside)
            .await
            .unwrap_or_else(|error| panic!("{inside:?} is allowed: {error:?}"));
        assert_eq!(validated.user.id, user.id);
    }
    // The unscoped entry point knows no source address.
    assert!(matches!(
        service.validate_api_key(&created.api_key).await,
        Err(ApiKeyServiceError::SourceNotAllowed { .. })
    ));
}

#[tokio::test]
async fn a_key_without_a_list_is_accepted_from_anywhere() {
    let (_db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(user.id, key_request("anywhere", "reader"))
        .await
        .unwrap();
    assert_eq!(created.allowed_cidrs, None);
    for source in [from("192.0.2.10"), from("2001:db8::1"), None] {
        service
            .validate_api_key_with_scope(&created.api_key, source)
            .await
            .unwrap_or_else(|error| panic!("{source:?}: {error:?}"));
    }
}

#[tokio::test]
async fn updating_the_allowed_networks_replaces_keeps_or_clears_them() {
    let (_db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(
            user.id,
            CreateApiKeyRequest {
                allowed_cidrs: sources(&["203.0.113.0/24"]),
                ..key_request("moving office", "reader")
            },
        )
        .await
        .unwrap();
    let update = |allowed_cidrs| UpdateApiKeyRequest {
        allowed_cidrs,
        ..Default::default()
    };

    // Left out: the stored list stays.
    let renamed = service
        .update_api_key(
            user.id,
            created.id,
            UpdateApiKeyRequest {
                name: Some("moved office".into()),
                ..Default::default()
            },
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();
    assert_eq!(renamed.allowed_cidrs, sources(&["203.0.113.0/24"]));

    let replaced = service
        .update_api_key(
            user.id,
            created.id,
            update(sources(&["198.51.100.0/24"])),
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();
    assert_eq!(replaced.allowed_cidrs, sources(&["198.51.100.0/24"]));
    assert!(service
        .validate_api_key_with_scope(&created.api_key, from("203.0.113.9"))
        .await
        .is_err());
    assert!(service
        .validate_api_key_with_scope(&created.api_key, from("198.51.100.9"))
        .await
        .is_ok());

    // An empty list removes the restriction.
    let cleared = service
        .update_api_key(
            user.id,
            created.id,
            update(Some(Vec::new())),
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();
    assert_eq!(cleared.allowed_cidrs, None);
    assert!(service
        .validate_api_key_with_scope(&created.api_key, from("203.0.113.9"))
        .await
        .is_ok());
}

#[tokio::test]
async fn rotating_a_key_keeps_its_allowed_networks() {
    let (_db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(
            user.id,
            CreateApiKeyRequest {
                allowed_cidrs: sources(&["203.0.113.0/24"]),
                ..key_request("rotated", "reader")
            },
        )
        .await
        .unwrap();
    let rotated = service.rotate_api_key(user.id, created.id).await.unwrap();
    assert_eq!(rotated.allowed_cidrs, sources(&["203.0.113.0/24"]));
    assert!(matches!(
        service
            .validate_api_key_with_scope(&rotated.api_key, from("192.0.2.1"))
            .await,
        Err(ApiKeyServiceError::SourceNotAllowed { .. })
    ));
    assert!(service
        .validate_api_key_with_scope(&rotated.api_key, from("203.0.113.1"))
        .await
        .is_ok());
}

#[tokio::test]
async fn an_invalid_or_oversized_list_is_refused_before_anything_is_stored() {
    // No query result is queued: a list refused by validation never reaches
    // the database.
    let service = ApiKeyService::new(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
    ));
    for bad in [
        "office",
        "203.0.113.0/33",
        "203.0.113.0/24,198.51.100.0/24",
        "",
    ] {
        let error = service
            .create_api_key(
                1,
                CreateApiKeyRequest {
                    allowed_cidrs: sources(&[bad]),
                    ..key_request("bad list", "reader")
                },
            )
            .await
            .expect_err("an entry that is not an address or CIDR must be refused");
        assert!(
            matches!(
                &error,
                ApiKeyServiceError::InvalidAllowedCidr { name, .. } if name == "bad list"
            ),
            "{bad:?}: {error:?}"
        );
        assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);
    }

    let too_many: Vec<String> = (0..=MAX_ALLOWED_CIDRS)
        .map(|n| format!("10.0.{n}.0/24"))
        .collect();
    let error = service
        .create_api_key(
            1,
            CreateApiKeyRequest {
                allowed_cidrs: Some(too_many),
                ..key_request("long list", "reader")
            },
        )
        .await
        .expect_err("more networks than the bound must be refused");
    assert!(
        matches!(
            error,
            ApiKeyServiceError::TooManyAllowedCidrs { count, .. } if count == MAX_ALLOWED_CIDRS + 1
        ),
        "{error:?}"
    );
    assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);
    assert!(error.to_string().contains("33"), "{error}");
}

#[tokio::test]
async fn create_trims_the_name_and_refuses_a_blank_one() {
    let (db, service, user) = setup_test_env().await;

    for blank in ["", "   ", "\t\n"] {
        let error = service
            .create_api_key(user.id, key_request(blank, "reader"))
            .await
            .expect_err("a blank name must be refused");
        assert!(
            matches!(error, ApiKeyServiceError::InvalidName { .. }),
            "{blank:?}: {error:?}"
        );
        assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);
    }
    let too_long = "k".repeat(API_KEY_NAME_MAX_CHARS + 1);
    let error = service
        .create_api_key(user.id, key_request(&too_long, "reader"))
        .await
        .expect_err("an over-long name must be refused");
    assert!(matches!(error, ApiKeyServiceError::InvalidName { .. }));
    assert!(!error.to_string().contains(&too_long));
    assert_eq!(key_count(&db, user.id).await, 0);

    let created = service
        .create_api_key(user.id, key_request("  padded  ", "reader"))
        .await
        .unwrap();
    assert_eq!(created.name, "padded");
    let duplicate = service
        .create_api_key(user.id, key_request("padded ", "reader"))
        .await
        .expect_err("the trimmed name is what must be unique");
    assert!(matches!(duplicate, ApiKeyServiceError::Conflict(_)));
}

#[tokio::test]
async fn create_refuses_permissions_with_a_predefined_role() {
    let (db, service, user) = setup_test_env().await;

    let error = service
        .create_api_key(
            user.id,
            CreateApiKeyRequest {
                permissions: Some(vec!["projects:write".to_string()]),
                ..key_request("e", "reader")
            },
        )
        .await
        .expect_err("a permission list a predefined role would drop must be refused");
    match &error {
        ApiKeyServiceError::PermissionsNeedCustomRole { role_type } => {
            assert_eq!(role_type, "reader")
        }
        other => panic!("expected PermissionsNeedCustomRole, got {other:?}"),
    }
    assert!(error.to_string().contains("role_type custom"), "{error}");
    assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);
    assert_eq!(key_count(&db, user.id).await, 0);

    // An empty list asks for nothing, so it is not refused.
    let created = service
        .create_api_key(
            user.id,
            CreateApiKeyRequest {
                permissions: Some(vec![]),
                ..key_request("reader-key", "reader")
            },
        )
        .await
        .expect("an empty list with a predefined role is accepted");
    assert_eq!(created.permissions, None);
}

#[tokio::test]
async fn create_explains_an_environment_scope_without_a_project() {
    let (_db, service, user) = setup_test_env().await;

    let error = service
        .create_api_key(
            user.id,
            CreateApiKeyRequest {
                environment_id: Some(1),
                ..key_request("d", "reader")
            },
        )
        .await
        .expect_err("an environment needs its project");
    let message = error.to_string();
    assert!(
        message.contains(
            "environment_id 1 needs project_id: an API key scoped to an environment must also \
             name its project"
        ),
        "{message}"
    );
    assert!(
        !message.contains("Some(") && !message.contains("None"),
        "{message}"
    );
    assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);
}

async fn custom_key(service: &ApiKeyService, user_id: i32, permissions: &[&str]) -> i32 {
    service
        .create_api_key(
            user_id,
            CreateApiKeyRequest {
                permissions: Some(permissions.iter().map(|p| p.to_string()).collect()),
                ..key_request("custom", "custom")
            },
        )
        .await
        .unwrap()
        .id
}

fn permissions_update(permissions: &[&str]) -> UpdateApiKeyRequest {
    UpdateApiKeyRequest {
        permissions: Some(permissions.iter().map(|p| p.to_string()).collect()),
        ..Default::default()
    }
}

#[tokio::test]
async fn update_refuses_a_permission_change_instead_of_ignoring_it() {
    let (_db, service, user) = setup_test_env().await;
    let id = custom_key(&service, user.id, &["projects:read"]).await;

    for requested in [
        &["deployments:read", "nonsense:perm"][..],
        &["projects:read", "deployments:read"],
        &[],
    ] {
        let error = service
            .update_api_key(
                user.id,
                id,
                permissions_update(requested),
                crate::KeyCaller::confirmed_session(false),
            )
            .await
            .expect_err("a permission change must be refused");
        assert!(
            matches!(error, ApiKeyServiceError::PermissionsImmutable { api_key_id } if api_key_id == id),
            "{requested:?}: {error:?}"
        );
        let problem = error.to_problem();
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        assert_eq!(
            problem.body.get("error_code"),
            Some(&serde_json::json!("API_KEY_PERMISSIONS_IMMUTABLE"))
        );
    }
    let stored = service.get_api_key(user.id, id).await.unwrap();
    assert_eq!(stored.permissions, Some(vec!["projects:read".to_string()]));

    // Sending the key's own permissions back, with other changes, is fine.
    let renamed = service
        .update_api_key(
            user.id,
            id,
            UpdateApiKeyRequest {
                name: Some("renamed".to_string()),
                ..permissions_update(&["projects:read"])
            },
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .expect("unchanged permissions are not a change");
    assert_eq!(renamed.name, "renamed");
    assert_eq!(renamed.permissions, Some(vec!["projects:read".to_string()]));
}

#[tokio::test]
async fn update_refuses_permissions_for_a_predefined_role_key() {
    let (_db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(user.id, key_request("admin-key", "admin"))
        .await
        .unwrap();

    let error = service
        .update_api_key(
            user.id,
            created.id,
            permissions_update(&["projects:read"]),
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .expect_err("a role key cannot gain a permission list");
    assert!(matches!(
        error,
        ApiKeyServiceError::PermissionsImmutable { .. }
    ));
    service
        .update_api_key(
            user.id,
            created.id,
            permissions_update(&[]),
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .expect("an empty list matches a role key's permissions");
}

#[tokio::test]
async fn update_keeps_or_extends_the_expiry_but_never_removes_it() {
    let (db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(user.id, key_request("expiring", "reader"))
        .await
        .unwrap();
    let stored_expiry = created.expires_at.expect("keys always expire");

    // `null` would make the key never expire: refused, nothing changes.
    let request: UpdateApiKeyRequest = serde_json::from_str(r#"{"expires_at":null}"#).unwrap();
    assert_eq!(request.expires_at, Some(None));
    let error = service
        .update_api_key(
            user.id,
            created.id,
            request,
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .expect_err("removing the expiry must be refused");
    assert!(
        matches!(error, ApiKeyServiceError::ExpiryRequired { api_key_id } if api_key_id == created.id),
        "{error:?}"
    );
    assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);

    // A past expiry is refused too.
    let error = service
        .update_api_key(
            user.id,
            created.id,
            UpdateApiKeyRequest {
                expires_at: Some(Some(Utc::now() - Duration::minutes(1))),
                ..Default::default()
            },
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .expect_err("a past expiry must be refused");
    assert!(matches!(error, ApiKeyServiceError::ExpiryInPast { .. }));

    // Leaving it out keeps it.
    let request: UpdateApiKeyRequest = serde_json::from_str(r#"{"is_active":false}"#).unwrap();
    assert_eq!(request.expires_at, None);
    let updated = service
        .update_api_key(
            user.id,
            created.id,
            request,
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();
    assert!(!updated.is_active);
    assert_eq!(
        updated.expires_at.map(|t| t.timestamp()),
        Some(stored_expiry.timestamp())
    );

    // A key stored without an expiry may be sent `null`: nothing changes.
    let mut model: ApiKeyActiveModel = ApiKeyEntity::find_by_id(created.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .into();
    model.expires_at = Set(None);
    model.update(db.db.as_ref()).await.unwrap();
    let request: UpdateApiKeyRequest = serde_json::from_str(r#"{"expires_at":null}"#).unwrap();
    let unchanged = service
        .update_api_key(
            user.id,
            created.id,
            request,
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .expect("null for a key without an expiry changes nothing");
    assert_eq!(unchanged.expires_at, None);
}

#[tokio::test]
async fn an_expired_key_can_be_renamed_or_deactivated_with_its_stored_expiry_resent() {
    let (db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(user.id, key_request("lapsed", "reader"))
        .await
        .unwrap();
    // A past expiry is refused on create, so let the stored one lapse, with a
    // sub-second part as a stored timestamp has.
    let lapsed = Utc::now() - Duration::days(3) - Duration::microseconds(123_456);
    let mut model: ApiKeyActiveModel = ApiKeyEntity::find_by_id(created.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .into();
    model.expires_at = Set(Some(lapsed));
    model.update(db.db.as_ref()).await.unwrap();

    // The console's edit form reads the key and sends its expiry back as it
    // read it, together with the fields the user changed.
    let read =
        serde_json::to_value(service.get_api_key(user.id, created.id).await.unwrap()).unwrap();
    let body = serde_json::json!({
        "name": "lapsed-renamed",
        "is_active": false,
        "expires_at": read["expires_at"],
    });
    let request: UpdateApiKeyRequest = serde_json::from_value(body).unwrap();
    let updated = service
        .update_api_key(
            user.id,
            created.id,
            request,
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .expect("an unchanged expiry is not a new one, even after it has passed");

    assert_eq!(updated.name, "lapsed-renamed");
    assert!(!updated.is_active);
    let stored = ApiKeyEntity::find_by_id(created.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.expires_at, read_expiry(&read));

    // A different past expiry is still refused.
    let error = service
        .update_api_key(
            user.id,
            created.id,
            UpdateApiKeyRequest {
                expires_at: Some(Some(lapsed - Duration::days(1))),
                ..Default::default()
            },
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .expect_err("a new expiry in the past must be refused");
    assert!(
        matches!(error, ApiKeyServiceError::ExpiryInPast { .. }),
        "{error:?}"
    );
}

fn read_expiry(read: &serde_json::Value) -> Option<chrono::DateTime<Utc>> {
    serde_json::from_value(read["expires_at"].clone()).unwrap()
}

#[tokio::test]
async fn update_trims_the_name_and_refuses_a_blank_one() {
    let (_db, service, user) = setup_test_env().await;
    let created = service
        .create_api_key(user.id, key_request("named", "reader"))
        .await
        .unwrap();

    let error = service
        .update_api_key(
            user.id,
            created.id,
            UpdateApiKeyRequest {
                name: Some("   ".to_string()),
                ..Default::default()
            },
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .expect_err("a blank name must be refused");
    assert!(matches!(error, ApiKeyServiceError::InvalidName { .. }));
    let stored = service.get_api_key(user.id, created.id).await.unwrap();
    assert_eq!(stored.name, "named");

    let renamed = service
        .update_api_key(
            user.id,
            created.id,
            UpdateApiKeyRequest {
                name: Some("  trimmed ".to_string()),
                ..Default::default()
            },
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();
    assert_eq!(renamed.name, "trimmed");
}

/// The UPDATE a resent, unchanged expiry produces: it must leave the column
/// alone, so it cannot overwrite an expiry changed by a concurrent request.
#[tokio::test]
async fn resending_the_stored_expiry_does_not_write_it() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let now = Utc::now();
    let stored = api_keys::Model {
        allowed_cidrs: None,
        id: 7,
        name: "lapsed".to_string(),
        key_hash: "hash".to_string(),
        key_prefix: "tk_lapse".to_string(),
        user_id: 3,
        created_by_user_id: None,
        role_type: "reader".to_string(),
        permissions: None,
        is_active: true,
        expires_at: Some(now - Duration::days(3)),
        rotated_at: None,
        last_used_at: None,
        created_at: now,
        updated_at: now,
        service_id: None,
        project_id: None,
        environment_id: None,
        bundle_id: None,
    };
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stored.clone()]])
            .append_query_results([vec![api_keys::Model {
                allowed_cidrs: None,
                is_active: false,
                ..stored.clone()
            }]])
            .into_connection(),
    );
    let service = ApiKeyService::new(db.clone());
    service
        .update_api_key(
            3,
            7,
            UpdateApiKeyRequest {
                is_active: Some(false),
                expires_at: Some(stored.expires_at),
                ..Default::default()
            },
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    drop(service);

    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("the service was dropped"))
        .into_transaction_log();
    let update = log
        .iter()
        .map(|t| format!("{t:?}"))
        .find(|t| t.contains("UPDATE"))
        .expect("the key is updated");
    // The transaction also holds the locking read; look at the UPDATE alone.
    let update = &update[update.find("UPDATE").unwrap_or(0)..];
    let set = update.split(" WHERE ").next().unwrap_or_default();
    assert!(set.contains("is_active"), "{update}");
    assert!(!set.contains("expires_at"), "{update}");
}

/// The key and whatever its caller writes with it exist together or not at
/// all, and the checks are those of `create_api_key`.
#[tokio::test]
async fn create_in_a_transaction_commits_with_the_caller() {
    use sea_orm::TransactionTrait;
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        println!("Docker not available, skipping test");
        return;
    }
    let (db, service, user) = setup_test_env().await;
    let request = |name: &str, role_type: &str| CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: name.to_string(),
        role_type: role_type.to_string(),
        permissions: None,
        expires_at: None,
    };
    let before = key_count(&db, user.id).await;

    let txn = db.connection().begin().await.unwrap();
    service
        .create_api_key_in(&txn, user.id, request("rolled back", "admin"))
        .await
        .unwrap();
    txn.rollback().await.unwrap();
    assert_eq!(key_count(&db, user.id).await, before);

    let txn = db.connection().begin().await.unwrap();
    let refused = service
        .create_api_key_in(&txn, user.id, request("wrong role", "no-such-role"))
        .await;
    assert!(refused.is_err(), "{refused:?}");
    service
        .create_api_key_in(&txn, user.id, request("kept", "admin"))
        .await
        .unwrap();
    txn.commit().await.unwrap();
    assert_eq!(key_count(&db, user.id).await, before + 1);
}

/// Who issued a key also holds its secret. A key made, or rotated, with that
/// key may be in their hands too, so it records them: nobody approves what
/// their own keys ask for (ADR-136).
#[tokio::test]
async fn a_key_made_or_rotated_with_somebody_elses_key_records_that_person() {
    let (db, service, owner) = setup_test_env().await;
    let issuer = users::ActiveModel {
        email: Set(format!("issuer_{}@example.com", uuid::Uuid::new_v4())),
        name: Set("Issuer".to_string()),
        email_verified: Set(true),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        mfa_enabled: Set(false),
        ..Default::default()
    }
    .insert(db.db.as_ref())
    .await
    .unwrap();
    let request = |name: &str| CreateApiKeyRequest {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        name: name.to_string(),
        role_type: "custom".to_string(),
        permissions: Some(vec!["projects:create".to_string()]),
        expires_at: None,
    };
    let creator_of = |key_id: i32| {
        let db = db.db.clone();
        async move {
            api_keys::Entity::find_by_id(key_id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .created_by_user_id
        }
    };

    // The issuer makes a key for the owner, then uses it to make another,
    // and that one to make a third.
    let issued = service
        .create_api_key_for_user(owner.id, issuer.id, request("issued"), called_with(None))
        .await
        .unwrap();
    let second = service
        .create_api_key_as(owner.id, request("second"), called_with(Some(issued.id)))
        .await
        .unwrap();
    let third = service
        .create_api_key_as(owner.id, request("third"), called_with(Some(second.id)))
        .await
        .unwrap();
    assert_eq!(creator_of(second.id).await, Some(issuer.id));
    assert_eq!(creator_of(third.id).await, Some(issuer.id));

    // Made in the owner's own session, and with a key of their own making,
    // a key records nobody else.
    let own = service
        .create_api_key_as(owner.id, request("own"), called_with(None))
        .await
        .unwrap();
    let from_own = service
        .create_api_key_as(owner.id, request("from own"), called_with(Some(own.id)))
        .await
        .unwrap();
    assert_eq!(creator_of(from_own.id).await, None);

    // Rotated by its owner, a key keeps the creator it records.
    service
        .rotate_api_key_as(owner.id, second.id, called_with(None))
        .await
        .unwrap();
    assert_eq!(creator_of(second.id).await, Some(issuer.id));
    // Rotated with the issuer's key, the new secret is in the issuer's
    // hands, so an own key is not the owner's alone any more.
    service
        .rotate_api_key_as(owner.id, own.id, called_with(Some(issued.id)))
        .await
        .unwrap();
    assert_eq!(creator_of(own.id).await, Some(issuer.id));

    // With the issuer's key, the owner cannot make one for a third person:
    // it would record the owner, and the issuer could approve what it asks.
    let third_person = users::ActiveModel {
        email: Set(format!("third_{}@example.com", uuid::Uuid::new_v4())),
        name: Set("Third".to_string()),
        email_verified: Set(true),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        mfa_enabled: Set(false),
        ..Default::default()
    }
    .insert(db.db.as_ref())
    .await
    .unwrap();
    crate::user_service::UserService::new(
        db.db.clone(),
        crate::mfa_guard::test_support::encryption(),
    )
    .assign_role_by_type(third_person.id, temps_entities::types::RoleType::Admin)
    .await
    .unwrap();
    let error = service
        .create_api_key_for_user(
            third_person.id,
            owner.id,
            request("for a third person"),
            called_with(Some(issued.id)),
        )
        .await
        .expect_err("the issuer would be left out");
    assert!(
        matches!(
            error,
            ApiKeyServiceError::CallingKeyIssuedByAnother { calling_key_id, .. }
                if calling_key_id == issued.id
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_key_is_not_made_with_a_calling_key_that_is_gone() {
    let service = ApiKeyService::new(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            // The key to rotate, then the calling key.
            .append_query_results([vec![stored_key(2, 1, None)], Vec::new()])
            .into_connection(),
    ));
    let error = service
        .rotate_api_key_as(1, 2, called_with(Some(77)))
        .await
        .expect_err("nobody can say who holds the new secret");
    assert!(
        matches!(&error, ApiKeyServiceError::Unauthorized(reason) if reason.contains("77")),
        "{error:?}"
    );
}

/// A request made with API key `key_id`, or in a browser session.
fn called_with(key_id: Option<i32>) -> KeyCaller {
    KeyCaller {
        is_admin: true,
        credential: key_id.map_or(
            CallerCredential::Session {
                widening_confirmed: false,
            },
            CallerCredential::ApiKey,
        ),
    }
}

fn stored_key(id: i32, user_id: i32, created_by_user_id: Option<i32>) -> api_keys::Model {
    let now = Utc::now();
    api_keys::Model {
        id,
        name: format!("key-{id}"),
        key_hash: "hash".to_string(),
        key_prefix: "tk_abcde".to_string(),
        user_id,
        created_by_user_id,
        role_type: "admin".to_string(),
        permissions: None,
        is_active: true,
        expires_at: None,
        rotated_at: None,
        last_used_at: None,
        created_at: now,
        updated_at: now,
        service_id: None,
        project_id: None,
        environment_id: None,
        bundle_id: None,
        allowed_cidrs: None,
    }
}

/// Rotating a key replaces the secret, not the row: a request the old secret
/// made would from then on be read as asked by whoever the key records now.
#[tokio::test]
async fn rotating_a_key_withdraws_what_its_old_secret_asked_for() {
    let key = stored_key(41, 2, Some(1));
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![key.clone()], vec![key]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let service = ApiKeyService::new(db.clone());

    service
        .rotate_api_key_as(2, 41, called_with(None))
        .await
        .unwrap_or_else(|error| panic!("{error}"));

    drop(service);
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("the service was dropped"))
        .into_transaction_log();
    // One transaction: neither happens without the other.
    assert_eq!(log.len(), 1, "{log:?}");
    let withdrawn = log[0]
        .statements()
        .iter()
        .find(|statement| statement.sql.contains(r#"UPDATE "approval_requests""#))
        .unwrap_or_else(|| panic!("nothing was withdrawn: {log:?}"));
    let values = format!("{:?}", withdrawn.values);
    assert!(
        withdrawn.sql.contains(r#""requester_credential_id" ="#),
        "{}",
        withdrawn.sql
    );
    for value in ["Int(Some(41))", "pending", "api_key", "unattended"] {
        assert!(values.contains(value), "{value} in {values}");
    }
}

#[tokio::test]
async fn a_rotation_does_not_replace_the_person_a_key_records_with_another() {
    const ISSUER: i32 = 1;
    const OWNER: i32 = 2;
    const SOMEBODY_ELSE: i32 = 3;
    // The key to rotate, then the calling key.
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([
            vec![stored_key(41, OWNER, Some(ISSUER))],
            vec![stored_key(77, OWNER, Some(SOMEBODY_ELSE))],
        ])
        .into_connection();

    let error = ApiKeyService::new(Arc::new(db))
        .rotate_api_key_as(OWNER, 41, called_with(Some(77)))
        .await
        .expect_err("the issuer could then approve what they asked for");

    assert!(
        matches!(
            error,
            ApiKeyServiceError::RotationDropsKeyCreator {
                api_key_id: 41,
                key_creator_id: ISSUER,
                calling_key_id: 77,
                caller_creator_id: SOMEBODY_ELSE,
            }
        ),
        "{error:?}"
    );
    assert_eq!(error.to_problem().status_code, StatusCode::FORBIDDEN);
}

// ---- credential limits ------------------------------------------------------

/// Keep whole seconds: Postgres stores microseconds, `Utc::now()` has more.
fn days_from_now(days: i64) -> UtcDateTime {
    use chrono::SubsecRound;
    (Utc::now() + Duration::days(days)).trunc_subsecs(0)
}

/// A provider a test can change while it runs, the way a plugin's limits
/// change while the server does. `Err` is a provider that cannot answer.
pub(super) struct TestLimits(std::sync::Mutex<Result<CredentialLimits, CredentialLimitsError>>);

impl TestLimits {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self(std::sync::Mutex::new(Ok(CredentialLimits::default()))))
    }

    pub(super) fn set(&self, limits: CredentialLimits) {
        *self.0.lock().unwrap() = Ok(limits);
    }

    fn cap(&self, max_lifetime_days: Option<u32>) {
        self.set(CredentialLimits {
            max_lifetime_days,
            ..CredentialLimits::default()
        });
    }

    fn fail(&self, reason: &str) {
        *self.0.lock().unwrap() = Err(CredentialLimitsError::new(reason));
    }
}

#[async_trait::async_trait]
impl CredentialLimitsProvider for TestLimits {
    async fn limits(&self) -> Result<CredentialLimits, CredentialLimitsError> {
        self.0.lock().unwrap().clone()
    }
}

/// [`setup_test_env`], with the service reading its limits from a provider
/// the test holds.
async fn setup_limited_env() -> (TestDatabase, ApiKeyService, users::Model, Arc<TestLimits>) {
    let (db, _, user) = setup_test_env().await;
    let limits = TestLimits::new();
    let service = ApiKeyService::new(db.db.clone()).with_credential_limits(limits.clone());
    (db, service, user, limits)
}

fn key_expiring(name: &str, expires_at: Option<UtcDateTime>) -> CreateApiKeyRequest {
    CreateApiKeyRequest {
        expires_at,
        ..admin_key_request(name)
    }
}

/// Moves a key's creation and last change into the past.
async fn age_key(db: &TestDatabase, id: i32, days: i64) {
    // Not through the entity: saving it sets `updated_at` to now.
    let made = days_from_now(-days);
    ApiKeyEntity::update_many()
        .col_expr(api_keys::Column::CreatedAt, Expr::value(made))
        .col_expr(api_keys::Column::UpdatedAt, Expr::value(made))
        .filter(api_keys::Column::Id.eq(id))
        .exec(db.db.as_ref())
        .await
        .unwrap();
}

#[tokio::test]
async fn without_a_provider_keys_are_made_as_before() {
    let (_db, service, user) = setup_test_env().await;
    assert_eq!(
        service.credential_limits().await.unwrap(),
        CredentialLimits::default()
    );
    let default = service
        .create_api_key(user.id, key_expiring("default", None))
        .await
        .unwrap();
    let expires_at = default.expires_at.unwrap();
    assert!(
        (expires_at - days_from_now(DEFAULT_API_KEY_LIFETIME_DAYS))
            .num_minutes()
            .abs()
            < 5
    );
    service
        .create_api_key(user.id, key_expiring("long", Some(days_from_now(3000))))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_new_key_cannot_outlive_the_server_s_limit() {
    let (_db, service, user, limits) = setup_limited_env().await;
    limits.cap(Some(30));

    let error = service
        .create_api_key(user.id, key_expiring("long", Some(days_from_now(31))))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ApiKeyServiceError::LifetimeTooLong { name, max_days: 30, .. } if name == "long"),
        "{error}"
    );
    assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);

    // The client's own clock may run ahead a little.
    service
        .create_api_key(user.id, key_expiring("allowed", Some(days_from_now(30))))
        .await
        .unwrap();
    // Without one, Temps picks the longest allowed instead of its default
    // lifetime, which is longer.
    let picked = service
        .create_api_key(user.id, key_expiring("picked", None))
        .await
        .unwrap();
    assert!(picked.expires_at.unwrap() <= Utc::now() + Duration::days(30));
}

/// Extending a key every month must not keep one secret alive for years.
#[tokio::test]
async fn extending_a_key_again_does_not_get_past_the_limit() {
    let (db, service, user, limits) = setup_limited_env().await;
    let key = service
        .create_api_key(user.id, key_expiring("renewed", Some(days_from_now(20))))
        .await
        .unwrap();
    age_key(&db, key.id, 25).await;
    limits.cap(Some(30));
    let extend = |days: i64| UpdateApiKeyRequest {
        expires_at: Some(Some(days_from_now(days))),
        ..Default::default()
    };

    let error = service
        .update_api_key(
            user.id,
            key.id,
            extend(25),
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::LifetimeTooLong { .. }),
        "{error}"
    );
    // Already over the limit (it ends 45 days after it was made), it can
    // still be shortened, though not to within it.
    let shortened = service
        .update_api_key(
            user.id,
            key.id,
            extend(10),
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();
    assert!(shortened.expires_at.unwrap() < Utc::now() + Duration::days(11));
}

/// A key an API key issues, extends or rotates is held to two things at
/// once: the server's longest lifetime, and the calling key's own expiry
/// (ADR-137). Neither replaces the other, and the shorter life wins.
#[tokio::test]
async fn the_server_s_limit_and_the_calling_key_s_expiry_both_hold() {
    let (_db, service, user, limits) = setup_limited_env().await;
    let by_key = |key_id: i32| KeyCaller {
        is_admin: true,
        credential: CallerCredential::ApiKey(key_id),
    };
    // Made while nothing limits them: one calling key that ends before the
    // limit set below, one that ends after it, and the keys they act on.
    let made = |name: &'static str, days: i64| {
        service.create_api_key(user.id, key_expiring(name, Some(days_from_now(days))))
    };
    let short = made("ends in 20 days", 20).await.unwrap();
    let long = made("ends in 60 days", 60).await.unwrap();
    let extended = made("extended", 10).await.unwrap();
    let rotated_by_long = made("rotated by the long key", 80).await.unwrap();
    let rotated_by_short = made("rotated by the short key", 80).await.unwrap();
    limits.cap(Some(30));
    let limit = Duration::days(30);

    // Creation. Within the limit but past the calling key: refused for the
    // calling key. Within the calling key but past the limit: refused for
    // the limit.
    let error = service
        .create_api_key_as(
            user.id,
            key_expiring("outlives its caller", Some(days_from_now(25))),
            by_key(short.id),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::ExpiryExceedsCaller { caller_key_id, .. } if caller_key_id == short.id),
        "{error}"
    );
    let error = service
        .create_api_key_as(
            user.id,
            key_expiring("outlives the limit", Some(days_from_now(45))),
            by_key(long.id),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            ApiKeyServiceError::LifetimeTooLong { max_days: 30, .. }
        ),
        "{error}"
    );
    // Past both: refused for the one that ends first, so that asking again
    // for the date in the refusal works.
    let past_both = service
        .create_api_key_as(
            user.id,
            key_expiring("outlives both", Some(days_from_now(90))),
            by_key(long.id),
        )
        .await
        .unwrap_err();
    let ApiKeyServiceError::LifetimeTooLong { latest, .. } = past_both else {
        panic!("the limit ends before the calling key: {past_both}");
    };
    service
        .create_api_key_as(
            user.id,
            key_expiring("outlives both", Some(latest)),
            by_key(long.id),
        )
        .await
        .expect("the date the refusal named");
    let error = service
        .create_api_key_as(
            user.id,
            key_expiring("outlives both, short caller", Some(days_from_now(90))),
            by_key(short.id),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::ExpiryExceedsCaller { latest, .. } if Some(latest) == short.expires_at),
        "{error}"
    );
    // Without an expiry the key gets the shortest of the default lifetime,
    // the limit and the calling key's expiry.
    let before = Utc::now();
    let from_short = service
        .create_api_key_as(
            user.id,
            key_expiring("default, short", None),
            by_key(short.id),
        )
        .await
        .unwrap();
    assert_eq!(from_short.expires_at, short.expires_at);
    let from_long = service
        .create_api_key_as(
            user.id,
            key_expiring("default, long", None),
            by_key(long.id),
        )
        .await
        .unwrap();
    let picked = from_long.expires_at.unwrap();
    assert!(
        picked >= before + limit && picked <= Utc::now() + limit,
        "{picked}"
    );

    // Extension, of a key made now that ends in 10 days.
    let extend = |days: i64| UpdateApiKeyRequest {
        expires_at: Some(Some(days_from_now(days))),
        ..Default::default()
    };
    let error = service
        .update_api_key(user.id, extended.id, extend(25), by_key(short.id))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::ExpiryExceedsCaller { caller_key_id, .. } if caller_key_id == short.id),
        "{error}"
    );
    let error = service
        .update_api_key(user.id, extended.id, extend(45), by_key(long.id))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            ApiKeyServiceError::LifetimeTooLong { max_days: 30, .. }
        ),
        "{error}"
    );
    let error = service
        .update_api_key(user.id, extended.id, extend(75), by_key(long.id))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::LifetimeTooLong { .. }),
        "past both, the limit ends first: {error}"
    );
    // Within both, each calling key may extend it.
    for (caller, days) in [(short.id, 15), (long.id, 25)] {
        let request = extend(days);
        let asked = request.expires_at.flatten();
        let updated = service
            .update_api_key(user.id, extended.id, request, by_key(caller))
            .await
            .unwrap();
        assert_eq!(updated.expires_at, asked);
    }

    // Rotation, of keys that had 80 days left. The limit brings the new
    // secret to 30 days; a calling key that ends later changes nothing more
    // and so warns about nothing.
    let before = Utc::now();
    let rotated = service
        .rotate_api_key_as(user.id, rotated_by_long.id, by_key(long.id))
        .await
        .unwrap();
    let expires_at = rotated.expires_at.unwrap();
    assert!(
        expires_at >= before + limit && expires_at <= Utc::now() + limit,
        "{expires_at}"
    );
    assert_eq!(rotated.warning, None);
    // A calling key that ends sooner than the limit brings it to its own
    // expiry, and says so.
    let rotated = service
        .rotate_api_key_as(user.id, rotated_by_short.id, by_key(short.id))
        .await
        .unwrap();
    assert_eq!(rotated.expires_at, short.expires_at);
    assert!(
        rotated
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("stricter limits")),
        "{:?}",
        rotated.warning
    );
}

#[tokio::test]
async fn a_new_limit_ends_no_existing_key_and_points_it_out() {
    let (_db, service, user, limits) = setup_limited_env().await;
    let old = service
        .create_api_key(user.id, key_expiring("old", Some(days_from_now(300))))
        .await
        .unwrap();
    let short = service
        .create_api_key(user.id, key_expiring("short", Some(days_from_now(5))))
        .await
        .unwrap();
    limits.cap(Some(30));

    assert!(service.validate_api_key(&old.api_key).await.is_ok());
    let listed = service.list_api_keys(user.id, 1, 20).await.unwrap();
    assert_eq!(
        service.credential_limits().await.unwrap().max_lifetime_days,
        Some(30)
    );
    let flagged = |id: i32| {
        listed
            .api_keys
            .iter()
            .find(|key| key.id == id)
            .unwrap()
            .outside_limits
    };
    assert!(flagged(old.id));
    assert!(!flagged(short.id));
    // Renaming or switching it off needs no new expiry.
    service.deactivate_api_key(user.id, old.id).await.unwrap();
    service.activate_api_key(user.id, old.id).await.unwrap();
}

#[tokio::test]
async fn rotating_a_key_brings_the_new_secret_within_the_limit() {
    let (_db, service, user, limits) = setup_limited_env().await;
    let long = service
        .create_api_key(user.id, key_expiring("long", Some(days_from_now(300))))
        .await
        .unwrap();
    let short = service
        .create_api_key(user.id, key_expiring("short", Some(days_from_now(5))))
        .await
        .unwrap();
    limits.cap(Some(30));

    let rotated = service.rotate_api_key(user.id, long.id).await.unwrap();
    assert!(rotated.expires_at.unwrap() <= Utc::now() + Duration::days(30));
    // Rotation never adds life.
    let rotated = service.rotate_api_key(user.id, short.id).await.unwrap();
    assert_eq!(rotated.expires_at, short.expires_at);
}

#[tokio::test]
async fn a_key_nobody_used_for_a_long_time_is_pointed_out() {
    let (db, service, user, limits) = setup_limited_env().await;
    let idle = service
        .create_api_key(user.id, key_expiring("idle", None))
        .await
        .unwrap();
    let used = service
        .create_api_key(user.id, key_expiring("used", None))
        .await
        .unwrap();
    age_key(&db, idle.id, 100).await;
    age_key(&db, used.id, 100).await;
    service.validate_api_key(&used.api_key).await.unwrap();

    let unused = |listed: ApiKeyListResponse| -> Vec<i32> {
        listed
            .api_keys
            .iter()
            .filter(|key| key.unused)
            .map(|key| key.id)
            .collect()
    };
    let listed = service.list_api_keys(user.id, 1, 20).await.unwrap();
    assert_eq!(unused(listed), [idle.id]);
    // It is a warning: the key works.
    assert!(service.validate_api_key(&idle.api_key).await.is_ok());

    age_key(&db, idle.id, 100).await;
    limits.set(CredentialLimits {
        unused_warning_days: None,
        ..CredentialLimits::default()
    });
    let listed = service.list_api_keys(user.id, 1, 20).await.unwrap();
    assert!(unused(listed).is_empty());
}

/// Whether the key list calls key `id` unused.
async fn called_unused(service: &ApiKeyService, user_id: i32, id: i32) -> bool {
    service
        .list_api_keys(user_id, 1, 20)
        .await
        .unwrap()
        .api_keys
        .iter()
        .find(|key| key.id == id)
        .expect("the key is listed")
        .unused
}

/// Renaming a key, or any other edit, moves `updated_at`. A key nobody ever
/// used must stay pointed out all the same, or one edit would hide it for
/// another whole warning period.
#[tokio::test]
async fn renaming_a_key_nobody_uses_does_not_hide_it() {
    let (db, service, user) = setup_test_env().await;
    let idle = service
        .create_api_key(user.id, key_expiring("idle", None))
        .await
        .unwrap();
    age_key(&db, idle.id, 100).await;
    assert!(called_unused(&service, user.id, idle.id).await);

    service
        .update_api_key(
            user.id,
            idle.id,
            UpdateApiKeyRequest {
                name: Some("idle, renamed".to_string()),
                ..Default::default()
            },
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();
    service.deactivate_api_key(user.id, idle.id).await.unwrap();
    service.activate_api_key(user.id, idle.id).await.unwrap();

    assert!(called_unused(&service, user.id, idle.id).await);
}

/// A rotated secret was not used yet, by nobody's neglect: the key counts as
/// unused from the rotation, and is pointed out again when that is long ago.
#[tokio::test]
async fn a_rotated_key_counts_as_unused_from_its_rotation() {
    let (db, service, user) = setup_test_env().await;
    let key = service
        .create_api_key(user.id, key_expiring("rotated", None))
        .await
        .unwrap();
    age_key(&db, key.id, 100).await;
    assert!(called_unused(&service, user.id, key.id).await);

    service.rotate_api_key(user.id, key.id).await.unwrap();
    assert!(!called_unused(&service, user.id, key.id).await);

    ApiKeyEntity::update_many()
        .col_expr(
            api_keys::Column::RotatedAt,
            Expr::value(Some(days_from_now(-100))),
        )
        .filter(api_keys::Column::Id.eq(key.id))
        .exec(db.db.as_ref())
        .await
        .unwrap();
    assert!(called_unused(&service, user.id, key.id).await);
}

/// "Every key must expire" without a longest lifetime says no lifetime, so
/// a key that never expired used to be rotated into another that never does.
/// Rotation is not refused: the new secret gets the life of a key made
/// without an expiry.
#[tokio::test]
async fn rotating_where_an_expiry_is_required_gives_the_new_secret_one() {
    let (db, service, user, limits) = setup_limited_env().await;
    let key = service
        .create_api_key(user.id, key_expiring("legacy", None))
        .await
        .unwrap();
    // A key from before keys always expired.
    ApiKeyEntity::update_many()
        .col_expr(
            api_keys::Column::ExpiresAt,
            Expr::value(Option::<UtcDateTime>::None),
        )
        .filter(api_keys::Column::Id.eq(key.id))
        .exec(db.db.as_ref())
        .await
        .unwrap();
    // With no limit, rotation leaves it as it is.
    let rotated = service.rotate_api_key(user.id, key.id).await.unwrap();
    assert_eq!(rotated.expires_at, None);

    limits.set(CredentialLimits {
        require_expiry: true,
        ..CredentialLimits::default()
    });
    let before = Utc::now();
    let rotated = service.rotate_api_key(user.id, key.id).await.unwrap();
    let expires_at = rotated.expires_at.expect("the new secret expires");
    // What a key created without an expiry gets.
    assert_eq!(
        i64::from(temps_core::ROTATED_WITHOUT_EXPIRY_DAYS),
        DEFAULT_API_KEY_LIFETIME_DAYS
    );
    let life = Duration::days(DEFAULT_API_KEY_LIFETIME_DAYS);
    assert!(expires_at >= before + life);
    assert!(expires_at <= Utc::now() + life);
    assert!(service.validate_api_key(&rotated.api_key).await.is_ok());
}

/// Rotation works the new expiry out from the row it read. It reads it under
/// the row lock, in the transaction that writes it, so an expiry another
/// request shortens in between is not written over. The key of a managed
/// service is not covered by the limits, so a provider that cannot answer
/// does not stop its rotation.
#[tokio::test]
async fn rotation_reads_the_key_under_its_row_lock() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let now = Utc::now();
    let stored = api_keys::Model {
        id: 7,
        name: "ci".to_string(),
        key_hash: "hash".to_string(),
        key_prefix: "tk_examp".to_string(),
        user_id: 3,
        created_by_user_id: None,
        role_type: "reader".to_string(),
        permissions: None,
        is_active: true,
        expires_at: None,
        rotated_at: None,
        last_used_at: None,
        created_at: now,
        updated_at: now,
        service_id: Some(5),
        project_id: None,
        environment_id: None,
        bundle_id: None,
        allowed_cidrs: None,
    };
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            // The locked read, then the row the UPDATE returns.
            .append_query_results([vec![stored.clone()], vec![stored.clone()]])
            // Withdrawing what the old secret asked for (ADR-136).
            .append_exec_results([sea_orm::MockExecResult::default()])
            .into_connection(),
    );
    let limits = TestLimits::new();
    limits.fail("the store is down");
    let service = ApiKeyService::new(db.clone()).with_credential_limits(limits);
    let rotated = service
        .rotate_api_key(3, 7)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(rotated.expires_at, None);
    drop(service);

    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("the service was dropped"))
        .into_transaction_log();
    // The log's debug form escapes the quotes around identifiers.
    let transaction = log
        .iter()
        .map(|t| format!("{t:?}").replace("\\\"", "\""))
        .find(|t| t.contains("UPDATE \"api_keys\""))
        .expect("the key is updated");
    assert!(
        transaction.contains("FOR UPDATE"),
        "the read is not locked in the writing transaction: {transaction}"
    );
    assert!(transaction.contains("rotated_at"), "{transaction}");
}

/// The key Temps gives a managed service never expires and ends with the
/// service. The limits do not cover it, so the list must not point it out:
/// that would ask for a fix nobody owes.
#[tokio::test]
async fn the_list_does_not_point_out_a_managed_services_key() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let long_ago = Utc::now() - chrono::Duration::days(400);
    let key = |id: i32, service_id: Option<i32>| api_keys::Model {
        id,
        name: format!("key-{id}"),
        key_hash: format!("hash-{id}"),
        key_prefix: "tk_examp".to_string(),
        user_id: 3,
        created_by_user_id: None,
        role_type: "reader".to_string(),
        permissions: None,
        is_active: true,
        expires_at: None,
        rotated_at: None,
        last_used_at: None,
        created_at: long_ago,
        updated_at: long_ago,
        service_id,
        project_id: None,
        environment_id: None,
        bundle_id: None,
        allowed_cidrs: None,
    };
    let limits = TestLimits::new();
    limits.set(CredentialLimits {
        max_lifetime_days: None,
        require_expiry: true,
        unused_warning_days: Some(90),
    });
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        // The page of keys, then the counts (none needed here).
        .append_query_results([vec![key(1, None), key(2, Some(5))]])
        .append_query_results([Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new()])
        .into_connection();

    let listed = ApiKeyService::new(Arc::new(db))
        .with_credential_limits(limits)
        .list_api_keys(3, 1, 20)
        .await
        .unwrap_or_else(|e| panic!("{e}"));

    let marks = |id: i32| {
        let key = listed
            .api_keys
            .iter()
            .find(|key| key.id == id)
            .expect("the key is listed");
        (key.outside_limits, key.unused)
    };
    // Made by someone, never expiring, never used: both marks.
    assert_eq!(marks(1), (true, true));
    // The service's key is the same in every column but its owner.
    assert_eq!(marks(2), (false, false));
}

/// A provider that cannot answer must not turn into "no limit": nothing is
/// issued, extended or rotated until it answers again. What exists keeps
/// working, can still be listed, renamed and shortened, and is listed
/// without notes.
#[tokio::test]
async fn limits_that_cannot_be_read_stop_new_keys_and_leave_existing_ones() {
    let (db, service, user, limits) = setup_limited_env().await;
    let existing = service
        .create_api_key(user.id, key_expiring("existing", Some(days_from_now(20))))
        .await
        .unwrap();
    age_key(&db, existing.id, 100).await;
    limits.fail("the store is down");

    let error = service
        .create_api_key(user.id, key_expiring("new", None))
        .await
        .unwrap_err();
    assert!(matches!(error, ApiKeyServiceError::Limits(_)), "{error}");
    assert!(error.to_string().contains("the store is down"), "{error}");
    let problem = error.to_problem();
    assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        problem.body.get("type").and_then(|value| value.as_str()),
        Some("https://temps.sh/probs/credential-limits-unavailable")
    );
    let expiring = |days: i64| UpdateApiKeyRequest {
        expires_at: Some(Some(days_from_now(days))),
        ..Default::default()
    };
    let error = service
        .update_api_key(
            user.id,
            existing.id,
            expiring(25),
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, ApiKeyServiceError::Limits(_)), "{error}");
    let error = service
        .rotate_api_key(user.id, existing.id)
        .await
        .unwrap_err();
    assert!(matches!(error, ApiKeyServiceError::Limits(_)), "{error}");
    assert!(matches!(
        service.credential_limits().await,
        Err(ApiKeyServiceError::Limits(_))
    ));

    assert!(service.validate_api_key(&existing.api_key).await.is_ok());
    let listed = service.list_api_keys(user.id, 1, 20).await.unwrap();
    let key = &listed.api_keys[0];
    assert_eq!(
        (key.id, key.unused, key.outside_limits),
        (existing.id, false, false)
    );
    service
        .update_api_key(
            user.id,
            existing.id,
            UpdateApiKeyRequest {
                name: Some("renamed".to_string()),
                ..Default::default()
            },
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();
    service
        .update_api_key(
            user.id,
            existing.id,
            expiring(5),
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();

    // Once it answers again, keys are issued again.
    limits.cap(Some(30));
    service
        .create_api_key(user.id, key_expiring("new", None))
        .await
        .unwrap();
}
