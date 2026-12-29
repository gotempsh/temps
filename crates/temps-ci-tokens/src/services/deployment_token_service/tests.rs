// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use chrono::Duration;
use sea_orm::{ActiveModelTrait, Set};
use temps_entities::{projects, users};
use temps_test_utils::TestDatabase;

/// Test encryption key for creating DeploymentTokenService in tests
const TEST_ENCRYPTION_KEY: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Set up a test environment with Docker-based PostgreSQL.
/// Returns None if Docker is not available (test should skip gracefully).
pub(crate) async fn setup_test_env(
) -> Option<(TestDatabase, DeploymentTokenService, projects::Model)> {
    let db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(e) => {
            println!("Docker not available, skipping test: {}", e);
            return None;
        }
    };

    // Create a test user (needed for FK constraint on deployment_tokens.created_by)
    let user = users::ActiveModel {
        name: Set("Test User".to_string()),
        email: Set(format!("test-{}@example.com", uuid::Uuid::new_v4())),
        email_verified: Set(true),
        mfa_enabled: Set(false),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    user.insert(db.db.as_ref()).await.unwrap();

    // Create a test project
    let project = projects::ActiveModel {
        name: Set("Test Project".to_string()),
        slug: Set(format!("test-project-{}", uuid::Uuid::new_v4())),
        repo_owner: Set("test-owner".to_string()),
        repo_name: Set("test-repo".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        directory: Set("/".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let project = project.insert(db.db.as_ref()).await.unwrap();
    // As a project from before the choice of API access: full access.
    temps_entities::project_deployment_api_access::Entity::delete_by_id(project.id)
        .exec(db.db.as_ref())
        .await
        .unwrap();

    let encryption_service = Arc::new(EncryptionService::new(TEST_ENCRYPTION_KEY).unwrap());

    let service = DeploymentTokenService::new(db.db.clone(), encryption_service);
    Some((db, service, project))
}

#[tokio::test]
async fn test_create_deployment_token() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let request = CreateDeploymentTokenRequest {
        name: "Test Token".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: Some(vec![
            "visitors:enrich".to_string(),
            "emails:send".to_string(),
        ]),
        expires_at: None,
    };

    let response = service
        .create_token(project.id, Some(1), request)
        .await
        .unwrap();

    assert_eq!(response.name, "Test Token");
    assert_eq!(response.project_id, project.id);
    assert!(response.token.starts_with("dt_"));
    assert_eq!(response.token.len(), 43); // dt_ + 40 chars
    assert!(response.permissions.is_some());
}

#[tokio::test]
async fn test_create_deployment_token_default_permissions() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let request = CreateDeploymentTokenRequest {
        name: "Default Perms Token".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: None, // Should default to full access
        expires_at: None,
    };

    let response = service
        .create_token(project.id, None, request)
        .await
        .unwrap();

    let perms = response.permissions.unwrap();
    assert!(perms.contains(&"*".to_string()));
}

#[tokio::test]
async fn test_create_deployment_token_invalid_permission() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let request = CreateDeploymentTokenRequest {
        name: "Invalid Perm Token".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: Some(vec!["invalid:permission".to_string()]),
        expires_at: None,
    };

    let result = service.create_token(project.id, None, request).await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, DeploymentTokenServiceError::ValidationError(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_create_deployment_token_duplicate_name() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let request1 = CreateDeploymentTokenRequest {
        name: "Duplicate Name".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: None,
        expires_at: None,
    };

    service
        .create_token(project.id, None, request1)
        .await
        .unwrap();

    let request2 = CreateDeploymentTokenRequest {
        name: "Duplicate Name".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: None,
        expires_at: None,
    };

    let result = service.create_token(project.id, None, request2).await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, DeploymentTokenServiceError::Conflict(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_list_deployment_tokens() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    // Create multiple tokens
    for i in 1..=3 {
        let request = CreateDeploymentTokenRequest {
            name: format!("Token {}", i),
            environment_id: None,
            deployment_id: None,
            permissions: None,
            expires_at: None,
        };
        service
            .create_token(project.id, None, request)
            .await
            .unwrap();
    }

    let response = service.list_tokens(project.id, 1, 10).await.unwrap();

    assert_eq!(response.total, 3);
    assert_eq!(response.tokens.len(), 3);
}

#[tokio::test]
async fn listing_tokens_of_a_missing_project_is_project_not_found() {
    let Some((_db, service, _project)) = setup_test_env().await else {
        return;
    };

    let result = service.list_tokens(999_999, 1, 10).await;

    assert!(
        matches!(
            result,
            Err(DeploymentTokenServiceError::ProjectNotFound {
                project_id: 999_999
            })
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn test_get_deployment_token() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let request = CreateDeploymentTokenRequest {
        name: "Get Token Test".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: None,
        expires_at: None,
    };

    let created = service
        .create_token(project.id, None, request)
        .await
        .unwrap();

    let retrieved = service.get_token(project.id, created.id).await.unwrap();

    assert_eq!(retrieved.id, created.id);
    assert_eq!(retrieved.name, "Get Token Test");
}

#[tokio::test]
async fn test_update_deployment_token() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let request = CreateDeploymentTokenRequest {
        name: "Original Name".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: None,
        expires_at: None,
    };

    let created = service
        .create_token(project.id, None, request)
        .await
        .unwrap();

    let update_request = UpdateDeploymentTokenRequest {
        name: Some("Updated Name".to_string()),
        is_active: Some(false),
        permissions: None,
        expires_at: None,
    };

    let updated = service
        .update_token(project.id, created.id, update_request)
        .await
        .unwrap()
        .current;

    assert_eq!(updated.name, "Updated Name");
    assert!(!updated.is_active);
}

#[tokio::test]
async fn test_delete_deployment_token() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let request = CreateDeploymentTokenRequest {
        name: "Delete Me".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: None,
        expires_at: None,
    };

    let created = service
        .create_token(project.id, None, request)
        .await
        .unwrap();

    service.delete_token(project.id, created.id).await.unwrap();

    let result = service.get_token(project.id, created.id).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn test_rotate_deployment_token_invalidates_old_secret_and_issues_new_one() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let request = CreateDeploymentTokenRequest {
        name: "Rotate Me".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: Some(vec!["visitors:enrich".to_string()]),
        expires_at: None,
    };

    let created = service
        .create_token(project.id, None, request)
        .await
        .unwrap();

    // Old token works before rotation.
    assert!(service.validate_token(&created.token).await.is_ok());

    let rotated = service.rotate_token(project.id, created.id).await.unwrap();

    // Same row: id, name, project scope, and permissions unchanged.
    assert_eq!(rotated.id, created.id);
    assert_eq!(rotated.name, created.name);
    assert_eq!(rotated.project_id, created.project_id);
    assert_eq!(rotated.permissions, created.permissions);

    // A brand new plaintext token was minted.
    assert_ne!(rotated.token, created.token);
    assert!(rotated.token.starts_with("dt_"));

    // The old token must no longer validate ...
    let old_result = service.validate_token(&created.token).await;
    assert!(old_result.is_err());
    assert!(matches!(
        old_result.unwrap_err(),
        DeploymentTokenServiceError::Unauthorized(_)
    ));

    // ... while the new token does.
    let (validated_project_id, _, permissions) =
        service.validate_token(&rotated.token).await.unwrap();
    assert_eq!(validated_project_id, project.id);
    assert_eq!(permissions, vec![DeploymentTokenPermission::VisitorsEnrich]);
}

#[tokio::test]
async fn test_rotate_deployment_token_not_found() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let result = service.rotate_token(project.id, 999999).await;

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        DeploymentTokenServiceError::NotFound(_)
    ));
}

#[tokio::test]
async fn test_rotate_deployment_token_wrong_project_is_not_found() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let request = CreateDeploymentTokenRequest {
        name: "Scoped Token".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: None,
        expires_at: None,
    };

    let created = service
        .create_token(project.id, None, request)
        .await
        .unwrap();

    // Rotating with the wrong project_id must not find the token.
    let result = service.rotate_token(project.id + 1, created.id).await;

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        DeploymentTokenServiceError::NotFound(_)
    ));
}

#[tokio::test]
async fn test_validate_deployment_token() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let request = CreateDeploymentTokenRequest {
        name: "Validate Me".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: Some(vec!["visitors:enrich".to_string()]),
        expires_at: None,
    };

    let created = service
        .create_token(project.id, None, request)
        .await
        .unwrap();

    let (validated_project_id, validated_env_id, permissions) =
        service.validate_token(&created.token).await.unwrap();

    assert_eq!(validated_project_id, project.id);
    assert!(validated_env_id.is_none());
    assert_eq!(permissions.len(), 1);
    assert_eq!(permissions[0], DeploymentTokenPermission::VisitorsEnrich);
}

