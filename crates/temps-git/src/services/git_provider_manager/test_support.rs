// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Fixtures shared by the manager's unit tests.

use super::*;
use crate::services::github_provider::GitHubProvider;
use temps_core::{async_trait::async_trait, Job, JobReceiver, QueueError};

pub(super) fn provider_model(
    provider_type: &str,
    base_url: Option<&str>,
    api_url: Option<&str>,
) -> git_providers::Model {
    let now = chrono::Utc::now();
    git_providers::Model {
        id: 1,
        name: "test-provider".to_string(),
        provider_type: provider_type.to_string(),
        base_url: base_url.map(str::to_string),
        api_url: api_url.map(str::to_string),
        auth_method: "pat".to_string(),
        auth_config: serde_json::json!({}),
        webhook_secret: None,
        is_active: true,
        is_default: false,
        created_at: now,
        updated_at: now,
    }
}

// Mock implementations for tests
pub(super) struct MockJobQueue;

#[async_trait]
impl JobQueue for MockJobQueue {
    async fn send(&self, _job: Job) -> Result<(), QueueError> {
        Ok(())
    }

    fn subscribe(&self) -> Box<dyn JobReceiver> {
        panic!("subscribe not needed for tests")
    }
}

pub(super) fn repository_fixture(connection_id: i32) -> repositories::Model {
    let now = chrono::Utc::now();
    repositories::Model {
        id: 42,
        git_provider_connection_id: connection_id,
        owner: "example-owner".to_string(),
        name: "example-repository".to_string(),
        full_name: "example-owner/example-repository".to_string(),
        description: None,
        private: true,
        fork: false,
        created_at: now,
        updated_at: now,
        pushed_at: now,
        size: 0,
        stargazers_count: 0,
        watchers_count: 0,
        language: None,
        default_branch: "main".to_string(),
        open_issues_count: 0,
        topics: String::new(),
        repo_object: "{}".to_string(),
        installation_id: None,
        clone_url: None,
        ssh_url: None,
        preset: None,
    }
}

pub(super) fn connection_fixture(id: i32, user_id: Option<i32>) -> git_provider_connections::Model {
    let now = chrono::Utc::now();
    git_provider_connections::Model {
        id,
        provider_id: 7,
        user_id,
        account_name: "example-account".to_string(),
        account_type: "User".to_string(),
        access_token: None,
        refresh_token: None,
        token_expires_at: None,
        refresh_token_expires_at: None,
        installation_id: None,
        metadata: None,
        is_active: true,
        is_expired: false,
        syncing: false,
        last_synced_at: None,
        synced_repository_count: 0,
        health_status: "healthy".to_string(),
        health_message: None,
        last_health_check_at: None,
        consecutive_health_failures: 0,
        last_sync_error: None,
        last_sync_error_at: None,
        credential_generation: 0,
        token_refresh_lease_id: None,
        token_refresh_lease_expires_at: None,
        scope: temps_entities::git_provider_connections::GitConnectionScope::Personal,
        team_id: None,
        created_at: now,
        updated_at: now,
    }
}

pub(super) fn github_provider_fixture() -> git_providers::Model {
    let now = chrono::Utc::now();
    git_providers::Model {
        id: 7,
        name: "GitHub".to_string(),
        provider_type: "github".to_string(),
        base_url: Some("https://github.com".to_string()),
        api_url: Some("https://api.github.com".to_string()),
        auth_method: "pat".to_string(),
        auth_config: serde_json::json!({}),
        webhook_secret: None,
        is_active: true,
        is_default: true,
        created_at: now,
        updated_at: now,
    }
}

pub(super) fn one_file(path: &str) -> Vec<(String, Vec<u8>)> {
    vec![(path.to_string(), b"package main\n".to_vec())]
}

// Helper function to create a test ConfigService
pub(super) fn create_test_config_service(
    db: Arc<DatabaseConnection>,
) -> Arc<temps_config::ConfigService> {
    let server_config = Arc::new(
        temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgresql://test".to_string(),
            None,
            Some("127.0.0.1:3001".to_string()),
        )
        .unwrap(),
    );
    Arc::new(temps_config::ConfigService::new(server_config, db))
}

/// A real provider client backed by a local API returning an untrusted URL.
pub(super) async fn manager_with_clone_url(
    clone_url: &str,
) -> (GitProviderManager, mockito::ServerGuard, mockito::Mock) {
    manager_with_repository(
        clone_url,
        connection_fixture(11, Some(5)),
        |database, provider| database.append_query_results([[provider]]),
    )
    .await
}

/// A manager for `connection` whose provider serves `owner/repository`,
/// cloned from `clone_url`. The database answers what
/// [`GitProviderManager::usable_connection`] reads; `then_reads` queues what is
/// read after it.
pub(super) async fn manager_with_repository(
    clone_url: &str,
    mut connection: git_provider_connections::Model,
    then_reads: impl FnOnce(sea_orm::MockDatabase, git_providers::Model) -> sea_orm::MockDatabase,
) -> (GitProviderManager, mockito::ServerGuard, mockito::Mock) {
    use sea_orm::{DatabaseBackend, MockDatabase};

    let mut server = mockito::Server::new_async().await;
    let request = server
        .mock("GET", "/repos/owner/repository")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": 1, "name": "repository", "full_name": "owner/repository",
                "owner": {"login": "owner"}, "private": true,
                "default_branch": "main", "clone_url": clone_url,
                "ssh_url": "", "html_url": "https://example.com/owner/repository",
                "size": 0, "stargazers_count": 0, "forks_count": 0,
                "created_at": "2026-09-11T00:00:00Z",
                "updated_at": "2026-09-11T00:00:00Z"
            })
            .to_string(),
        )
        .create_async()
        .await;
    let encryption = Arc::new(
        temps_core::EncryptionService::new(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap(),
    );
    connection.access_token = Some(encryption.encrypt_string("synthetic-token").unwrap());
    let mut provider = github_provider_fixture();
    provider.auth_config = serde_json::to_value(AuthMethod::PersonalAccessToken {
        token: "unused".to_string(),
    })
    .unwrap();
    let database = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([[connection.clone()]])
        .append_query_results([[provider.clone()]])
        .append_query_results([[connection.clone()]])
        .append_query_results([[provider.clone()]])
        .append_query_results([[connection]]);
    let db = Arc::new(then_reads(database, provider).into_connection());
    let manager = GitProviderManager::new(
        db.clone(),
        encryption,
        Arc::new(MockJobQueue),
        create_test_config_service(db),
        Arc::new(temps_core::NoopAuditLogger),
    );
    manager.providers_cache.write().await.insert(
        7,
        Arc::new(GitHubProvider::new(
            Some(server.url()),
            AuthMethod::PersonalAccessToken {
                token: "unused".to_string(),
            },
        )),
    );
    (manager, server, request)
}