#[tokio::test]
async fn test_validate_expired_token() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let request = CreateDeploymentTokenRequest {
        name: "Expired Token".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: None,
        expires_at: Some(Utc::now() + Duration::hours(1)),
    };

    let created = service
        .create_token(project.id, None, request)
        .await
        .unwrap();

    // A past expiry is refused on create, so let the stored one lapse.
    let stored = DeploymentTokenEntity::find_by_id(created.id)
        .one(_db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let mut stored: DeploymentTokenActiveModel = stored.into();
    stored.expires_at = Set(Some(Utc::now() - Duration::days(1)));
    stored.update(_db.db.as_ref()).await.unwrap();

    let result = service.validate_token(&created.token).await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, DeploymentTokenServiceError::Unauthorized(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_validate_invalid_token() {
    let Some((_db, service, _project)) = setup_test_env().await else {
        return;
    };

    let result = service.validate_token("dt_invalidtoken123456").await;

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(
        matches!(error, DeploymentTokenServiceError::Unauthorized(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_token_generation_format() {
    // This test doesn't need Docker — generate_token is a pure function.
    // Use a mock DB connection to construct the service.
    let mock_db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let encryption_service = Arc::new(EncryptionService::new(TEST_ENCRYPTION_KEY).unwrap());
    let service = DeploymentTokenService::new(mock_db, encryption_service);

    let token = service.generate_token();

    assert!(token.starts_with("dt_"));
    assert_eq!(token.len(), 43); // dt_ + 40 random chars

    // Check that it only contains valid characters
    let valid_chars = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    for c in token[3..].chars() {
        assert!(valid_chars.contains(c));
    }
}

#[tokio::test]
async fn test_token_hash_consistency() {
    // This test doesn't need Docker — hash_token is a pure function.
    let mock_db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let encryption_service = Arc::new(EncryptionService::new(TEST_ENCRYPTION_KEY).unwrap());
    let service = DeploymentTokenService::new(mock_db, encryption_service);

    let token = "dt_testtoken123456";

    let hash1 = service.hash_token(token);
    let hash2 = service.hash_token(token);

    // Same input should produce same hash
    assert_eq!(hash1, hash2);

    // Hash should be 64 chars (SHA256 hex)
    assert_eq!(hash1.len(), 64);
}

// ============================================
// Unit tests that don't require Docker
// ============================================

/// Test DeploymentTokenPermission parsing from string
#[test]
fn test_permission_from_str() {
    assert_eq!(
        DeploymentTokenPermission::from_str("visitors:enrich"),
        Some(DeploymentTokenPermission::VisitorsEnrich)
    );
    assert_eq!(
        DeploymentTokenPermission::from_str("emails:send"),
        Some(DeploymentTokenPermission::EmailsSend)
    );
    assert_eq!(
        DeploymentTokenPermission::from_str("analytics:read"),
        Some(DeploymentTokenPermission::AnalyticsRead)
    );
    assert_eq!(
        DeploymentTokenPermission::from_str("events:write"),
        Some(DeploymentTokenPermission::EventsWrite)
    );
    assert_eq!(
        DeploymentTokenPermission::from_str("errors:read"),
        Some(DeploymentTokenPermission::ErrorsRead)
    );
    assert_eq!(
        DeploymentTokenPermission::from_str("*"),
        Some(DeploymentTokenPermission::FullAccess)
    );
    assert_eq!(DeploymentTokenPermission::from_str("invalid:perm"), None);
    assert_eq!(DeploymentTokenPermission::from_str(""), None);
}

/// Test DeploymentTokenPermission as_str method
#[test]
fn test_permission_as_str() {
    assert_eq!(
        DeploymentTokenPermission::VisitorsEnrich.as_str(),
        "visitors:enrich"
    );
    assert_eq!(
        DeploymentTokenPermission::EmailsSend.as_str(),
        "emails:send"
    );
    assert_eq!(
        DeploymentTokenPermission::AnalyticsRead.as_str(),
        "analytics:read"
    );
    assert_eq!(
        DeploymentTokenPermission::EventsWrite.as_str(),
        "events:write"
    );
    assert_eq!(
        DeploymentTokenPermission::ErrorsRead.as_str(),
        "errors:read"
    );
    assert_eq!(DeploymentTokenPermission::FullAccess.as_str(), "*");
}

/// Test permission roundtrip (as_str -> from_str)
#[test]
fn test_permission_roundtrip() {
    let permissions = vec![
        DeploymentTokenPermission::VisitorsEnrich,
        DeploymentTokenPermission::EmailsSend,
        DeploymentTokenPermission::AnalyticsRead,
        DeploymentTokenPermission::EventsWrite,
        DeploymentTokenPermission::ErrorsRead,
        DeploymentTokenPermission::AiGatewayExecute,
        DeploymentTokenPermission::FlagsRead,
        DeploymentTokenPermission::BlobRead,
        DeploymentTokenPermission::BlobWrite,
        DeploymentTokenPermission::BlobDelete,
        DeploymentTokenPermission::KvRead,
        DeploymentTokenPermission::KvWrite,
        DeploymentTokenPermission::KvDelete,
        DeploymentTokenPermission::SourceMapsWrite,
        DeploymentTokenPermission::FullAccess,
    ];

    for perm in permissions {
        let as_string = perm.as_str();
        let parsed = DeploymentTokenPermission::from_str(as_string);
        assert_eq!(
            parsed,
            Some(perm.clone()),
            "Roundtrip failed for {:?}",
            perm
        );
    }
}

/// Test DeploymentTokenPermission::all() returns all variants
///
/// The length assertion is deliberate: adding a variant without listing it
/// here means it silently misses `all()`, and `all()` is what the UI offers
/// when scoping a token. Update both when adding a permission.
#[test]
fn test_permission_all() {
    let all = DeploymentTokenPermission::all();
    assert_eq!(all.len(), 15);
    assert!(all.contains(&DeploymentTokenPermission::VisitorsEnrich));
    assert!(all.contains(&DeploymentTokenPermission::EmailsSend));
    assert!(all.contains(&DeploymentTokenPermission::AnalyticsRead));
    assert!(all.contains(&DeploymentTokenPermission::EventsWrite));
    assert!(all.contains(&DeploymentTokenPermission::ErrorsRead));
    assert!(all.contains(&DeploymentTokenPermission::AiGatewayExecute));
    assert!(all.contains(&DeploymentTokenPermission::FlagsRead));
    assert!(all.contains(&DeploymentTokenPermission::BlobRead));
    assert!(all.contains(&DeploymentTokenPermission::BlobWrite));
    assert!(all.contains(&DeploymentTokenPermission::BlobDelete));
    assert!(all.contains(&DeploymentTokenPermission::KvRead));
    assert!(all.contains(&DeploymentTokenPermission::KvWrite));
    assert!(all.contains(&DeploymentTokenPermission::KvDelete));
    assert!(all.contains(&DeploymentTokenPermission::SourceMapsWrite));
    assert!(all.contains(&DeploymentTokenPermission::FullAccess));
}

/// Test DeploymentTokenPermission::grants() method
#[test]
fn test_permission_grants() {
    // FullAccess grants everything
    assert!(
        DeploymentTokenPermission::FullAccess.grants(&DeploymentTokenPermission::VisitorsEnrich)
    );
    assert!(DeploymentTokenPermission::FullAccess.grants(&DeploymentTokenPermission::EmailsSend));
    assert!(DeploymentTokenPermission::FullAccess.grants(&DeploymentTokenPermission::FullAccess));

    // Specific permission only grants itself
    assert!(DeploymentTokenPermission::VisitorsEnrich
        .grants(&DeploymentTokenPermission::VisitorsEnrich));
    assert!(
        !DeploymentTokenPermission::VisitorsEnrich.grants(&DeploymentTokenPermission::EmailsSend)
    );
    assert!(
        !DeploymentTokenPermission::EmailsSend.grants(&DeploymentTokenPermission::AnalyticsRead)
    );
}

/// Test token generation format without database
#[test]
fn test_token_generation_format_unit() {
    // We can't call generate_token without a service instance,
    // but we can test the format requirements
    let valid_token = "dt_abcdefghijklmnopqrstuvwxyzABCDEFGHIJ1234";

    // Should start with dt_
    assert!(valid_token.starts_with("dt_"));

    // Should be 43 characters total (dt_ + 40 random)
    assert_eq!(valid_token.len(), 43);

    // Characters after prefix should be alphanumeric
    let valid_chars = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    for c in valid_token[3..].chars() {
        assert!(
            valid_chars.contains(c),
            "Invalid character '{}' in token",
            c
        );
    }
}

/// Test token hash format
#[test]
fn test_token_hash_format_unit() {
    use sha2::{Digest, Sha256};

    let token = "dt_testtoken123456789012345678901234567890";

    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let hash = hex::encode(hasher.finalize());

    // SHA256 hash should be 64 hex characters
    assert_eq!(hash.len(), 64);

    // Should only contain hex characters
    for c in hash.chars() {
        assert!(c.is_ascii_hexdigit(), "Invalid hex character: {}", c);
    }
}

/// Test hash consistency
#[test]
fn test_hash_consistency_unit() {
    use sha2::{Digest, Sha256};

    let token = "dt_testtoken123456789012345678901234567890";

    let hash1 = {
        let mut hasher = Sha256::new();
        hasher.update(token.as_bytes());
        hex::encode(hasher.finalize())
    };

    let hash2 = {
        let mut hasher = Sha256::new();
        hasher.update(token.as_bytes());
        hex::encode(hasher.finalize())
    };

    // Same input should produce same hash
    assert_eq!(hash1, hash2);
}

/// Test different tokens produce different hashes
#[test]
fn test_different_tokens_different_hashes() {
    use sha2::{Digest, Sha256};

    let token1 = "dt_testtoken1111111111111111111111111111111";
    let token2 = "dt_testtoken2222222222222222222222222222222";

    let hash1 = {
        let mut hasher = Sha256::new();
        hasher.update(token1.as_bytes());
        hex::encode(hasher.finalize())
    };

    let hash2 = {
        let mut hasher = Sha256::new();
        hasher.update(token2.as_bytes());
        hex::encode(hasher.finalize())
    };

    // Different tokens should produce different hashes
    assert_ne!(hash1, hash2);
}

/// Test CreateDeploymentTokenRequest default values
#[test]
fn test_create_request_serialization() {
    let request = CreateDeploymentTokenRequest {
        name: "Test Token".to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: Some(vec!["visitors:enrich".to_string()]),
        expires_at: None,
    };

    // Verify fields
    assert_eq!(request.name, "Test Token");
    assert!(request.environment_id.is_none());
    assert!(request.permissions.is_some());
    assert_eq!(request.permissions.as_ref().unwrap().len(), 1);
    assert!(request.expires_at.is_none());
}

/// Test UpdateDeploymentTokenRequest with partial updates
#[test]
fn test_update_request_partial() {
    // Only update name
    let update1 = UpdateDeploymentTokenRequest {
        name: Some("New Name".to_string()),
        is_active: None,
        permissions: None,
        expires_at: None,
    };
    assert!(update1.name.is_some());
    assert!(update1.is_active.is_none());

    // Only update is_active
    let update2 = UpdateDeploymentTokenRequest {
        name: None,
        is_active: Some(false),
        permissions: None,
        expires_at: None,
    };
    assert!(update2.name.is_none());
    assert_eq!(update2.is_active, Some(false));

    // Update multiple fields
    let update3 = UpdateDeploymentTokenRequest {
        name: Some("Updated".to_string()),
        is_active: Some(true),
        permissions: Some(vec!["*".to_string()]),
        expires_at: None,
    };
    assert!(update3.name.is_some());
    assert!(update3.is_active.is_some());
    assert!(update3.permissions.is_some());
}

/// Test DeploymentTokenServiceError variants
#[test]
fn test_error_variants() {
    let not_found = DeploymentTokenServiceError::NotFound("Token not found".to_string());
    assert!(matches!(
        not_found,
        DeploymentTokenServiceError::NotFound(_)
    ));

    let validation = DeploymentTokenServiceError::ValidationError("Invalid".to_string());
    assert!(matches!(
        validation,
        DeploymentTokenServiceError::ValidationError(_)
    ));

    let conflict = DeploymentTokenServiceError::Conflict("Already exists".to_string());
    assert!(matches!(conflict, DeploymentTokenServiceError::Conflict(_)));

    let unauthorized = DeploymentTokenServiceError::Unauthorized("Bad token".to_string());
    assert!(matches!(
        unauthorized,
        DeploymentTokenServiceError::Unauthorized(_)
    ));
}

/// Test error to Problem conversion produces valid Problem instances
#[test]
fn test_error_to_problem_creation() {
    // Test that to_problem() doesn't panic and returns a Problem
    let not_found = DeploymentTokenServiceError::NotFound("Token 123 not found".to_string());
    let _problem = not_found.to_problem();

    let validation = DeploymentTokenServiceError::ValidationError("Invalid permission".to_string());
    let _problem = validation.to_problem();

    let conflict = DeploymentTokenServiceError::Conflict("Token already exists".to_string());
    let _problem = conflict.to_problem();

    let unauthorized = DeploymentTokenServiceError::Unauthorized("Invalid token".to_string());
    let _problem = unauthorized.to_problem();

    let internal_error =
        DeploymentTokenServiceError::InternalServerError("Connection failed".to_string());
    let _problem = internal_error.to_problem();
}

/// Test all permission variants exist
#[test]
fn test_all_permissions_covered() {
    // Ensure all permission strings are valid
    let all_perm_strings = vec![
        "visitors:enrich",
        "emails:send",
        "analytics:read",
        "events:write",
        "errors:read",
        "ai_gateway:execute",
        "flags:read",
        "blob:read",
        "blob:write",
        "blob:delete",
        "kv:read",
        "kv:write",
        "kv:delete",
        "source_maps:write",
        "*",
    ];

    for perm_str in all_perm_strings {
        let parsed = DeploymentTokenPermission::from_str(perm_str);
        assert!(
            parsed.is_some(),
            "Permission '{}' should be parseable",
            perm_str
        );
    }
}

/// Test token prefix extraction
#[test]
fn test_token_prefix_extraction() {
    let token = "dt_abcdefghijklmnopqrstuvwxyz1234567890abcd";

    // Token prefix is the first 8 characters of the token (as stored in DB)
    // The service stores: token.chars().take(8).collect::<String>()
    let prefix: String = token.chars().take(8).collect();
    assert_eq!(prefix.len(), 8); // "dt_abcde"
    assert!(prefix.starts_with("dt_"));
    assert_eq!(prefix, "dt_abcde");
}

/// Test permission JSON serialization
#[test]
fn test_permission_serialization() {
    let perms = vec![
        DeploymentTokenPermission::VisitorsEnrich,
        DeploymentTokenPermission::EmailsSend,
    ];

    // Test that it can be serialized to JSON
    let json = serde_json::to_string(&perms).unwrap();
    assert!(json.contains("visitors_enrich") || json.contains("VisitorsEnrich"));

    // Test that it can be deserialized
    let parsed: Vec<DeploymentTokenPermission> = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.len(), 2);
}

/// Test CreateDeploymentTokenResponse structure
#[test]
fn test_create_response_structure() {
    let response = CreateDeploymentTokenResponse {
        id: 1,
        project_id: 100,
        environment_id: Some(50),
        deployment_id: None,
        name: "Test Token".to_string(),
        token: "dt_abcdefghij1234567890abcdefghij1234567890".to_string(),
        token_prefix: "dt_abcdef...".to_string(),
        permissions: Some(vec!["*".to_string()]),
        expires_at: None,
        created_at: Utc::now(),
    };

    assert_eq!(response.id, 1);
    assert_eq!(response.project_id, 100);
    assert_eq!(response.environment_id, Some(50));
    assert!(response.token.starts_with("dt_"));
    assert!(response.token_prefix.ends_with("..."));
}

/// Test DeploymentTokenResponse structure (without plain token)
#[test]
fn test_token_response_structure() {
    let response = DeploymentTokenResponse {
        id: 1,
        project_id: 100,
        environment_id: None,
        deployment_id: None,
        name: "API Token".to_string(),
        token_prefix: "dt_xyz123...".to_string(),
        permissions: Some(vec![
            "visitors:enrich".to_string(),
            "emails:send".to_string(),
        ]),
        is_active: true,
        expires_at: None,
        last_used_at: None,
        created_at: Utc::now(),
        created_by: Some(1),
        auto_injected: false,
        unreadable: false,
        unused: false,
        managed_purpose: None,
    };

    assert_eq!(response.id, 1);
    assert_eq!(response.name, "API Token");
    // Note: DeploymentTokenResponse doesn't have a `token` field - only token_prefix
    assert!(response.token_prefix.ends_with("..."));
    assert_eq!(response.permissions.as_ref().unwrap().len(), 2);
}

/// The plaintext of an issued token; panics when it was withheld.
fn issued(outcome: DeploymentTokenForDeploy) -> IssuedDeploymentToken {
    match outcome {
        DeploymentTokenForDeploy::Issued(issued) => issued,
        DeploymentTokenForDeploy::Withheld { token_id, reason } => {
            panic!("token {token_id} was withheld: {reason}")
        }
        DeploymentTokenForDeploy::TurnedOff => panic!("the project gives no API token"),
    }
}

/// Marks a user's token as the injected one, as the migration's backfill or
/// an older pipeline would have left it.
async fn mark_injected(service: &DeploymentTokenService, token_id: i32) {
    let token = DeploymentTokenEntity::find_by_id(token_id)
        .one(service.db.as_ref())
        .await
        .unwrap()
        .expect("token exists");
    let mut active: DeploymentTokenActiveModel = token.into();
    active.auto_injected = Set(true);
    active.update(service.db.as_ref()).await.unwrap();
}

/// The deploy pipeline is never handed a short-lived token another
/// subsystem holds (`workflow-run-*`, 2h): the container would bake it into
/// TEMPS_API_TOKEN and 401 once it expired. It mints its own instead.
#[tokio::test]
async fn test_get_or_create_skips_short_lived_tokens() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let short_lived = service
        .create_token(
            project.id,
            Some(1),
            CreateDeploymentTokenRequest {
                name: "workflow-run-fake-1".to_string(),
                environment_id: None,
                deployment_id: None,
                permissions: Some(vec!["*".to_string()]),
                expires_at: Some(Utc::now() + Duration::hours(2)),
            },
        )
        .await
        .unwrap();

    let returned = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    assert_ne!(
        returned.token, short_lived.token,
        "deploy pipeline reused a short-lived (expiring) token — would 401 after expiry"
    );

    let minted = DeploymentTokenEntity::find_by_id(returned.token_id)
        .one(service.db.as_ref())
        .await
        .unwrap()
        .expect("get_or_create should have created a token");
    assert!(minted.name.starts_with("Auto-generated"));
    assert!(
        minted.auto_injected,
        "the minted token is marked as injected"
    );
    assert_eq!(minted.expires_at, None);
    assert_eq!(minted.created_by, None);
    assert_eq!(minted.permissions, Some(serde_json::json!(["*"])));
    assert!(returned.can_write_telemetry);

    let response = DeploymentTokenResponse::from(minted);
    assert!(response.auto_injected, "the console can tell it apart");
}

/// When the injected token exists, every deploy reuses it instead of
/// minting a new one.
#[tokio::test]
async fn test_get_or_create_reuses_permanent_token() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let first = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    let second = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    assert_eq!(first.token, second.token);
    assert_eq!(first.token_id, second.token_id);
}

#[test]
fn first_free_token_name_skips_taken_suffixes() {
    let taken = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
    assert_eq!(first_free_token_name("Auto", &taken(&[])), "Auto");
    assert_eq!(first_free_token_name("Auto", &taken(&["Auto"])), "Auto (2)");
    assert_eq!(
        first_free_token_name("Auto", &taken(&["Auto", "Auto (2)", "Auto (4)"])),
        "Auto (3)"
    );
}

/// #2410: an owner who narrows the injected token keeps it narrowed. It used
/// to be skipped once it lacked `events:write`, and the next deploy minted a
/// fresh full-access token. It is now issued as it is, and flagged so the
/// OTLP exporter, which ingest would refuse, is not given it.
#[tokio::test]
async fn narrowing_the_injected_token_sticks() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };
    let original = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    service
        .update_token(
            project.id,
            original.token_id,
            UpdateDeploymentTokenRequest {
                permissions: Some(vec!["kv:read".to_string()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let next = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    assert_eq!(next.token, original.token, "no replacement is minted");
    assert!(!next.can_write_telemetry);
    assert!(!next.can_upload_source_maps);
    assert!(original.can_upload_source_maps);
    let tokens = DeploymentTokenEntity::find()
        .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project.id))
        .all(service.db.as_ref())
        .await
        .unwrap();
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].permissions, Some(serde_json::json!(["kv:read"])));

    // Narrowed but still allowed to write telemetry: the exporter gets it.
    service
        .update_token(
            project.id,
            original.token_id,
            UpdateDeploymentTokenRequest {
                permissions: Some(vec!["events:write".to_string()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let telemetry = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    assert_eq!(telemetry.token, original.token);
    assert!(telemetry.can_write_telemetry);
}

/// #2410: a revoked injected token is withheld, not replaced, on every
/// later deploy.
#[tokio::test]
async fn a_revoked_injected_token_is_withheld_not_replaced() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (environment, _) = environment_with_deployment(&db, project.id, "production").await;
    let original = issued(
        service
            .get_or_create_deployment_token(project.id, Some(environment.id), None)
            .await
            .unwrap(),
    );
    service.revoke_token_by_id(original.token_id).await.unwrap();

    for _ in 0..2 {
        let outcome = service
            .get_or_create_deployment_token(project.id, Some(environment.id), None)
            .await
            .unwrap();
        assert!(
            matches!(
                outcome,
                DeploymentTokenForDeploy::Withheld { token_id, .. }
                    if token_id == original.token_id
            ),
            "{outcome:?}"
        );
    }
    assert_eq!(token_count(&db).await, 1, "no replacement was minted");
}

/// #2410: a deactivated injected token is withheld too; reactivating it
/// restores the same token, and deleting it lets a new one be minted.
#[tokio::test]
async fn a_deactivated_injected_token_is_withheld_until_reactivated_or_deleted() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let original = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    let set_active = |is_active| UpdateDeploymentTokenRequest {
        is_active: Some(is_active),
        ..Default::default()
    };
    service
        .update_token(project.id, original.token_id, set_active(false))
        .await
        .unwrap();
    let outcome = service
        .get_or_create_deployment_token(project.id, None, None)
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            DeploymentTokenForDeploy::Withheld {
                reason: WithheldDeploymentTokenReason::Deactivated,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(token_count(&db).await, 1);

    service
        .update_token(project.id, original.token_id, set_active(true))
        .await
        .unwrap();
    let reactivated = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    assert_eq!(reactivated.token, original.token);

    service
        .delete_token(project.id, original.token_id)
        .await
        .unwrap();
    let fresh = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    assert_ne!(fresh.token, original.token);
    assert_ne!(fresh.token_id, original.token_id);
}

/// An expiry the owner gave the injected token is respected: the token is
/// issued until then, and withheld afterwards.
#[tokio::test]
async fn an_injected_token_with_a_future_expiry_is_issued_until_it_passes() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };
    let original = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    service
        .update_token(
            project.id,
            original.token_id,
            UpdateDeploymentTokenRequest {
                expires_at: Some(Some(Utc::now() + Duration::days(30))),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let before = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    assert_eq!(before.token, original.token);

    let stored = DeploymentTokenEntity::find_by_id(original.token_id)
        .one(service.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let mut lapsed: DeploymentTokenActiveModel = stored.into();
    lapsed.expires_at = Set(Some(Utc::now() - Duration::minutes(1)));
    lapsed.update(service.db.as_ref()).await.unwrap();
    assert!(matches!(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
        DeploymentTokenForDeploy::Withheld {
            reason: WithheldDeploymentTokenReason::Expired { .. },
            ..
        }
    ));
}

/// #2410: a token a user created, however broad and permanent, is never
/// injected; it used to be picked whenever it granted `events:write`.
#[tokio::test]
async fn a_users_permanent_full_access_token_is_never_injected() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };
    for (name, permissions) in [("long-form full access", "full_access"), ("star", "*")] {
        service
            .create_token(
                project.id,
                Some(1),
                CreateDeploymentTokenRequest {
                    name: name.to_string(),
                    environment_id: None,
                    deployment_id: None,
                    permissions: Some(vec![permissions.to_string()]),
                    expires_at: None,
                },
            )
            .await
            .unwrap();
    }
    // A user token that took the default name keeps it; the minted token
    // takes the next free one.
    let squatter = service
        .create_token(project.id, Some(1), named("Auto-generated project token"))
        .await
        .unwrap();

    let returned = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    assert_ne!(returned.token, squatter.token);
    let minted = DeploymentTokenEntity::find_by_id(returned.token_id)
        .one(service.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(minted.auto_injected);
    assert_eq!(minted.name, "Auto-generated project token (2)");
}

/// #2410: an environment's own injected token wins over a project-wide one.
/// `ORDER BY environment_id DESC` put the project-wide token (NULL) first.
#[tokio::test]
async fn an_environments_own_injected_token_wins_over_a_project_wide_one() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (environment, _) = environment_with_deployment(&db, project.id, "production").await;
    let own = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                environment_id: Some(environment.id),
                ..named("environment's own")
            },
        )
        .await
        .unwrap();
    mark_injected(&service, own.id).await;
    // Newer, so only the NULLS LAST ordering keeps it second.
    let project_wide = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    assert_ne!(project_wide.token, own.token);

    let returned = issued(
        service
            .get_or_create_deployment_token(project.id, Some(environment.id), None)
            .await
            .unwrap(),
    );
    assert_eq!(returned.token, own.token);

    // And the environment's revoked token is withheld rather than falling
    // back to the project-wide one.
    service.revoke_token_by_id(own.id).await.unwrap();
    assert!(matches!(
        service
            .get_or_create_deployment_token(project.id, Some(environment.id), None)
            .await
            .unwrap(),
        DeploymentTokenForDeploy::Withheld { token_id, .. } if token_id == own.id
    ));
}

/// One injected token per scope: the database refuses a second, which is
/// what turns a race between two deployments minting one into a retry that
/// reuses the winner's.
#[tokio::test]
async fn a_second_injected_token_in_a_scope_is_refused() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (environment, _) = environment_with_deployment(&db, project.id, "production").await;
    issued(
        service
            .get_or_create_deployment_token(project.id, Some(environment.id), None)
            .await
            .unwrap(),
    );
    issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    let other = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                environment_id: Some(environment.id),
                ..named("another")
            },
        )
        .await
        .unwrap();
    let stored = DeploymentTokenEntity::find_by_id(other.id)
        .one(service.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let mut second: DeploymentTokenActiveModel = stored.into();
    second.auto_injected = Set(true);
    let error = second
        .update(service.db.as_ref())
        .await
        .expect_err("a second injected token for the environment");
    assert!(matches!(
        error.sql_err(),
        Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
    ));
}

#[test]
fn only_grants_that_include_events_write_allow_telemetry() {
    for (permissions, expected) in [
        (serde_json::json!(["*"]), true),
        (serde_json::json!(["full_access"]), true),
        (serde_json::json!(["kv:read", "events:write"]), true),
        (serde_json::json!(["kv:read"]), false),
        (serde_json::json!([]), false),
        (serde_json::json!("not a list"), false),
    ] {
        assert_eq!(
            token_grants_events_write(Some(&permissions)),
            expected,
            "{permissions}"
        );
    }
    assert!(!token_grants_events_write(None));
}

#[test]
fn an_issued_tokens_debug_output_hides_the_secret() {
    let issued = IssuedDeploymentToken {
        token: "dt_secret_value".to_string(),
        token_id: 7,
        can_write_telemetry: true,
        can_upload_source_maps: true,
    };
    let rendered = format!("{issued:?}");
    assert!(!rendered.contains("dt_secret_value"), "{rendered}");
    assert!(rendered.contains("***"));
}

/// Concurrent deployments of a project with no token race to create the
/// default one under the same unique name. Every caller must still get a
/// usable token: the losers retry and reuse the winner's.
#[tokio::test]
async fn test_concurrent_get_or_create_all_receive_a_token() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    let call = || service.get_or_create_deployment_token(project.id, None, None);
    let (a, b, c, d, e, f) = tokio::join!(call(), call(), call(), call(), call(), call());
    let tokens = [a, b, c, d, e, f]
        .into_iter()
        .map(|result| issued(result.expect("every concurrent deployment must receive a token")))
        .collect::<Vec<_>>();

    for token in &tokens {
        let (_, _, granted) = service.validate_token(&token.token).await.unwrap();
        assert!(granted
            .iter()
            .any(|p| p.grants(&DeploymentTokenPermission::EventsWrite)));
    }
    assert!(
        tokens.iter().all(|token| token.token == tokens[0].token),
        "every deployment gets the one injected token"
    );
    let injected = DeploymentTokenEntity::find()
        .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project.id))
        .filter(temps_entities::deployment_tokens::Column::AutoInjected.eq(true))
        .count(service.db.as_ref())
        .await
        .unwrap();
    assert_eq!(injected, 1);
}

// ── Security: run token revocation ────────────────────────────────────────

/// After `revoke_token_by_id` is called, `validate_token` must reject
/// the same token — verifying that immediate revocation works end-to-end.
///
/// This is the integration test required for security fix #2:
/// run-scoped tokens are now revoked at run completion so the remaining
/// expiry window cannot be abused.
#[tokio::test]
async fn test_revoke_token_by_id_makes_token_invalid() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    // Mint a run-scoped token exactly as the executor does.
    let created = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                name: "workflow-run-test-agent-1".to_string(),
                environment_id: None,
                deployment_id: None,
                // FullAccess ("*") as issued by the executor.
                permissions: Some(vec!["*".to_string()]),
                expires_at: Some(Utc::now() + Duration::seconds(720)),
            },
        )
        .await
        .unwrap();

    // Token must be valid immediately after creation.
    assert!(
        service.validate_token(&created.token).await.is_ok(),
        "token must validate before revocation"
    );

    // The executor-issued token must NOT use plain wildcard as its sole
    // protection — verify the permissions field is ["*"] (FullAccess) as
    // expected by the current implementation.
    let perms = created.permissions.as_deref().unwrap_or(&[]);
    assert_eq!(
        perms,
        &["*".to_string()],
        "run token must carry FullAccess permission"
    );

    // Revoke the token by its database ID.
    service.revoke_token_by_id(created.id).await.unwrap();

    // After revocation, validate_token must return Unauthorized.
    let result = service.validate_token(&created.token).await;
    assert!(result.is_err(), "token must be rejected after revocation");
    assert!(
        matches!(
            result.unwrap_err(),
            DeploymentTokenServiceError::Unauthorized(_)
        ),
        "rejection must be Unauthorized, not a database error"
    );
}

/// `revoke_token_by_id` on a non-existent token must silently succeed —
/// the executor cleanup path must not fail a completed run because the
/// token was already cleaned up.
#[tokio::test]
async fn test_revoke_token_by_id_nonexistent_is_noop() {
    let Some((_db, service, _project)) = setup_test_env().await else {
        return;
    };

    let result = service.revoke_token_by_id(99999).await;
    assert!(
        result.is_ok(),
        "revoking a non-existent token must not return an error"
    );
}

// ---- scope and input validation -----------------------------------------

/// A second project with one environment and one deployment in it.
async fn other_project_scope(
    db: &TestDatabase,
) -> (
    projects::Model,
    temps_entities::environments::Model,
    temps_entities::deployments::Model,
) {
    let project = projects::ActiveModel {
        name: Set("Other Project".to_string()),
        slug: Set(format!("other-project-{}", uuid::Uuid::new_v4())),
        repo_owner: Set("test-owner".to_string()),
        repo_name: Set("other-repo".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        directory: Set("/".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.db.as_ref())
    .await
    .unwrap();
    let (environment, deployment) = environment_with_deployment(db, project.id, "other").await;
    (project, environment, deployment)
}

pub(super) async fn environment_with_deployment(
    db: &TestDatabase,
    project_id: i32,
    name: &str,
) -> (
    temps_entities::environments::Model,
    temps_entities::deployments::Model,
) {
    let environment = temps_entities::environments::ActiveModel {
        name: Set(name.to_string()),
        slug: Set(format!("{name}-{}", uuid::Uuid::new_v4())),
        subdomain: Set(format!("{name}-{}", uuid::Uuid::new_v4())),
        host: Set(String::new()),
        upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
        project_id: Set(project_id),
        ..Default::default()
    }
    .insert(db.db.as_ref())
    .await
    .unwrap();
    let deployment = temps_entities::deployments::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment.id),
        slug: Set(format!("{name}-deployment-{}", uuid::Uuid::new_v4())),
        state: Set("completed".to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        ..Default::default()
    }
    .insert(db.db.as_ref())
    .await
    .unwrap();
    (environment, deployment)
}

fn named(name: &str) -> CreateDeploymentTokenRequest {
    CreateDeploymentTokenRequest {
        name: name.to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: None,
        expires_at: None,
    }
}

async fn token_count(db: &TestDatabase) -> u64 {
    DeploymentTokenEntity::find()
        .count(db.db.as_ref())
        .await
        .unwrap()
}

#[tokio::test]
async fn create_accepts_an_environment_and_deployment_of_its_own_project() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (environment, deployment) = environment_with_deployment(&db, project.id, "prod").await;

    let created = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                environment_id: Some(environment.id),
                deployment_id: Some(deployment.id),
                ..named("scoped")
            },
        )
        .await
        .expect("an environment and deployment of the project are accepted");

    assert_eq!(created.project_id, project.id);
    assert_eq!(created.environment_id, Some(environment.id));
    assert_eq!(created.deployment_id, Some(deployment.id));
}

#[tokio::test]
async fn create_refuses_an_environment_of_another_project() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (_, other_environment, _) = other_project_scope(&db).await;

    let error = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                environment_id: Some(other_environment.id),
                ..named("cross-project")
            },
        )
        .await
        .expect_err("another project's environment must be refused");

    match &error {
        DeploymentTokenServiceError::EnvironmentNotInProject {
            project_id,
            environment_id,
        } => {
            assert_eq!(*project_id, project.id);
            assert_eq!(*environment_id, other_environment.id);
        }
        other => panic!("expected EnvironmentNotInProject, got {other:?}"),
    }
    assert_eq!(error.to_problem().status_code, StatusCode::NOT_FOUND);
    assert_eq!(token_count(&db).await, 0, "nothing is stored");
}

#[tokio::test]
async fn create_refuses_a_deleted_or_unknown_environment() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (environment, _) = environment_with_deployment(&db, project.id, "gone").await;
    let mut deleted: temps_entities::environments::ActiveModel = environment.clone().into();
    deleted.deleted_at = Set(Some(Utc::now()));
    deleted.update(db.db.as_ref()).await.unwrap();

    for environment_id in [environment.id, i32::MAX] {
        let error = service
            .create_token(
                project.id,
                None,
                CreateDeploymentTokenRequest {
                    environment_id: Some(environment_id),
                    ..named(&format!("env-{environment_id}"))
                },
            )
            .await
            .expect_err("a deleted or unknown environment must be refused");
        assert!(
            matches!(
                error,
                DeploymentTokenServiceError::EnvironmentNotInProject { .. }
            ),
            "{error:?}"
        );
    }
}

#[tokio::test]
async fn create_refuses_a_deployment_of_another_project() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (_, _, other_deployment) = other_project_scope(&db).await;

    let error = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                deployment_id: Some(other_deployment.id),
                ..named("cross-project-deployment")
            },
        )
        .await
        .expect_err("another project's deployment must be refused");

    match &error {
        DeploymentTokenServiceError::DeploymentNotInProject {
            project_id,
            deployment_id,
        } => {
            assert_eq!(*project_id, project.id);
            assert_eq!(*deployment_id, other_deployment.id);
        }
        other => panic!("expected DeploymentNotInProject, got {other:?}"),
    }
    assert_eq!(error.to_problem().status_code, StatusCode::NOT_FOUND);
    assert_eq!(token_count(&db).await, 0);
}

#[tokio::test]
async fn create_refuses_a_deployment_of_a_different_environment() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (production, _) = environment_with_deployment(&db, project.id, "production").await;
    let (staging, staging_deployment) =
        environment_with_deployment(&db, project.id, "staging").await;

    let error = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                environment_id: Some(production.id),
                deployment_id: Some(staging_deployment.id),
                ..named("mismatched")
            },
        )
        .await
        .expect_err("a deployment of another environment must be refused");

    match &error {
        DeploymentTokenServiceError::DeploymentNotInEnvironment {
            deployment_id,
            environment_id,
            deployment_environment_id,
        } => {
            assert_eq!(*deployment_id, staging_deployment.id);
            assert_eq!(*environment_id, production.id);
            assert_eq!(*deployment_environment_id, staging.id);
        }
        other => panic!("expected DeploymentNotInEnvironment, got {other:?}"),
    }
    assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn create_refuses_a_missing_project_with_not_found() {
    let Some((db, service, _project)) = setup_test_env().await else {
        return;
    };

    let error = service
        .create_token(i32::MAX, None, named("orphan"))
        .await
        .expect_err("a missing project must be refused");

    assert!(
        matches!(
            error,
            DeploymentTokenServiceError::ProjectNotFound { project_id } if project_id == i32::MAX
        ),
        "{error:?}"
    );
    assert_eq!(error.to_problem().status_code, StatusCode::NOT_FOUND);
    assert_eq!(token_count(&db).await, 0);
}

#[tokio::test]
async fn create_refuses_an_expiry_in_the_past() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let past = Utc::now() - Duration::days(1);

    let error = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                expires_at: Some(past),
                ..named("already-expired")
            },
        )
        .await
        .expect_err("a token that can never work must be refused");

    assert!(
        matches!(error, DeploymentTokenServiceError::ExpiryInPast { expires_at } if expires_at == past),
        "{error:?}"
    );
    let problem = error.to_problem();
    assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
    assert_eq!(token_count(&db).await, 0);
}

#[tokio::test]
async fn create_trims_the_name_and_refuses_a_blank_one() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };

    for blank in ["", "   ", "\t\n"] {
        let error = service
            .create_token(project.id, None, named(blank))
            .await
            .expect_err("a blank name must be refused");
        assert!(
            matches!(error, DeploymentTokenServiceError::InvalidName { .. }),
            "{blank:?}: {error:?}"
        );
        assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);
    }

    let too_long = "x".repeat(TOKEN_NAME_MAX_CHARS + 1);
    let error = service
        .create_token(project.id, None, named(&too_long))
        .await
        .expect_err("an over-long name must be refused");
    assert!(matches!(
        error,
        DeploymentTokenServiceError::InvalidName { .. }
    ));
    assert!(
        !error.to_string().contains(&too_long),
        "the refusal does not echo the name"
    );

    let created = service
        .create_token(project.id, None, named("  padded  "))
        .await
        .unwrap();
    assert_eq!(created.name, "padded");
    let duplicate = service
        .create_token(project.id, None, named("padded "))
        .await
        .expect_err("the trimmed name is what must be unique");
    assert!(matches!(
        duplicate,
        DeploymentTokenServiceError::Conflict(_)
    ));
}

#[tokio::test]
async fn create_refuses_an_empty_permission_list() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };

    let error = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                permissions: Some(vec![]),
                ..named("powerless")
            },
        )
        .await
        .expect_err("a token that can do nothing must be refused");

    assert!(
        matches!(error, DeploymentTokenServiceError::EmptyPermissions { project_id } if project_id == project.id),
        "{error:?}"
    );
    assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);
    assert_eq!(token_count(&db).await, 0);
}

#[tokio::test]
async fn update_null_expiry_removes_it_and_an_absent_one_keeps_it() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };
    let expiry = Utc::now() + Duration::days(7);
    let created = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                expires_at: Some(expiry),
                ..named("expiring")
            },
        )
        .await
        .unwrap();

    // Leaving expires_at out keeps the stored expiry.
    let request: UpdateDeploymentTokenRequest =
        serde_json::from_str(r#"{"name":"renamed"}"#).unwrap();
    assert_eq!(request.expires_at, None);
    let renamed = service
        .update_token(project.id, created.id, request)
        .await
        .unwrap()
        .current;
    assert_eq!(renamed.name, "renamed");
    assert_eq!(
        renamed.expires_at.map(|t| t.timestamp()),
        Some(expiry.timestamp())
    );

    // An explicit null removes it.
    let request: UpdateDeploymentTokenRequest =
        serde_json::from_str(r#"{"expires_at":null}"#).unwrap();
    assert_eq!(request.expires_at, Some(None));
    let cleared = service
        .update_token(project.id, created.id, request)
        .await
        .unwrap()
        .current;
    assert_eq!(cleared.expires_at, None);
    assert_eq!(cleared.name, "renamed", "other fields are kept");
    let stored = service.get_token(project.id, created.id).await.unwrap();
    assert_eq!(stored.expires_at, None);
}

#[tokio::test]
async fn update_refuses_a_past_expiry_blank_name_and_empty_permissions() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };
    let created = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                permissions: Some(vec!["analytics:read".to_string()]),
                ..named("kept")
            },
        )
        .await
        .unwrap();

    let refusals = [
        UpdateDeploymentTokenRequest {
            expires_at: Some(Some(Utc::now() - Duration::minutes(1))),
            ..Default::default()
        },
        UpdateDeploymentTokenRequest {
            name: Some("  ".to_string()),
            ..Default::default()
        },
        UpdateDeploymentTokenRequest {
            permissions: Some(vec![]),
            ..Default::default()
        },
    ];
    for request in refusals {
        let error = service
            .update_token(project.id, created.id, request)
            .await
            .expect_err("the update must be refused");
        assert_eq!(
            error.to_problem().status_code,
            StatusCode::BAD_REQUEST,
            "{error:?}"
        );
    }

    let stored = service.get_token(project.id, created.id).await.unwrap();
    assert_eq!(stored.name, "kept");
    assert_eq!(stored.expires_at, None);
    assert_eq!(stored.permissions, Some(vec!["analytics:read".to_string()]));
}

#[tokio::test]
async fn update_accepts_the_stored_expiry_of_an_expired_token_unchanged() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let created = service
        .create_token(
            project.id,
            None,
            CreateDeploymentTokenRequest {
                expires_at: Some(Utc::now() + Duration::hours(1)),
                ..named("lapsed")
            },
        )
        .await
        .unwrap();
    // A past expiry is refused on create, so let the stored one lapse.
    let lapsed = Utc::now() - Duration::days(3) - Duration::microseconds(123_456);
    let mut stored: DeploymentTokenActiveModel = DeploymentTokenEntity::find_by_id(created.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .into();
    stored.expires_at = Set(Some(lapsed));
    stored.update(db.db.as_ref()).await.unwrap();

    // A client sends the token back as it read it, with a new name.
    let read =
        serde_json::to_value(service.get_token(project.id, created.id).await.unwrap()).unwrap();
    let request: UpdateDeploymentTokenRequest = serde_json::from_value(serde_json::json!({
        "name": "lapsed-renamed",
        "expires_at": read["expires_at"],
    }))
    .unwrap();
    let updated = service
        .update_token(project.id, created.id, request)
        .await
        .expect("an unchanged expiry is not a new one, even after it has passed")
        .current;
    assert_eq!(updated.name, "lapsed-renamed");
    let kept: Option<chrono::DateTime<Utc>> =
        serde_json::from_value(read["expires_at"].clone()).unwrap();
    assert_eq!(updated.expires_at, kept);

    // A different past expiry is still refused.
    let error = service
        .update_token(
            project.id,
            created.id,
            UpdateDeploymentTokenRequest {
                expires_at: Some(Some(lapsed - Duration::days(1))),
                ..Default::default()
            },
        )
        .await
        .expect_err("a new expiry in the past must be refused");
    assert!(
        matches!(error, DeploymentTokenServiceError::ExpiryInPast { .. }),
        "{error:?}"
    );
}

#[test]
fn update_request_tells_null_expiry_from_an_absent_one() {
    let absent: UpdateDeploymentTokenRequest = serde_json::from_str("{}").unwrap();
    assert_eq!(absent.expires_at, None);
    let null: UpdateDeploymentTokenRequest =
        serde_json::from_str(r#"{"expires_at":null}"#).unwrap();
    assert_eq!(null.expires_at, Some(None));
    let set: UpdateDeploymentTokenRequest =
        serde_json::from_str(r#"{"expires_at":"2030-01-01T00:00:00Z"}"#).unwrap();
    assert!(matches!(set.expires_at, Some(Some(_))));
}

/// The UPDATE a resent, unchanged expiry produces: it must leave the column
/// alone, so it cannot overwrite an expiry changed by a concurrent request.
#[tokio::test]
async fn resending_the_stored_expiry_does_not_write_it() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let now = Utc::now();
    let stored = temps_entities::deployment_tokens::Model {
        id: 7,
        project_id: 3,
        environment_id: None,
        deployment_id: None,
        name: "lapsed".to_string(),
        token_hash: "hash".to_string(),
        token_prefix: "dt_lapse".to_string(),
        encrypted_token: None,
        permissions: None,
        is_active: true,
        expires_at: Some(now - Duration::days(3)),
        rotated_at: None,
        last_used_at: None,
        created_at: now,
        updated_at: now,
        created_by: None,
        sandbox_id: None,
        auto_injected: false,
        managed_purpose: None,
    };
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stored.clone()]])
            .append_query_results([vec![temps_entities::deployment_tokens::Model {
                is_active: false,
                ..stored.clone()
            }]])
            .into_connection(),
    );
    let service = DeploymentTokenService::new(
        db.clone(),
        Arc::new(EncryptionService::new(TEST_ENCRYPTION_KEY).unwrap()),
    );
    service
        .update_token(
            3,
            7,
            UpdateDeploymentTokenRequest {
                is_active: Some(false),
                expires_at: Some(stored.expires_at),
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    drop(service);

    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("the service was dropped"))
        .into_transaction_log();
    // The log's debug form escapes the quotes around identifiers.
    let update = log
        .iter()
        .map(|t| format!("{t:?}").replace("\\\"", "\""))
        .find(|t| t.contains("UPDATE \"deployment_tokens\""))
        .expect("the token is updated");
    // The transaction also holds the locking read (`FOR UPDATE`); look at
    // the UPDATE statement alone.
    let update = &update[update
        .find("UPDATE \"deployment_tokens\"")
        .expect("the UPDATE statement")..];
    let set = update.split(" WHERE ").next().unwrap_or_default();
    assert!(set.contains("is_active"), "{update}");
    assert!(!set.contains("expires_at"), "{update}");
}

// ---- workspace sandbox tokens ---------------------------------------------

/// A workspace sandbox of `project_id`, as `POST /sandboxes` records one.
async fn workspace_sandbox(db: &TestDatabase, project_id: i32) -> temps_entities::sandboxes::Model {
    let now = Utc::now();
    temps_entities::sandboxes::ActiveModel {
        public_id: Set(format!(
            "sbx_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..16]
        )),
        name: Set("workspace".to_string()),
        status: Set("running".to_string()),
        lifecycle: Set("workspace".to_string()),
        project_id: Set(Some(project_id)),
        work_dir: Set("/workspace".to_string()),
        timeout_secs: Set(3600),
        created_at: Set(now),
        last_activity_at: Set(now),
        expires_at: Set(now + Duration::hours(1)),
        ..Default::default()
    }
    .insert(db.db.as_ref())
    .await
    .unwrap()
}

fn sandbox_scope(
    sandbox: &temps_entities::sandboxes::Model,
    project_id: i32,
    environment_id: Option<i32>,
) -> temps_core::SandboxApiTokenScope {
    temps_core::SandboxApiTokenScope {
        sandbox_id: sandbox.id,
        sandbox_public_id: sandbox.public_id.clone(),
        project_id,
        environment_id,
        created_by: None,
        permissions: vec!["*".to_string()],
    }
}

async fn mark_destroyed(db: &TestDatabase, sandbox: &temps_entities::sandboxes::Model) {
    temps_entities::sandboxes::ActiveModel {
        id: Set(sandbox.id),
        status: Set("destroyed".to_string()),
        ..Default::default()
    }
    .update(db.db.as_ref())
    .await
    .unwrap();
}

/// The workspace's token is its own: labelled with the sandbox, bound to it,
/// scoped to the project and environment, with the permissions of a
/// deployed container's token, never expiring on its own. The request-path
/// validation accepts it as the project's, AI gateway included, and the
/// project scope refuses it for any other project.
#[tokio::test]
async fn a_workspace_token_is_scoped_to_its_project_with_a_deployed_containers_permissions() {
    use temps_core::SandboxApiTokenIssuer;
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (environment, _) = environment_with_deployment(&db, project.id, "production").await;
    let (other_project, _, _) = other_project_scope(&db).await;
    let sandbox = workspace_sandbox(&db, project.id).await;

    let issued = service
        .issue_for_sandbox(&sandbox_scope(&sandbox, project.id, Some(environment.id)))
        .await
        .unwrap();
    assert!(issued.token.starts_with("dt_"));

    let row = DeploymentTokenEntity::find_by_id(issued.token_id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.sandbox_id, Some(sandbox.id));
    assert_eq!(row.project_id, project.id);
    assert_eq!(row.environment_id, Some(environment.id));
    assert_eq!(row.deployment_id, None);
    assert_eq!(row.name, format!("Workspace {}", sandbox.public_id));
    assert_eq!(row.permissions, Some(serde_json::json!(["*"])));
    assert_eq!(row.expires_at, None);
    assert!(row.is_active);
    // The plaintext is stored only encrypted.
    assert_ne!(row.encrypted_token.as_deref(), Some(issued.token.as_str()));

    let validated = temps_auth::DeploymentTokenValidationService::new(db.db.clone())
        .validate_token(&issued.token)
        .await
        .unwrap();
    assert_eq!(validated.token_id, issued.token_id);
    assert_eq!(validated.project_id, project.id);
    assert_eq!(validated.environment_id, Some(environment.id));
    let auth = temps_auth::AuthContext::new_deployment_token(
        validated.project_id,
        validated.environment_id,
        validated.deployment_id,
        validated.token_id,
        validated.name,
        validated.permissions,
    );
    assert!(auth.has_permission(&temps_auth::permissions::Permission::AiGatewayExecute));
    assert!(auth.has_deployment_permission(&DeploymentTokenPermission::AiGatewayExecute));
    assert!(auth.is_scoped_to_project(project.id));
    assert!(!auth.is_scoped_to_project(other_project.id));
    let info = auth.deployment_token_info().unwrap();
    assert_eq!(
        (info.project_id, info.token_id),
        (project.id, issued.token_id),
        "gateway usage is attributed to the project and this token"
    );
}

/// Marking the sandbox destroyed revokes its token in the same statement,
/// whatever path destroyed it, and leaves every other token alone.
#[tokio::test]
async fn destroying_a_workspace_revokes_its_token_and_no_other() {
    use temps_core::SandboxApiTokenIssuer;
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (environment, _) = environment_with_deployment(&db, project.id, "production").await;
    let sandbox = workspace_sandbox(&db, project.id).await;
    let neighbour = workspace_sandbox(&db, project.id).await;
    let workspace = service
        .issue_for_sandbox(&sandbox_scope(&sandbox, project.id, Some(environment.id)))
        .await
        .unwrap();
    let other_workspace = service
        .issue_for_sandbox(&sandbox_scope(&neighbour, project.id, Some(environment.id)))
        .await
        .unwrap();
    let deployed = service
        .get_or_create_deployment_token(project.id, Some(environment.id), None)
        .await
        .unwrap()
        .into_token()
        .unwrap();
    assert!(service.validate_token(&workspace.token).await.is_ok());

    mark_destroyed(&db, &sandbox).await;

    assert!(matches!(
        service.validate_token(&workspace.token).await,
        Err(DeploymentTokenServiceError::Unauthorized(_))
    ));
    assert!(
        temps_auth::DeploymentTokenValidationService::new(db.db.clone())
            .validate_token(&workspace.token)
            .await
            .is_err()
    );
    let revoked = DeploymentTokenEntity::find_by_id(workspace.token_id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(!revoked.is_active);
    // Expired by the database's clock, so even a binary that ignores
    // `is_active` refuses it.
    assert!(revoked.expires_at.is_some());
    assert!(service.validate_token(&other_workspace.token).await.is_ok());
    assert!(service.validate_token(&deployed).await.is_ok());

    // A row destroyed outright takes its token with it.
    temps_entities::sandboxes::Entity::delete_by_id(neighbour.id)
        .exec(db.db.as_ref())
        .await
        .unwrap();
    assert!(DeploymentTokenEntity::find_by_id(other_workspace.token_id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .is_none());
}

/// The deploy path never hands a deployment a workspace's token, which the
/// workspace's destruction would revoke under the running app.
#[tokio::test]
async fn the_deploy_path_never_reuses_a_workspace_token() {
    use temps_core::SandboxApiTokenIssuer;
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (environment, _) = environment_with_deployment(&db, project.id, "production").await;
    let sandbox = workspace_sandbox(&db, project.id).await;
    let workspace = service
        .issue_for_sandbox(&sandbox_scope(&sandbox, project.id, Some(environment.id)))
        .await
        .unwrap();

    let deployed = service
        .get_or_create_deployment_token(project.id, Some(environment.id), None)
        .await
        .unwrap()
        .into_token()
        .unwrap();
    assert_ne!(deployed, workspace.token);
    let project_wide = service
        .get_or_create_deployment_token(project.id, None, None)
        .await
        .unwrap()
        .into_token()
        .unwrap();
    assert_ne!(project_wide, workspace.token);
    assert_eq!(token_count(&db).await, 3);
}

/// A workspace token names its own project's environment, or none.
#[tokio::test]
async fn a_workspace_token_for_another_projects_environment_is_refused() {
    use temps_core::SandboxApiTokenIssuer;
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let (_, other_environment, _) = other_project_scope(&db).await;
    let sandbox = workspace_sandbox(&db, project.id).await;

    let error = service
        .issue_for_sandbox(&sandbox_scope(
            &sandbox,
            project.id,
            Some(other_environment.id),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            temps_core::SandboxApiTokenError::InvalidScope { project_id, environment_id, .. }
                if *project_id == project.id && *environment_id == Some(other_environment.id)
        ),
        "{error}"
    );
    assert!(error.to_string().contains(&sandbox.public_id), "{error}");
    assert_eq!(token_count(&db).await, 0);

    // A project with no environment yet gets a project-wide token.
    let project_wide = service
        .issue_for_sandbox(&sandbox_scope(&sandbox, project.id, None))
        .await
        .unwrap();
    let (project_id, environment_id, _) =
        service.validate_token(&project_wide.token).await.unwrap();
    assert_eq!((project_id, environment_id), (project.id, None));
}

/// A destroyed sandbox gets no token: the trigger that revokes its tokens
/// has already run, so one minted now would outlive it.
#[tokio::test]
async fn a_destroyed_workspace_gets_no_token() {
    use temps_core::SandboxApiTokenIssuer;
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let sandbox = workspace_sandbox(&db, project.id).await;
    mark_destroyed(&db, &sandbox).await;

    let error = service
        .issue_for_sandbox(&sandbox_scope(&sandbox, project.id, None))
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            temps_core::SandboxApiTokenError::InvalidScope { .. }
        ),
        "{error}"
    );
    assert!(error.to_string().contains("destroyed"), "{error}");
    assert!(error.to_string().contains(&sandbox.public_id), "{error}");
    assert_eq!(token_count(&db).await, 0);
}

/// A workspace whose creator could not grant full access gets the part it
/// could: the gateway works, what the creator lacks does not.
#[tokio::test]
async fn a_workspace_token_holds_only_the_permissions_it_was_given() {
    use temps_core::SandboxApiTokenIssuer;
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let sandbox = workspace_sandbox(&db, project.id).await;
    let mut scope = sandbox_scope(&sandbox, project.id, None);
    scope.permissions = vec!["ai_gateway:execute".to_string(), "kv:read".to_string()];

    let issued = service.issue_for_sandbox(&scope).await.unwrap();
    let row = DeploymentTokenEntity::find_by_id(issued.token_id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.permissions,
        Some(serde_json::json!(["ai_gateway:execute", "kv:read"]))
    );

    // Nothing, or a permission that does not exist, mints nothing.
    for permissions in [vec![], vec!["kv:everything".to_string()]] {
        scope.permissions = permissions.clone();
        let error = service.issue_for_sandbox(&scope).await.unwrap_err();
        assert!(
            error.to_string().contains(&sandbox.public_id)
                || matches!(error, temps_core::SandboxApiTokenError::InvalidScope { .. }),
            "{permissions:?}: {error}"
        );
    }
    assert_eq!(token_count(&db).await, 1);
}

/// A new name with a line break, an escape or a bidi override is refused on
/// create and rename, named by code point, never echoed. A token saved with
/// one before the check still saves when its name is sent back unchanged.
#[tokio::test]
async fn names_with_control_characters_are_refused_but_an_old_one_still_saves() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    for (name, codepoint) in [
        ("ci\ndeploy", "U+000A"),
        ("ci\u{1b}[31m", "U+001B"),
        ("ci \u{202E}yolped", "U+202E"),
    ] {
        let error = service
            .create_token(project.id, None, named(name))
            .await
            .expect_err("a control character in a new name");
        assert!(
            matches!(&error, DeploymentTokenServiceError::InvalidName { .. }),
            "{name:?}: {error:?}"
        );
        assert_eq!(error.to_problem().status_code, StatusCode::BAD_REQUEST);
        let message = error.to_string();
        assert!(message.contains(codepoint), "{message}");
        assert!(!message.contains(name), "echoed raw: {message}");
    }

    let created = service
        .create_token(project.id, None, named("ci"))
        .await
        .unwrap();
    let error = service
        .update_token(
            project.id,
            created.id,
            UpdateDeploymentTokenRequest {
                name: Some("ci\u{7}".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("a control character in a new name on rename");
    assert!(error.to_string().contains("U+0007"), "{error}");

    // A name stored before the check, as an older release allowed.
    let legacy = "ci\u{1b}[31m";
    let mut stored: DeploymentTokenActiveModel = DeploymentTokenEntity::find_by_id(created.id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .into();
    stored.name = Set(legacy.to_string());
    stored.update(db.db.as_ref()).await.unwrap();

    let updated = service
        .update_token(
            project.id,
            created.id,
            UpdateDeploymentTokenRequest {
                name: Some(legacy.to_string()),
                permissions: Some(vec!["analytics:read".to_string()]),
                ..Default::default()
            },
        )
        .await
        .expect("an unchanged old name still saves")
        .current;
    assert_eq!(updated.name, legacy);
    let renamed = service
        .update_token(
            project.id,
            created.id,
            UpdateDeploymentTokenRequest {
                name: Some("ci".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("an old name can be renamed to a clean one")
        .current;
    assert_eq!(renamed.name, "ci");
}

// ---- credential limits ------------------------------------------------------

fn token_request(name: &str, expires_at: Option<UtcDateTime>) -> CreateDeploymentTokenRequest {
    CreateDeploymentTokenRequest {
        name: name.to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: Some(vec!["analytics:read".to_string()]),
        expires_at,
    }
}

/// A provider a test can change while it runs, the way a plugin's limits
/// change while the server does. `Err` is a provider that cannot answer.
struct TestLimits(std::sync::Mutex<Result<CredentialLimits, CredentialLimitsError>>);

impl TestLimits {
    fn set(&self, limits: CredentialLimits) {
        *self.0.lock().unwrap() = Ok(limits);
    }

    fn cap(&self, days: u32) {
        self.set(CredentialLimits {
            max_lifetime_days: Some(days),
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
async fn setup_limited_env() -> Option<(
    TestDatabase,
    DeploymentTokenService,
    projects::Model,
    Arc<TestLimits>,
)> {
    let (db, _, project) = setup_test_env().await?;
    let limits = Arc::new(TestLimits(std::sync::Mutex::new(Ok(
        CredentialLimits::default(),
    ))));
    let service = DeploymentTokenService::new(
        db.db.clone(),
        Arc::new(EncryptionService::new(TEST_ENCRYPTION_KEY).unwrap()),
    )
    .with_credential_limits(limits.clone());
    Some((db, service, project, limits))
}

async fn a_user(db: &TestDatabase) -> i32 {
    users::Entity::find()
        .one(db.db.as_ref())
        .await
        .unwrap()
        .expect("the fixture made a user")
        .id
}

#[tokio::test]
async fn a_token_made_by_hand_meets_the_server_s_limit() {
    let Some((db, service, project, limits)) = setup_limited_env().await else {
        return;
    };
    let user = Some(a_user(&db).await);
    // Before there is a limit, a token may live for ever.
    let old = service
        .create_token(project.id, user, token_request("old", None))
        .await
        .unwrap();
    limits.cap(30);

    let error = service
        .create_token(project.id, user, token_request("for ever", None))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, DeploymentTokenServiceError::ExpiryRequired { name, .. } if name == "for ever"),
        "{error}"
    );
    let too_long = Some(Utc::now() + Duration::days(31));
    let error = service
        .create_token(project.id, user, token_request("long", too_long))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            DeploymentTokenServiceError::LifetimeTooLong { max_days: 30, .. }
        ),
        "{error}"
    );
    let token = service
        .create_token(
            project.id,
            user,
            token_request("short", Some(Utc::now() + Duration::days(10))),
        )
        .await
        .unwrap();

    // Neither removing the expiry nor extending it gets around the limit.
    for expires_at in [None, too_long] {
        let error = service
            .update_token(
                project.id,
                token.id,
                UpdateDeploymentTokenRequest {
                    expires_at: Some(expires_at),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                DeploymentTokenServiceError::ExpiryRequired { .. }
                    | DeploymentTokenServiceError::LifetimeTooLong { .. }
            ),
            "{error}"
        );
    }

    // The one made before keeps working, and its next secret gets an end.
    assert!(service.validate_token(&old.token).await.is_ok());
    let rotated = service.rotate_token(project.id, old.id).await.unwrap();
    assert!(rotated.expires_at.unwrap() <= Utc::now() + Duration::days(30));
}

/// An app's own token is not made by anyone and has nobody to renew it: a
/// limit must neither refuse a deployment its token nor end a running app's.
#[tokio::test]
async fn the_limit_leaves_the_tokens_temps_gives_an_app_alone() {
    let Some((db, service, project, limits)) = setup_limited_env().await else {
        return;
    };
    limits.cap(1);
    let secret = service
        .get_or_create_deployment_token(project.id, None, None)
        .await
        .unwrap()
        .into_token()
        .expect("the app is given a token");
    assert!(service.validate_token(&secret).await.is_ok());
    let row = DeploymentTokenEntity::find()
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((row.created_by, row.expires_at), (None, None));
    let rotated = service.rotate_token(project.id, row.id).await.unwrap();
    assert_eq!(rotated.expires_at, None);
    // Nor does it cut a run's own token short, which ends with the run.
    service
        .create_token(
            project.id,
            None,
            token_request("run", Some(Utc::now() + Duration::days(2))),
        )
        .await
        .unwrap();
}

/// "Every token must expire" without a longest lifetime says no lifetime, so
/// a token that never expired used to be rotated into another that never
/// does. Rotation is not refused: the new secret gets the life an API key
/// made without an expiry has.
#[tokio::test]
async fn rotating_where_an_expiry_is_required_gives_the_new_secret_one() {
    let Some((db, service, project, limits)) = setup_limited_env().await else {
        return;
    };
    let user = Some(a_user(&db).await);
    let old = service
        .create_token(project.id, user, token_request("old", None))
        .await
        .unwrap();
    // With no limit, rotation leaves a token without an expiry as it is.
    let rotated = service.rotate_token(project.id, old.id).await.unwrap();
    assert_eq!(rotated.expires_at, None);

    limits.set(CredentialLimits {
        require_expiry: true,
        ..CredentialLimits::default()
    });
    let before = Utc::now();
    let rotated = service.rotate_token(project.id, old.id).await.unwrap();
    let expires_at = rotated.expires_at.expect("the new secret expires");
    let life = Duration::days(i64::from(temps_core::ROTATED_WITHOUT_EXPIRY_DAYS));
    assert!(expires_at >= before + life);
    assert!(expires_at <= Utc::now() + life);
    assert!(service.validate_token(&rotated.token).await.is_ok());

    // An expiry it already has is kept: there is no longest lifetime.
    let far = Utc::now() + Duration::days(2000);
    let long = service
        .create_token(project.id, user, token_request("long", Some(far)))
        .await
        .unwrap();
    let rotated = service.rotate_token(project.id, long.id).await.unwrap();
    assert_eq!(rotated.expires_at, long.expires_at);
}

/// A workspace sandbox's token names the user who started the sandbox, but
/// it is Temps that makes it and it ends with the sandbox: a limit must not
/// give it an expiry on rotation, nor refuse to remove one.
#[tokio::test]
async fn the_limit_leaves_a_sandbox_token_alone() {
    use temps_core::SandboxApiTokenIssuer;
    let Some((db, service, project, limits)) = setup_limited_env().await else {
        return;
    };
    let sandbox = workspace_sandbox(&db, project.id).await;
    let mut scope = sandbox_scope(&sandbox, project.id, None);
    scope.created_by = Some(a_user(&db).await);
    let issued = service.issue_for_sandbox(&scope).await.unwrap();
    let row = DeploymentTokenEntity::find_by_id(issued.token_id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (row.created_by, row.sandbox_id, row.expires_at),
        (scope.created_by, Some(sandbox.id), None)
    );
    limits.cap(30);

    let rotated = service.rotate_token(project.id, row.id).await.unwrap();
    assert_eq!(rotated.expires_at, None);

    // An expiry someone gives it can be taken away again.
    for expires_at in [Some(Utc::now() + Duration::days(300)), None] {
        let updated = service
            .update_token(
                project.id,
                row.id,
                UpdateDeploymentTokenRequest {
                    expires_at: Some(expires_at),
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|error| panic!("{expires_at:?}: {error}"));
        assert_eq!(updated.current.expires_at.is_some(), expires_at.is_some());
    }
}

/// The same for an app's own token, which has no creator: once it was given
/// an expiry, removing it was refused as if the token had to expire.
#[tokio::test]
async fn an_app_token_can_lose_an_expiry_it_was_given() {
    let Some((db, service, project, limits)) = setup_limited_env().await else {
        return;
    };
    limits.cap(1);
    service
        .get_or_create_deployment_token(project.id, None, None)
        .await
        .unwrap()
        .into_token()
        .expect("the app is given a token");
    let row = DeploymentTokenEntity::find()
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    for expires_at in [Some(Utc::now() + Duration::days(10)), None] {
        let updated = service
            .update_token(
                project.id,
                row.id,
                UpdateDeploymentTokenRequest {
                    expires_at: Some(expires_at),
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|error| panic!("{expires_at:?}: {error}"));
        assert_eq!(updated.current.expires_at.is_some(), expires_at.is_some());
    }
}

/// Rotation records when the secret changed, and clears the last use of the
/// old one: the token counts as unused from the rotation, not from an edit.
#[tokio::test]
async fn rotation_records_when_the_secret_changed() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let user = Some(a_user(&db).await);
    let token = service
        .create_token(project.id, user, token_request("ci", None))
        .await
        .unwrap();
    let row = |id: i32| {
        let db = db.db.clone();
        async move {
            DeploymentTokenEntity::find_by_id(id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
        }
    };
    assert_eq!(row(token.id).await.rotated_at, None);
    // An edit is not a rotation.
    service
        .update_token(
            project.id,
            token.id,
            UpdateDeploymentTokenRequest {
                name: Some("ci renamed".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(row(token.id).await.rotated_at, None);

    let before = Utc::now() - Duration::seconds(1);
    service.rotate_token(project.id, token.id).await.unwrap();
    let rotated = row(token.id).await;
    assert!(rotated.rotated_at.expect("rotation is recorded") >= before);
    assert_eq!(rotated.last_used_at, None);
}

/// Rotation and an update both work an expiry out from the row they read.
/// Each reads it under the row lock, in the transaction that writes it, so
/// neither writes over what the other stored in between.
#[tokio::test]
async fn rotation_and_update_read_the_token_under_its_row_lock() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let now = Utc::now();
    let stored = temps_entities::deployment_tokens::Model {
        id: 7,
        project_id: 3,
        environment_id: None,
        deployment_id: None,
        name: "ci".to_string(),
        token_hash: "hash".to_string(),
        token_prefix: "dt_examp".to_string(),
        encrypted_token: None,
        permissions: None,
        is_active: true,
        expires_at: Some(now + Duration::days(300)),
        rotated_at: None,
        last_used_at: None,
        created_at: now,
        updated_at: now,
        created_by: None,
        sandbox_id: None,
        auto_injected: false,
        managed_purpose: None,
    };
    let locked_statements = |db: Arc<DbConnection>| -> String {
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("the service was dropped"))
            .into_transaction_log();
        // The log's debug form escapes the quotes around identifiers.
        let transaction = log
            .iter()
            .map(|t| format!("{t:?}").replace("\\\"", "\""))
            .find(|t| t.contains("UPDATE \"deployment_tokens\""))
            .expect("the token is updated");
        assert!(
            transaction.contains("FOR UPDATE"),
            "the read is not locked in the writing transaction: {transaction}"
        );
        transaction
    };

    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stored.clone()], vec![stored.clone()]])
            .into_connection(),
    );
    let service = DeploymentTokenService::new(
        db.clone(),
        Arc::new(EncryptionService::new(TEST_ENCRYPTION_KEY).unwrap()),
    );
    service
        .rotate_token(3, 7)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    drop(service);
    let rotation = locked_statements(db);
    assert!(rotation.contains("rotated_at"), "{rotation}");

    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stored.clone()], vec![stored.clone()]])
            .into_connection(),
    );
    let service = DeploymentTokenService::new(
        db.clone(),
        Arc::new(EncryptionService::new(TEST_ENCRYPTION_KEY).unwrap()),
    );
    service
        .update_token(
            3,
            7,
            UpdateDeploymentTokenRequest {
                expires_at: Some(Some(now + Duration::days(10))),
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    drop(service);
    locked_statements(db);
}

/// A token somebody made and nobody used for the warning period is noted in
/// the list. The app's own token is not: nobody owes it a use. A use, or a
/// rotation, starts the period again; renaming does not.
#[tokio::test]
async fn a_token_nobody_used_for_a_long_time_is_noted_in_the_list() {
    use sea_orm::sea_query::Expr;
    let Some((db, service, project, limits)) = setup_limited_env().await else {
        return;
    };
    let user = Some(a_user(&db).await);
    let idle = service
        .create_token(project.id, user, token_request("idle", None))
        .await
        .unwrap();
    let used = service
        .create_token(project.id, user, token_request("used", None))
        .await
        .unwrap();
    service
        .get_or_create_deployment_token(project.id, None, None)
        .await
        .unwrap();
    // Everything was made long ago; one token was used since.
    let long_ago = Utc::now() - Duration::days(100);
    DeploymentTokenEntity::update_many()
        .col_expr(
            temps_entities::deployment_tokens::Column::CreatedAt,
            Expr::value(long_ago),
        )
        .exec(db.db.as_ref())
        .await
        .unwrap();
    DeploymentTokenEntity::update_many()
        .col_expr(
            temps_entities::deployment_tokens::Column::LastUsedAt,
            Expr::value(Some(Utc::now())),
        )
        .filter(temps_entities::deployment_tokens::Column::Id.eq(used.id))
        .exec(db.db.as_ref())
        .await
        .unwrap();
    let unused = || async {
        let listed = service.list_tokens(project.id, 1, 20).await.unwrap();
        assert_eq!(listed.total, 3);
        listed
            .tokens
            .iter()
            .filter(|token| token.unused)
            .map(|token| token.id)
            .collect::<Vec<_>>()
    };

    assert_eq!(unused().await, [idle.id]);

    // Renaming moves `updated_at` and must not hide it.
    service
        .update_token(
            project.id,
            idle.id,
            UpdateDeploymentTokenRequest {
                name: Some("idle, renamed".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(unused().await, [idle.id]);

    // A switched-off token is not asked to be used.
    service
        .update_token(
            project.id,
            idle.id,
            UpdateDeploymentTokenRequest {
                is_active: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(unused().await.is_empty());
    service
        .update_token(
            project.id,
            idle.id,
            UpdateDeploymentTokenRequest {
                is_active: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // A new secret was not used yet by nobody's neglect.
    let rotated = service.rotate_token(project.id, idle.id).await.unwrap();
    assert!(unused().await.is_empty());
    DeploymentTokenEntity::update_many()
        .col_expr(
            temps_entities::deployment_tokens::Column::RotatedAt,
            Expr::value(Some(long_ago)),
        )
        .filter(temps_entities::deployment_tokens::Column::Id.eq(idle.id))
        .exec(db.db.as_ref())
        .await
        .unwrap();
    assert_eq!(unused().await, [idle.id]);

    // The provider decides the period, and can switch the note off.
    limits.set(CredentialLimits {
        unused_warning_days: Some(200),
        ..CredentialLimits::default()
    });
    assert!(unused().await.is_empty());
    limits.set(CredentialLimits {
        unused_warning_days: None,
        ..CredentialLimits::default()
    });
    assert!(unused().await.is_empty());

    // It is a note: the token works all along, and using it is what ends
    // the note.
    limits.set(CredentialLimits::default());
    assert_eq!(unused().await, [idle.id]);
    assert!(service.validate_token(&rotated.token).await.is_ok());
    assert!(unused().await.is_empty());
}

/// Without a provider the service applies the defaults: no limit on a
/// token's life, and the note after 90 unused days.
#[tokio::test]
async fn without_a_provider_tokens_are_made_as_before_and_noted_after_ninety_days() {
    use sea_orm::sea_query::Expr;
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let user = Some(a_user(&db).await);
    let token = service
        .create_token(project.id, user, token_request("for ever", None))
        .await
        .unwrap();
    assert_eq!(token.expires_at, None);
    let unused = |days: i64| {
        let db = db.db.clone();
        let service = &service;
        async move {
            DeploymentTokenEntity::update_many()
                .col_expr(
                    temps_entities::deployment_tokens::Column::CreatedAt,
                    Expr::value(Utc::now() - Duration::days(days)),
                )
                .exec(db.as_ref())
                .await
                .unwrap();
            service.list_tokens(project.id, 1, 20).await.unwrap().tokens[0].unused
        }
    };
    assert!(!unused(89).await);
    assert!(unused(91).await);
}

/// A provider that cannot answer must not turn into "no limit": no token is
/// made, extended or rotated by a person until it answers again. What exists
/// keeps working, is listed without notes, and can be renamed and shortened.
/// The tokens Temps gives an app are not held to the limits and need no
/// answer.
#[tokio::test]
async fn limits_that_cannot_be_read_stop_new_tokens_and_leave_existing_ones() {
    let Some((db, service, project, limits)) = setup_limited_env().await else {
        return;
    };
    let user = Some(a_user(&db).await);
    let existing = service
        .create_token(
            project.id,
            user,
            token_request("existing", Some(Utc::now() + Duration::days(20))),
        )
        .await
        .unwrap();
    limits.fail("the store is down");

    let error = service
        .create_token(project.id, user, token_request("new", None))
        .await
        .unwrap_err();
    assert!(
        matches!(error, DeploymentTokenServiceError::Limits(_)),
        "{error}"
    );
    assert!(error.to_string().contains("the store is down"), "{error}");
    let problem = error.to_problem();
    assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        problem.body.get("type").and_then(|value| value.as_str()),
        Some("https://temps.sh/probs/credential-limits-unavailable")
    );
    let expiring = |days: i64| UpdateDeploymentTokenRequest {
        expires_at: Some(Some(Utc::now() + Duration::days(days))),
        ..Default::default()
    };
    let error = service
        .update_token(project.id, existing.id, expiring(25))
        .await
        .unwrap_err();
    assert!(
        matches!(error, DeploymentTokenServiceError::Limits(_)),
        "{error}"
    );
    let error = service
        .rotate_token(project.id, existing.id)
        .await
        .unwrap_err();
    assert!(
        matches!(error, DeploymentTokenServiceError::Limits(_)),
        "{error}"
    );

    assert!(service.validate_token(&existing.token).await.is_ok());
    let listed = service.list_tokens(project.id, 1, 20).await.unwrap();
    assert_eq!((listed.total, listed.tokens[0].unused), (1, false));
    service
        .update_token(
            project.id,
            existing.id,
            UpdateDeploymentTokenRequest {
                name: Some("renamed".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    service
        .update_token(project.id, existing.id, expiring(5))
        .await
        .unwrap();
    // A deployment still gets its token, and its token still rotates.
    service
        .get_or_create_deployment_token(project.id, None, None)
        .await
        .unwrap()
        .into_token()
        .expect("the app is given a token");
    let app_token = DeploymentTokenEntity::find()
        .filter(temps_entities::deployment_tokens::Column::CreatedBy.is_null())
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    service
        .rotate_token(project.id, app_token.id)
        .await
        .unwrap();

    // Once it answers again, tokens are made again.
    limits.cap(30);
    service
        .create_token(
            project.id,
            user,
            token_request("new", Some(Utc::now() + Duration::days(10))),
        )
        .await
        .unwrap();
}

/// A legacy injected token (stored without its value) that two deployments
/// regenerate at once ends up with one value, which both are handed and
/// which authenticates; its narrowed permissions and expiry are kept. The
/// second call stands in for the deployment that read the row before the
/// first one stored the new value.
#[tokio::test]
async fn concurrent_regeneration_of_a_legacy_token_hands_out_one_value() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };
    let original = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    let expires_at = Utc::now() + Duration::days(30);
    let stored = DeploymentTokenEntity::find_by_id(original.token_id)
        .one(service.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let mut legacy: DeploymentTokenActiveModel = stored.into();
    legacy.encrypted_token = Set(None);
    legacy.permissions = Set(Some(serde_json::json!(["emails:send"])));
    legacy.expires_at = Set(Some(expires_at));
    legacy.update(service.db.as_ref()).await.unwrap();

    let first = service
        .regenerate_legacy_token(project.id, original.token_id)
        .await
        .unwrap();
    let second = service
        .regenerate_legacy_token(project.id, original.token_id)
        .await
        .unwrap();
    assert_eq!(first, second, "the later caller gets the stored value");
    assert_ne!(first, original.token);
    assert!(service.validate_token(&first).await.is_ok());

    let row = DeploymentTokenEntity::find_by_id(original.token_id)
        .one(service.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.permissions, Some(serde_json::json!(["emails:send"])));
    assert_eq!(
        row.expires_at.map(|at| at.timestamp()),
        Some(expires_at.timestamp())
    );
    assert_eq!(
        issued(
            service
                .get_or_create_deployment_token(project.id, None, None)
                .await
                .unwrap()
        )
        .token,
        first
    );
}

mod encryption_key;
