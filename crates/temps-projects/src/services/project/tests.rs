// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::create::initial_deployment_config;
use super::templates::applied_service_template_from_model;
use super::*;

use sea_orm::{
    ActiveModelTrait, DatabaseBackend, DbErr, MockDatabase, MockExecResult, PaginatorTrait, Set,
};

use std::sync::Arc;
use std::sync::Mutex;
use temps_core::async_trait::async_trait;
use temps_core::{JobQueue, QueueError};
use temps_entities::preset::Preset;
use temps_test_utils::TestDatabase;
// Mock JobQueue for testing
pub(crate) struct MockJobQueue {
    jobs: Arc<Mutex<Vec<Job>>>,
}

impl MockJobQueue {
    pub(crate) fn new() -> Self {
        Self {
            jobs: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(super) async fn get_jobs(&self) -> Vec<Job> {
        self.jobs.lock().unwrap().clone()
    }
}

#[async_trait]
impl JobQueue for MockJobQueue {
    async fn send(&self, job: Job) -> Result<(), QueueError> {
        self.jobs.lock().unwrap().push(job);
        Ok(())
    }

    fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
        unimplemented!("Not needed for these tests")
    }
}

// Helper function to create test services
pub(crate) async fn create_test_services(
    db: Arc<temps_database::DbConnection>,
    mock_queue: Arc<MockJobQueue>,
) -> ProjectService {
    // Create ConfigService
    let server_config = Arc::new(
        temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgresql://test".to_string(),
            None,
            None,
        )
        .unwrap(),
    );
    let config_service = Arc::new(temps_config::ConfigService::new(server_config, db.clone()));

    // Create ExternalServiceManager
    let encryption_service = Arc::new(
        temps_core::EncryptionService::new(
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .expect("Failed to create encryption service"),
    );

    // Create Docker client for ExternalServiceManager
    let docker = Arc::new(
        bollard::Docker::connect_with_local_defaults()
            .or_else(|_| bollard::Docker::connect_with_http_defaults())
            .expect("a Docker client can be configured without connecting for mock tests"),
    );

    let external_service_manager = Arc::new(temps_providers::ExternalServiceManager::new(
        db.clone(),
        encryption_service.clone(),
        docker,
        Arc::new(temps_providers::DnsRegistry::new(db.clone())),
    ));

    // Create GitProviderManager
    let git_provider_manager = Arc::new(temps_git::GitProviderManager::new(
        db.clone(),
        encryption_service.clone(),
        mock_queue.clone() as Arc<dyn temps_core::JobQueue>,
        config_service.clone(),
        Arc::new(temps_core::NoopAuditLogger),
    ));

    // Create EnvironmentService
    let environment_service = Arc::new(temps_environments::EnvironmentService::new(
        db.clone(),
        config_service.clone(),
    ));

    ProjectService::new(
        db,
        mock_queue,
        config_service,
        external_service_manager,
        git_provider_manager,
        environment_service,
        encryption_service,
    )
}

async fn insert_reinstall_test_project(
    db: &temps_database::DbConnection,
    slug: &str,
    connection_id: Option<i32>,
) -> projects::Model {
    temps_entities::projects::ActiveModel {
        name: Set(slug.to_string()),
        slug: Set(slug.to_string()),
        repo_name: Set("example-repository".to_string()),
        repo_owner: Set("example-owner".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        git_provider_connection_id: Set(connection_id),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

async fn insert_github_connection(db: &temps_database::DbConnection, auth_method: &str) -> i32 {
    let now = chrono::Utc::now();
    let provider = temps_entities::git_providers::ActiveModel {
        name: Set(format!("github-{auth_method}")),
        provider_type: Set("github".to_string()),
        auth_method: Set(auth_method.to_string()),
        auth_config: Set(serde_json::json!({})),
        is_active: Set(true),
        is_default: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    temps_entities::git_provider_connections::ActiveModel {
        provider_id: Set(provider.id),
        account_name: Set("example-owner".to_string()),
        account_type: Set("User".to_string()),
        is_active: Set(true),
        is_expired: Set(false),
        syncing: Set(false),
        synced_repository_count: Set(0),
        health_status: Set("unknown".to_string()),
        consecutive_health_failures: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

#[tokio::test]
async fn reinstall_github_webhook_rejects_a_missing_project() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let service = create_test_services(test_db.db.clone(), Arc::new(MockJobQueue::new())).await;

    let result = service.reinstall_github_webhook(999_999).await;

    assert!(
        matches!(result, Err(ProjectError::NotFound(ref msg)) if msg.contains("999999")),
        "{result:?}"
    );
}

#[tokio::test]
async fn reinstall_github_webhook_requires_a_git_connection() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = insert_reinstall_test_project(db.as_ref(), "no-connection", None).await;

    let result = service.reinstall_github_webhook(project.id).await;

    assert!(
        matches!(result, Err(ProjectError::InvalidInput(ref msg)) if msg.contains("no git provider connection")),
        "{result:?}"
    );
}

/// A project created from a public repository has no git connection; asking
/// to reinstall its GitLab webhook is the caller's mistake (400), not a 500.
#[tokio::test]
async fn reinstall_gitlab_webhook_requires_a_git_connection() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = insert_reinstall_test_project(db.as_ref(), "no-gitlab-connection", None).await;

    let result = service.reinstall_gitlab_webhook(project.id).await;

    assert!(
        matches!(result, Err(ProjectError::InvalidInput(ref msg))
            if msg.contains("no git provider connection") && msg.contains(&project.id.to_string())),
        "{result:?}"
    );
}

#[tokio::test]
async fn reinstall_gitlab_webhook_rejects_a_missing_project() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let service = create_test_services(test_db.db.clone(), Arc::new(MockJobQueue::new())).await;

    let result = service.reinstall_gitlab_webhook(999_999).await;

    assert!(
        matches!(result, Err(ProjectError::NotFound(ref msg)) if msg.contains("999999")),
        "{result:?}"
    );
}

/// A GitHub App delivers pushes through its own webhook; installing a
/// repository webhook as well would deploy every push twice, so the
/// endpoint refuses (without calling GitHub) and says why.
#[tokio::test]
async fn reinstall_github_webhook_refuses_github_app_connections() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let connection_id = insert_github_connection(db.as_ref(), "github_app").await;
    let project =
        insert_reinstall_test_project(db.as_ref(), "app-connection", Some(connection_id)).await;

    let result = service.reinstall_github_webhook(project.id).await;

    assert!(
        matches!(result, Err(ProjectError::InvalidInput(ref msg)) if msg.contains("GitHub App")),
        "{result:?}"
    );
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.github_webhook_id, None);
    assert_eq!(stored.github_webhook_signing_token, None);
}

/// A personal-access-token GitHub connection whose API is `api_url`.
async fn insert_mock_github_pat_connection(
    db: &temps_database::DbConnection,
    api_url: String,
) -> i32 {
    let encryption = temps_core::EncryptionService::new(
        "0000000000000000000000000000000000000000000000000000000000000000",
    )
    .unwrap();
    let provider = temps_entities::git_providers::ActiveModel {
        name: Set("github-pat-mock".to_string()),
        provider_type: Set("github".to_string()),
        base_url: Set(None),
        api_url: Set(Some(api_url)),
        auth_method: Set("pat".to_string()),
        auth_config: Set(serde_json::json!({
            "PersonalAccessToken": { "token": "synthetic-token" }
        })),
        webhook_secret: Set(None),
        is_active: Set(true),
        is_default: Set(false),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    temps_entities::git_provider_connections::ActiveModel {
        provider_id: Set(provider.id),
        account_name: Set("example-owner".to_string()),
        account_type: Set("User".to_string()),
        access_token: Set(Some(encryption.encrypt_string("synthetic-token").unwrap())),
        is_active: Set(true),
        is_expired: Set(false),
        syncing: Set(false),
        synced_repository_count: Set(0),
        health_status: Set("unknown".to_string()),
        consecutive_health_failures: Set(0),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

/// Mock GitHub's "create a repository webhook" for `owner/repo`,
/// answering with `hook_id` and recording the request body.
async fn mock_github_hook_creation(
    server: &mut mockito::Server,
    repo: &str,
    hook_id: i64,
) -> (
    mockito::Mock,
    Arc<std::sync::Mutex<Option<serde_json::Value>>>,
) {
    mock_github_hook_request(
        server,
        "POST",
        &format!("/repos/example-owner/{repo}/hooks"),
        201,
        hook_id,
    )
    .await
}

/// Mock one GitHub webhook request, answering `status` with a hook whose
/// ID is `hook_id` and recording the request body. Expects one call.
async fn mock_github_hook_request(
    server: &mut mockito::Server,
    method: &str,
    path: &str,
    status: usize,
    hook_id: i64,
) -> (
    mockito::Mock,
    Arc<std::sync::Mutex<Option<serde_json::Value>>>,
) {
    let captured = Arc::new(std::sync::Mutex::new(None));
    let sink = captured.clone();
    let mock = server
        .mock(method, path)
        .with_status(status)
        .with_header("content-type", "application/json")
        .with_body_from_request(move |request| {
            let body = request.body().map(|b| b.to_vec()).unwrap_or_default();
            *sink.lock().unwrap() = serde_json::from_slice(&body).ok();
            if (200..300).contains(&status) {
                serde_json::json!({ "id": hook_id })
            } else {
                serde_json::json!({ "message": "Not Found" })
            }
            .to_string()
            .into_bytes()
        })
        .expect(1)
        .create_async()
        .await;
    (mock, captured)
}

/// Mocks for webhook calls a test expects not to happen.
async fn forbid_github_hook_calls(
    server: &mut mockito::Server,
    methods: &[&str],
) -> Vec<mockito::Mock> {
    let mut forbidden = Vec::new();
    for method in methods {
        forbidden.push(
            server
                .mock(method, mockito::Matcher::Regex("/hooks".into()))
                .expect(0)
                .create_async()
                .await,
        );
    }
    forbidden
}

async fn insert_project_with_github_hook(
    db: &temps_database::DbConnection,
    slug: &str,
    connection_id: i32,
    hook_id: i64,
    encrypted_secret: String,
) -> projects::Model {
    let project = insert_reinstall_test_project(db, slug, Some(connection_id)).await;
    let mut active: projects::ActiveModel = project.into();
    active.directory = Set(".".to_string());
    active.github_webhook_id = Set(Some(hook_id));
    active.github_webhook_signing_token = Set(Some(encrypted_secret));
    active.update(db).await.unwrap()
}

fn decrypt_with_test_key(encrypted: &str) -> String {
    temps_core::EncryptionService::new(
        "0000000000000000000000000000000000000000000000000000000000000000",
    )
    .unwrap()
    .decrypt_string(encrypted)
    .unwrap()
}

/// Reinstalling gives the project's existing hook a new secret in place:
/// GitHub refuses a second hook with the same URL and events, so it must
/// not register another one.
#[tokio::test]
async fn reinstall_github_webhook_updates_the_existing_hook_in_place() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let mut server = mockito::Server::new_async().await;
    let connection_id = insert_mock_github_pat_connection(db.as_ref(), server.url()).await;
    let project = insert_project_with_github_hook(
        db.as_ref(),
        "reinstall-update",
        connection_id,
        11,
        test_db_encrypt("old-secret"),
    )
    .await;
    let (update, captured) = mock_github_hook_request(
        &mut server,
        "PATCH",
        "/repos/example-owner/example-repository/hooks/11",
        200,
        11,
    )
    .await;
    let forbidden = forbid_github_hook_calls(&mut server, &["POST", "DELETE"]).await;

    let hook_id = service.reinstall_github_webhook(project.id).await.unwrap();

    assert_eq!(hook_id, 11);
    update.assert_async().await;
    for mock in forbidden {
        mock.assert_async().await;
    }
    let request = captured.lock().unwrap().clone().expect("hook update body");
    assert_eq!(
        request["events"],
        serde_json::json!(["push", "pull_request"])
    );
    assert_eq!(request["active"], serde_json::json!(true));
    assert!(
        request["config"]["url"]
            .as_str()
            .unwrap()
            .ends_with(&format!(
                "/api/webhook/git/github/repo-events?project_id={}",
                project.id
            )),
        "{request}"
    );
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.github_webhook_id, Some(11));
    let stored_secret =
        decrypt_with_test_key(stored.github_webhook_signing_token.as_deref().unwrap());
    assert_eq!(
        request["config"]["secret"],
        serde_json::json!(stored_secret)
    );
    assert_eq!(stored_secret.len(), 64);
    assert_ne!(stored_secret, "old-secret");
}

/// When the stored hook was deleted on GitHub, reinstalling registers a
/// new one and stores its ID and secret.
#[tokio::test]
async fn reinstall_github_webhook_registers_a_new_hook_when_the_old_one_is_gone() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let mut server = mockito::Server::new_async().await;
    let connection_id = insert_mock_github_pat_connection(db.as_ref(), server.url()).await;
    let project = insert_project_with_github_hook(
        db.as_ref(),
        "reinstall-recreate",
        connection_id,
        11,
        test_db_encrypt("old-secret"),
    )
    .await;
    let (update, _) = mock_github_hook_request(
        &mut server,
        "PATCH",
        "/repos/example-owner/example-repository/hooks/11",
        404,
        11,
    )
    .await;
    let (create, captured) = mock_github_hook_creation(&mut server, "example-repository", 22).await;
    let forbidden = forbid_github_hook_calls(&mut server, &["DELETE"]).await;

    let hook_id = service.reinstall_github_webhook(project.id).await.unwrap();

    assert_eq!(hook_id, 22);
    update.assert_async().await;
    create.assert_async().await;
    for mock in forbidden {
        mock.assert_async().await;
    }
    let request = captured
        .lock()
        .unwrap()
        .clone()
        .expect("hook creation body");
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.github_webhook_id, Some(22));
    assert_eq!(
        request["config"]["secret"],
        serde_json::json!(decrypt_with_test_key(
            stored.github_webhook_signing_token.as_deref().unwrap()
        ))
    );
}

/// A reinstall GitHub refuses leaves the project's existing hook in place
/// on GitHub and its ID and secret in the database.
#[tokio::test]
async fn failed_github_webhook_reinstall_keeps_the_existing_hook() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let mut server = mockito::Server::new_async().await;
    let connection_id = insert_mock_github_pat_connection(db.as_ref(), server.url()).await;
    let old_secret = test_db_encrypt("old-secret");
    let project = insert_project_with_github_hook(
        db.as_ref(),
        "reinstall-failure",
        connection_id,
        11,
        old_secret.clone(),
    )
    .await;
    server
        .mock("PATCH", "/repos/example-owner/example-repository/hooks/11")
        .with_status(403)
        .with_header("content-type", "application/json")
        .with_body(r#"{"message":"Must have admin rights to Repository."}"#)
        .create_async()
        .await;
    let forbidden = forbid_github_hook_calls(&mut server, &["POST", "DELETE"]).await;

    let result = service.reinstall_github_webhook(project.id).await;

    assert!(
        matches!(result, Err(ProjectError::GitHubError(_))),
        "{result:?}"
    );
    for mock in forbidden {
        mock.assert_async().await;
    }
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.github_webhook_id, Some(11));
    assert_eq!(stored.github_webhook_signing_token, Some(old_secret));
}

/// #2465: deleting a project removes the repository webhook it registered on
/// GitHub. Another project deploying from the same repository has a hook of
/// its own, which stays.
#[tokio::test]
async fn deleting_a_project_removes_its_github_webhook_and_only_its_own() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let mut server = mockito::Server::new_async().await;
    let connection_id = insert_mock_github_pat_connection(db.as_ref(), server.url()).await;
    let project = insert_project_with_github_hook(
        db.as_ref(),
        "delete-removes-hook",
        connection_id,
        11,
        test_db_encrypt("secret"),
    )
    .await;
    let neighbour = insert_project_with_github_hook(
        db.as_ref(),
        "delete-keeps-neighbour-hook",
        connection_id,
        12,
        test_db_encrypt("neighbour-secret"),
    )
    .await;
    let removal = server
        .mock("DELETE", "/repos/example-owner/example-repository/hooks/11")
        .with_status(204)
        .expect(1)
        .create_async()
        .await;
    let neighbour_removal = server
        .mock("DELETE", "/repos/example-owner/example-repository/hooks/12")
        .expect(0)
        .create_async()
        .await;

    service
        .delete_project(project.id, &project.name)
        .await
        .unwrap();

    removal.assert_async().await;
    neighbour_removal.assert_async().await;
    assert!(projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .is_none());
    let neighbour = projects::Entity::find_by_id(neighbour.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("the neighbour project survives");
    assert_eq!(neighbour.github_webhook_id, Some(12));
}

/// A hook GitHub refuses to delete (revoked token, hook already removed)
/// does not keep the project from being deleted.
#[tokio::test]
async fn a_github_webhook_that_cannot_be_removed_does_not_block_the_project_delete() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let mut server = mockito::Server::new_async().await;
    let connection_id = insert_mock_github_pat_connection(db.as_ref(), server.url()).await;
    let project = insert_project_with_github_hook(
        db.as_ref(),
        "delete-hook-refused",
        connection_id,
        11,
        test_db_encrypt("secret"),
    )
    .await;
    let removal = server
        .mock("DELETE", "/repos/example-owner/example-repository/hooks/11")
        .with_status(403)
        .with_header("content-type", "application/json")
        .with_body(r#"{"message":"Must have admin rights to Repository."}"#)
        .expect_at_least(1)
        .create_async()
        .await;

    service
        .delete_project(project.id, &project.name)
        .await
        .unwrap();

    removal.assert_async().await;
    assert!(projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .is_none());
}

/// A settings save can clear a project's connection and keep its hook ID.
/// That hook is still on the repository, so the delete must still see it (and
/// warn that it needs removing by hand) rather than treat it as absent.
#[tokio::test]
async fn a_stored_github_webhook_without_a_connection_is_still_reported_on_delete() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = insert_reinstall_test_project(db.as_ref(), "hook-without-connection", None).await;
    let mut active: projects::ActiveModel = project.into();
    active.github_webhook_id = Set(Some(11));
    let project = active.update(db.as_ref()).await.unwrap();

    let hook = service
        .registered_github_webhook(project.id)
        .await
        .unwrap()
        .expect("the stored hook is kept without a connection");

    assert_eq!(hook.hook_id, 11);
    assert_eq!(hook.connection_id, None);
    service
        .delete_project(project.id, &project.name)
        .await
        .unwrap();
}

/// A connection that is no longer a PAT/OAuth GitHub connection sends no
/// delete, and says so, so the caller does not report the hook as removed.
#[tokio::test]
async fn a_github_app_connection_reports_the_webhook_as_not_removed() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let connection_id = insert_github_connection(db.as_ref(), "github_app").await;

    let removed = service
        .delete_github_webhook_for_connection(
            connection_id,
            "example-owner",
            "example-repository",
            11,
        )
        .await
        .unwrap();

    assert!(!removed);
}

/// A Git settings save resends the connection ID with every edit. Only a
/// change of repository replaces the hook: a branch change keeps it.
#[tokio::test]
async fn git_settings_saves_replace_the_github_webhook_only_on_a_repository_change() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let mut server = mockito::Server::new_async().await;
    let connection_id = insert_mock_github_pat_connection(db.as_ref(), server.url()).await;
    let old_secret = test_db_encrypt("old-secret");
    let project = insert_project_with_github_hook(
        db.as_ref(),
        "settings-save",
        connection_id,
        11,
        old_secret.clone(),
    )
    .await;
    let save = |branch: &str, repo: &str| {
        service.update_git_settings(
            project.id,
            Some(connection_id),
            branch.to_string(),
            "example-owner".to_string(),
            repo.to_string(),
            None,
            ".".to_string(),
            None,
            None,
            None,
            None,
            DeployCaller::default(),
        )
    };

    // Each save verifies the branch exists.
    server
        .mock("GET", mockito::Matcher::Regex("/commits/release$".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "sha": "0123456789abcdef0123456789abcdef01234567",
                "commit": {
                    "message": "release",
                    "author": {
                        "name": "Example Author",
                        "email": "author@example.com",
                        "date": "2026-01-01T00:00:00Z"
                    }
                }
            })
            .to_string(),
        )
        .create_async()
        .await;
    let untouched = forbid_github_hook_calls(&mut server, &["POST", "PATCH", "DELETE"]).await;
    save("release", "example-repository").await.unwrap();
    for mock in untouched {
        mock.assert_async().await;
        mock.remove_async().await;
    }
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.github_webhook_id, Some(11));
    assert_eq!(stored.github_webhook_signing_token, Some(old_secret));

    let delete = server
        .mock("DELETE", "/repos/example-owner/example-repository/hooks/11")
        .with_status(204)
        .expect(1)
        .create_async()
        .await;
    let (create, _) = mock_github_hook_creation(&mut server, "other-repository", 33).await;
    save("release", "other-repository").await.unwrap();
    delete.assert_async().await;
    create.assert_async().await;
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.github_webhook_id, Some(33));
    assert!(stored.github_webhook_signing_token.is_some());
}

/// A migrated database, or `None` when nothing here can run one: no external
/// test database and no container runtime. Anything else that goes wrong, a
/// migration included, fails the test.
pub(super) async fn migrated_test_database() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error)
            if !temps_test_utils::external_database_configured()
                && temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) =>
        {
            eprintln!("skipping: no container runtime for a test database: {error}");
            None
        }
        Err(error) => panic!("the test database is set up: {error:#}"),
    }
}

/// A save refused at the last check, because the project moved meanwhile or
/// the connection was taken back, must not have touched the webhook of the
/// repository the project keeps, or pushes would stop deploying.
#[tokio::test]
async fn a_refused_git_save_leaves_the_webhook_alone() {
    use temps_git::{ConnectionAccess, ConnectionCaller};

    let Some(test_db) = migrated_test_database().await else {
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let mut server = mockito::Server::new_async().await;
    let current = insert_mock_github_pat_connection(db.as_ref(), server.url()).await;
    let taken_back = insert_github_connection_taken_back(db.as_ref(), current).await;
    let secret = test_db_encrypt("secret");
    let project =
        insert_project_with_github_hook(db.as_ref(), "refused-save", current, 11, secret.clone())
            .await;
    let caller = ConnectionCaller::with_checked_permission(999_999, ConnectionAccess::Read);
    let keep_source = service
        .authorize_git_source_change(
            &caller,
            Some(project.id),
            RequestedGitSource {
                connection_id: Some(current),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    server
        .mock("GET", mockito::Matcher::Regex("/commits/main$".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "sha": "0123456789abcdef0123456789abcdef01234567",
                "commit": {
                    "message": "main",
                    "author": {
                        "name": "Example Author",
                        "email": "author@example.com",
                        "date": "2026-01-01T00:00:00Z"
                    }
                }
            })
            .to_string(),
        )
        .create_async()
        .await;
    let untouched = forbid_github_hook_calls(&mut server, &["POST", "PATCH", "DELETE"]).await;
    let save = |connection_id: i32, repo: &str, grant: GitSourceGrant| {
        service.update_git_settings_checked(
            project.id,
            Some(connection_id),
            "main".to_string(),
            "example-owner".to_string(),
            repo.to_string(),
            None,
            ".".to_string(),
            None,
            None,
            None,
            None,
            DeployCaller::default(),
            grant,
            &SourceCheck::NotGated,
        )
    };

    let withdrawn = save(
        taken_back,
        "example-repository",
        GitSourceGrant::reader(caller),
    )
    .await;
    assert!(
        matches!(
            withdrawn,
            Err(ProjectError::GitConnectionAccess(
                temps_git::ConnectionAccessError::NotShared { .. }
            ))
        ),
        "attaching a connection taken back must be refused"
    );
    let stale = save(current, "another-repository", keep_source).await;
    assert!(
        matches!(stale, Err(ProjectError::GitSourceChangedMeanwhile { .. })),
        "a request allowed to keep the source must not change it"
    );

    for mock in untouched {
        mock.assert_async().await;
    }
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.git_provider_connection_id, Some(current));
    assert_eq!(stored.repo_name, "example-repository");
    assert_eq!(stored.github_webhook_id, Some(11));
    assert_eq!(stored.github_webhook_signing_token, Some(secret));
}

/// Two saves overlap: this one moved the project to `other-repository`, and
/// by the time its webhook is installed the project is elsewhere. The hook is
/// taken off again, since nothing would know its ID.
#[tokio::test]
async fn a_webhook_installed_for_a_repository_the_project_has_left_is_removed() {
    let Some(test_db) = migrated_test_database().await else {
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let mut server = mockito::Server::new_async().await;
    let connection_id = insert_mock_github_pat_connection(db.as_ref(), server.url()).await;
    let secret = test_db_encrypt("secret");
    let current = insert_project_with_github_hook(
        db.as_ref(),
        "overlapping-saves",
        connection_id,
        11,
        secret.clone(),
    )
    .await;
    let before = projects::Model {
        github_webhook_id: None,
        repo_name: "first-repository".to_string(),
        ..current.clone()
    };
    let saved = projects::Model {
        github_webhook_id: None,
        repo_name: "other-repository".to_string(),
        ..current.clone()
    };
    let (create, _) = mock_github_hook_creation(&mut server, "other-repository", 33).await;
    let removal = server
        .mock("DELETE", "/repos/example-owner/other-repository/hooks/33")
        .with_status(204)
        .expect(1)
        .create_async()
        .await;

    let stored = service.move_webhooks(&before, saved, true).await;

    create.assert_async().await;
    removal.assert_async().await;
    assert_eq!(stored.repo_name, "example-repository");
    assert_eq!(stored.github_webhook_id, Some(11));
    assert_eq!(stored.github_webhook_signing_token, Some(secret));
}

/// A GitHub that remembers its webhooks and, like the real one, refuses a
/// second one with the same URL. The first removal waits until it is let go.
struct FakeGithub {
    /// Hook IDs by repository name.
    hooks: std::sync::Mutex<std::collections::BTreeMap<String, Vec<i64>>>,
    removal_started: tokio::sync::Semaphore,
    let_removal_go: tokio::sync::Semaphore,
}

impl FakeGithub {
    async fn start(hooks: &[(&str, i64)]) -> (Arc<Self>, String) {
        let github = Arc::new(Self {
            hooks: std::sync::Mutex::new(
                hooks
                    .iter()
                    .map(|(repo, id)| (repo.to_string(), vec![*id]))
                    .collect(),
            ),
            removal_started: tokio::sync::Semaphore::new(0),
            let_removal_go: tokio::sync::Semaphore::new(0),
        });
        let app = axum::Router::new()
            .fallback(Self::answer)
            .with_state(github.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (github, url)
    }

    async fn answer(
        axum::extract::State(github): axum::extract::State<Arc<Self>>,
        method: axum::http::Method,
        uri: axum::http::Uri,
    ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
        use axum::http::StatusCode;
        let reply = |status, body| (status, axum::Json(body));
        let parts: Vec<_> = uri.path().trim_matches('/').split('/').collect();
        match (method.as_str(), parts.as_slice()) {
            ("GET", ["repos", _, _, "commits", "main"]) => reply(
                StatusCode::OK,
                serde_json::json!({
                    "sha": "0123456789abcdef0123456789abcdef01234567",
                    "commit": {
                        "message": "main",
                        "author": {
                            "name": "Example Author",
                            "email": "author@example.com",
                            "date": "2026-01-01T00:00:00Z"
                        }
                    }
                }),
            ),
            ("POST", ["repos", _, repo, "hooks"]) => {
                let mut hooks = github.hooks.lock().unwrap();
                let id = 100 + hooks.values().flatten().max().copied().unwrap_or(0);
                let on_repo = hooks.entry(repo.to_string()).or_default();
                if !on_repo.is_empty() {
                    return reply(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        serde_json::json!({"message": "Hook already exists on this repository"}),
                    );
                }
                on_repo.push(id);
                reply(StatusCode::CREATED, serde_json::json!({ "id": id }))
            }
            ("DELETE", ["repos", _, repo, "hooks", id]) => {
                github.removal_started.add_permits(1);
                // Every removal after the first passes at once.
                let go = github.let_removal_go.acquire().await.unwrap();
                drop(go);
                let id: i64 = id.parse().unwrap();
                let mut hooks = github.hooks.lock().unwrap();
                hooks
                    .entry(repo.to_string())
                    .or_default()
                    .retain(|hook| *hook != id);
                reply(StatusCode::NO_CONTENT, serde_json::Value::Null)
            }
            _ => reply(
                StatusCode::NOT_FOUND,
                serde_json::json!({"message": "Not Found"}),
            ),
        }
    }

    fn hooks_on(&self, repo: &str) -> Vec<i64> {
        self.hooks
            .lock()
            .unwrap()
            .get(repo)
            .cloned()
            .unwrap_or_default()
    }
}

/// Save `repo` as the repository of project `project_id`, on `service`.
fn save_repository(
    service: &ProjectService,
    project_id: i32,
    connection_id: i32,
    repo: &'static str,
) -> tokio::task::JoinHandle<Result<Project, ProjectError>> {
    let service = service.clone();
    tokio::spawn(async move {
        service
            .update_git_settings(
                project_id,
                Some(connection_id),
                "main".to_string(),
                "example-owner".to_string(),
                repo.to_string(),
                None,
                ".".to_string(),
                None,
                None,
                None,
                None,
                DeployCaller::default(),
            )
            .await
    })
}

/// A save moves the project away and, while GitHub is still removing its old
/// webhook, another one moves it back. The second runs in another server
/// process (a service of its own shares no memory with the first), and must
/// still end with the project's repository having a webhook it knows.
#[tokio::test]
async fn overlapping_saves_away_and_back_leave_the_webhook_the_project_needs() {
    let Some(test_db) = migrated_test_database().await else {
        return;
    };
    let db = test_db.db.clone();
    let first_server = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let second_server = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let (github, url) = FakeGithub::start(&[("example-repository", 11)]).await;
    let connection_id = insert_mock_github_pat_connection(db.as_ref(), url).await;
    let project = insert_project_with_github_hook(
        db.as_ref(),
        "away-and-back",
        connection_id,
        11,
        test_db_encrypt("secret"),
    )
    .await;

    let away = save_repository(&first_server, project.id, connection_id, "other-repository");
    // From here on the first save is committed and waiting for GitHub.
    github.removal_started.acquire().await.unwrap().forget();
    let back = save_repository(
        &second_server,
        project.id,
        connection_id,
        "example-repository",
    );
    // Long enough for the second save to reach GitHub if nothing held it.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert!(
        !back.is_finished(),
        "the second save waits for the first one's provider calls"
    );
    github.let_removal_go.add_permits(1);
    away.await.unwrap().unwrap();
    back.await.unwrap().unwrap();

    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.repo_name, "example-repository");
    let hook_id = stored
        .github_webhook_id
        .expect("the project knows its webhook");
    assert_eq!(github.hooks_on("example-repository"), [hook_id]);
    assert_eq!(github.hooks_on("other-repository"), [] as [i64; 0]);
}

/// A save that ends early gives its turn back: the next one is not kept
/// waiting, and other projects never are.
#[tokio::test]
async fn a_webhook_turn_ends_with_the_change_that_took_it() {
    let Some(test_db) = migrated_test_database().await else {
        return;
    };
    let db = test_db.db.clone();
    let first_server = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let second_server = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let soon = std::time::Duration::from_secs(10);

    let turn = first_server.webhook_turn(1).await.unwrap();
    let other_project = tokio::time::timeout(soon, second_server.webhook_turn(2)).await;
    assert!(
        matches!(other_project, Ok(Ok(_))),
        "another project does not wait"
    );
    drop(other_project);
    // Dropped, not released, as when a save returns an error.
    drop(turn);
    let next = tokio::time::timeout(soon, second_server.webhook_turn(1)).await;
    assert!(matches!(next, Ok(Ok(_))), "the dropped turn was given back");
}

/// A second connection like `like`, personal to a new user.
async fn insert_github_connection_taken_back(db: &temps_database::DbConnection, like: i32) -> i32 {
    use temps_entities::git_provider_connections::{self, GitConnectionScope};

    let owner = temps_entities::users::ActiveModel {
        name: Set("Connection owner".to_string()),
        email: Set("connection-owner@example.com".to_string()),
        email_verified: Set(true),
        must_change_password: Set(false),
        mfa_enabled: Set(false),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    let mut copy: git_provider_connections::ActiveModel =
        git_provider_connections::Entity::find_by_id(like)
            .one(db)
            .await
            .unwrap()
            .unwrap()
            .into();
    copy.id = sea_orm::ActiveValue::NotSet;
    copy.user_id = Set(Some(owner.id));
    copy.scope = Set(GitConnectionScope::Personal);
    copy.account_name = Set("second-account".to_string());
    copy.reset_all().insert(db).await.unwrap().id
}

/// Creating a project on a GitHub PAT connection registers its
/// repository webhook and stores the hook ID and secret.
#[tokio::test]
async fn creating_a_project_on_a_github_pat_connection_installs_its_webhook() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let mut server = mockito::Server::new_async().await;
    let connection_id = insert_mock_github_pat_connection(db.as_ref(), server.url()).await;
    let (create, captured) = mock_github_hook_creation(&mut server, "starter", 44).await;
    let mut request = template_service_request("Webhook Install", "webhook-install");
    request.repo_owner = Some("example-owner".to_string());
    request.git_provider_connection_id = Some(connection_id);

    let project = service.create_project(request).await.unwrap();

    create.assert_async().await;
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.github_webhook_id, Some(44));
    let request = captured
        .lock()
        .unwrap()
        .clone()
        .expect("hook creation body");
    assert!(
        request["config"]["url"]
            .as_str()
            .unwrap()
            .ends_with(&format!(
                "/api/webhook/git/github/repo-events?project_id={}",
                project.id
            )),
        "{request}"
    );
    assert_eq!(
        request["config"]["secret"],
        serde_json::json!(decrypt_with_test_key(
            stored.github_webhook_signing_token.as_deref().unwrap()
        ))
    );
}

fn test_db_encrypt(value: &str) -> String {
    temps_core::EncryptionService::new(
        "0000000000000000000000000000000000000000000000000000000000000000",
    )
    .unwrap()
    .encrypt_string(value)
    .unwrap()
}

#[tokio::test]
async fn begin_project_deletion_persists_idempotent_deployment_fence() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = temps_entities::projects::ActiveModel {
        name: Set("Deleting Project".to_string()),
        slug: Set("deleting-project".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    service.begin_project_deletion(project.id).await.unwrap();
    service.begin_project_deletion(project.id).await.unwrap();

    let fenced = temps_entities::projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project remains until container cleanup completes");
    assert!(fenced.is_deleted);
    assert!(fenced.deleted_at.is_some());
}

/// A project whose app runs elsewhere is never deployed: creating it
/// queues no first deployment even with a repository, and it can be
/// switched to hosted and back.
#[tokio::test]
async fn an_external_project_is_not_deployed_on_creation() {
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();
    let queue = Arc::new(MockJobQueue::new());
    let service = create_test_services(db.clone(), queue.clone()).await;

    let project = service
        .create_project(CreateProjectRequest {
            cloudflare_enabled: None,
            delivery_provider: None,
            deployment_api_access: None,
            name: "Marketing Site".to_string(),
            expected_slug: None,
            repo_name: Some("site".to_string()),
            repo_owner: Some("acme".to_string()),
            directory: "/".to_string(),
            main_branch: "main".to_string(),
            preset: Preset::Nixpacks.to_string(),
            preset_config: None,
            environment_variables: None,
            git_url: None,
            git_provider_connection_id: None,
            automatic_deploy: false,
            exposed_port: None,
            cpu_request: None,
            cpu_limit: None,
            memory_request: None,
            memory_limit: None,
            is_public_repo: None,
            storage_service_ids: vec![],
            storage_service_env_aliases: Default::default(),
            storage_service_claim_ids: vec![],
            storage_service_claim_user_id: None,
            source_type: temps_entities::source_type::SourceType::Git,
            template_slug: None,
            hosting: temps_entities::types::Hosting::External,
        })
        .await
        .unwrap();

    assert_eq!(project.hosting, temps_entities::types::Hosting::External);
    let deploys = queue
        .get_jobs()
        .await
        .into_iter()
        .filter(|job| matches!(job, Job::GitPushEvent(_)))
        .count();
    assert_eq!(deploys, 0, "an external project must not be deployed");

    let hosted = service
        .set_hosting(
            project.id,
            temps_entities::types::Hosting::Hosted,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .unwrap();
    assert_eq!(hosted.hosting, temps_entities::types::Hosting::Hosted);
    let external = service
        .set_hosting(
            project.id,
            temps_entities::types::Hosting::External,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .unwrap();
    assert_eq!(external.hosting, temps_entities::types::Hosting::External);
}

fn imported_project_request(name: &str) -> CreateProjectRequest {
    CreateProjectRequest {
        cloudflare_enabled: None,
        delivery_provider: None,
        deployment_api_access: None,
        name: name.to_string(),
        expected_slug: None,
        repo_name: Some("shop".to_string()),
        repo_owner: Some("acme".to_string()),
        directory: "/".to_string(),
        main_branch: "main".to_string(),
        preset: Preset::Nixpacks.to_string(),
        preset_config: None,
        environment_variables: None,
        git_url: None,
        git_provider_connection_id: None,
        automatic_deploy: true,
        exposed_port: None,
        cpu_request: None,
        cpu_limit: None,
        memory_request: None,
        memory_limit: None,
        is_public_repo: None,
        storage_service_ids: vec![],
        storage_service_env_aliases: Default::default(),
        storage_service_claim_ids: vec![],
        storage_service_claim_user_id: None,
        source_type: temps_entities::source_type::SourceType::Git,
        template_slug: None,
        hosting: Default::default(),
    }
}

/// An import that is not started queues no deployment and turns automatic
/// deploys off; one that is started keeps doing both.
#[tokio::test]
async fn an_imported_project_is_deployed_only_when_it_is_started() {
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();

    for start in [false, true] {
        let queue = Arc::new(MockJobQueue::new());
        let service = create_test_services(db.clone(), queue.clone()).await;
        let project = service
            .create_imported_project(
                imported_project_request(&format!("Import {start}")),
                start,
                1,
            )
            .await
            .unwrap();

        let deploys = queue
            .get_jobs()
            .await
            .into_iter()
            .filter(|job| matches!(job, Job::GitPushEvent(_)))
            .count();
        assert_eq!(deploys, usize::from(start), "start: {start}");
        let stored = projects::Entity::find_by_id(project.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.deployment_config.and_then(|c| c.automatic_deploy),
            Some(start),
            "start: {start}"
        );
    }
}

#[tokio::test]
async fn deferred_git_deployment_preserves_admin_authority_without_granting_it_by_default() {
    use temps_core::docker_socket_grant::{DeployCaller, DockerSocketGrant};
    if !temps_test_utils::docker_available().await {
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let queue = Arc::new(MockJobQueue::new());
    let mut service = create_test_services(test_db.db.clone(), queue.clone()).await;
    let project = service
        .create_imported_project(imported_project_request("Deferred service"), false, 1)
        .await
        .unwrap();
    service.docker_socket_grant = DockerSocketGrant::parse(Some(&project.slug));
    assert!(matches!(
        service.queue_initial_deployment(project.id).await,
        Err(ProjectError::DockerSocketDeployRequiresAdmin { .. })
    ));
    service
        .queue_initial_deployment_as(project.id, DeployCaller::InstanceAdmin)
        .await
        .unwrap();
    let callers: Vec<_> = queue
        .get_jobs()
        .await
        .into_iter()
        .filter_map(|job| match job {
            Job::GitPushEvent(push) => Some(push.effective_deploy_caller()),
            _ => None,
        })
        .collect();
    assert_eq!(callers, vec![DeployCaller::InstanceAdmin]);
}

pub(super) fn template_service_request(name: &str, slug: &str) -> CreateProjectRequest {
    CreateProjectRequest {
        cloudflare_enabled: None,
        delivery_provider: None,
        deployment_api_access: None,
        name: name.to_string(),
        expected_slug: Some(slug.to_string()),
        repo_name: Some("starter".to_string()),
        repo_owner: Some("example".to_string()),
        directory: ".".to_string(),
        main_branch: "main".to_string(),
        preset: Preset::Nixpacks.to_string(),
        preset_config: None,
        environment_variables: None,
        git_url: None,
        git_provider_connection_id: None,
        automatic_deploy: false,
        exposed_port: None,
        cpu_request: None,
        cpu_limit: None,
        memory_request: None,
        memory_limit: None,
        is_public_repo: None,
        storage_service_ids: vec![],
        storage_service_env_aliases: Default::default(),
        storage_service_claim_ids: vec![],
        storage_service_claim_user_id: None,
        source_type: temps_entities::source_type::SourceType::Git,
        template_slug: None,
        hosting: Default::default(),
    }
}

/// The final ownership token appears only on a fully initialized project
/// (it has its environment), is absent from every other creation path,
/// never reaches a serialized project row, and can be held by only one
/// project.
#[tokio::test]
async fn a_template_service_takes_its_instantiation_token_once_initialized() {
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let caller = SlugClaimCaller::project_writer();

    let token = temps_entities::projects::instantiation_token(41, "backend");
    let owned = service
        .create_template_service_as(
            template_service_request("Owned Backend", "owned-backend"),
            None,
            &caller,
            true,
            Some(token.clone()),
            GitSourceGrant::trusted(),
        )
        .await
        .unwrap();
    let stored = temps_entities::projects::Entity::find_by_id(owned.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    assert_eq!(stored.instantiation_token.as_deref(), Some(token.as_str()));
    assert!(
        environment_count(db.as_ref(), owned.id).await > 0,
        "a project holding the final token is initialized"
    );
    let serialized = serde_json::to_value(&stored).unwrap();
    assert!(
        serialized.get("instantiation_token").is_none(),
        "the ownership token must not be serialized: {serialized}"
    );

    // Every other creation path leaves the column NULL.
    let plain = service
        .create_template_service_as(
            template_service_request("Plain Template Service", "plain-template-service"),
            None,
            &caller,
            true,
            None,
            GitSourceGrant::trusted(),
        )
        .await
        .unwrap();
    let ordinary = service
        .create_project(template_service_request("Ordinary", "ordinary"))
        .await
        .unwrap();
    for id in [plain.id, ordinary.id] {
        let row = temps_entities::projects::Entity::find_by_id(id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("project row");
        assert_eq!(row.instantiation_token, None, "project {id}");
    }

    // A second project cannot carry the same token.
    let error = service
        .create_template_service_as(
            template_service_request("Imposter", "imposter"),
            None,
            &caller,
            true,
            Some(token.clone()),
            GitSourceGrant::trusted(),
        )
        .await
        .err()
        .expect("a token has at most one project");
    let message = error.to_string();
    assert!(
        message.contains(&token) && message.contains("owned-backend"),
        "the error names the token and its holder: {message}"
    );
    assert!(
        service.get_project_by_slug("imposter").await.is_err(),
        "the refused creation left no project behind"
    );
}

async fn environment_count(db: &sea_orm::DatabaseConnection, project_id: i32) -> u64 {
    use sea_orm::PaginatorTrait;
    temps_entities::environments::Entity::find()
        .filter(temps_entities::environments::Column::ProjectId.eq(project_id))
        .count(db)
        .await
        .unwrap()
}

async fn project_by_slug(
    db: &sea_orm::DatabaseConnection,
    slug: &str,
) -> Option<temps_entities::projects::Model> {
    temps_entities::projects::Entity::find()
        .filter(temps_entities::projects::Column::Slug.eq(slug))
        .one(db)
        .await
        .unwrap()
}

/// A creation that fails inside initialization (here, after the
/// environment and a first variable exist: a duplicate variable) leaves
/// no project, environment or variable at all, tokened or not -- neither the final token nor the pending one
/// stays behind to be adopted, and the same token creates a project on
/// the next attempt.
#[tokio::test]
async fn a_failed_initialization_leaves_no_tokened_project_behind() {
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let caller = SlugClaimCaller::project_writer();
    let token = temps_entities::projects::instantiation_token(52, "backend");

    let mut request = template_service_request("Half Backend", "half-backend");
    // Two services of one engine: linking them is refused once the
    // environment and its variable exist, so initialization is cut short
    // half-way. (A variable given twice no longer gets that far: it is
    // refused before the insert.)
    let now = chrono::Utc::now();
    let mut same_engine = Vec::new();
    for name in ["half-cache-a", "half-cache-b"] {
        let row = external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("redis".to_string()),
            status: Set("running".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        same_engine.push(row.id);
    }
    request.storage_service_ids = same_engine;
    request.environment_variables = Some(vec![CreateProjectEnvVar {
        key: "API_TOKEN".to_string(),
        value: "first".to_string(),
        is_secret: false,
    }]);
    let error = service
        .create_template_service_as(
            request,
            None,
            &caller,
            true,
            Some(token.clone()),
            GitSourceGrant::trusted(),
        )
        .await
        .err()
        .expect("linking two services of one engine fails initialization");
    assert!(
        matches!(error, ProjectError::StorageLinksFailed { .. }),
        "the failure happens inside initialization, after the insert: {error:?}"
    );

    assert!(
        project_by_slug(db.as_ref(), "half-backend").await.is_none(),
        "the half-initialized project was rolled back"
    );
    assert_eq!(
        temps_entities::environments::Entity::find()
            .all(db.as_ref())
            .await
            .unwrap()
            .len(),
        0,
        "its environment went with it"
    );
    let holders = temps_entities::projects::Entity::find()
        .filter(temps_entities::projects::Column::InstantiationToken.is_in([
            token.clone(),
            temps_entities::projects::pending_instantiation_token(&token),
        ]))
        .all(db.as_ref())
        .await
        .unwrap();
    assert!(
        holders.is_empty(),
        "no project holds the token: {holders:?}"
    );

    let retried = service
        .create_template_service_as(
            template_service_request("Half Backend", "half-backend"),
            None,
            &caller,
            true,
            Some(token.clone()),
            GitSourceGrant::trusted(),
        )
        .await
        .unwrap();
    let stored = temps_entities::projects::Entity::find_by_id(retried.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.instantiation_token.as_deref(), Some(token.as_str()));
}

/// The crash window: a project inserted and never sealed (the process
/// stopped before it finished initializing) holds the pending token. It
/// is not the final token an adopter looks for, it blocks a second
/// creation for the same service until discarded, and discarding it
/// frees the service for a clean creation.
#[tokio::test]
async fn an_unfinished_instantiation_project_is_discarded_not_adopted() {
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let caller = SlugClaimCaller::project_writer();
    let token = temps_entities::projects::instantiation_token(53, "backend");
    let pending = temps_entities::projects::pending_instantiation_token(&token);

    // What a process that stopped right after the INSERT leaves.
    let orphan = temps_entities::projects::ActiveModel {
        name: Set("Orphan Backend".to_string()),
        slug: Set("orphan-backend".to_string()),
        repo_name: Set("starter".to_string()),
        repo_owner: Set("example".to_string()),
        directory: Set(".".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        source_type: Set(temps_entities::source_type::SourceType::Git),
        instantiation_token: Set(Some(pending.clone())),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    assert_eq!(environment_count(db.as_ref(), orphan.id).await, 0);
    assert!(
        temps_entities::projects::Entity::find()
            .filter(temps_entities::projects::Column::InstantiationToken.eq(token.as_str()))
            .one(db.as_ref())
            .await
            .unwrap()
            .is_none(),
        "an unfinished project never holds the final token"
    );

    // It cannot be mistaken for a second creation succeeding.
    let blocked = service
        .create_template_service_as(
            template_service_request("Replacement Backend", "replacement-backend"),
            None,
            &caller,
            true,
            Some(token.clone()),
            GitSourceGrant::trusted(),
        )
        .await
        .err()
        .expect("the unfinished project still holds the service");
    assert!(
        blocked.to_string().contains("orphan-backend"),
        "the error names the holder: {blocked}"
    );
    assert!(project_by_slug(db.as_ref(), "replacement-backend")
        .await
        .is_none());

    // Only a pending token can be discarded this way, and only the row
    // that still holds it.
    assert!(service
        .discard_unfinished_instantiation_project(orphan.id, &token)
        .await
        .is_err());
    assert!(!service
        .discard_unfinished_instantiation_project(
            orphan.id,
            &temps_entities::projects::pending_instantiation_token("instantiation:99:service:x"),
        )
        .await
        .unwrap());
    assert!(project_by_slug(db.as_ref(), "orphan-backend")
        .await
        .is_some());

    assert!(service
        .discard_unfinished_instantiation_project(orphan.id, &pending)
        .await
        .unwrap());
    assert!(project_by_slug(db.as_ref(), "orphan-backend")
        .await
        .is_none());

    // The service can now be created, completely, under the same token.
    let created = service
        .create_template_service_as(
            template_service_request("Orphan Backend", "orphan-backend"),
            None,
            &caller,
            true,
            Some(token.clone()),
            GitSourceGrant::trusted(),
        )
        .await
        .unwrap();
    assert!(environment_count(db.as_ref(), created.id).await > 0);
    let stored = temps_entities::projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.instantiation_token.as_deref(), Some(token.as_str()));

    // A sealed project is never discarded through its (old) pending token.
    assert!(!service
        .discard_unfinished_instantiation_project(created.id, &pending)
        .await
        .unwrap());
    assert!(project_by_slug(db.as_ref(), "orphan-backend")
        .await
        .is_some());
}

/// Opting a Git project into alternate sources must leave everything that
/// makes it a Git project intact. If `source_type` flipped here, the
/// project would lose rollback rebuild-from-source (which keys off
/// `source_type == Git` in temps-deployments) while still looking fine.
#[tokio::test]
async fn allowing_alternate_sources_preserves_git_configuration() {
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = temps_entities::projects::ActiveModel {
        name: Set("Flexible Project".to_string()),
        slug: Set("flexible-project".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        preset: Set(Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        source_type: Set(temps_entities::source_type::SourceType::Git),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    assert_eq!(project.allow_alternate_sources, None, "defaults to off");

    let opted_in = service
        .set_allow_alternate_sources(
            project.id,
            true,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .unwrap();

    assert_eq!(opted_in.allow_alternate_sources, Some(true));
    assert_eq!(
        opted_in.source_type,
        temps_entities::source_type::SourceType::Git,
        "the project must remain git-sourced"
    );
    assert_eq!(opted_in.repo_owner.as_deref(), Some("owner"));
    assert_eq!(opted_in.repo_name.as_deref(), Some("repo"));
    assert_eq!(opted_in.main_branch, "main");

    // And it must be reversible, without disturbing git config either.
    let opted_out = service
        .set_allow_alternate_sources(
            project.id,
            false,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .unwrap();
    assert_eq!(opted_out.allow_alternate_sources, Some(false));
    assert_eq!(
        opted_out.source_type,
        temps_entities::source_type::SourceType::Git
    );
    assert_eq!(opted_out.repo_owner.as_deref(), Some("owner"));
}

/// The console draws a provider logo for each project. Before this, it had
/// nothing authoritative to draw it from and guessed from the clone URL —
/// which reports GitHub for every project whose URL is missing, and for
/// self-hosted instances whose hostname doesn't happen to spell out the
/// vendor. A GitLab-connected project must report GitLab.
#[tokio::test]
async fn connected_projects_report_the_provider_they_are_linked_to() {
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    // Self-hosted GitLab on a hostname that says nothing about the vendor,
    // and a project connected to it that stores no clone URL at all.
    let provider = temps_entities::git_providers::ActiveModel {
        name: Set("Internal Git".to_string()),
        provider_type: Set("gitlab".to_string()),
        base_url: Set(Some("https://code.example.internal".to_string())),
        api_url: Set(None),
        auth_method: Set("pat".to_string()),
        auth_config: Set(serde_json::json!({})),
        webhook_secret: Set(None),
        is_active: Set(true),
        is_default: Set(false),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let connection = temps_entities::git_provider_connections::ActiveModel {
        provider_id: Set(provider.id),
        user_id: Set(None),
        account_name: Set("platform-team".to_string()),
        account_type: Set("Organization".to_string()),
        is_active: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let connected = temps_entities::projects::ActiveModel {
        name: Set("Connected Project".to_string()),
        slug: Set("connected-project".to_string()),
        repo_name: Set("api".to_string()),
        repo_owner: Set("platform-team".to_string()),
        preset: Set(Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        git_url: Set(None),
        git_provider_connection_id: Set(Some(connection.id)),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let standalone = temps_entities::projects::ActiveModel {
        name: Set("Image Project".to_string()),
        slug: Set("image-project".to_string()),
        repo_name: Set("image".to_string()),
        repo_owner: Set("owner".to_string()),
        preset: Set(Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        git_provider_connection_id: Set(None),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let fetched = service.get_project(connected.id).await.unwrap();
    assert_eq!(fetched.git_provider_type.as_deref(), Some("gitlab"));

    let by_slug = service
        .get_project_by_slug("connected-project")
        .await
        .unwrap();
    assert_eq!(by_slug.git_provider_type.as_deref(), Some("gitlab"));

    // A project with no connection has no provider to report — it must stay
    // empty rather than fall back to a guess.
    let unconnected = service.get_project(standalone.id).await.unwrap();
    assert_eq!(unconnected.git_provider_type, None);

    // The dashboard list carries the provider in the same query.
    let (listed, total) = service
        .get_projects_paginated_excluding_search(1, 100, &[], None)
        .await
        .unwrap();
    let matching = |id: i32| listed.iter().filter(move |project| project.id == id);
    let listed_connected = matching(connected.id)
        .next()
        .expect("connected project is listed");
    let listed_standalone = matching(standalone.id)
        .next()
        .expect("standalone project is listed");
    assert_eq!(
        listed_connected.git_provider_type.as_deref(),
        Some("gitlab")
    );
    assert_eq!(listed_standalone.git_provider_type, None);

    // The provider join must not fan a project out into several rows, and
    // must not drift from the count query, which stays join-free.
    assert_eq!(matching(connected.id).count(), 1, "no duplicate rows");
    assert_eq!(
        total,
        listed.len() as i64,
        "count query and page agree once the provider join is in the page query"
    );

    // A write answers with the provider too. A client that trusts its own
    // mutation response would otherwise downgrade a connected project to
    // "no provider" until its next read.
    let after_write = service
        .set_allow_alternate_sources(
            connected.id,
            true,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        after_write.git_provider_type.as_deref(),
        Some("gitlab"),
        "an update response must not drop the connected provider"
    );

    let after_write_unconnected = service
        .set_allow_alternate_sources(
            standalone.id,
            true,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .unwrap();
    assert_eq!(after_write_unconnected.git_provider_type, None);
}

/// The console marks a service that runs a plugin, so it is not taken for an
/// ordinary one. The answer comes with the project in the same query, for a
/// service whose container answered as a plugin and for one set aside for a
/// plugin before its first deployment.
#[tokio::test]
async fn a_service_that_runs_a_plugin_is_marked_as_one() {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let mut ids = Vec::new();
    for slug in ["ordinary", "set-aside", "running", "removed"] {
        let project = temps_entities::projects::ActiveModel {
            name: Set(slug.to_string()),
            slug: Set(slug.to_string()),
            repo_name: Set("image".to_string()),
            repo_owner: Set("owner".to_string()),
            preset: Set(Preset::NextJs),
            main_branch: Set("main".to_string()),
            directory: Set("/".to_string()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        ids.push(project.id);
    }
    let [ordinary, set_aside, running, removed] = ids[..] else {
        panic!("four projects were inserted");
    };

    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO plugin_service_reservations (project_id) VALUES ($1)",
        [set_aside.into()],
    ))
    .await
    .unwrap();
    // Two actors on the running service: the marker must not return it twice.
    for (name, project_id, active) in [
        ("notes", running, true),
        ("notes-again", running, true),
        ("gone", removed, false),
    ] {
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO external_plugin_actors \
             (id, plugin_name, binary_sha256, source_identity, active, isolation, project_id) \
             VALUES (gen_random_uuid(), $1, '', $2, $3, 'service', $4)",
            [
                name.into(),
                format!("service:{name}").into(),
                active.into(),
                project_id.into(),
            ],
        ))
        .await
        .unwrap();
    }

    assert!(!service.get_project(ordinary).await.unwrap().is_plugin);
    assert!(service.get_project(set_aside).await.unwrap().is_plugin);
    assert!(service.get_project(running).await.unwrap().is_plugin);
    assert!(
        !service.get_project(removed).await.unwrap().is_plugin,
        "once the plugin is removed its service is an ordinary one again"
    );
    assert!(
        service
            .get_project_by_slug("running")
            .await
            .unwrap()
            .is_plugin
    );

    let (listed, total) = service
        .get_projects_paginated_excluding_search(1, 100, &[], None)
        .await
        .unwrap();
    let marked: Vec<i32> = listed
        .iter()
        .filter(|project| project.is_plugin)
        .map(|project| project.id)
        .collect();
    assert_eq!(marked.len(), 2, "each plugin service is listed once");
    assert!(marked.contains(&set_aside) && marked.contains(&running));
    assert_eq!(total, listed.len() as i64, "the marker adds no rows");

    // A write answers with the marker too.
    let after_write = service
        .set_allow_alternate_sources(
            running,
            true,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .unwrap();
    assert!(
        after_write.is_plugin,
        "an update response must not turn a plugin's service into an ordinary one"
    );
    let after_write_ordinary = service
        .set_allow_alternate_sources(
            ordinary,
            true,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .unwrap();
    assert!(!after_write_ordinary.is_plugin);
}

#[tokio::test]
async fn test_update_project_emits_event() {
    // Setup test database
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();

    // Create mock queue service
    let mock_queue = Arc::new(MockJobQueue::new());

    // Create project service
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    // Insert a test project
    let project = temps_entities::projects::ActiveModel {
        name: Set("Test Project".to_string()),
        slug: Set("test-project".to_string()),
        repo_name: Set("test-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("test-project".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };

    let inserted_project = project.insert(db.as_ref()).await.unwrap();

    // Update the project
    let update_request = CreateProjectRequest {
        cloudflare_enabled: None,
        delivery_provider: None,
        deployment_api_access: None,
        name: "Updated Test Project".to_string(),
        expected_slug: None,
        repo_name: None,
        repo_owner: None,
        directory: "/".to_string(),
        main_branch: "develop".to_string(),
        preset: Preset::Nixpacks.to_string(),
        preset_config: None,
        environment_variables: None,
        git_url: None,
        git_provider_connection_id: None,
        automatic_deploy: false,
        exposed_port: None,
        cpu_request: None,
        cpu_limit: None,
        memory_request: None,
        memory_limit: None,
        is_public_repo: None,
        storage_service_ids: vec![],
        storage_service_env_aliases: Default::default(),
        storage_service_claim_ids: vec![],
        storage_service_claim_user_id: None,
        source_type: temps_entities::source_type::SourceType::Git,
        template_slug: None,
        hosting: Default::default(),
    };

    let result = project_service
        .update_project(
            inserted_project.id,
            update_request,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await;

    assert!(result.is_ok(), "update_project should succeed");

    // Verify event was emitted
    let jobs = mock_queue.get_jobs().await;
    assert_eq!(jobs.len(), 1, "Should emit exactly one job");

    match &jobs[0] {
        Job::ProjectUpdated(job) => {
            assert_eq!(job.project_id, inserted_project.id);
            assert_eq!(job.project_name, "Updated Test Project");
        }
        _ => panic!("Expected ProjectUpdated job"),
    }
}

/// ADR 066 I10: a Shield mode is stored with the attack-mode column the
/// older consoles read, and a legacy attack-mode write maps onto a mode.
#[tokio::test]
async fn shield_mode_and_legacy_attack_mode_are_written_together() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = temps_entities::projects::ActiveModel {
        name: Set("Shield".to_string()),
        slug: Set("shield-modes".to_string()),
        repo_name: Set("shield-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("shield-dir".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let stored = |id| {
        let db = db.clone();
        async move {
            let row = projects::Entity::find_by_id(id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap();
            (row.shield_mode, row.attack_mode)
        }
    };
    assert_eq!(stored(project.id).await, ("log".to_string(), false));

    for (params, expected) in [
        (
            UpdateProjectSettingsParams {
                shield_mode: Some(temps_shield::ShieldMode::Attack),
                ..Default::default()
            },
            ("attack", true),
        ),
        (
            UpdateProjectSettingsParams {
                shield_mode: Some(temps_shield::ShieldMode::Selective),
                ..Default::default()
            },
            ("selective", false),
        ),
        (
            UpdateProjectSettingsParams {
                attack_mode: Some(true),
                ..Default::default()
            },
            ("attack", true),
        ),
        (
            UpdateProjectSettingsParams {
                attack_mode: Some(false),
                ..Default::default()
            },
            ("log", false),
        ),
    ] {
        let update = project_service
            .update_project_settings(project.id, params)
            .await
            .expect("settings update succeeds");
        assert_eq!(update.project.shield_mode, expected.0);
        assert_eq!(update.project.attack_mode, expected.1);
        assert_eq!(
            stored(project.id).await,
            (expected.0.to_string(), expected.1)
        );
    }
}

/// Renaming must change only the display name — the slug is the routing
/// identifier, and a rename that silently moved a project's URL would break
/// every domain already pointing at it.
#[tokio::test]
async fn test_update_project_settings_renames_without_touching_slug() {
    // create_test_services needs a Docker daemon; skip rather than fail
    // where one isn't available (CLAUDE.md: no #[ignore] on Docker tests).
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let project = temps_entities::projects::ActiveModel {
        name: Set("Old Name".to_string()),
        slug: Set("rename-keeps-slug".to_string()),
        repo_name: Set("rename-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("rename-dir".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };
    let inserted_project = project.insert(db.as_ref()).await.unwrap();

    let updated = project_service
        .update_project_settings(
            inserted_project.id,
            UpdateProjectSettingsParams {
                name: Some("  New Display Name  ".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("rename should succeed");

    // The service reports the transition it actually performed — both ends
    // captured under one lock — so the audit never has to infer it from a
    // racy read-before-write, nor splice two requests' renames together.
    let rename = updated.rename.as_ref().expect("a rename was performed");
    assert_eq!(rename.from, "Old Name");
    assert_eq!(rename.to, "New Display Name");

    let updated = updated.project;

    // Trimmed, persisted, and the slug is exactly as it was.
    assert_eq!(updated.name, "New Display Name");
    assert_eq!(updated.slug, "rename-keeps-slug");

    let reloaded = projects::Entity::find_by_id(inserted_project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project should still exist");
    assert_eq!(reloaded.name, "New Display Name");
    assert_eq!(reloaded.slug, "rename-keeps-slug");
}

/// The rename can also travel inside the git-settings transaction, which is
/// a separate implementation from the tail path above: it mutates a
/// pre-lock ActiveModel and takes the row lock afterwards. Cover it, and
/// assert the accompanying git change commits alongside the rename.
#[tokio::test]
async fn test_update_project_settings_renames_alongside_git_settings() {
    // create_test_services needs a Docker daemon; skip rather than fail
    // where one isn't available (CLAUDE.md: no #[ignore] on Docker tests).
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let project = temps_entities::projects::ActiveModel {
        name: Set("Before Git Rename".to_string()),
        slug: Set("rename-with-git".to_string()),
        repo_name: Set("git-rename-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("git-rename-dir".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };
    let inserted_project = project.insert(db.as_ref()).await.unwrap();

    // `main_branch` makes `needs_git_update` true, routing the rename
    // through the git-settings transaction rather than the tail path.
    let updated = project_service
        .update_project_settings(
            inserted_project.id,
            UpdateProjectSettingsParams {
                name: Some("  After Git Rename  ".to_string()),
                main_branch: Some("develop".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("rename alongside git settings should succeed");

    let rename = updated
        .rename
        .as_ref()
        .expect("the git path must report the rename it performed");
    assert_eq!(rename.from, "Before Git Rename");
    assert_eq!(rename.to, "After Git Rename");
    assert_eq!(updated.project.name, "After Git Rename");

    // Both halves of the transaction committed together.
    let stored = projects::Entity::find_by_id(inserted_project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project should still exist");
    assert_eq!(stored.name, "After Git Rename");
    assert_eq!(stored.main_branch, "develop");
    assert_eq!(stored.slug, "rename-with-git");
}

/// Validation of the accompanying git settings happens before the rename is
/// staged, so a request that renames *and* sends an unusable preset leaves
/// the name untouched. (Failures after the rename is staged are covered by
/// the slug-conflict test, which exercises the rollback itself.)
#[tokio::test]
async fn test_update_project_settings_rename_not_applied_when_preset_is_invalid() {
    // create_test_services needs a Docker daemon; skip rather than fail
    // where one isn't available (CLAUDE.md: no #[ignore] on Docker tests).
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let project = temps_entities::projects::ActiveModel {
        name: Set("Keep This Name".to_string()),
        slug: Set("rename-git-rollback".to_string()),
        repo_name: Set("git-rollback-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("git-rollback-dir".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };
    let inserted_project = project.insert(db.as_ref()).await.unwrap();

    let result = project_service
        .update_project_settings(
            inserted_project.id,
            UpdateProjectSettingsParams {
                name: Some("Renamed Before Failure".to_string()),
                preset: Some("definitely-not-a-real-preset".to_string()),
                ..Default::default()
            },
        )
        .await;

    assert!(
        matches!(result, Err(ProjectError::InvalidInput(_))),
        "an unknown preset should fail validation, not something unrelated"
    );

    let stored = projects::Entity::find_by_id(inserted_project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project should still exist");
    assert_eq!(
        stored.name, "Keep This Name",
        "a request rejected during validation must not have renamed anything"
    );
}

/// Re-submitting the name a project already has performs no write, so the
/// service must report no rename — otherwise the audit records a transition
/// that never happened.
#[tokio::test]
async fn test_update_project_settings_reports_no_rename_for_a_no_op() {
    // create_test_services needs a Docker daemon; skip rather than fail
    // where one isn't available (CLAUDE.md: no #[ignore] on Docker tests).
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let project = temps_entities::projects::ActiveModel {
        name: Set("Unchanged Name".to_string()),
        slug: Set("rename-noop".to_string()),
        repo_name: Set("noop-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("noop-dir".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };
    let inserted_project = project.insert(db.as_ref()).await.unwrap();

    // Whitespace that trims back to the stored name is still a no-op.
    let updated = project_service
        .update_project_settings(
            inserted_project.id,
            UpdateProjectSettingsParams {
                name: Some("  Unchanged Name  ".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("no-op rename should succeed");

    assert!(
        updated.rename.is_none(),
        "a no-op rename must not report a transition"
    );
    assert_eq!(updated.project.name, "Unchanged Name");
}

/// A request that renames *and* fails on something else must not leave the
/// rename behind: the endpoint reporting an error while the project silently
/// kept a new name is exactly the kind of half-applied write a self-hosted
/// operator has no way to diagnose.
#[tokio::test]
async fn test_update_project_settings_rename_does_not_persist_when_slug_conflicts() {
    // create_test_services needs a Docker daemon; skip rather than fail
    // where one isn't available (CLAUDE.md: no #[ignore] on Docker tests).
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    // The project we will try to rename...
    let target = temps_entities::projects::ActiveModel {
        name: Set("Original Name".to_string()),
        slug: Set("rename-rollback-target".to_string()),
        repo_name: Set("rollback-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("rollback-dir".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };
    let target = target.insert(db.as_ref()).await.unwrap();

    // ...and a second project already holding the slug we will collide with.
    let occupier = temps_entities::projects::ActiveModel {
        name: Set("Occupier".to_string()),
        slug: Set("rename-rollback-taken".to_string()),
        repo_name: Set("occupier-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("occupier-dir".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };
    occupier.insert(db.as_ref()).await.unwrap();

    let result = project_service
        .update_project_settings(
            target.id,
            UpdateProjectSettingsParams {
                name: Some("Renamed Before Failure".to_string()),
                slug: Some("rename-rollback-taken".to_string()),
                ..Default::default()
            },
        )
        .await;

    assert!(
        matches!(result, Err(ProjectError::SlugAlreadyExists(_))),
        "conflicting slug should be rejected"
    );

    let reloaded = projects::Entity::find_by_id(target.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project should still exist");
    assert_eq!(
        reloaded.name, "Original Name",
        "rename must not survive a failed request"
    );
    assert_eq!(reloaded.slug, "rename-rollback-target");
}

#[tokio::test]
async fn test_update_project_settings_rejects_blank_and_overlong_names() {
    // create_test_services needs a Docker daemon; skip rather than fail
    // where one isn't available (CLAUDE.md: no #[ignore] on Docker tests).
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let project = temps_entities::projects::ActiveModel {
        name: Set("Keep Me".to_string()),
        slug: Set("rename-validation".to_string()),
        repo_name: Set("rename-validation-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("rename-validation".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };
    let inserted_project = project.insert(db.as_ref()).await.unwrap();

    for candidate in ["   ".to_string(), "x".repeat(101)] {
        let result = project_service
            .update_project_settings(
                inserted_project.id,
                UpdateProjectSettingsParams {
                    name: Some(candidate.clone()),
                    ..Default::default()
                },
            )
            .await;

        assert!(
            matches!(result, Err(ProjectError::InvalidInput(_))),
            "name {:?} should be rejected as invalid input",
            candidate
        );
    }

    // A rejected rename must not have partially applied.
    let reloaded = projects::Entity::find_by_id(inserted_project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project should still exist");
    assert_eq!(reloaded.name, "Keep Me");
}

#[tokio::test]
async fn test_update_project_settings_emits_event() {
    // Setup test database
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();

    // Create mock queue service
    let mock_queue = Arc::new(MockJobQueue::new());

    // Create project service
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    // Insert a test project
    let project = temps_entities::projects::ActiveModel {
        name: Set("Settings Test Project".to_string()),
        slug: Set("settings-test-project".to_string()),
        repo_name: Set("settings-test-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("settings-test-project".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };

    let inserted_project = project.insert(db.as_ref()).await.unwrap();

    // Update project settings
    let result = project_service
        .update_project_settings(
            inserted_project.id,
            UpdateProjectSettingsParams {
                slug: Some("new-slug".to_string()),
                main_branch: Some("develop".to_string()),
                preset: Some(Preset::Nixpacks.to_string()),
                ..Default::default()
            },
        )
        .await;

    assert!(result.is_ok(), "update_project_settings should succeed");

    // Verify event was emitted
    let jobs = mock_queue.get_jobs().await;
    assert_eq!(jobs.len(), 1, "Should emit exactly one job");

    match &jobs[0] {
        Job::ProjectUpdated(job) => {
            assert_eq!(job.project_id, inserted_project.id);
            assert_eq!(job.project_name, "Settings Test Project");
        }
        _ => panic!("Expected ProjectUpdated job"),
    }
}

#[tokio::test]
async fn test_update_project_event_includes_correct_data() {
    // Setup test database
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();

    // Create mock queue service
    let mock_queue = Arc::new(MockJobQueue::new());

    // Create project service
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    // Insert a test project with specific name
    let project = temps_entities::projects::ActiveModel {
        name: Set("Event Data Test".to_string()),
        slug: Set("event-data-test".to_string()),
        repo_name: Set("event-data-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("event-data-test".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };

    let inserted_project = project.insert(db.as_ref()).await.unwrap();
    let project_id = inserted_project.id;

    // Update the project name
    let update_request = CreateProjectRequest {
        cloudflare_enabled: None,
        delivery_provider: None,
        deployment_api_access: None,
        name: "Event Data Test Updated".to_string(),
        expected_slug: None,
        repo_name: None,
        repo_owner: None,
        directory: "/".to_string(),
        main_branch: "main".to_string(),
        preset: Preset::Nixpacks.as_str().to_string(),
        preset_config: None,
        environment_variables: None,
        automatic_deploy: false,
        storage_service_ids: vec![],
        storage_service_env_aliases: Default::default(),
        storage_service_claim_ids: vec![],
        storage_service_claim_user_id: None,
        is_public_repo: None,
        git_url: None,
        git_provider_connection_id: None,
        exposed_port: None,
        cpu_request: None,
        cpu_limit: None,
        memory_request: None,
        memory_limit: None,
        source_type: temps_entities::source_type::SourceType::Git,
        template_slug: None,
        hosting: Default::default(),
    };

    project_service
        .update_project(
            project_id,
            update_request,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .unwrap();

    // Verify the event contains the updated name
    let jobs = mock_queue.get_jobs().await;
    assert_eq!(jobs.len(), 1);

    if let Job::ProjectUpdated(job) = &jobs[0] {
        assert_eq!(job.project_id, project_id);
        assert_eq!(
            job.project_name, "Event Data Test Updated",
            "Event should contain the updated project name"
        );
    } else {
        panic!("Expected ProjectUpdated job");
    }
}

/// Docker is required by `create_test_services` because it constructs an
/// `ExternalServiceManager`. When Docker isn't available locally
/// (CI without docker-in-docker, dev machines without daemon) skip
/// rather than failing — matches the `cargo test` discipline in CLAUDE.md.
/// Pins an assumption the git-settings path depends on: it builds its
/// `ActiveModel` from a project snapshot loaded *before* the transaction's
/// row lock, so if `update()` wrote back every column of that snapshot, an
/// unrelated concurrent change would be silently lost.
///
/// It does not: `Model -> ActiveModel` marks columns `Unchanged`, and
/// `update()` emits a SET clause containing only the columns explicitly
/// `Set`. This test exists because that is a Sea-ORM behaviour rather than
/// something visible in our code — if it ever changed, the git-settings path
/// would start clobbering concurrent writes with no other signal.
#[tokio::test]
async fn test_partial_update_does_not_clobber_concurrent_columns() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();

    let inserted = temps_entities::projects::ActiveModel {
        name: Set("Probe Original".to_string()),
        slug: Set("probe-stale-snapshot".to_string()),
        repo_name: Set("probe-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("probe-dir".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    // A stale snapshot, taken before the "concurrent" write below.
    let stale = projects::Entity::find_by_id(inserted.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();

    // Concurrent, unrelated update: someone else changes attack_mode.
    let mut other: projects::ActiveModel = projects::Entity::find_by_id(inserted.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .into();
    other.attack_mode = Set(true);
    other.update(db.as_ref()).await.unwrap();

    // Now write the stale snapshot back, setting only `directory`.
    let mut from_stale: projects::ActiveModel = stale.into();
    from_stale.directory = Set("probe-dir-changed".to_string());
    from_stale.update(db.as_ref()).await.unwrap();

    let final_row = projects::Entity::find_by_id(inserted.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(final_row.directory, "probe-dir-changed");
    assert!(
        final_row.attack_mode,
        "LOST UPDATE: the stale snapshot clobbered the concurrent attack_mode change"
    );
}

#[tokio::test]
async fn service_template_runtime_update_is_atomic_and_can_clear_resources() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;

    let old_runtime = temps_entities::preset::ImageRuntimeConfig {
        image_ref: "quay.io/keycloak/keycloak:26.7.2".to_string(),
        command: Some(vec!["start".to_string()]),
        health_check_path: Some("/realms/master".to_string()),
    };
    let applied = temps_presets::templates::ServiceTemplateInstance::new(
        temps_presets::templates::SERVICE_TEMPLATE_SCHEMA_VERSION,
        temps_presets::templates::bundled_template_by_slug("keycloak")
            .expect("bundled Keycloak release"),
    );
    let project = projects::ActiveModel {
        name: Set("Template runtime".to_string()),
        slug: Set("template-runtime".to_string()),
        repo_name: Set(String::new()),
        repo_owner: Set(String::new()),
        directory: Set(".".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Dockerfile),
        preset_config: Set(Some(temps_entities::preset::PresetConfig::Dockerfile(
            temps_entities::preset::DockerfileConfig {
                image_runtime: Some(old_runtime.clone()),
                ..Default::default()
            },
        ))),
        deployment_config: Set(Some(temps_entities::deployment_config::DeploymentConfig {
            cpu_request: Some(500_000),
            memory_request: Some(512),
            exposed_port: Some(8080),
            ..Default::default()
        })),
        source_type: Set(temps_entities::source_type::SourceType::DockerImage),
        project_type: Set(ProjectType::Service),
        template_slug: Set(Some(applied.slug.clone())),
        service_template: Set(Some(
            serde_json::to_value(applied).expect("serialize applied service release"),
        )),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    project_service
        .update_service_template_runtime(
            project.id,
            UpdateServiceTemplateRuntimeRequest {
                image_ref: "quay.io/keycloak/keycloak:27.0.0".to_string(),
                command: Vec::new(),
                health_check_path: "/ready".to_string(),
                cpu_request: None,
                cpu_limit: None,
                memory_request: None,
                memory_limit: None,
                exposed_port: None,
            },
            temps_config::CeilingEnforcement::Bypass,
            DeployCaller::Platform,
        )
        .await
        .unwrap();

    let updated = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let Some(temps_entities::preset::PresetConfig::Dockerfile(config)) =
        updated.preset_config.as_ref()
    else {
        panic!("expected Dockerfile config");
    };
    let runtime = config.image_runtime.as_ref().unwrap();
    assert_eq!(runtime.image_ref, "quay.io/keycloak/keycloak:27.0.0");
    assert_eq!(runtime.command, None);
    assert_eq!(runtime.health_check_path.as_deref(), Some("/ready"));
    let deployment_config = updated.deployment_config.as_ref().unwrap();
    assert_eq!(deployment_config.cpu_request, None);
    assert_eq!(deployment_config.memory_request, None);
    assert_eq!(deployment_config.exposed_port, None);

    let invalid = project_service
        .update_service_template_runtime(
            project.id,
            UpdateServiceTemplateRuntimeRequest {
                image_ref: "quay.io/keycloak/keycloak:99.0.0".to_string(),
                command: vec!["start".to_string()],
                health_check_path: "https://attacker.example".to_string(),
                cpu_request: Some(750_000),
                cpu_limit: None,
                memory_request: None,
                memory_limit: None,
                exposed_port: Some(9090),
            },
            temps_config::CeilingEnforcement::Bypass,
            DeployCaller::Platform,
        )
        .await;
    assert!(matches!(invalid, Err(ProjectError::InvalidInput(_))));

    let unchanged = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let Some(temps_entities::preset::PresetConfig::Dockerfile(config)) =
        unchanged.preset_config.as_ref()
    else {
        panic!("expected Dockerfile config");
    };
    assert_eq!(
        config.image_runtime.as_ref().unwrap().image_ref,
        "quay.io/keycloak/keycloak:27.0.0"
    );
    assert_eq!(unchanged.deployment_config.unwrap().exposed_port, None);
}

#[tokio::test]
async fn service_template_upgrade_persists_release_and_preserves_runtime_overrides() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;
    let mut applied = temps_presets::templates::ServiceTemplateInstance::new(
        temps_presets::templates::SERVICE_TEMPLATE_SCHEMA_VERSION,
        temps_presets::templates::bundled_template_by_slug("browserless")
            .expect("bundled Browserless release"),
    );
    applied.template.services[0]
        .env_vars
        .push(temps_presets::templates::EnvVarTemplate {
            name: "OPTIONAL_SETTING".to_string(),
            example: None,
            default: None,
            description: Some("Becomes required and sensitive in the next release".to_string()),
            required: false,
            secret: false,
            default_generator: None,
        });
    let mut request = create_request("Browserless upgrade");
    request.preset = Preset::Dockerfile.to_string();
    request.source_type = temps_entities::source_type::SourceType::DockerImage;
    request.template_slug = Some(applied.slug.clone());
    request.preset_config = Some(
        serde_json::to_value(temps_entities::preset::PresetConfig::Dockerfile(
            temps_entities::preset::DockerfileConfig {
                image_runtime: Some(temps_entities::preset::ImageRuntimeConfig {
                    // User customization: an upgrade must not replace this.
                    image_ref: "registry.example/browserless-custom:7".to_string(),
                    command: applied.template.services[0].command.clone(),
                    health_check_path: applied.template.services[0].health_check_path.clone(),
                }),
                ..Default::default()
            },
        ))
        .expect("Dockerfile config serialization"),
    );
    request.exposed_port = applied.template.services[0].exposed_port;
    request.cpu_request = applied.template.services[0]
        .resources
        .as_ref()
        .and_then(|resources| resources.cpu_request);
    request.cpu_limit = applied.template.services[0]
        .resources
        .as_ref()
        .and_then(|resources| resources.cpu_limit);
    request.memory_request = applied.template.services[0]
        .resources
        .as_ref()
        .and_then(|resources| resources.memory_request);
    request.memory_limit = applied.template.services[0]
        .resources
        .as_ref()
        .and_then(|resources| resources.memory_limit);
    request.environment_variables = Some(vec![
        CreateProjectEnvVar {
            key: "TOKEN".to_string(),
            value: "existing-secret".to_string(),
            is_secret: true,
        },
        CreateProjectEnvVar {
            key: "EXTERNAL".to_string(),
            value: "https://browser.example.test".to_string(),
            is_secret: false,
        },
        CreateProjectEnvVar {
            key: "CONCURRENT".to_string(),
            value: "2".to_string(),
            is_secret: false,
        },
        CreateProjectEnvVar {
            key: "OPTIONAL_SETTING".to_string(),
            value: String::new(),
            is_secret: false,
        },
    ]);

    let created = project_service
        .create_service_project(request, applied.clone())
        .await
        .expect("service project creation");
    assert_eq!(
        created.service_template_image_url,
        applied.template.image_url.clone()
    );
    assert_eq!(
        created.service_template_version.as_deref(),
        Some(applied.version.as_str())
    );
    let stored = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.project_type, ProjectType::Service);
    assert_eq!(
        applied_service_template_from_model(&stored)
            .unwrap()
            .version,
        applied.version
    );

    // A legacy/global fallback can coexist with a production-scoped row.
    // The production row remains authoritative even when empty, and every
    // applicable duplicate must be promoted if the template later marks
    // the key sensitive.
    let encrypted_global = project_service
        .encryption_service
        .encrypt_string("global-readable")
        .expect("encrypt global fallback");
    env_vars::ActiveModel {
        project_id: Set(created.id),
        environment_id: Set(None),
        key: Set("OPTIONAL_SETTING".to_string()),
        value: Set(encrypted_global),
        include_in_preview: Set(false),
        is_encrypted: Set(true),
        is_secret: Set(false),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert global duplicate");
    let production_environment = environments::Entity::find()
        .filter(environments::Column::ProjectId.eq(created.id))
        .filter(environments::Column::IsPreview.eq(false))
        .one(db.as_ref())
        .await
        .expect("query production environment")
        .expect("production environment");
    let mut preview_environment: environments::ActiveModel = production_environment.into();
    preview_environment.id = sea_orm::NotSet;
    preview_environment.name = Set("Preview".to_string());
    preview_environment.slug = Set("preview-secret-promotion".to_string());
    preview_environment.subdomain = Set("preview-secret-promotion".to_string());
    preview_environment.host = Set("preview-secret-promotion.localho.st".to_string());
    preview_environment.branch = Set(Some("preview-secret-promotion".to_string()));
    preview_environment.is_preview = Set(true);
    preview_environment.current_deployment_id = Set(None);
    preview_environment.last_deployment = Set(None);
    let preview_environment = preview_environment
        .insert(db.as_ref())
        .await
        .expect("insert preview environment");
    let encrypted_preview = project_service
        .encryption_service
        .encrypt_string("preview-readable")
        .expect("encrypt preview value");
    env_vars::ActiveModel {
        project_id: Set(created.id),
        environment_id: Set(Some(preview_environment.id)),
        key: Set("OPTIONAL_SETTING".to_string()),
        value: Set(encrypted_preview),
        include_in_preview: Set(true),
        is_encrypted: Set(true),
        is_secret: Set(false),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert preview duplicate");

    let mut target = applied.clone();
    target.version = "1.1.0".to_string();
    target.template.version = target.version.clone();
    target.template.services[0].image = Some(
        "ghcr.io/browserless/chromium@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            .to_string(),
    );
    target.template.services[0].exposed_port = Some(3100);
    target.template.services[0].health_check_path = Some("/ready".to_string());
    target.template.services[0]
        .resources
        .as_mut()
        .unwrap()
        .memory_limit = Some(2_560);
    let promoted_definition = target.template.services[0]
        .env_vars
        .iter_mut()
        .find(|definition| definition.name == "OPTIONAL_SETTING")
        .expect("optional setting definition");
    promoted_definition.required = true;
    promoted_definition.secret = true;

    let missing_value = project_service
        .upgrade_service_template(
            created.id,
            target.clone(),
            Vec::new(),
            temps_config::CeilingEnforcement::Bypass,
            DeployCaller::Platform,
        )
        .await;
    assert!(matches!(missing_value, Err(ProjectError::InvalidInput(_))));

    project_service
        .upgrade_service_template(
            created.id,
            target.clone(),
            vec![CreateProjectEnvVar {
                key: "OPTIONAL_SETTING".to_string(),
                value: "configured-after-upgrade".to_string(),
                is_secret: false,
            }],
            temps_config::CeilingEnforcement::Bypass,
            DeployCaller::Platform,
        )
        .await
        .expect("same-family template upgrade");

    let upgraded = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let snapshot = applied_service_template_from_model(&upgraded).unwrap();
    assert_eq!(snapshot.version, "1.1.0");
    assert_eq!(snapshot, target);
    let Some(temps_entities::preset::PresetConfig::Dockerfile(config)) =
        upgraded.preset_config.as_ref()
    else {
        panic!("expected Dockerfile config");
    };
    let runtime = config.image_runtime.as_ref().unwrap();
    assert_eq!(
        runtime.image_ref, "registry.example/browserless-custom:7",
        "a user-pinned image must survive a catalog default change"
    );
    assert_eq!(runtime.health_check_path.as_deref(), Some("/ready"));
    let deployment = upgraded.deployment_config.unwrap();
    assert_eq!(deployment.exposed_port, Some(3100));
    assert_eq!(deployment.memory_limit, Some(2_560));
    let promoted = env_vars::Entity::find()
        .filter(env_vars::Column::ProjectId.eq(created.id))
        .filter(env_vars::Column::Key.eq("OPTIONAL_SETTING"))
        .all(db.as_ref())
        .await
        .unwrap();
    assert!(
        promoted.len() == 3 && promoted.iter().all(|variable| variable.is_secret),
        "upgrade must protect every project-scoped duplicate"
    );
    let values = promoted
        .iter()
        .map(|variable| {
            project_service
                .encryption_service
                .decrypt_string(&variable.value)
                .expect("decrypt promoted value")
        })
        .collect::<HashSet<_>>();
    assert_eq!(
        values,
        [
            "configured-after-upgrade",
            "global-readable",
            "preview-readable",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );
}

/// An app template with two source-built services and one pinned image.
/// The git host is not GitHub, so creating its services never asks a
/// public API whether `api/` or `web/` exists.
const STACK_APP_TEMPLATE: &str = r#"
version: "3"
templates:
  - slug: stack-app
    name: Stack app
    version: 1.0.0
    kind: app
    git:
      url: https://git.example.test/example/stack-app.git
      ref: v1.0.0
    databases: [postgres]
    services:
      - name: api
        directory: api
        preset: dockerfile
        exposed_port: 8080
        database_bindings:
          postgres:
            DATABASE_URL: POSTGRES_URL
      - name: web
        directory: web
        preset: vite
      - name: cache
        preset: dockerfile
        image: registry.example.test/cache@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
        exposed_port: 6379
"#;

struct DiscardingAudit;

#[async_trait]
impl temps_core::AuditLogger for DiscardingAudit {
    async fn create_audit_log(
        &self,
        _operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Ok(())
    }
}

fn stack_app_template() -> temps_presets::templates::ProjectTemplate {
    temps_presets::templates::TemplatesConfig::from_yaml(STACK_APP_TEMPLATE)
        .expect("the test template parses")
        .templates
        .into_iter()
        .next()
        .expect("the test template is listed")
}

fn stack_app_service_request(
    template: &temps_presets::templates::ProjectTemplate,
    service_name: &str,
    instantiation_id: i32,
) -> crate::template_creation::TemplateServiceRequest {
    let service = template
        .service(service_name)
        .cloned()
        .expect("the template declares the service");
    let release = temps_presets::templates::ServiceTemplateInstance::new(
        temps_presets::templates::SERVICE_TEMPLATE_SCHEMA_VERSION,
        template.clone(),
    )
    .for_service(service_name);
    let repository = (!service.is_image()).then(|| {
        let source = service.source(&template.git);
        crate::template_creation::RepositoryTarget {
            repo_owner: "example".to_string(),
            repo_name: "stack-app".to_string(),
            branch: source.r#ref.clone(),
            git_url: Some(template.git.url.clone()),
            git_provider_connection_id: None,
            is_public: true,
            directory: service.directory.clone().unwrap_or_else(|| ".".to_string()),
            automatic_deploy: false,
        }
    });
    crate::template_creation::TemplateServiceRequest {
        template: template.clone(),
        service,
        release: Some(release),
        project_name: format!("Stack {service_name}"),
        project_slug: format!("stack-{service_name}"),
        provenance: Some(template.slug.clone()),
        variables: Vec::new(),
        variable_templates: Vec::new(),
        storage_service_ids: Vec::new(),
        storage_service_claim_ids: Vec::new(),
        repository,
        git_source: GitSourceGrant::trusted(),
        runtime_overrides: Default::default(),
        defer_initial_deployment: true,
        instantiation_token: Some(temps_entities::projects::instantiation_token(
            instantiation_id,
            service_name,
        )),
        deploy_mode: "public_repo",
        cloudflare_enabled: None,
        delivery_provider: None,
        deployment_api_access: None,
    }
}

/// `projects_service_template_identity` only exists in a real database,
/// and the mock-database tests cannot see it: it once rejected every
/// source-built service of an app, which none of them noticed. This
/// creates all three kinds of service an app can have through the
/// creator the instantiation engine uses.
#[tokio::test]
async fn app_template_services_satisfy_the_service_identity_constraint() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service =
        Arc::new(create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await);
    let server_config = Arc::new(
        temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgresql://test".to_string(),
            None,
            None,
        )
        .unwrap(),
    );
    let creator = crate::template_creation::TemplateServiceCreator {
        project_service: project_service.clone(),
        config_service: Arc::new(temps_config::ConfigService::new(server_config, db.clone())),
        public_hostname_resolver: Arc::new(temps_core::StandardHostnameResolver),
        audit_service: Arc::new(DiscardingAudit),
        telemetry: Arc::new(temps_core::NoopTelemetryReporter),
    };
    let session = SlugClaimSession::admin(&db).await;
    let slug_claim = session.caller();
    let caller = crate::template_creation::TemplateCreationCaller {
        auth: &session.auth,
        slug_claim: &slug_claim,
        ip_address: None,
        user_agent: "test".to_string(),
    };
    let template = stack_app_template();

    let mut stored = std::collections::BTreeMap::new();
    for service_name in ["api", "web", "cache"] {
        let created = creator
            .create(
                stack_app_service_request(&template, service_name, 41),
                &caller,
            )
            .await
            .unwrap_or_else(|problem| {
                panic!("service '{service_name}' must be created: {problem:?}")
            });
        let row = projects::Entity::find_by_id(created.project.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("the created service is stored");
        stored.insert(service_name, (created, row));
    }

    // Source-built: the lifecycle the preset gives them, so the normal
    // build pipeline runs, plus the release and the template it is from.
    let (api, api_row) = &stored["api"];
    assert_eq!(api_row.project_type, ProjectType::Server);
    assert_eq!(
        api_row.source_type,
        temps_entities::source_type::SourceType::Git
    );
    let (_, web_row) = &stored["web"];
    assert_eq!(web_row.project_type, ProjectType::Static);

    // An image-only service is a service project, as before.
    let (_, cache_row) = &stored["cache"];
    assert_eq!(cache_row.project_type, ProjectType::Service);
    assert_eq!(
        cache_row.source_type,
        temps_entities::source_type::SourceType::DockerImage
    );

    for (service_name, (created, row)) in &stored {
        assert_eq!(row.template_slug.as_deref(), Some("stack-app"));
        assert_eq!(
            row.instantiation_token.as_deref(),
            Some(temps_entities::projects::instantiation_token(41, service_name).as_str()),
            "'{service_name}' is sealed with the final token"
        );
        let snapshot = serde_json::from_value::<temps_presets::templates::ServiceTemplateInstance>(
            row.service_template
                .clone()
                .unwrap_or_else(|| panic!("'{service_name}' keeps its release")),
        )
        .expect("the stored release decodes");
        snapshot.validate().expect("the stored release is valid");
        assert_eq!(snapshot.service.as_deref(), Some(*service_name));
        assert_eq!(
            snapshot.spec().map(|spec| spec.name.as_str()),
            Some(*service_name)
        );
        assert_eq!(
            created.project.service_template_version.as_deref(),
            Some("1.0.0")
        );
        let environments = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(row.id))
            .count(db.as_ref())
            .await
            .unwrap();
        assert!(environments > 0, "'{service_name}' has its environment");
    }

    // What the deployment environment reads back: the source-built
    // backend still carries its managed-database bindings.
    let api_release = serde_json::from_value::<temps_presets::templates::ServiceTemplateInstance>(
        api_row.service_template.clone().expect("api release"),
    )
    .unwrap();
    assert_eq!(
        api_release
            .spec()
            .and_then(|spec| spec.database_bindings.get("postgres"))
            .and_then(|bindings| bindings.get("DATABASE_URL"))
            .map(String::as_str),
        Some("POSTGRES_URL")
    );
    assert_eq!(api.project.project_type, "server");

    // Upgrades are for image releases only: a source-built service
    // reports that plainly instead of failing a constraint.
    let error = project_service
        .get_applied_service_template(api_row.id)
        .await
        .expect_err("a source-built service has no upgradeable release");
    assert!(
        matches!(&error, ProjectError::InvalidInput(message)
            if message.contains(&api_row.id.to_string())),
        "{error:?}"
    );
    assert!(project_service
        .get_applied_service_template(cache_row.id)
        .await
        .is_ok());
}

/// Provenance is what lets a project carry a release without being a
/// service project, so a release with none must never reach the table.
#[tokio::test]
async fn a_release_without_template_provenance_is_refused_before_it_is_stored() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let template = stack_app_template();
    let release = temps_presets::templates::ServiceTemplateInstance::new(
        temps_presets::templates::SERVICE_TEMPLATE_SCHEMA_VERSION,
        template,
    )
    .for_service("api");
    let mut request = create_request("Provenance missing");
    request.preset = "dockerfile".to_string();
    request.template_slug = None;

    let result = project_service
        .create_template_service_as(
            request,
            Some(release),
            &SlugClaimCaller::project_writer(),
            true,
            None,
            GitSourceGrant::trusted(),
        )
        .await;
    assert!(
        matches!(result, Err(ProjectError::InvalidInput(_))),
        "a release needs its template slug"
    );
    assert_eq!(
        projects::Entity::find().count(db.as_ref()).await.unwrap(),
        0,
        "nothing was inserted"
    );
}

/// A one-service app cannot be moved onto a release with several
/// services: only the first service's runtime would be applied while the
/// whole snapshot was persisted.
#[tokio::test]
async fn service_template_upgrade_rejects_a_multi_service_target() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;
    let applied = temps_presets::templates::ServiceTemplateInstance::new(
        temps_presets::templates::SERVICE_TEMPLATE_SCHEMA_VERSION,
        temps_presets::templates::bundled_template_by_slug("browserless")
            .expect("bundled Browserless release"),
    );
    let mut request = create_request("Single service upgrade");
    request.preset = Preset::Dockerfile.to_string();
    request.source_type = temps_entities::source_type::SourceType::DockerImage;
    request.template_slug = Some(applied.slug.clone());
    request.preset_config = Some(
        serde_json::to_value(temps_entities::preset::PresetConfig::Dockerfile(
            temps_entities::preset::DockerfileConfig {
                image_runtime: Some(temps_entities::preset::ImageRuntimeConfig {
                    image_ref: applied.template.services[0]
                        .image
                        .clone()
                        .unwrap_or_default(),
                    command: applied.template.services[0].command.clone(),
                    health_check_path: applied.template.services[0].health_check_path.clone(),
                }),
                ..Default::default()
            },
        ))
        .expect("Dockerfile config serialization"),
    );
    request.exposed_port = applied.template.services[0].exposed_port;
    request.environment_variables = Some(vec![
        CreateProjectEnvVar {
            key: "TOKEN".to_string(),
            value: "existing-secret".to_string(),
            is_secret: true,
        },
        CreateProjectEnvVar {
            key: "EXTERNAL".to_string(),
            value: "https://browser.example.test".to_string(),
            is_secret: false,
        },
    ]);
    let created = project_service
        .create_service_project(request, applied.clone())
        .await
        .expect("service project creation");

    let mut target = applied.clone();
    target.version = "1.1.0".to_string();
    target.template.version = target.version.clone();
    let mut worker = target.template.services[0].clone();
    worker.name = "worker".to_string();
    target.template.services.push(worker);
    assert!(target.template.is_multi_service());

    let refused = project_service
        .upgrade_service_template(
            created.id,
            target,
            Vec::new(),
            temps_config::CeilingEnforcement::Bypass,
            DeployCaller::Platform,
        )
        .await;
    match refused {
        Err(ProjectError::SingleServiceUpgradeToMultiService {
            project_id,
            template_slug,
            target_version,
            service_count,
        }) => {
            assert_eq!(project_id, created.id);
            assert_eq!(template_slug, applied.slug);
            assert_eq!(target_version, "1.1.0");
            assert_eq!(service_count, 2);
        }
        Err(other) => panic!("expected SingleServiceUpgradeToMultiService, got {other:?}"),
        Ok(_) => panic!("a multi-service target must be refused"),
    }

    // Nothing was persisted: the project still carries the applied release.
    let stored = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        applied_service_template_from_model(&stored)
            .unwrap()
            .version,
        applied.version
    );
}

// ── ADR 045: claiming a slug the host grants the Docker socket to ────
//
// The rule itself, against an explicit grant. `ProjectService` answers
// from a snapshot of the process grant, which is a `OnceLock` frozen at
// first use and therefore not settable from a parallel test — the same
// reason `docker_socket_bind_for` is a free function in the deployer.
mod reserved_slug {
    use super::*;
    use temps_core::docker_socket_grant::DockerSocketGrant;

    fn guard(granted: &str, slug: &str, authority: SlugClaimAuthority) -> Result<(), ProjectError> {
        guard_change(granted, slug, authority, ReservedSlugChange::Claim)
    }

    fn guard_change(
        granted: &str,
        slug: &str,
        authority: SlugClaimAuthority,
        change: ReservedSlugChange,
    ) -> Result<(), ProjectError> {
        ProjectService::guard_reserved_slug_against(
            &DockerSocketGrant::parse(Some(granted)),
            slug,
            authority,
            None,
            change,
        )
    }

    #[test]
    fn a_project_writer_cannot_claim_a_granted_slug() {
        let error = guard(
            "node-daemon",
            "node-daemon",
            SlugClaimAuthority::ProjectWriter,
        )
        .expect_err("a non-admin claim on host root must be refused");
        match error {
            ProjectError::DockerSocketSlugReserved {
                ref slug,
                change: ReservedSlugChange::Claim,
            } => {
                assert_eq!(slug, "node-daemon");
                // The operator reading the 403 has nobody to ask: it must
                // name the ADR, the variable and who may do it.
                let rendered = error.to_string();
                assert!(rendered.contains("ADR 045"), "{rendered}");
                assert!(
                    rendered.contains("TEMPS_DOCKER_SOCKET_PROJECTS"),
                    "{rendered}"
                );
            }
            other => panic!("expected DockerSocketSlugReserved, got {other:?}"),
        }
    }

    #[test]
    fn an_instance_admin_may_claim_a_granted_slug() {
        // Whoever can set the variable on the host is the same person who
        // is allowed to point a project at it.
        guard(
            "node-daemon",
            "node-daemon",
            SlugClaimAuthority::InstanceAdmin,
        )
        .expect("an admin may claim a granted slug");
    }

    #[test]
    fn an_unrelated_slug_is_unaffected_for_anyone() {
        guard("node-daemon", "my-app", SlugClaimAuthority::ProjectWriter)
            .expect("ordinary project creation is untouched");
        // Exact match, same as the bind: a near miss is not reserved
        // *and* would not be granted, so the two cannot disagree.
        guard(
            "node-daemon",
            "node-daemon-2",
            SlugClaimAuthority::ProjectWriter,
        )
        .expect("a near miss is not the granted slug");
    }

    #[test]
    fn nothing_is_reserved_when_this_host_grants_nothing() {
        // The state of every install that never set the variable.
        ProjectService::guard_reserved_slug_against(
            &DockerSocketGrant::default(),
            "node-daemon",
            SlugClaimAuthority::ProjectWriter,
            None,
            ReservedSlugChange::Claim,
        )
        .expect("an empty grant reserves nothing");
    }

    #[test]
    fn giving_up_a_granted_slug_is_admin_only_too() {
        // The symmetric half: guarding only the claim would leave
        // "rename it away, then create your own project with it" open to
        // any project writer, which is the same host-root outcome by two
        // requests instead of one.
        let error = guard_change(
            "node-daemon",
            "node-daemon",
            SlugClaimAuthority::ProjectWriter,
            ReservedSlugChange::Release,
        )
        .expect_err("a non-admin must not rename a granted project away");
        match error {
            ProjectError::DockerSocketSlugReserved {
                ref slug,
                change: ReservedSlugChange::Release,
            } => {
                assert_eq!(slug, "node-daemon");
                // The two refusals must not read alike: this one is about
                // losing access, not gaining it.
                let rendered = error.to_string();
                assert!(
                    rendered.contains("Renaming this project away"),
                    "{rendered}"
                );
                assert!(rendered.contains("revoke"), "{rendered}");
                assert!(rendered.contains("instance admin"), "{rendered}");
            }
            other => panic!("expected a Release refusal, got {other:?}"),
        }

        guard_change(
            "node-daemon",
            "node-daemon",
            SlugClaimAuthority::InstanceAdmin,
            ReservedSlugChange::Release,
        )
        .expect("an admin may rename a granted project away");

        // A project that never held a granted slug can be renamed freely.
        guard_change(
            "node-daemon",
            "my-app",
            SlugClaimAuthority::ProjectWriter,
            ReservedSlugChange::Release,
        )
        .expect("an ungranted slug is not reserved in either direction");
    }

    #[test]
    fn authority_defaults_to_the_fail_closed_answer() {
        // A caller that never thought about this must not be able to
        // claim host root by omission.
        assert_eq!(
            SlugClaimAuthority::default(),
            SlugClaimAuthority::ProjectWriter
        );
        assert!(!SlugClaimAuthority::default().may_claim_reserved_slug());
        assert!(SlugClaimAuthority::from_instance_admin(true).may_claim_reserved_slug());
        assert!(!SlugClaimAuthority::from_instance_admin(false).may_claim_reserved_slug());
    }
}

// ── ADR 045: writes that decide what a granted project runs ──────────
//
// The two-step version of the deploy attack: a project writer does not
// deploy anything, they change the input a later deployment executes as
// host root. Same injected-grant treatment as `reserved_slug` above, for
// the same reason.
mod granted_project_write {
    use super::*;
    use temps_core::docker_socket_grant::DockerSocketGrant;

    fn guard(granted: &str, slug: &str, caller: DeployCaller) -> Result<(), ProjectError> {
        ProjectService::guard_granted_project_write_against(
            &DockerSocketGrant::parse(Some(granted)),
            slug,
            "the runtime image and command",
            caller,
        )
    }

    /// The planted-payload path: `Role::User` holds `ProjectsWrite`, and
    /// the command it persists becomes the default for the *next*
    /// deployment — including one an admin starts.
    #[test]
    fn a_project_writer_cannot_change_what_a_granted_project_runs() {
        let error = guard("node-daemon", "node-daemon", DeployCaller::ProjectWriter)
            .expect_err("a non-admin must not decide what runs as host root");
        match error {
            ProjectError::DockerSocketWriteRequiresAdmin {
                ref slug,
                ref field,
            } => {
                assert_eq!(slug, "node-daemon");
                assert_eq!(field, "the runtime image and command");
                // The operator reading the 403 is alone: it has to name
                // the ADR, the variable, and which field was refused.
                let rendered = error.to_string();
                assert!(rendered.contains("ADR 045"), "{rendered}");
                assert!(
                    rendered.contains("TEMPS_DOCKER_SOCKET_PROJECTS"),
                    "{rendered}"
                );
                assert!(
                    rendered.contains("the runtime image and command"),
                    "{rendered}"
                );
            }
            other => panic!("expected DockerSocketWriteRequiresAdmin, got {other:?}"),
        }
    }

    #[test]
    fn an_instance_admin_may_change_it() {
        guard("node-daemon", "node-daemon", DeployCaller::InstanceAdmin)
            .expect("an admin may change what a granted project runs");
    }

    #[test]
    fn every_other_project_is_untouched() {
        for caller in [
            DeployCaller::ProjectWriter,
            DeployCaller::InstanceAdmin,
            DeployCaller::Platform,
        ] {
            guard("node-daemon", "my-app", caller)
                .expect("an undeclared project is untouched by ADR 045");
            // Exact match, same as the bind: a near miss is neither
            // declared nor granted, so the two cannot disagree.
            guard("node-daemon", "node-daemon-2", caller)
                .expect("a near miss is not the declared slug");
            ProjectService::guard_granted_project_write_against(
                &DockerSocketGrant::default(),
                "node-daemon",
                "the source repository",
                caller,
            )
            .expect("an install that never set the variable declares nothing");
        }
    }
}

/// What the acting user has done about MFA — the whole input to the
/// step-up policy (ADR 045).
#[derive(Clone, Copy)]
enum MfaState {
    /// No factor enrolled. `DefaultSensitiveActionAuthorizer` has nothing
    /// to re-verify and allows the action through without a challenge —
    /// deliberate, and documented in the ADR.
    NotEnrolled,
    /// Enrolled, but the session has not verified recently (or ever).
    EnrolledStale,
    /// Enrolled and verified inside the step-up window.
    EnrolledVerified,
}

static NEXT_SLUG_CLAIM_USER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// A signed-in caller for the reserved-slug guard: their session, and the
/// real step-up policy evaluated against the same database the session
/// lives in.
///
/// Built through [`SlugClaimCaller::from_request`], exactly as the
/// handlers build it, so a test cannot assert an authority the request
/// itself would not have carried.
struct SlugClaimSession {
    auth: temps_auth::AuthContext,
    authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
}

impl SlugClaimSession {
    async fn create(
        db: &Arc<temps_database::DbConnection>,
        role: temps_auth::Role,
        mfa: MfaState,
    ) -> Self {
        let seq = NEXT_SLUG_CLAIM_USER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let user = temps_entities::users::ActiveModel {
            name: Set(format!("Slug Claimant {seq}")),
            email: Set(format!("slug-claimant-{seq}@example.com")),
            mfa_enabled: Set(!matches!(mfa, MfaState::NotEnrolled)),
            mfa_secret: Set(match mfa {
                MfaState::NotEnrolled => None,
                _ => Some("TOTPSECRET".to_string()),
            }),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("the acting user is inserted");
        let session = temps_entities::sessions::ActiveModel {
            user_id: Set(user.id),
            session_token: Set(format!("slug-claim-session-{seq}")),
            expires_at: Set(chrono::Utc::now() + chrono::Duration::hours(1)),
            mfa_pending: Set(false),
            step_up_expires_at: Set(match mfa {
                MfaState::EnrolledVerified => {
                    Some(chrono::Utc::now() + chrono::Duration::minutes(5))
                }
                _ => None,
            }),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("the acting session is inserted");
        Self {
            auth: temps_auth::AuthContext::new_persisted_session(user, role, session.id),
            authorizer: Arc::new(temps_auth::DefaultSensitiveActionAuthorizer::new(
                db.clone(),
            )),
        }
    }

    /// An instance admin who never enrolled MFA — the shape most existing
    /// ADR 045 tests need, and the documented pass-through case.
    async fn admin(db: &Arc<temps_database::DbConnection>) -> Self {
        Self::create(db, temps_auth::Role::Admin, MfaState::NotEnrolled).await
    }

    /// An ordinary project writer, MFA enrolled and *not* stepped up, so
    /// a test can prove the 403 comes out before step-up is consulted.
    async fn project_writer(db: &Arc<temps_database::DbConnection>) -> Self {
        Self::create(db, temps_auth::Role::User, MfaState::EnrolledStale).await
    }

    fn caller(&self) -> SlugClaimCaller<'_> {
        SlugClaimCaller::from_request(&self.auth, self.authorizer.as_ref())
    }
}

/// A non-admin creating a project whose slug this host grants the Docker
/// socket to is refused — including when the slug is only *derived* from
/// the display name, which is how the claim would be made in practice.
#[tokio::test]
async fn create_project_refuses_a_non_admin_claim_on_a_granted_slug() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let writer = SlugClaimSession::project_writer(&db).await;

    // `Project`/`ProjectSettingsUpdate` are not `Debug`, so the error is
    // taken by match rather than `expect_err`.
    let error = match project_service
        .create_project_as(create_request("Node Daemon"), &writer.caller())
        .await
    {
        Ok(project) => panic!("a project writer claimed a granted slug: {}", project.slug),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ProjectError::DockerSocketSlugReserved {
            ref slug,
            change: ReservedSlugChange::Claim,
        } if slug == "node-daemon"
    ));

    // Nothing was written: the guard runs before the insert.
    let existing = projects::Entity::find()
        .filter(projects::Column::Slug.eq("node-daemon"))
        .one(db.as_ref())
        .await
        .unwrap();
    assert!(existing.is_none(), "no project row may be created");
}

#[tokio::test]
async fn create_project_allows_an_instance_admin_to_claim_a_granted_slug() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let admin = SlugClaimSession::admin(&db).await;

    let project = project_service
        .create_project_as(create_request("Node Daemon"), &admin.caller())
        .await
        .expect("an admin may create the granted project");
    assert_eq!(project.slug, "node-daemon");
}

#[tokio::test]
async fn update_project_settings_refuses_a_non_admin_rename_onto_a_granted_slug() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let writer = SlugClaimSession::project_writer(&db).await;
    let admin = SlugClaimSession::admin(&db).await;

    let project = temps_entities::projects::ActiveModel {
        name: Set("Ordinary App".to_string()),
        slug: Set("ordinary-app".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let error = match project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                slug: Some("node-daemon".to_string()),
                ..Default::default()
            },
            &writer.caller(),
            GitSourceGrant::trusted(),
        )
        .await
    {
        Ok(_) => panic!("a project writer renamed a project onto a granted slug"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ProjectError::DockerSocketSlugReserved {
            ref slug,
            change: ReservedSlugChange::Claim,
        } if slug == "node-daemon"
    ));

    let reloaded = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project still exists");
    assert_eq!(reloaded.slug, "ordinary-app", "the rename must not persist");

    // The same rename from an admin goes through.
    project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                slug: Some("node-daemon".to_string()),
                ..Default::default()
            },
            &admin.caller(),
            GitSourceGrant::trusted(),
        )
        .await
        .expect("an admin may claim the granted slug");
}

/// ADR 045, the git-push path: the slug guard and the deploy guard both
/// leave this open. A project writer who cannot rename the project and
/// cannot deploy it can still repoint its repository and push — and the
/// resulting build+deploy arrives from a provider webhook with no
/// authenticated principal, so there is nothing for the deploy guard to
/// refuse and no HTTP deploy request is ever made.
#[tokio::test]
async fn update_project_settings_refuses_a_non_admin_repo_change_on_a_granted_project() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let writer = SlugClaimSession::project_writer(&db).await;

    let project = temps_entities::projects::ActiveModel {
        name: Set("Node Daemon".to_string()),
        slug: Set("node-daemon".to_string()),
        repo_name: Set("node-daemon".to_string()),
        repo_owner: Set("operator".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let error = match project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                repo_owner: Some("attacker".to_string()),
                repo_name: Some("payload".to_string()),
                ..Default::default()
            },
            &writer.caller(),
            GitSourceGrant::trusted(),
        )
        .await
    {
        Ok(_) => panic!("a project writer repointed a granted project's repository"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ProjectError::DockerSocketWriteRequiresAdmin { ref slug, .. } if slug == "node-daemon"
    ));

    // Nothing was written: the guard runs before the first of this
    // endpoint's several independent writes.
    let reloaded = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project still exists");
    assert_eq!(reloaded.repo_owner, "operator");
    assert_eq!(reloaded.repo_name, "node-daemon");

    // A project no host declares is untouched — the ordinary case, and
    // the only one on an install that never set the variable.
    let ordinary = temps_entities::projects::ActiveModel {
        name: Set("Ordinary App".to_string()),
        slug: Set("ordinary-app".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    project_service
        .update_project_settings_as(
            ordinary.id,
            UpdateProjectSettingsParams {
                main_branch: Some("release".to_string()),
                ..Default::default()
            },
            &writer.caller(),
            GitSourceGrant::trusted(),
        )
        .await
        .expect("an undeclared project's source is writable by any project writer");
}

/// `git_provider_connection_id` alone, with owner/name/branch untouched.
/// `DownloadRepoJob` resolves the clone host from the *connection*, not
/// from a stored URL, so repointing only the connection is the same
/// escalation as the repo-owner/repo-name case above through a field the
/// guard's predicate previously missed.
#[tokio::test]
async fn update_project_settings_refuses_a_non_admin_connection_change_on_a_granted_project() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let writer = SlugClaimSession::project_writer(&db).await;

    // Two real connections on the same provider -- the escalation is
    // repointing *which one* the project trusts, not whether the target
    // id exists, so both ends of the move must resolve.
    let provider = temps_entities::git_providers::ActiveModel {
        name: Set("Operator Git".to_string()),
        provider_type: Set("gitea".to_string()),
        base_url: Set(Some("https://git.example.internal".to_string())),
        api_url: Set(None),
        auth_method: Set("pat".to_string()),
        auth_config: Set(serde_json::json!({})),
        webhook_secret: Set(None),
        is_active: Set(true),
        is_default: Set(false),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let operator_connection = temps_entities::git_provider_connections::ActiveModel {
        provider_id: Set(provider.id),
        user_id: Set(None),
        account_name: Set("operator".to_string()),
        account_type: Set("Organization".to_string()),
        is_active: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let attacker_connection = temps_entities::git_provider_connections::ActiveModel {
        provider_id: Set(provider.id),
        user_id: Set(None),
        account_name: Set("attacker".to_string()),
        account_type: Set("User".to_string()),
        is_active: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let project = temps_entities::projects::ActiveModel {
        name: Set("Node Daemon".to_string()),
        slug: Set("node-daemon".to_string()),
        repo_name: Set("node-daemon".to_string()),
        repo_owner: Set("operator".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        git_provider_connection_id: Set(Some(operator_connection.id)),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let error = match project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                git_provider_connection_id: Some(attacker_connection.id),
                ..Default::default()
            },
            &writer.caller(),
            GitSourceGrant::trusted(),
        )
        .await
    {
        Ok(_) => panic!("a project writer repointed a granted project's git connection"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ProjectError::DockerSocketWriteRequiresAdmin { ref slug, .. } if slug == "node-daemon"
    ));

    let reloaded = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project still exists");
    assert_eq!(
        reloaded.git_provider_connection_id,
        Some(operator_connection.id)
    );

    // An instance admin may still repoint it.
    let admin = SlugClaimSession::admin(&db).await;
    project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                git_provider_connection_id: Some(attacker_connection.id),
                ..Default::default()
            },
            &admin.caller(),
            GitSourceGrant::trusted(),
        )
        .await
        .expect("an instance admin may repoint a granted project's git connection");
}

/// `enable_preview_environments` was missing from the guard predicate:
/// once on, any push to an untracked branch gets a preview environment
/// auto-created and deployed as `DeployCaller::Platform`, which neither
/// the deploy gate nor the exec gate refuses.
#[tokio::test]
async fn update_project_settings_refuses_a_non_admin_enabling_preview_environments_on_a_granted_project(
) {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let writer = SlugClaimSession::project_writer(&db).await;

    let project = temps_entities::projects::ActiveModel {
        name: Set("Node Daemon".to_string()),
        slug: Set("node-daemon".to_string()),
        repo_name: Set("node-daemon".to_string()),
        repo_owner: Set("operator".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let error = match project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                enable_preview_environments: Some(true),
                ..Default::default()
            },
            &writer.caller(),
            GitSourceGrant::trusted(),
        )
        .await
    {
        Ok(_) => panic!("a project writer enabled preview environments on a granted project"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ProjectError::DockerSocketWriteRequiresAdmin { ref slug, .. } if slug == "node-daemon"
    ));

    let admin = SlugClaimSession::admin(&db).await;
    project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                enable_preview_environments: Some(true),
                ..Default::default()
            },
            &admin.caller(),
            GitSourceGrant::trusted(),
        )
        .await
        .expect("an instance admin may enable preview environments on a granted project");
}

/// ADR 045: `update_project` took no `caller` at all until this test —
/// it unconditionally rewrites the same source-definition fields
/// `update_project_settings_as` gates, through a sibling handler that
/// bypassed the guard entirely.
#[tokio::test]
async fn update_project_refuses_a_non_admin_on_a_granted_project() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));

    let project = temps_entities::projects::ActiveModel {
        name: Set("Node Daemon".to_string()),
        slug: Set("node-daemon".to_string()),
        repo_name: Set("node-daemon".to_string()),
        repo_owner: Set("operator".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let mut attacker_request = create_request("Node Daemon");
    attacker_request.repo_owner = Some("attacker".to_string());
    attacker_request.repo_name = Some("payload".to_string());

    let error = match project_service
        .update_project(
            project.id,
            attacker_request,
            temps_core::docker_socket_grant::DeployCaller::ProjectWriter,
        )
        .await
    {
        Ok(_) => panic!("a project writer repointed a granted project's repository"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ProjectError::DockerSocketWriteRequiresAdmin { ref slug, .. } if slug == "node-daemon"
    ));

    let reloaded = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project still exists");
    assert_eq!(reloaded.repo_owner, "operator");
    assert_eq!(reloaded.repo_name, "node-daemon");

    // An instance admin may still update it.
    let mut admin_request = create_request("Node Daemon");
    admin_request.repo_owner = Some("attacker".to_string());
    admin_request.repo_name = Some("payload".to_string());
    project_service
        .update_project(
            project.id,
            admin_request,
            temps_core::docker_socket_grant::DeployCaller::InstanceAdmin,
        )
        .await
        .expect("an instance admin may update a granted project");
}

/// A new environment is a new push-deploy target bound to whatever
/// branch the request names, and inherits the project's
/// `automatic_deploy` — reachable by `EnvironmentsCreate`
/// (`Role::User`) with no ADR-045 check until this test.
#[tokio::test]
async fn update_automatic_deploy_refuses_a_non_admin_on_a_granted_project() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));

    let project = temps_entities::projects::ActiveModel {
        name: Set("Node Daemon".to_string()),
        slug: Set("node-daemon".to_string()),
        repo_name: Set("node-daemon".to_string()),
        repo_owner: Set("operator".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let error = match project_service
        .update_automatic_deploy(
            project.id,
            true,
            temps_core::docker_socket_grant::DeployCaller::ProjectWriter,
        )
        .await
    {
        Ok(_) => panic!("a project writer armed auto-deploy on a granted project"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ProjectError::DockerSocketWriteRequiresAdmin { ref slug, .. } if slug == "node-daemon"
    ));

    project_service
        .update_automatic_deploy(
            project.id,
            true,
            temps_core::docker_socket_grant::DeployCaller::InstanceAdmin,
        )
        .await
        .expect("an instance admin may arm auto-deploy on a granted project");
}

/// The symmetric case: renaming a project *away* from a granted slug is
/// admin-only too. It revokes that project's host Docker access on every
/// host, and frees the slug for the next project created — so allowing it
/// would let any project writer reach host root in two requests.
#[tokio::test]
async fn update_project_settings_refuses_a_non_admin_rename_away_from_a_granted_slug() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let writer = SlugClaimSession::project_writer(&db).await;
    let admin = SlugClaimSession::admin(&db).await;

    let project = temps_entities::projects::ActiveModel {
        name: Set("Node Daemon".to_string()),
        slug: Set("node-daemon".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let error = match project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                slug: Some("something-else".to_string()),
                ..Default::default()
            },
            &writer.caller(),
            GitSourceGrant::trusted(),
        )
        .await
    {
        Ok(_) => panic!("a project writer renamed a granted project away from its slug"),
        Err(error) => error,
    };
    assert!(
        matches!(
            error,
            ProjectError::DockerSocketSlugReserved {
                ref slug,
                change: ReservedSlugChange::Release,
            } if slug == "node-daemon"
        ),
        "the refusal must name the slug being given up, not the new one: {error}"
    );

    let reloaded = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project still exists");
    assert_eq!(reloaded.slug, "node-daemon", "the rename must not persist");

    // The same rename from an admin goes through.
    let updated = project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                slug: Some("something-else".to_string()),
                ..Default::default()
            },
            &admin.caller(),
            GitSourceGrant::trusted(),
        )
        .await
        .expect("an admin may rename a granted project away");
    assert_eq!(updated.project.slug, "something-else");
}

/// Only a slug *change* is gated. An existing granted project must keep
/// working through ordinary settings saves by anyone who can write it —
/// including one that re-sends its current (granted) slug unchanged.
#[tokio::test]
async fn update_project_settings_leaves_an_already_granted_project_alone() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let writer = SlugClaimSession::project_writer(&db).await;

    let project = temps_entities::projects::ActiveModel {
        name: Set("Node Daemon".to_string()),
        slug: Set("node-daemon".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    // No slug in the request at all.
    project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                name: Some("Node Daemon v2".to_string()),
                ..Default::default()
            },
            &writer.caller(),
            GitSourceGrant::trusted(),
        )
        .await
        .expect("an unrelated settings change is not a claim");

    // The current slug, re-sent unchanged (what a settings form posts).
    let updated = project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                slug: Some("node-daemon".to_string()),
                ..Default::default()
            },
            &writer.caller(),
            GitSourceGrant::trusted(),
        )
        .await
        .expect("re-sending the existing slug is not a claim");
    assert_eq!(updated.project.slug, "node-daemon");
}

/// The capability query asks Postgres which nodes advertise the slug,
/// rather than loading the fleet and filtering in Rust. Exercised against
/// a real database because the whole point of the change is the SQL — a
/// mock would assert the shape of a query nobody ran.
#[tokio::test]
async fn docker_socket_capability_matches_advertised_slugs_in_the_database() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));

    let insert_node = |name: &'static str, capacity: serde_json::Value| {
        let db = db.clone();
        async move {
            temps_entities::nodes::ActiveModel {
                name: Set(name.to_string()),
                token_hash: Set(format!("hash-{name}")),
                address: Set(format!("https://{name}.invalid:3100")),
                private_address: Set("10.100.0.2".to_string()),
                role: Set("worker".to_string()),
                status: Set("active".to_string()),
                labels: Set(serde_json::json!({})),
                capacity: Set(capacity),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("the node is inserted");
        }
    };

    insert_node(
        "worker-b",
        serde_json::json!({ "docker_socket_projects": ["node-daemon"] }),
    )
    .await;
    insert_node(
        "worker-a",
        serde_json::json!({ "docker_socket_projects": ["other-thing", "node-daemon"] }),
    )
    .await;
    // Near miss, wrong key, malformed value and no capacity at all: every
    // one of these must fail closed rather than widen the grant.
    insert_node(
        "worker-c",
        serde_json::json!({ "docker_socket_projects": ["node-daemon-2"] }),
    )
    .await;
    insert_node(
        "worker-d",
        serde_json::json!({ "docker_socket_projects": "node-daemon" }),
    )
    .await;
    insert_node("worker-e", serde_json::json!({ "cpu_cores": 4 })).await;

    let capability = project_service
        .docker_socket_capability("node-daemon")
        .await
        .expect("the capability is computed");
    assert!(capability.granted, "the control plane declares this slug");
    assert_eq!(
        capability.nodes,
        vec![
            // This control plane grants it too, by declaring it.
            "control-plane".to_string(),
            "worker-a".to_string(),
            "worker-b".to_string()
        ],
        "only exact advertisements count, ordered by name"
    );

    // A slug this control plane never declared is not granted, whatever
    // any node advertises — the declare/provide split of ADR 045.
    let undeclared = project_service
        .docker_socket_capability("other-thing")
        .await
        .expect("the capability is computed");
    assert!(!undeclared.granted);
}

// ── ADR 045: MFA step-up on top of the instance-admin check ─────────
//
// The admin check answers "may this principal move host root between
// projects". These answer "and is this really them, right now". The order
// is load-bearing and is asserted explicitly below.

/// A granted project, so both directions of the guard have something to
/// bite on.
async fn insert_granted_project(
    db: &Arc<temps_database::DbConnection>,
) -> temps_entities::projects::Model {
    temps_entities::projects::ActiveModel {
        name: Set("Node Daemon".to_string()),
        slug: Set("node-daemon".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("the granted project is inserted")
}

/// The 428 body the console's step-up dialog reads. Asserted here rather
/// than trusted, because `ProjectError::SlugClaimStepUpRequired` passes
/// the `Problem` through verbatim — if the contract ever changed, this is
/// where it must fail.
fn assert_step_up_challenge(error: &ProjectError, expected_action: &str) {
    let ProjectError::SlugClaimStepUpRequired { problem } = error else {
        panic!("expected a step-up challenge, got {error:?}");
    };
    assert_eq!(
        problem.status_code,
        axum::http::StatusCode::PRECONDITION_REQUIRED
    );
    assert_eq!(
        problem.body.get("error_code").and_then(|v| v.as_str()),
        Some("STEP_UP_REQUIRED")
    );
    assert_eq!(
        problem.body.get("action").and_then(|v| v.as_str()),
        Some(expected_action),
        "the challenge must name the exact action, not a shared one"
    );
}

/// An MFA-enrolled admin whose session has not verified recently is
/// challenged for the claim, and nothing is written until they do.
#[tokio::test]
async fn claiming_a_granted_slug_challenges_an_mfa_enrolled_admin() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let stale =
        SlugClaimSession::create(&db, temps_auth::Role::Admin, MfaState::EnrolledStale).await;

    let error = match project_service
        .create_project_as(create_request("Node Daemon"), &stale.caller())
        .await
    {
        Ok(project) => panic!(
            "an admin claimed host root without recent verification: {}",
            project.slug
        ),
        Err(error) => error,
    };
    assert_step_up_challenge(&error, "claim_docker_socket_slug");

    // The challenge is a refusal, not a warning: the project must not
    // exist yet.
    assert!(
        projects::Entity::find()
            .filter(projects::Column::Slug.eq("node-daemon"))
            .one(db.as_ref())
            .await
            .unwrap()
            .is_none(),
        "a challenged claim must not create the project"
    );

    // Same admin, same authority — only the verification is new.
    let verified =
        SlugClaimSession::create(&db, temps_auth::Role::Admin, MfaState::EnrolledVerified).await;
    let project = project_service
        .create_project_as(create_request("Node Daemon"), &verified.caller())
        .await
        .expect("a verified admin may claim the granted slug");
    assert_eq!(project.slug, "node-daemon");
}

/// Giving the slug up is a separate action with its own name, so an
/// operator reading the audit trail can tell a grant from a revocation.
#[tokio::test]
async fn releasing_a_granted_slug_challenges_with_its_own_action_name() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let project = insert_granted_project(&db).await;
    let stale =
        SlugClaimSession::create(&db, temps_auth::Role::Admin, MfaState::EnrolledStale).await;

    let error = match project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                slug: Some("something-else".to_string()),
                ..Default::default()
            },
            &stale.caller(),
            GitSourceGrant::trusted(),
        )
        .await
    {
        Ok(_) => panic!("an admin revoked host Docker access without recent verification"),
        Err(error) => error,
    };
    // The claim half of the rename passes first (`something-else` is not
    // reserved), so the challenge that surfaces is the release.
    assert_step_up_challenge(&error, "release_docker_socket_slug");

    let reloaded = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project still exists");
    assert_eq!(
        reloaded.slug, "node-daemon",
        "a challenged release must not persist"
    );

    let verified =
        SlugClaimSession::create(&db, temps_auth::Role::Admin, MfaState::EnrolledVerified).await;
    let updated = project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                slug: Some("something-else".to_string()),
                ..Default::default()
            },
            &verified.caller(),
            GitSourceGrant::trusted(),
        )
        .await
        .expect("a verified admin may release the granted slug");
    assert_eq!(updated.project.slug, "something-else");
}

/// An admin who never enrolled MFA is allowed through with no challenge.
///
/// Asserted rather than left implicit, because it is a deliberate policy
/// choice of `DefaultSensitiveActionAuthorizer` (there is no second factor
/// to re-verify, and denying would lock the only admin out of their own
/// instance), not an oversight in this guard. An operator who wants the
/// stronger rule enrolls MFA — or registers an authorizer that denies
/// unenrolled principals. See ADR 045.
#[tokio::test]
async fn an_admin_without_mfa_is_allowed_through_without_a_challenge() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let unenrolled =
        SlugClaimSession::create(&db, temps_auth::Role::Admin, MfaState::NotEnrolled).await;

    let project = project_service
        .create_project_as(create_request("Node Daemon"), &unenrolled.caller())
        .await
        .expect("an admin with no enrolled factor is not challenged");
    assert_eq!(project.slug, "node-daemon");
}

/// Order matters: a project writer is refused by the authority check,
/// *before* step-up is considered. They must get the 403 that explains the
/// rule, never an MFA prompt for an operation they still could not perform
/// after satisfying it.
#[tokio::test]
async fn a_non_admin_is_refused_before_step_up_is_considered() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    // MFA enrolled and stale: this session *would* be challenged if the
    // guard ever reached step-up for it.
    let writer =
        SlugClaimSession::create(&db, temps_auth::Role::User, MfaState::EnrolledStale).await;

    let error = match project_service
        .create_project_as(create_request("Node Daemon"), &writer.caller())
        .await
    {
        Ok(project) => panic!("a project writer claimed a granted slug: {}", project.slug),
        Err(error) => error,
    };
    assert!(
        matches!(
            error,
            ProjectError::DockerSocketSlugReserved {
                change: ReservedSlugChange::Claim,
                ..
            }
        ),
        "a non-admin must be refused outright, not challenged: {error:?}"
    );
}

/// The challenge is scoped to reserved slugs. Every other project an
/// MFA-enrolled admin creates or renames goes through untouched — this is
/// the regression that would turn one operator control into friction on
/// every project in the console.
#[tokio::test]
async fn an_unreserved_slug_never_challenges_anyone() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let stale =
        SlugClaimSession::create(&db, temps_auth::Role::Admin, MfaState::EnrolledStale).await;

    let project = project_service
        .create_project_as(create_request("Ordinary App"), &stale.caller())
        .await
        .expect("an ordinary project is not a sensitive action");
    assert_eq!(project.slug, "ordinary-app");

    let updated = project_service
        .update_project_settings_as(
            project.id,
            UpdateProjectSettingsParams {
                slug: Some("still-ordinary".to_string()),
                ..Default::default()
            },
            &stale.caller(),
            GitSourceGrant::trusted(),
        )
        .await
        .expect("renaming between two unreserved slugs is not a sensitive action");
    assert_eq!(updated.project.slug, "still-ordinary");
}

/// [`ProjectService::preflight_guard_reserved_slug`] exists so a caller
/// with an irreversible side effect (a template fork's upstream repo
/// creation) between planning a slug and creating the project can fail
/// fast, before that side effect runs. It must therefore apply the exact
/// same authority check as the creation-time guard it stands in front
/// of: a project writer preflighting a granted slug is refused outright,
/// with no MFA prompt, identically to `create_project_as`.
#[tokio::test]
async fn preflight_guard_reserved_slug_refuses_a_non_admin() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let writer =
        SlugClaimSession::create(&db, temps_auth::Role::User, MfaState::EnrolledStale).await;

    let error = project_service
        .preflight_guard_reserved_slug("node-daemon", &writer.caller())
        .await
        .expect_err("a project writer must not pass the preflight for a granted slug");
    assert!(
        matches!(
            error,
            ProjectError::DockerSocketSlugReserved {
                change: ReservedSlugChange::Claim,
                ..
            }
        ),
        "a non-admin must be refused outright, not challenged: {error:?}"
    );
}

/// The preflight is a sensitive action too: an admin whose MFA is
/// enrolled but stale gets the same 428 step-up challenge the
/// creation-time guard would give, so the console can prompt for
/// re-verification before the caller does anything irreversible.
#[tokio::test]
async fn preflight_guard_reserved_slug_challenges_stale_mfa() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let stale =
        SlugClaimSession::create(&db, temps_auth::Role::Admin, MfaState::EnrolledStale).await;

    let error = project_service
        .preflight_guard_reserved_slug("node-daemon", &stale.caller())
        .await
        .expect_err("stale MFA must be challenged before an irreversible side effect");
    assert_step_up_challenge(&error, "claim_docker_socket_slug");
}

/// The success path: a recently-verified admin passes the preflight for
/// the exact slug they plan to create, clearing the way for the
/// irreversible side effect (e.g. the template fork's repository push)
/// to run before the authoritative creation-time guard is reached.
#[tokio::test]
async fn preflight_guard_reserved_slug_allows_a_verified_admin() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let verified =
        SlugClaimSession::create(&db, temps_auth::Role::Admin, MfaState::EnrolledVerified).await;

    project_service
        .preflight_guard_reserved_slug("node-daemon", &verified.caller())
        .await
        .expect("a recently-verified admin may preflight a granted slug");
}

/// The preflight is scoped to reserved slugs, exactly like the
/// creation-time guard: an ordinary slug never challenges anyone, so a
/// template fork onto a non-granted name sees no MFA friction.
#[tokio::test]
async fn preflight_guard_reserved_slug_ignores_an_unreserved_slug() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let writer =
        SlugClaimSession::create(&db, temps_auth::Role::User, MfaState::EnrolledStale).await;

    project_service
        .preflight_guard_reserved_slug("ordinary-app", &writer.caller())
        .await
        .expect("an unreserved slug is not a sensitive action for anyone");
}

pub(super) fn create_request(name: &str) -> CreateProjectRequest {
    CreateProjectRequest {
        cloudflare_enabled: None,
        delivery_provider: None,
        deployment_api_access: None,
        name: name.to_string(),
        expected_slug: None,
        repo_name: Some("repo".to_string()),
        repo_owner: Some("owner".to_string()),
        directory: "/".to_string(),
        main_branch: "main".to_string(),
        preset: Preset::Nixpacks.to_string(),
        preset_config: None,
        environment_variables: None,
        git_url: None,
        git_provider_connection_id: None,
        automatic_deploy: false,
        exposed_port: None,
        cpu_request: None,
        cpu_limit: None,
        memory_request: None,
        memory_limit: None,
        is_public_repo: None,
        storage_service_ids: vec![],
        storage_service_env_aliases: Default::default(),
        storage_service_claim_ids: vec![],
        storage_service_claim_user_id: None,
        source_type: temps_entities::source_type::SourceType::Git,
        template_slug: None,
        hosting: Default::default(),
    }
}

pub(super) fn project_for_hosting_lock_test(slug: &str) -> projects::Model {
    serde_json::from_value(serde_json::json!({
        "id": 10, "name": "My project", "slug": slug,
        "repo_name": "repo", "repo_owner": "owner", "directory": "/",
        "main_branch": "main", "preset": "nixpacks", "pull_only_root_directory": false,
        "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now(),
        "is_deleted": false, "is_public_repo": false, "attack_mode": false, "shield_mode": "log", "ai_write_actions_enabled": false,
        "error_source_context_enabled": false, "vulnerability_scanning_enabled": false,
        "enable_preview_environments": false, "preview_envs_on_demand": false,
        "preview_envs_idle_timeout_seconds": 300, "preview_envs_wake_timeout_seconds": 30,
        "source_type": temps_entities::source_type::SourceType::External,
        "project_type": ProjectType::Server, "cross_project_trace_sharing": true,
        "cloud_telemetry_fidelity": "metered", "cloud_telemetry_attribute_allowlist": [],
        "cloud_telemetry_write_mode": "local", "cloud_analytics_write_mode": "local",
        "hosting": "hosted"
    }))
    .expect("valid project fixture")
}

#[tokio::test]
async fn health_probe_updates_require_admin_on_socket_granted_projects() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    for (slug, caller, allowed) in [
        ("node-daemon", DeployCaller::ProjectWriter, false),
        ("node-daemon", DeployCaller::InstanceAdmin, true),
        ("ordinary-app", DeployCaller::ProjectWriter, true),
    ] {
        let project = project_for_hosting_lock_test(slug);
        let mut updated = project.clone();
        let health = temps_core::repo_config::HealthCheckConfig {
            probe_type: Some("exec".into()),
            command: vec!["check-worker".into()],
            ..Default::default()
        };
        updated.deployment_config = Some(temps_entities::deployment_config::DeploymentConfig {
            health: Some(health.clone()),
            ..Default::default()
        });
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![project], vec![updated]])
                .into_connection(),
        );
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
            .await
            .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
                Some("node-daemon"),
            ));
        let request = serde_json::from_value(serde_json::json!({"health": health})).unwrap();
        let result = service
            .update_project_deployment_config(
                10,
                request,
                temps_config::CeilingEnforcement::Bypass,
                caller,
            )
            .await;
        if allowed {
            assert_eq!(
                result.unwrap().deployment_config.unwrap().health,
                Some(health)
            );
        } else {
            assert!(matches!(
                result,
                Err(ProjectError::DockerSocketWriteRequiresAdmin { .. })
            ));
        }
    }
}

/// A delete fences the project (`is_deleted`) before tearing it down, and every
/// read answers as if it were already gone. The project count and the
/// first-deploy signal on the dashboard must agree with the list.
#[tokio::test]
async fn project_counts_leave_out_a_project_fenced_for_deletion() {
    use sea_orm::{DatabaseBackend, MockDatabase, Value};
    let count = |n: i64| std::collections::BTreeMap::from([("num_items", Value::BigInt(Some(n)))]);
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![count(3)]])
            .append_query_results([vec![count(3)]])
            .append_query_results([Vec::<std::collections::BTreeMap<&str, Value>>::new()])
            .into_connection(),
    );
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    assert_eq!(service.get_total_projects().await.unwrap(), 3);
    let stats = service.get_project_statistics_excluding(&[]).await.unwrap();
    assert_eq!(stats.total_count, 3);
    assert!(!stats.has_completed_deployment);
    drop(service);
    let db = Arc::try_unwrap(db).expect("the service was dropped");
    let statements: Vec<String> = db
        .into_transaction_log()
        .iter()
        .flat_map(|t| {
            t.statements()
                .iter()
                .map(|s| s.sql.clone())
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(statements.len(), 3, "{statements:#?}");
    for sql in &statements {
        assert!(
            sql.contains("\"is_deleted\" = $"),
            "a read counted projects fenced for deletion: {sql}"
        );
    }
}

/// #1806: the stop timeout is saved through the deployment-config API like
/// the startup timeout, and refused outside 1-3600 seconds.
#[tokio::test]
async fn stop_timeout_is_saved_and_validated() {
    use sea_orm::{DatabaseBackend, MockDatabase};

    let project = project_for_hosting_lock_test("drains-slowly");
    let mut updated = project.clone();
    updated.deployment_config = Some(temps_entities::deployment_config::DeploymentConfig {
        stop_timeout_seconds: Some(120),
        ..Default::default()
    });
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![project.clone()], vec![updated]])
            .into_connection(),
    );
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let request = serde_json::from_value(serde_json::json!({"stopTimeoutSeconds": 120})).unwrap();
    let saved = service
        .update_project_deployment_config(
            10,
            request,
            temps_config::CeilingEnforcement::Bypass,
            DeployCaller::ProjectWriter,
        )
        .await
        .expect("an in-range stop timeout is saved");
    assert_eq!(
        saved.deployment_config.unwrap().stop_timeout_seconds,
        Some(120)
    );
    // The UPDATE itself carries the value, not only the mock's canned reply.
    drop(service);
    let log = format!(
        "{:?}",
        Arc::try_unwrap(db)
            .expect("the service was dropped")
            .into_transaction_log()
    );
    assert!(log.contains(r#"stopTimeoutSeconds": Number(120)"#), "{log}");

    for bad in [0, 3601] {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // Read, then re-read under the row lock, before validating.
                .append_query_results([vec![project.clone()], vec![project.clone()]])
                .into_connection(),
        );
        let service = create_test_services(db, Arc::new(MockJobQueue::new())).await;
        let request =
            serde_json::from_value(serde_json::json!({"stopTimeoutSeconds": bad})).unwrap();
        let result = service
            .update_project_deployment_config(
                10,
                request,
                temps_config::CeilingEnforcement::Bypass,
                DeployCaller::ProjectWriter,
            )
            .await;
        match result {
            Err(ProjectError::InvalidInput(message)) => {
                assert!(
                    message.contains(&format!("Stop timeout {bad}")),
                    "{message}"
                );
            }
            Err(other) => panic!("expected InvalidInput, got {other:?}"),
            Ok(_) => panic!("an out-of-range stop timeout {bad} was saved"),
        }
    }
}

#[tokio::test]
async fn git_settings_merge_startup_overrides_from_locked_row() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_entities::preset::{ContainerRuntimeOverrides, DockerfileConfig, PresetConfig};
    for preset in [None, Some("dockerfile".to_string())] {
        let mut stale = project_for_hosting_lock_test("startup-test");
        stale.source_type = temps_entities::source_type::SourceType::Git;
        stale.directory = ".".into();
        stale.preset = Preset::Dockerfile;
        stale.preset_config = Some(PresetConfig::Dockerfile(DockerfileConfig::default()));
        let mut current = stale.clone();
        current.preset_config = Some(PresetConfig::Dockerfile(DockerfileConfig {
            runtime: ContainerRuntimeOverrides {
                command: Some(vec!["concurrent-command".into()]),
                entrypoint: Some(vec!["concurrent-entrypoint".into()]),
            },
            ..Default::default()
        }));
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![stale], vec![current.clone()], vec![current]])
                .into_connection(),
        );
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        service
            .update_git_settings(
                10,
                None,
                "main".into(),
                "owner".into(),
                "repo".into(),
                preset,
                ".".into(),
                Some(serde_json::json!({"target": "production"})),
                None,
                None,
                None,
                DeployCaller::Platform,
            )
            .await
            .unwrap();
        drop(service);
        let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
        let writes = transactions
            .iter()
            .map(|txn| format!("{txn:?}"))
            .filter(|txn| txn.contains("UPDATE"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            writes.contains("concurrent-command"),
            "stale command overwrote locked value: {writes}"
        );
        assert!(
            writes.contains("concurrent-entrypoint"),
            "stale entrypoint overwrote locked value: {writes}"
        );
        assert!(
            writes.contains("production"),
            "incoming patch was not applied: {writes}"
        );
        assert!(
            writes.contains("FOR UPDATE"),
            "merge and write must hold the row lock: {writes}"
        );
    }
}

#[tokio::test]
async fn git_settings_reject_concurrent_conversion_to_service() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let mut stale = project_for_hosting_lock_test("startup-test");
    stale.source_type = temps_entities::source_type::SourceType::Git;
    stale.directory = ".".into();
    let mut current = stale.clone();
    current.project_type = ProjectType::Service;
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![stale], vec![current]])
            .into_connection(),
    );
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let error = service
        .update_git_settings(
            10,
            None,
            "main".into(),
            "owner".into(),
            "repo".into(),
            Some("dockerfile".into()),
            ".".into(),
            None,
            None,
            None,
            None,
            DeployCaller::Platform,
        )
        .await
        .err()
        .expect("a concurrent service conversion must prevent the Git write");
    assert!(
        matches!(error, ProjectError::InvalidInput(message) if message.contains("service project"))
    );
}

#[tokio::test]
async fn hosting_mutations_authorize_the_locked_project_slug() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    for mutation in 0..7 {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![project_for_hosting_lock_test("ordinary-app")]])
                .append_query_results(vec![vec![project_for_hosting_lock_test("node-daemon")]])
                .into_connection(),
        );
        let queue = Arc::new(MockJobQueue::new());
        let service = create_test_services(db.clone(), queue.clone())
            .await
            .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
                Some("node-daemon"),
            ));
        let error = match mutation {
            0..=4 => {
                let mut params = UpdateProjectSettingsParams::default();
                match mutation {
                    0 => params.slug = Some("renamed-app".into()),
                    1 => params.git_provider_connection_id = Some(0),
                    2 => params.enable_preview_environments = Some(true),
                    3 => params.main_branch = Some("release".into()),
                    _ => params.preset = Some("nixpacks".into()),
                }
                service
                    .update_project_settings_as(
                        10,
                        params,
                        &SlugClaimCaller::project_writer(),
                        GitSourceGrant::trusted(),
                    )
                    .await
                    .err()
            }
            5 => service
                .set_source_type(
                    10,
                    temps_entities::source_type::SourceType::DockerImage,
                    DeployCaller::default(),
                )
                .await
                .err(),
            _ => service
                .update_git_settings(
                    10,
                    None,
                    "main".into(),
                    "owner".into(),
                    "repo".into(),
                    None,
                    "/".into(),
                    None,
                    None,
                    None,
                    None,
                    DeployCaller::default(),
                )
                .await
                .err(),
        }
        .expect("a writer cannot mutate a project now holding host Docker access");
        if mutation == 0 {
            assert!(matches!(
                error,
                ProjectError::DockerSocketSlugReserved {
                    change: ReservedSlugChange::Release,
                    ..
                }
            ));
        } else {
            assert!(
                matches!(error, ProjectError::DockerSocketWriteRequiresAdmin { .. }),
                "mutation {mutation}: {error}"
            );
        }
        assert!(queue.get_jobs().await.is_empty());
        drop(service);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("only test owns db")
                .into_transaction_log()
        );
        assert!(
            log.contains("FOR UPDATE"),
            "authorization must check the locked project: {log}"
        );
        assert!(
            !log.contains("UPDATE ") && !log.contains("environment_domains"),
            "authorization failure must precede any write: {log}"
        );
    }
}

#[tokio::test]
async fn external_hosting_activation_rolls_back_domains_and_source_on_failure() {
    if !temps_test_utils::docker_available().await {
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let queue = Arc::new(MockJobQueue::new());
    let service = create_test_services(db.clone(), queue.clone()).await;
    let mut request = create_request("External rollback");
    request.source_type = temps_entities::source_type::SourceType::External;
    request.repo_name = None;
    request.repo_owner = None;
    request.preset.clear();
    let project = service.create_project(request).await.unwrap();
    let staging = service
        .environment_service
        .create_new_environment(project.id, "staging".into(), "develop".into(), None)
        .await
        .unwrap();
    service
        .environment_service
        .update_environment_subdomain(project.id, staging.id, "fail-managed-staging".into())
        .await
        .unwrap();
    db.execute(Statement::from_string(sea_orm::DatabaseBackend::Postgres,
        "ALTER TABLE environment_domains ADD CONSTRAINT fail_managed_domain CHECK (domain <> 'fail-managed-staging')".to_owned()))
        .await.unwrap();
    let error = service
        .set_source_type(
            project.id,
            temps_entities::source_type::SourceType::DockerImage,
            DeployCaller::default(),
        )
        .await
        .err()
        .expect("failed managed domain registration must abort hosting activation");
    assert!(
        matches!(&error, ProjectError::DatabaseError { reason } if reason.contains(&format!("project {}", project.id)) && reason.contains(&format!("environment {}", staging.id)))
    );
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.source_type,
        temps_entities::source_type::SourceType::External
    );
    for env in service
        .environment_service
        .get_environments(project.id)
        .await
        .unwrap()
    {
        assert_eq!(
            temps_entities::environment_domains::Entity::find()
                .filter(temps_entities::environment_domains::Column::EnvironmentId.eq(env.id))
                .count(db.as_ref())
                .await
                .unwrap(),
            0,
            "even the earlier environment's domain rolls back"
        );
    }
    assert!(!queue
        .get_jobs()
        .await
        .iter()
        .any(|job| matches!(job, Job::EnvironmentCreated(_))));
}

#[tokio::test]
async fn external_project_creates_telemetry_environment_and_can_enable_hosting() {
    if !temps_test_utils::docker_available().await {
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let queue = Arc::new(MockJobQueue::new());
    let mut service = create_test_services(db.clone(), queue.clone()).await;
    service.environment_service = Arc::new(
        temps_environments::EnvironmentService::new(db.clone(), service.config_service.clone())
            .with_queue_service(queue.clone()),
    );
    let external_request = || {
        let mut request = create_request("External app");
        request.source_type = temps_entities::source_type::SourceType::External;
        request.repo_name = None;
        request.repo_owner = None;
        request.preset.clear();
        request
    };
    let project = service.create_project(external_request()).await.unwrap();
    assert_eq!(
        project.source_type,
        temps_entities::source_type::SourceType::External
    );
    assert!(project.preset.is_none());
    let envs = environments::Entity::find()
        .filter(environments::Column::ProjectId.eq(project.id))
        .all(db.as_ref())
        .await
        .unwrap();
    assert_eq!(envs.len(), 1);
    assert!(envs[0].current_deployment_id.is_none());
    assert_eq!(
        temps_entities::environment_domains::Entity::find()
            .filter(temps_entities::environment_domains::Column::EnvironmentId.eq(envs[0].id))
            .count(db.as_ref())
            .await
            .unwrap(),
        0
    );
    assert!(!queue
        .get_jobs()
        .await
        .iter()
        .any(|job| matches!(job, Job::EnvironmentCreated(_) | Job::GitPushEvent(_))));
    assert!(matches!(
        service
            .set_source_type(
                project.id,
                temps_entities::source_type::SourceType::External,
                DeployCaller::default()
            )
            .await,
        Err(ProjectError::InvalidInput(_))
    ));
    let staging = service
        .environment_service
        .create_new_environment(project.id, "staging".into(), "develop".into(), None)
        .await
        .unwrap();
    let preview = service
        .environment_service
        .create_environment(
            project.id,
            "preview".into(),
            None,
            None,
            None,
            None,
            "feature".into(),
        )
        .await
        .unwrap();
    let custom = temps_entities::environment_domains::ActiveModel {
        environment_id: Set(staging.id),
        domain: Set("custom.example.com".into()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    service
        .environment_service
        .update_environment_subdomain(project.id, staging.id, "external-staging".into())
        .await
        .unwrap();
    service
        .update_project_settings(
            project.id,
            UpdateProjectSettingsParams {
                slug: Some("external-renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // All three restoration APIs must remove legacy managed rows without
    // reintroducing an endpoint or an automatic health-check job.
    for restore_path in 0..3 {
        let env_id = if restore_path == 0 {
            staging.id
        } else {
            preview.id
        };
        let env = environments::Entity::find_by_id(env_id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        temps_entities::environment_domains::ActiveModel {
            environment_id: Set(env.id),
            domain: Set(env.subdomain.clone()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        service
            .environment_service
            .delete_environment(project.id, env.id)
            .await
            .unwrap();
        let restored = match restore_path {
            0 => service
                .environment_service
                .create_new_environment(project.id, "staging".into(), "develop".into(), None)
                .await
                .unwrap(),
            1 => service
                .environment_service
                .create_environment(
                    project.id,
                    "preview".into(),
                    None,
                    None,
                    None,
                    None,
                    "feature".into(),
                )
                .await
                .unwrap(),
            _ => service
                .environment_service
                .get_or_create_environment_for_branch(project.id, "feature")
                .await
                .unwrap(),
        };
        assert_eq!(restored.id, env.id);
        assert!(restored.deleted_at.is_none());
        assert_eq!(
            temps_entities::environment_domains::Entity::find()
                .filter(temps_entities::environment_domains::Column::EnvironmentId.eq(env.id))
                .filter(temps_entities::environment_domains::Column::Domain.eq(&env.subdomain))
                .count(db.as_ref())
                .await
                .unwrap(),
            0
        );
    }
    let custom_after = temps_entities::environment_domains::Entity::find_by_id(custom.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(custom_after.domain, "custom.example.com");
    assert!(!queue
        .get_jobs()
        .await
        .iter()
        .any(|job| matches!(job, Job::EnvironmentCreated(_))));
    // Simulate duplicate rows left by earlier versions of External creation.
    let production = environments::Entity::find_by_id(envs[0].id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    for _ in 0..2 {
        temps_entities::environment_domains::ActiveModel {
            environment_id: Set(production.id),
            domain: Set(production.subdomain.clone()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
    }
    let mut git_request = external_request();
    git_request.name = "External to git".to_string();
    let git_project = service.create_project(git_request).await.unwrap();
    let git_environment = environments::Entity::find()
        .filter(environments::Column::ProjectId.eq(git_project.id))
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let git_custom = temps_entities::environment_domains::ActiveModel {
        environment_id: Set(git_environment.id),
        domain: Set("git-custom.example.com".into()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    temps_entities::environment_domains::ActiveModel {
        environment_id: Set(git_environment.id),
        domain: Set(git_environment.subdomain.clone()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let git_hosted = service
        .update_git_settings(
            git_project.id,
            None,
            "release".to_string(),
            "example".to_string(),
            "app".to_string(),
            Some("nextjs".to_string()),
            "/".to_string(),
            None,
            Some("https://github.com/example/app.git".to_string()),
            Some(true),
            None,
            DeployCaller::default(),
        )
        .await
        .unwrap();
    assert_eq!(git_hosted.id, git_project.id);
    assert_eq!(
        git_hosted.source_type,
        temps_entities::source_type::SourceType::Git
    );
    let preserved = environments::Entity::find_by_id(git_environment.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(preserved.project_id, git_project.id);
    assert_eq!(preserved.branch.as_deref(), Some("release"));
    assert!(
        temps_entities::environment_domains::Entity::find_by_id(git_custom.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        temps_entities::environment_domains::Entity::find()
            .filter(
                temps_entities::environment_domains::Column::EnvironmentId.eq(git_environment.id)
            )
            .count(db.as_ref())
            .await
            .unwrap(),
        2
    );
    let mut request = external_request();
    request.repo_owner = Some("owner".to_string());
    assert!(matches!(
        service.create_project(request).await,
        Err(ProjectError::InvalidInput(_))
    ));
    let hosted = service
        .set_source_type(
            project.id,
            temps_entities::source_type::SourceType::DockerImage,
            DeployCaller::default(),
        )
        .await
        .unwrap();
    assert_eq!(hosted.id, project.id);
    for env_id in [production.id, staging.id, preview.id] {
        let env = environments::Entity::find_by_id(env_id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            temps_entities::environment_domains::Entity::find()
                .filter(temps_entities::environment_domains::Column::EnvironmentId.eq(env_id))
                .filter(temps_entities::environment_domains::Column::Domain.eq(&env.subdomain))
                .count(db.as_ref())
                .await
                .unwrap(),
            1,
            "one managed row per active environment"
        );
    }
    let monitored_envs = || async {
        queue.get_jobs().await.iter().filter(|job| matches!(job, Job::EnvironmentCreated(created) if created.project_id == project.id)).count()
    };
    assert_eq!(monitored_envs().await, 3);
    service
        .set_source_type(
            project.id,
            temps_entities::source_type::SourceType::DockerImage,
            DeployCaller::default(),
        )
        .await
        .unwrap();
    let txn = db.begin().await.unwrap();
    service
        .activate_hosting_domains(&txn, project.id)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    assert_eq!(
        monitored_envs().await,
        3,
        "repeated activation does not enqueue duplicate monitors"
    );
    assert!(
        temps_entities::environment_domains::Entity::find_by_id(custom.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        temps_entities::environment_domains::Entity::find()
            .filter(temps_entities::environment_domains::Column::EnvironmentId.eq(envs[0].id))
            .count(db.as_ref())
            .await
            .unwrap(),
        1
    );
    assert!(matches!(
        service
            .set_source_type(
                project.id,
                temps_entities::source_type::SourceType::External,
                DeployCaller::default()
            )
            .await,
        Err(ProjectError::InvalidInput(_))
    ));
    assert!(matches!(
        service
            .set_source_type(
                -1,
                temps_entities::source_type::SourceType::DockerImage,
                DeployCaller::default()
            )
            .await,
        Err(ProjectError::NotFound(_))
    ));
}

#[test]
fn curated_template_resources_override_project_defaults() {
    let mut request = create_request("Keycloak");
    request.exposed_port = Some(8080);
    request.cpu_request = Some(500_000);
    request.cpu_limit = Some(1_000_000);
    request.memory_request = Some(512);
    request.memory_limit = Some(1_536);

    let config = initial_deployment_config(&request);

    assert_eq!(config.exposed_port, Some(8080));
    assert_eq!(config.cpu_request, Some(500_000));
    assert_eq!(config.cpu_limit, Some(1_000_000));
    assert_eq!(config.memory_request, Some(512));
    assert_eq!(config.memory_limit, Some(1_536));
}

async fn insert_search_test_project(
    db: &temps_database::DbConnection,
    name: &str,
    slug: &str,
) -> temps_entities::projects::Model {
    temps_entities::projects::ActiveModel {
        name: Set(name.to_string()),
        slug: Set(slug.to_string()),
        repo_name: Set(slug.to_string()),
        repo_owner: Set("search-tests".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert search test project")
}

/// A project just created and not yet deployed sorts after every deployed
/// one by default, so a caller watching for it lists newest first instead.
#[tokio::test]
async fn a_new_undeployed_project_leads_the_newest_first_order() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let deployed = insert_search_test_project(db.as_ref(), "Deployed", "deployed").await;
    let mut stamped: temps_entities::projects::ActiveModel = deployed.clone().into();
    stamped.created_at = Set(chrono::Utc::now() - chrono::Duration::days(30));
    stamped.last_deployment = Set(Some(chrono::Utc::now()));
    stamped.update(db.as_ref()).await.expect("stamp deployment");
    let fresh = insert_search_test_project(db.as_ref(), "Fresh", "fresh").await;

    let (by_deployment, _) = service
        .get_projects_paginated_filtered(
            1,
            1,
            ProjectVisibility::default(),
            None,
            None,
            ProjectOrder::LastDeployed,
        )
        .await
        .unwrap();
    assert_eq!(by_deployment[0].id, deployed.id);
    let (newest, total) = service
        .get_projects_paginated_filtered(
            1,
            1,
            ProjectVisibility::default(),
            None,
            None,
            ProjectOrder::Created,
        )
        .await
        .unwrap();
    assert_eq!(total, 2);
    assert_eq!(newest[0].id, fresh.id);
}

/// A list limited to some projects must not give away how many others exist.
#[tokio::test]
async fn a_list_limited_to_some_projects_counts_and_pages_only_those() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let first = insert_search_test_project(db.as_ref(), "Alpha", "alpha").await;
    insert_search_test_project(db.as_ref(), "Other one", "other-one").await;
    let second = insert_search_test_project(db.as_ref(), "Beta", "beta").await;
    let hidden = insert_search_test_project(db.as_ref(), "Hidden", "hidden").await;

    let list = |page, only: Vec<i32>| {
        let service = &service;
        async move {
            service
                .get_projects_paginated_filtered(
                    page,
                    1,
                    ProjectVisibility {
                        hidden: &[hidden.id],
                        only: Some(&only),
                    },
                    None,
                    None,
                    ProjectOrder::Created,
                )
                .await
                .expect("limited list")
        }
    };

    // Granting a project the caller may not see does not reveal it.
    let granted = vec![first.id, second.id, hidden.id];
    let mut seen = Vec::new();
    for page in 1..=3 {
        let (projects, total) = list(page, granted.clone()).await;
        assert_eq!(total, 2);
        seen.extend(projects.into_iter().map(|project| project.id));
    }
    assert_eq!(seen, vec![second.id, first.id]);

    let (none, total) = list(1, Vec::new()).await;
    assert!(none.is_empty());
    assert_eq!(total, 0);
}

#[tokio::test]
async fn project_search_is_case_insensitive_bounded_and_honors_hidden_projects() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let alpha = insert_search_test_project(db.as_ref(), "Acme Alpha", "alpha").await;
    let beta = insert_search_test_project(db.as_ref(), "ACME Beta", "beta").await;
    let slug_match = insert_search_test_project(db.as_ref(), "Gamma", "Special-SLUG").await;
    let hidden = insert_search_test_project(db.as_ref(), "Acme Secret", "acme-secret").await;
    insert_search_test_project(db.as_ref(), "Unrelated", "unrelated").await;
    let literal_wildcard =
        insert_search_test_project(db.as_ref(), "Percent%Project", "percent-project").await;

    let (first_page, total) = service
        .get_projects_paginated_excluding_search(1, 1, &[hidden.id], Some("aCmE"))
        .await
        .expect("mixed-case name search");
    let (second_page, second_total) = service
        .get_projects_paginated_excluding_search(2, 1, &[hidden.id], Some("ACME"))
        .await
        .expect("second filtered page");

    assert_eq!(
        total, 2,
        "filtered total must omit hidden and unrelated rows"
    );
    assert_eq!(second_total, 2);
    let visible_ids = [first_page[0].id, second_page[0].id];
    assert!(visible_ids.contains(&alpha.id));
    assert!(visible_ids.contains(&beta.id));
    assert!(!visible_ids.contains(&hidden.id));

    let (slug_results, slug_total) = service
        .get_projects_paginated_excluding_search(1, 25, &[], Some("special-slug"))
        .await
        .expect("mixed-case slug search");
    assert_eq!(slug_total, 1);
    assert_eq!(slug_results[0].id, slug_match.id);

    let (literal_results, literal_total) = service
        .get_projects_paginated_excluding_search(1, 25, &[], Some("%"))
        .await
        .expect("LIKE wildcard characters are treated literally");
    assert_eq!(literal_total, 1);
    assert_eq!(literal_results[0].id, literal_wildcard.id);

    for result in [
        service
            .get_projects_paginated_excluding_search(0, 25, &[], None)
            .await,
        service
            .get_projects_paginated_excluding_search(1, 0, &[], None)
            .await,
        service
            .get_projects_paginated_excluding_search(1, 101, &[], None)
            .await,
        service
            .get_projects_paginated_excluding_search(i64::MAX, 100, &[], None)
            .await,
    ] {
        assert!(matches!(result, Err(ProjectError::InvalidInput(_))));
    }
}

#[tokio::test]
async fn create_project_rejects_a_name_another_active_project_uses() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let _first = project_service
        .create_project(create_request("whoami"))
        .await
        .expect("the first project with a name is accepted");

    // Same name in a different case: still the same project to a reader.
    let error = match project_service
        .create_project(create_request("  WhoAmI "))
        .await
    {
        Ok(project) => panic!("duplicate name was accepted as slug {}", project.slug),
        Err(error) => error,
    };
    assert!(
        matches!(
            error,
            ProjectError::NameAlreadyExists { ref name }
                if name == "WhoAmI"
        ),
        "unexpected error: {error}"
    );
    assert!(
        !error.to_string().contains("slug"),
        "collision must not disclose an inaccessible project identifier: {error}"
    );

    let count = projects::Entity::find()
        .filter(projects::Column::IsDeleted.eq(false))
        .count(db.as_ref())
        .await
        .unwrap();
    assert_eq!(count, 1, "no second project row may be created");
}

#[tokio::test]
async fn create_project_reuses_the_name_of_a_deleted_project() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let deleted = projects::ActiveModel {
        name: Set("whoami".to_string()),
        slug: Set("whoami".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        is_deleted: Set(true),
        deleted_at: Set(Some(chrono::Utc::now())),
        ..Default::default()
    };
    deleted.insert(db.as_ref()).await.unwrap();

    let project = project_service
        .create_project(create_request("whoami"))
        .await
        .expect("a deleted project's name is free to reuse");
    assert_eq!(project.name, "whoami");
    // The deleted project's slug stays reserved.
    assert_ne!(project.slug, "whoami");
    assert!(project.slug.starts_with("whoami-"));
}

#[tokio::test]
async fn legacy_duplicate_names_allow_unrelated_updates_and_unchanged_settings() {
    if !temps_test_utils::docker_available().await {
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let service = create_test_services(test_db.db.clone(), Arc::new(MockJobQueue::new())).await;
    let first = service
        .create_project(create_request("legacy"))
        .await
        .unwrap();
    let second = service
        .create_project(create_request("other"))
        .await
        .unwrap();
    // Seed a state permitted before display-name uniqueness enforcement.
    let second = projects::ActiveModel {
        id: Set(second.id),
        name: Set("legacy".to_string()),
        ..Default::default()
    };
    second.update(test_db.db.as_ref()).await.unwrap();
    let update = projects::ActiveModel {
        id: Set(first.id),
        name: Set("legacy".to_string()),
        directory: Set("/changed".to_string()),
        ..Default::default()
    };
    assert_eq!(
        service
            .persist_named_project(
                update,
                super::naming::NamedWrite::Update(&super::SourceCheck::NotGated),
                GitSourceGrant::trusted(),
            )
            .await
            .unwrap()
            .directory,
        "/changed"
    );
    service
        .update_project_settings(
            first.id,
            UpdateProjectSettingsParams {
                name: Some("legacy".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    service
        .update_project_settings(
            first.id,
            UpdateProjectSettingsParams {
                name: Some("LEGACY".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_project_renames_keep_names_unique() {
    if !temps_test_utils::docker_available().await {
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let service = create_test_services(test_db.db.clone(), Arc::new(MockJobQueue::new())).await;
    let a = service
        .create_project(create_request("first"))
        .await
        .unwrap();
    let b = service
        .create_project(create_request("second"))
        .await
        .unwrap();
    // Both callers already loaded and validated their original rows.
    let mut a = projects::ActiveModel {
        id: Set(a.id),
        ..Default::default()
    };
    let mut b = projects::ActiveModel {
        id: Set(b.id),
        ..Default::default()
    };
    a.name = Set("Shared".to_string());
    b.name = Set("shared".to_string());
    let (a, b) = tokio::join!(
        service.persist_named_project(
            a,
            super::naming::NamedWrite::Update(&super::SourceCheck::NotGated),
            GitSourceGrant::trusted(),
        ),
        service.persist_named_project(
            b,
            super::naming::NamedWrite::Update(&super::SourceCheck::NotGated),
            GitSourceGrant::trusted(),
        )
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert!(
        matches!(a, Err(ProjectError::NameAlreadyExists { .. }))
            || matches!(b, Err(ProjectError::NameAlreadyExists { .. }))
    );
}

#[tokio::test]
async fn rename_onto_another_projects_name_is_rejected_but_recasing_is_not() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let _api = project_service
        .create_project(create_request("api"))
        .await
        .expect("create api");
    let web = project_service
        .create_project(create_request("web"))
        .await
        .expect("create web");

    let result = project_service
        .update_project_settings(
            web.id,
            UpdateProjectSettingsParams {
                name: Some("API".to_string()),
                ..Default::default()
            },
        )
        .await;
    assert!(
        matches!(result, Err(ProjectError::NameAlreadyExists { .. })),
        "renaming onto another project's name must be refused"
    );
    let reloaded = projects::Entity::find_by_id(web.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("web still exists");
    assert_eq!(reloaded.name, "web");

    // A project may change the case of its own name.
    let updated = match project_service
        .update_project_settings(
            web.id,
            UpdateProjectSettingsParams {
                name: Some("Web".to_string()),
                ..Default::default()
            },
        )
        .await
    {
        Ok(updated) => updated,
        Err(error) => panic!("re-casing its own name failed: {error}"),
    };
    assert_eq!(updated.project.name, "Web");
}

#[tokio::test]
async fn test_create_project_succeeds_and_creates_default_environment() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let result = project_service
        .create_project(create_request("My Project"))
        .await
        .expect("create_project should succeed");

    assert_eq!(result.name, "My Project");
    assert_eq!(result.slug, "my-project");

    // Default production environment should exist for the new project
    use temps_entities::environments;
    let env_count = environments::Entity::find()
        .filter(environments::Column::ProjectId.eq(result.id))
        .count(db.as_ref())
        .await
        .unwrap();
    assert_eq!(env_count, 1, "should auto-create one environment");

    let created_project = projects::Entity::find_by_id(result.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("created project row should exist");
    let project_config = created_project
        .deployment_config
        .expect("new project should seed deployment_config");
    assert_eq!(project_config.memory_limit, Some(DEFAULT_MEMORY_LIMIT));

    let production = environments::Entity::find()
        .filter(environments::Column::ProjectId.eq(result.id))
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("production environment should exist");
    let env_config = production
        .deployment_config
        .expect("default environment should seed deployment_config");
    assert_eq!(env_config.memory_limit, Some(DEFAULT_MEMORY_LIMIT));
}

#[tokio::test]
async fn a_new_project_starts_cookieless_and_an_existing_one_keeps_its_mode() {
    // A project nobody configured must not have the proxy set tracking
    // cookies before consent (issue 2404), so new projects start cookieless.
    // Projects that already exist keep the mode they were stored with.
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    use temps_entities::analytics_identity_mode::AnalyticsIdentityMode;

    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let existing = project_service
        .create_project(create_request("Existing Site"))
        .await
        .expect("create_project should succeed");
    projects::Entity::update(projects::ActiveModel {
        id: Set(existing.id),
        analytics_identity_mode: Set(AnalyticsIdentityMode::Persistent),
        ..Default::default()
    })
    .exec(db.as_ref())
    .await
    .unwrap();

    let created = project_service
        .create_project(create_request("New Site"))
        .await
        .expect("create_project should succeed");

    let mode_of = |id: i32| {
        let db = db.clone();
        async move {
            projects::Entity::find_by_id(id)
                .one(db.as_ref())
                .await
                .unwrap()
                .expect("project row should exist")
                .analytics_identity_mode
        }
    };
    assert_eq!(mode_of(created.id).await, AnalyticsIdentityMode::Cookieless);
    assert_eq!(
        mode_of(existing.id).await,
        AnalyticsIdentityMode::Persistent,
        "creating a project changes no other project's mode"
    );
}

#[tokio::test]
async fn test_create_project_applies_resource_profile_to_default_environment() {
    use temps_entities::environments;

    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;
    let mut request = create_request("Keycloak Resources");
    request.cpu_request = Some(500_000);
    request.memory_request = Some(512);
    request.memory_limit = Some(1_536);

    let project = project_service
        .create_project(request)
        .await
        .expect("project with curated resources should be created");

    let production = environments::Entity::find()
        .filter(environments::Column::ProjectId.eq(project.id))
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("production environment should exist");
    let config = production
        .deployment_config
        .expect("production should inherit the project's resource profile");

    assert_eq!(config.cpu_request, Some(500_000));
    assert_eq!(config.memory_request, Some(512));
    assert_eq!(config.memory_limit, Some(1_536));
}

#[tokio::test]
async fn test_create_project_persists_curated_template_provenance() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;
    let mut request = create_request("Observability Starter");
    request.template_slug = Some("observability-starter".to_string());

    let created = project_service
        .create_project(request)
        .await
        .expect("template project creation should succeed");
    let persisted = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .expect("template project query should succeed")
        .expect("template project should exist");

    assert_eq!(
        persisted.template_slug.as_deref(),
        Some("observability-starter")
    );
}

#[tokio::test]
async fn test_create_project_rejects_template_slug_longer_than_schema_limit() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db, mock_queue).await;
    let mut request = create_request("Custom Template");
    request.template_slug = Some("x".repeat(temps_presets::templates::MAX_TEMPLATE_SLUG_CHARS + 1));

    let error = match project_service.create_project(request).await {
        Ok(_) => panic!("oversized template slug must be rejected before insertion"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ProjectError::InvalidInput(message) if message.contains("255")
    ));
}

#[tokio::test]
async fn test_create_project_nixpacks_node_stores_provider_and_returns_runtime_slug() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let mut request = create_request("Nixpacks Node App");
    request.preset = "nixpacks-node".to_string();

    let result = project_service
        .create_project(request)
        .await
        .expect("create with nixpacks-node should succeed");

    // API/UI surface reconstructs the provider-specific slug
    assert_eq!(result.preset.as_deref(), Some("nixpacks-node"));

    let row = projects::Entity::find_by_id(result.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");

    // Persistable column stays the single Nixpacks enum variant
    assert_eq!(row.preset, Preset::Nixpacks);

    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::Nixpacks(cfg)) => {
            assert_eq!(
                cfg.providers,
                vec![temps_entities::preset::NixpacksProvider::Node]
            );
        }
        other => panic!("expected Nixpacks preset_config with providers=[node], got {other:?}"),
    }
}

#[tokio::test]
async fn test_create_project_rejects_unknown_nixpacks_provider_slug() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let mut request = create_request("Bad Nixpacks");
    request.preset = "nixpacks-not-a-real-provider".to_string();

    match project_service.create_project(request).await {
        Err(ProjectError::InvalidInput(message)) => {
            assert!(message.contains("nixpacks-not-a-real-provider"));
        }
        Err(other) => panic!("expected InvalidInput, got {other:?}"),
        Ok(_) => panic!("unknown nixpacks provider slug must be rejected"),
    }
}

#[tokio::test]
async fn test_update_project_leaving_nixpacks_clears_stale_preset_config() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let mut create = create_request("Leave Nixpacks");
    create.preset = "nixpacks-node".to_string();
    let created = project_service
        .create_project(create)
        .await
        .expect("create nixpacks-node");

    let mut update = create_request("Leave Nixpacks");
    update.preset = "nextjs".to_string();
    let updated = project_service
        .update_project(
            created.id,
            update,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .expect("switch to nextjs");

    assert_eq!(updated.preset.as_deref(), Some("nextjs"));
    assert!(
        updated.preset_config.is_none(),
        "stale Nixpacks preset_config must be cleared, got {:?}",
        updated.preset_config
    );

    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    assert_eq!(row.preset, Preset::NextJs);
    assert!(row.preset_config.is_none());
}

#[tokio::test]
async fn test_partial_preset_config_patch_preserves_nixpacks_providers() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let mut create = create_request("Preserve Provider");
    create.preset = "nixpacks-node".to_string();
    let created = project_service
        .create_project(create)
        .await
        .expect("create nixpacks-node");

    let toml = "[start]\ncmd = \"npm start\"";
    let updated = project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset_config: Some(serde_json::json!({ "nixpacksConfig": toml })),
                ..Default::default()
            },
        )
        .await
        .expect("partial preset_config patch")
        .project;

    assert_eq!(updated.preset.as_deref(), Some("nixpacks-node"));

    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::Nixpacks(cfg)) => {
            assert_eq!(
                cfg.providers,
                vec![temps_entities::preset::NixpacksProvider::Node]
            );
            assert_eq!(cfg.nixpacks_config.as_deref(), Some(toml));
        }
        other => panic!("expected Nixpacks config with providers=[node], got {other:?}"),
    }
}

#[tokio::test]
async fn test_partial_preset_config_patch_preserves_docker_compose_fields() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let mut create = create_request("Preserve Compose Fields");
    create.preset = "docker-compose".to_string();
    create.preset_config = Some(serde_json::json!({
        "composePath": "compose.yml",
        "composeServices": [
            {"name": "postgres", "image": "postgres:17-alpine", "looksLikeDatabase": true},
            {"name": "hub", "image": "ghcr.io/getpaseo/hub:latest", "looksLikeDatabase": false}
        ]
    }));
    let created = project_service
        .create_project(create)
        .await
        .expect("create docker-compose project");

    // A settings patch must not wipe Compose fields already captured at
    // project creation.
    let updated = project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset_config: Some(serde_json::json!({
                    "excludedServices": ["postgres"]
                })),
                ..Default::default()
            },
        )
        .await
        .expect("partial excludedServices patch")
        .project;

    assert_eq!(updated.preset.as_deref(), Some("docker-compose"));

    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::DockerCompose(cfg)) => {
            assert_eq!(cfg.compose_path, Some("compose.yml".to_string()));
            assert_eq!(cfg.excluded_services, vec!["postgres".to_string()]);
            assert_eq!(cfg.compose_services.len(), 2);
            assert_eq!(cfg.compose_services[0].name, "postgres");
        }
        other => panic!("expected DockerCompose config, got {other:?}"),
    }

    // A patch touching only relaxedCapabilityServices must not wipe the
    // other DockerCompose fields either — same bug class, new field.
    // "postgres" is still present and looksLikeDatabase in the snapshot
    // at this point, so the server-side database-service check passes.
    let updated = project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset_config: Some(
                    serde_json::json!({ "relaxedCapabilityServices": ["postgres"] }),
                ),
                ..Default::default()
            },
        )
        .await
        .expect("partial relaxedCapabilityServices patch")
        .project;
    assert_eq!(updated.preset.as_deref(), Some("docker-compose"));

    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::DockerCompose(cfg)) => {
            assert_eq!(
                cfg.relaxed_capability_services,
                vec!["postgres".to_string()]
            );
            // Still preserved from the earlier patch.
            assert_eq!(cfg.compose_services.len(), 2);
            assert_eq!(cfg.excluded_services, vec!["postgres".to_string()]);
        }
        other => panic!("expected DockerCompose config, got {other:?}"),
    }

    // A patch explicitly replacing composeServices to drop "postgres"
    // entirely must still succeed even though it leaves
    // relaxedCapabilityServices pointing at a service that no longer
    // exists in the new snapshot — this patch doesn't touch that field,
    // so the server-side database-service check must not re-run against
    // the now-stale reference and wedge the update.
    let updated = project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset_config: Some(serde_json::json!({
                "composeServices": [
                    {"name": "hub", "image": "ghcr.io/getpaseo/hub:latest", "looksLikeDatabase": false}
                ]
            })),
                ..Default::default()
            },
        )
        .await
        .expect("explicit composeServices patch, even though it strands relaxedCapabilityServices")
        .project;
    assert_eq!(updated.preset.as_deref(), Some("docker-compose"));

    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::DockerCompose(cfg)) => {
            assert_eq!(cfg.compose_services.len(), 1);
            assert_eq!(cfg.compose_services[0].name, "hub");
            // excludedServices was omitted from this patch too, so it must
            // still survive from the previous update.
            assert_eq!(cfg.excluded_services, vec!["postgres".to_string()]);
            // relaxedCapabilityServices survives too, even though it now
            // references a service absent from the new snapshot.
            assert_eq!(
                cfg.relaxed_capability_services,
                vec!["postgres".to_string()]
            );
        }
        other => panic!("expected DockerCompose config, got {other:?}"),
    }

    // And a subsequent unrelated patch must not wipe (or re-reject)
    // relaxedCapabilityServices either.
    let updated = project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset_config: Some(serde_json::json!({ "excludedServices": [] })),
                ..Default::default()
            },
        )
        .await
        .expect("unrelated excludedServices patch")
        .project;
    assert_eq!(updated.preset.as_deref(), Some("docker-compose"));

    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::DockerCompose(cfg)) => {
            assert_eq!(
                cfg.relaxed_capability_services,
                vec!["postgres".to_string()]
            );
        }
        other => panic!("expected DockerCompose config, got {other:?}"),
    }
}

#[tokio::test]
async fn test_relaxed_capability_services_allows_non_database_service_via_settings_update() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let mut create = create_request("Allow Non-DB Relax");
    create.preset = "docker-compose".to_string();
    create.preset_config = Some(serde_json::json!({
        "composePath": "compose.yml",
        "composeServices": [
            {"name": "postgres", "image": "postgres:17-alpine", "looksLikeDatabase": true},
            {"name": "gitea", "image": "gitea/gitea:latest", "looksLikeDatabase": false}
        ]
    }));
    let created = project_service
        .create_project(create)
        .await
        .expect("create docker-compose project");

    // "gitea" is a real service in the snapshot and not flagged
    // looksLikeDatabase, but the fix isn't database-specific (confirmed
    // live: Gitea's own official image hits the identical ownership-fix
    // failure at startup) — the toggle must accept any real service.
    let result = project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset_config: Some(serde_json::json!({ "relaxedCapabilityServices": ["gitea"] })),
                ..Default::default()
            },
        )
        .await
        .expect("relaxedCapabilityServices patch for a real non-database service")
        .project;
    assert_eq!(result.preset.as_deref(), Some("docker-compose"));

    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::DockerCompose(cfg)) => {
            assert_eq!(cfg.relaxed_capability_services, vec!["gitea".to_string()]);
        }
        other => panic!("expected DockerCompose config, got {other:?}"),
    }
}

#[tokio::test]
async fn test_relaxed_capability_services_rejects_phantom_service_via_settings_update() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let mut create = create_request("Reject Phantom Relax");
    create.preset = "docker-compose".to_string();
    create.preset_config = Some(serde_json::json!({
        "composePath": "compose.yml",
        "composeServices": [
            {"name": "postgres", "image": "postgres:17-alpine", "looksLikeDatabase": true}
        ]
    }));
    let created = project_service
        .create_project(create)
        .await
        .expect("create docker-compose project");

    // A name that doesn't correspond to any service in the compose file
    // at all — typo or a fabricated API request — must still be
    // rejected.
    let result = project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset_config: Some(
                    serde_json::json!({ "relaxedCapabilityServices": ["does-not-exist"] }),
                ),
                ..Default::default()
            },
        )
        .await;

    assert!(matches!(result, Err(ProjectError::InvalidInput(_))));

    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::DockerCompose(cfg)) => {
            assert!(cfg.relaxed_capability_services.is_empty());
        }
        other => panic!("expected DockerCompose config, got {other:?}"),
    }
}

#[tokio::test]
async fn test_explicit_empty_providers_resets_nixpacks_to_auto() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let mut create = create_request("Clear Provider");
    create.preset = "nixpacks-node".to_string();
    let created = project_service
        .create_project(create)
        .await
        .expect("create nixpacks-node");

    let updated = project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset_config: Some(serde_json::json!({ "providers": [] })),
                ..Default::default()
            },
        )
        .await
        .expect("explicit empty providers")
        .project;

    assert_eq!(updated.preset.as_deref(), Some("nixpacks"));

    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::Nixpacks(cfg)) => {
            assert!(cfg.providers.is_empty());
        }
        other => panic!("expected Nixpacks config without providers, got {other:?}"),
    }
}

#[tokio::test]
async fn test_update_project_base_nixpacks_resets_provider_and_preserves_toml() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;

    let toml = "[start]\ncmd = \"npm start\"";
    let mut create = create_request("Reset Through Full Update");
    create.preset = "nixpacks-node".to_string();
    create.preset_config = Some(serde_json::json!({ "nixpacksConfig": toml }));
    let created = project_service
        .create_project(create)
        .await
        .expect("create nixpacks-node project");

    let mut update = create_request("Reset Through Full Update");
    update.preset = "nixpacks".to_string();
    let updated = project_service
        .update_project(
            created.id,
            update,
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .expect("select base nixpacks");

    assert_eq!(updated.preset.as_deref(), Some("nixpacks"));
    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::Nixpacks(config)) => {
            assert!(config.providers.is_empty());
            assert_eq!(config.nixpacks_config.as_deref(), Some(toml));
        }
        other => panic!("expected base Nixpacks config, got {other:?}"),
    }
}

#[tokio::test]
async fn test_nixpacks_config_rejects_unknown_provider() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db, mock_queue).await;

    let created = project_service
        .create_project(create_request("Reject Invalid Provider"))
        .await
        .expect("create nixpacks project");

    let result = project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset_config: Some(serde_json::json!({ "providers": ["not-real"] })),
                ..Default::default()
            },
        )
        .await;

    match result {
        Err(ProjectError::InvalidInput(message)) => {
            assert!(message.contains("not-real"));
        }
        Err(other) => panic!("expected InvalidInput, got {other:?}"),
        Ok(_) => panic!("invalid provider must be rejected"),
    }

    let row = projects::Entity::find_by_id(created.id)
        .one(project_service.db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::Nixpacks(config)) => {
            assert!(config.providers.is_empty());
        }
        other => panic!("expected unchanged Nixpacks config, got {other:?}"),
    }
}

#[tokio::test]
async fn test_nixpacks_invalid_inline_toml_is_rejected_during_create() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db, mock_queue).await;

    let mut request = create_request("Invalid Nixpacks TOML");
    request.preset_config = Some(serde_json::json!({
        "nixpacksConfig": "secret_token = [\"do-not-echo\""
    }));
    let result = project_service.create_project(request).await;

    match result {
        Err(ProjectError::InvalidInput(message)) => {
            assert!(message.contains("failed to parse Nixpacks TOML"));
            assert!(
                !message.contains("do-not-echo"),
                "validation errors must not echo inline config contents"
            );
        }
        Err(other) => panic!("expected InvalidInput, got {other:?}"),
        Ok(_) => panic!("invalid Nixpacks TOML must be rejected"),
    }
}

#[tokio::test]
async fn test_nixpacks_invalid_inline_toml_is_rejected_during_config_only_settings_update() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;

    let created = project_service
        .create_project(create_request("Invalid Settings TOML"))
        .await
        .expect("create nixpacks project");
    let original_config = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row")
        .preset_config;

    let result = project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset_config: Some(serde_json::json!({ "nixpacksConfig": "invalid = [" })),
                ..Default::default()
            },
        )
        .await;

    match result {
        Err(ProjectError::InvalidInput(message)) => {
            assert!(message.contains("failed to parse Nixpacks TOML"));
        }
        Err(other) => panic!("expected InvalidInput, got {other:?}"),
        Ok(_) => panic!("invalid Nixpacks TOML must be rejected"),
    }

    let persisted_config = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row")
        .preset_config;
    assert_eq!(persisted_config, original_config);
}

#[tokio::test]
async fn test_nixpacks_invalid_inline_toml_is_rejected_during_config_only_git_update() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;

    let created = project_service
        .create_project(create_request("Invalid Git Settings TOML"))
        .await
        .expect("create nixpacks project");
    let original_config = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row")
        .preset_config;

    let result = project_service
        .update_git_settings(
            created.id,
            None,
            "main".to_string(),
            "owner".to_string(),
            "repo".to_string(),
            None,
            ".".to_string(),
            Some(serde_json::json!({ "nixpacksConfig": "invalid = [" })),
            None,
            None,
            None,
            DeployCaller::Platform,
        )
        .await;

    match result {
        Err(ProjectError::InvalidInput(message)) => {
            assert!(message.contains("failed to parse Nixpacks TOML"));
        }
        Err(other) => panic!("expected InvalidInput, got {other:?}"),
        Ok(_) => panic!("invalid Nixpacks TOML must be rejected"),
    }

    let persisted_config = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row")
        .preset_config;
    assert_eq!(persisted_config, original_config);
}

#[tokio::test]
async fn test_config_only_settings_update_preserves_custom_dockerfile_variant() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;

    let mut request = create_request("Custom Settings Variant");
    request.preset = "custom".to_string();
    request.preset_config = Some(serde_json::json!({
        "dockerfilePath": "Dockerfile.custom",
        "buildContext": "."
    }));
    let created = project_service
        .create_project(request)
        .await
        .expect("create custom Dockerfile project");

    project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset_config: Some(serde_json::json!({
                    "dockerfilePath": "Dockerfile.updated"
                })),
                ..Default::default()
            },
        )
        .await
        .expect("update custom Dockerfile config");

    let persisted_config = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row")
        .preset_config
        .expect("preset config");
    match &persisted_config {
        temps_entities::preset::PresetConfig::Dockerfile(config) => {
            assert_eq!(
                config.variant,
                temps_entities::preset::DockerfileVariant::Custom
            );
            assert_eq!(
                config.dockerfile_path.as_deref(),
                Some("Dockerfile.updated")
            );
        }
        other => panic!("expected Dockerfile config, got {other:?}"),
    }
    let runtime = temps_presets::get_preset_for_storage(
        temps_entities::preset::Preset::Dockerfile,
        Some(&persisted_config),
    )
    .expect("resolve stored preset")
    .expect("runtime preset");
    assert_eq!(runtime.slug(), "custom");
}

#[tokio::test]
async fn test_config_only_git_update_preserves_custom_dockerfile_variant() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;

    let mut request = create_request("Custom Git Variant");
    request.preset = "custom".to_string();
    request.preset_config = Some(serde_json::json!({
        "dockerfilePath": "Dockerfile.custom",
        "buildContext": "."
    }));
    let created = project_service
        .create_project(request)
        .await
        .expect("create custom Dockerfile project");

    project_service
        .update_git_settings(
            created.id,
            None,
            "main".to_string(),
            "owner".to_string(),
            "repo".to_string(),
            None,
            ".".to_string(),
            Some(serde_json::json!({
                "dockerfilePath": "Dockerfile.updated"
            })),
            None,
            None,
            None,
            DeployCaller::Platform,
        )
        .await
        .expect("update custom Dockerfile Git config");

    let persisted_config = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row")
        .preset_config
        .expect("preset config");
    match &persisted_config {
        temps_entities::preset::PresetConfig::Dockerfile(config) => {
            assert_eq!(
                config.variant,
                temps_entities::preset::DockerfileVariant::Custom
            );
            assert_eq!(
                config.dockerfile_path.as_deref(),
                Some("Dockerfile.updated")
            );
        }
        other => panic!("expected Dockerfile config, got {other:?}"),
    }
    let runtime = temps_presets::get_preset_for_storage(
        temps_entities::preset::Preset::Dockerfile,
        Some(&persisted_config),
    )
    .expect("resolve stored preset")
    .expect("runtime preset");
    assert_eq!(runtime.slug(), "custom");
}

#[tokio::test]
async fn test_nixpacks_supports_multiple_ordered_providers() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;

    let mut request = create_request("Multiple Providers");
    request.preset_config = Some(serde_json::json!({
        "providers": ["...", "python"]
    }));
    let created = project_service
        .create_project(request)
        .await
        .expect("create multi-provider Nixpacks project");

    assert_eq!(created.preset.as_deref(), Some("nixpacks"));
    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::Nixpacks(config)) => {
            assert_eq!(
                config.providers,
                vec![
                    temps_entities::preset::NixpacksProvider::Auto,
                    temps_entities::preset::NixpacksProvider::Python,
                ]
            );
        }
        other => panic!("expected multi-provider Nixpacks config, got {other:?}"),
    }
}

#[tokio::test]
async fn test_git_settings_persist_multiple_ordered_nixpacks_providers() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;

    let created = project_service
        .create_project(create_request("Git Settings Providers"))
        .await
        .expect("create project");
    let updated = project_service
        .update_git_settings(
            created.id,
            None,
            "main".to_string(),
            "owner".to_string(),
            "repo".to_string(),
            Some("nixpacks".to_string()),
            ".".to_string(),
            Some(serde_json::json!({ "providers": ["...", "python"] })),
            None,
            None,
            None,
            DeployCaller::Platform,
        )
        .await
        .expect("update git settings");

    assert_eq!(updated.preset.as_deref(), Some("nixpacks"));
    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::Nixpacks(config)) => {
            assert_eq!(
                config.providers,
                vec![
                    temps_entities::preset::NixpacksProvider::Auto,
                    temps_entities::preset::NixpacksProvider::Python,
                ]
            );
        }
        other => panic!("expected multi-provider Nixpacks config, got {other:?}"),
    }
}

#[tokio::test]
async fn test_preset_and_config_update_use_effective_new_preset() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue).await;

    let mut request = create_request("Atomic Preset Update");
    request.preset = "nextjs".to_string();
    let created = project_service
        .create_project(request)
        .await
        .expect("create nextjs project");

    let toml = "[start]\ncmd = \"npm start\"";
    let updated = project_service
        .update_project_settings(
            created.id,
            UpdateProjectSettingsParams {
                preset: Some("nixpacks-node".to_string()),
                preset_config: Some(serde_json::json!({ "nixpacksConfig": toml })),
                ..Default::default()
            },
        )
        .await
        .expect("update preset and config together")
        .project;

    assert_eq!(updated.preset.as_deref(), Some("nixpacks-node"));
    let row = projects::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("project row");
    match row.preset_config {
        Some(temps_entities::preset::PresetConfig::Nixpacks(config)) => {
            assert_eq!(
                config.providers,
                vec![temps_entities::preset::NixpacksProvider::Node]
            );
            assert_eq!(config.nixpacks_config.as_deref(), Some(toml));
        }
        other => panic!("expected updated Nixpacks config, got {other:?}"),
    }
}

#[tokio::test]
async fn test_reusing_a_deleted_projects_name_gets_suffixed_slug() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let first = project_service
        .create_project(create_request("Duplicate Name"))
        .await
        .expect("first create should succeed");
    // While the first project is active its name is taken...
    assert!(matches!(
        project_service.plan_project_slug("Duplicate Name").await,
        Err(ProjectError::NameAlreadyExists { .. })
    ));
    // ...once deleted the name is free, but its slug stays reserved.
    let mut deleted: projects::ActiveModel = projects::Entity::find_by_id(first.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("first project row")
        .into();
    deleted.is_deleted = Set(true);
    deleted.deleted_at = Set(Some(chrono::Utc::now()));
    deleted.update(db.as_ref()).await.unwrap();

    let planned_slug = project_service
        .plan_project_slug("Duplicate Name")
        .await
        .expect("slug planning should succeed");
    let mut second_request = create_request("Duplicate Name");
    second_request.expected_slug = Some(planned_slug.clone());
    let second = project_service
        .create_project(second_request)
        .await
        .expect("reusing a deleted project's name should succeed with a suffixed slug");

    assert_eq!(first.slug, "duplicate-name");
    assert!(
        second.slug.starts_with("duplicate-name-"),
        "second slug should be suffixed, got {}",
        second.slug
    );
    assert_ne!(first.id, second.id);
    assert_eq!(second.slug, planned_slug);
}

#[tokio::test]
async fn test_create_project_slug_conflict_returns_typed_error() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    // Pre-insert a project occupying the slug we're about to ask for, but
    // bypass `generate_unique_project_slug` (which would have suffixed it)
    // by inserting directly. This simulates the race window between the
    // SELECT in `generate_unique_project_slug` and the INSERT below.
    let pre_existing = temps_entities::projects::ActiveModel {
        name: Set("Race".to_string()),
        slug: Set("squatted-slug".to_string()),
        repo_name: Set("r".to_string()),
        repo_owner: Set("o".to_string()),
        directory: Set(".".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };
    pre_existing.insert(db.as_ref()).await.unwrap();

    // Now drive `create_project` straight at that slug by patching the
    // ActiveModel. Since we don't have a hook to inject the slug, we
    // instead synthesize the unique-violation by trying to insert a
    // second row with the same slug directly and verifying our
    // detector classifies it as a conflict.
    let dup = temps_entities::projects::ActiveModel {
        name: Set("Race 2".to_string()),
        slug: Set("squatted-slug".to_string()),
        repo_name: Set("r".to_string()),
        repo_owner: Set("o".to_string()),
        directory: Set(".".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    };
    let err = dup.insert(db.as_ref()).await.unwrap_err();
    assert!(
        super::super::types::is_unique_violation(&err),
        "expected unique-violation classification, got {:?}",
        err
    );
    // And the From<ProjectError> for Problem path should map this branch
    // to 409 once it's wrapped as SlugConflict — exercise the type:
    let project_err = ProjectError::SlugConflict {
        slug: "squatted-slug".to_string(),
    };
    let problem: temps_core::problemdetails::Problem = project_err.into();
    let response = axum::response::IntoResponse::into_response(problem);
    assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);

    // ensure the `_` binding suppresses the unused warning on mock_queue
    let _ = project_service;
}

#[tokio::test]
async fn test_create_project_rolls_back_on_invalid_storage_service() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    // Reference a storage_service_id that doesn't exist. The pre-insert
    // verification (`found_count != ids.len()`) returns InvalidInput
    // BEFORE the project insert, so no rollback is needed for this path.
    // To exercise rollback we'd need to fail during a post-insert step,
    // which requires forcing a failure inside finalize. The simplest
    // mid-flight failure is exhausted resources / constraint violations
    // we can't easily inject here without mocking. So this test verifies
    // the early-validation path produces 400 InvalidInput and creates
    // zero projects.
    let req = CreateProjectRequest {
        cloudflare_enabled: None,
        delivery_provider: None,
        deployment_api_access: None,
        storage_service_ids: vec![999_999],
        storage_service_env_aliases: Default::default(),
        ..create_request("rollback-test")
    };

    let result = project_service.create_project(req).await;
    match result {
        Ok(_) => panic!("should reject unknown storage service id"),
        Err(ProjectError::InvalidInput(_)) => {}
        Err(other) => panic!("expected InvalidInput, got {:?}", other),
    }

    // No project should have been inserted
    use temps_entities::projects;
    let count = projects::Entity::find()
        .filter(projects::Column::Name.eq("rollback-test"))
        .count(db.as_ref())
        .await
        .unwrap();
    assert_eq!(count, 0, "no project should remain after validation error");
}

#[tokio::test]
async fn test_is_unique_violation_detects_record_not_inserted() {
    // Pure unit test, no DB needed — guards the classifier itself.
    let err = sea_orm::DbErr::RecordNotInserted;
    assert!(super::super::types::is_unique_violation(&err));

    let err = sea_orm::DbErr::Custom("23505: duplicate key".to_string());
    assert!(super::super::types::is_unique_violation(&err));

    let err = sea_orm::DbErr::Custom("connection refused".to_string());
    assert!(!super::super::types::is_unique_violation(&err));
}

// ── Regression test: git provider connections are installation-scoped ───
//
// Connections belong to the installation (workspace-wide), not to the
// user who created them — a GitHub App installation is inherently
// shared, and PAT connections are meant to be usable by any project
// maintainer, not gated to their creator. update_git_settings must not
// reject a connection just because a different user created it; access
// to the project itself is what `permission_guard!`/`project_scope_guard!`
// already enforce in the handler.

#[tokio::test]
async fn test_update_git_settings_allows_connection_created_by_different_user() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    use temps_entities::{git_provider_connections, git_providers, users};
    let creator = users::ActiveModel {
        email: Set("git-connection-creator@example.com".to_string()),
        name: Set("Connection Creator".to_string()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    // Create a git provider (required FK for connections).
    let provider = git_providers::ActiveModel {
        name: Set("Scoping Test Provider".to_string()),
        provider_type: Set("github".to_string()),
        base_url: Set(None),
        api_url: Set(None),
        auth_method: Set("oauth".to_string()),
        auth_config: Set(serde_json::json!({})),
        webhook_secret: Set(None),
        is_active: Set(true),
        is_default: Set(false),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    // Connection created by `creator` — a different caller must still be
    // able to attach it to a project they have write access to.
    let connection = git_provider_connections::ActiveModel {
        provider_id: Set(provider.id),
        user_id: Set(Some(creator.id)),
        account_name: Set("creator-account".to_string()),
        account_type: Set("User".to_string()),
        access_token: Set(None),
        refresh_token: Set(None),
        token_expires_at: Set(None),
        refresh_token_expires_at: Set(None),
        installation_id: Set(None),
        metadata: Set(None),
        is_active: Set(true),
        is_expired: Set(false),
        syncing: Set(false),
        last_synced_at: Set(None),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let project = temps_entities::projects::ActiveModel {
        name: Set("Scoping Test Project".to_string()),
        slug: Set("scoping-test-project".to_string()),
        repo_name: Set("test-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set(".".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let result = project_service
        .update_git_settings(
            project.id,
            Some(connection.id),
            "main".to_string(),
            "test-owner".to_string(),
            "test-repo".to_string(),
            None,
            ".".to_string(),
            None,
            None,
            None,
            None,
            DeployCaller::Platform,
        )
        .await;

    // The connection lookup itself must succeed regardless of who
    // created it — GitProviderConnectionNotFound must not fire here.
    // (The call may still fail later, e.g. verifying the branch against
    // a real git host, which this test doesn't stub.)
    assert!(
        !matches!(
            result,
            Err(ProjectError::GitProviderConnectionNotFound { .. })
        ),
        "connection created by a different user was rejected; connections must be installation-scoped, not user-scoped"
    );
}

// ── Root directory checked against the repository (issue #1350) ─────

#[test]
fn a_source_is_rechecked_only_when_its_location_changes() {
    let project = temps_entities::projects::Model {
        git_provider_connection_id: Some(3),
        repo_owner: "example".to_string(),
        repo_name: "monorepo".to_string(),
        main_branch: "main".to_string(),
        // Stored before normalization existed.
        directory: "./apps/api".to_string(),
        log_ingest_lines_per_sec: None,
        log_ingest_kib_per_sec: None,
        ..project_for_hosting_lock_test("directory-check")
    };
    let same = SourceDirectoryTarget {
        connection_id: Some(3),
        is_public_repo: false,
        git_url: None,
        repo_owner: "example",
        repo_name: "monorepo",
        branch: "main",
        directory: "apps/api",
    };
    assert!(!same.differs_from(&project));
    for changed in [
        SourceDirectoryTarget {
            directory: "apps/web",
            ..same
        },
        SourceDirectoryTarget {
            branch: "release",
            ..same
        },
        SourceDirectoryTarget {
            repo_owner: "other",
            ..same
        },
        SourceDirectoryTarget {
            repo_name: "other",
            ..same
        },
        SourceDirectoryTarget {
            connection_id: Some(4),
            ..same
        },
        // A connectionless project moved to a public URL (or between
        // providers) is checked against the new repository.
        SourceDirectoryTarget {
            is_public_repo: true,
            ..same
        },
        SourceDirectoryTarget {
            git_url: Some("https://github.com/example/monorepo"),
            ..same
        },
    ] {
        assert!(changed.differs_from(&project), "{changed:?}");
    }
}

/// A save that points the root directory at a path the repository does
/// not have is refused with the repository, branch and what is there
/// instead; a path that exists saves; an unreachable provider saves too.
#[tokio::test]
async fn root_directory_changes_are_checked_against_the_repository() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    use temps_entities::{git_provider_connections, git_providers};
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let mut server = mockito::Server::new_async().await;
    let listing = |entries: &[(&str, &str)]| {
        serde_json::Value::Array(
            entries
                .iter()
                .map(|(name, kind)| serde_json::json!({ "name": name, "path": name, "type": kind }))
                .collect(),
        )
        .to_string()
    };
    let main_ref = || mockito::Matcher::UrlEncoded("ref".into(), "main".into());
    server
        .mock("GET", "/repos/example/monorepo/contents/")
        .match_query(main_ref())
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(listing(&[("apps", "dir"), ("README.md", "file")]))
        .create_async()
        .await;
    server
        .mock("GET", "/repos/example/monorepo/contents/apps")
        .match_query(main_ref())
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(listing(&[("api", "dir"), ("web", "dir")]))
        .create_async()
        .await;

    let encryption = temps_core::EncryptionService::new(
        "0000000000000000000000000000000000000000000000000000000000000000",
    )
    .unwrap();
    let provider = git_providers::ActiveModel {
        name: Set("Directory Check Provider".to_string()),
        provider_type: Set("github".to_string()),
        base_url: Set(None),
        api_url: Set(Some(server.url())),
        auth_method: Set("pat".to_string()),
        auth_config: Set(serde_json::json!({
            "PersonalAccessToken": { "token": "synthetic-token" }
        })),
        webhook_secret: Set(None),
        is_active: Set(true),
        is_default: Set(false),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let connection = git_provider_connections::ActiveModel {
        provider_id: Set(provider.id),
        user_id: Set(None),
        account_name: Set("example".to_string()),
        account_type: Set("User".to_string()),
        access_token: Set(Some(encryption.encrypt_string("synthetic-token").unwrap())),
        refresh_token: Set(None),
        token_expires_at: Set(None),
        refresh_token_expires_at: Set(None),
        installation_id: Set(None),
        metadata: Set(None),
        is_active: Set(true),
        is_expired: Set(false),
        syncing: Set(false),
        last_synced_at: Set(None),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let project = temps_entities::projects::ActiveModel {
        name: Set("Directory Check Project".to_string()),
        slug: Set("directory-check-project".to_string()),
        repo_name: Set("monorepo".to_string()),
        repo_owner: Set("example".to_string()),
        directory: Set(".".to_string()),
        git_provider_connection_id: Set(Some(connection.id)),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let stored_directory = |db: Arc<temps_database::DbConnection>, id: i32| async move {
        temps_entities::projects::Entity::find_by_id(id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap()
            .directory
    };

    let Err(error) = project_service
        .update_project_settings(
            project.id,
            UpdateProjectSettingsParams {
                directory: Some("apps/apii".to_string()),
                ..Default::default()
            },
        )
        .await
    else {
        panic!("a directory the repository does not have must be refused");
    };
    assert!(
        matches!(error, ProjectError::DirectoryNotInRepository { .. }),
        "{error:?}"
    );
    let message = error.to_string();
    for expected in [
        "'apps/apii'",
        "example/monorepo",
        "branch 'main'",
        "'apps' has no 'apii'; it contains: api, web",
    ] {
        assert!(
            message.contains(expected),
            "{expected} missing from: {message}"
        );
    }
    assert_eq!(stored_directory(db.clone(), project.id).await, ".");

    project_service
        .update_project_settings(
            project.id,
            UpdateProjectSettingsParams {
                directory: Some("apps/api".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("a directory the repository has is saved");
    assert_eq!(stored_directory(db.clone(), project.id).await, "apps/api");

    // The provider going away must not block saving.
    drop(server);
    project_service
        .update_project_settings(
            project.id,
            UpdateProjectSettingsParams {
                directory: Some("apps/worker".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("an unreachable provider saves unverified");
    assert_eq!(
        stored_directory(db.clone(), project.id).await,
        "apps/worker"
    );
}

#[tokio::test]
async fn test_update_project_settings_normalizes_blank_directory() {
    // Regression: saving project settings with an empty "Base directory"
    // used to persist "" verbatim, after which every deployment failed with
    // "directory must be a non-empty relative path (got '')".
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let inserted_project = temps_entities::projects::ActiveModel {
        name: Set("Blank Dir Project".to_string()),
        slug: Set("blank-dir-project".to_string()),
        repo_name: Set("blank-dir-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("apps/web".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::DockerCompose),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    project_service
        .update_project_settings(
            inserted_project.id,
            UpdateProjectSettingsParams {
                main_branch: Some("main".to_string()),
                directory: Some(String::new()),
                ..Default::default()
            },
        )
        .await
        .expect("update_project_settings should succeed");

    let stored = temps_entities::projects::Entity::find_by_id(inserted_project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.directory, ".",
        "a blank directory must be stored as the repo-root marker, not \"\""
    );
}

/// `ImageRetentionSettings::effective_default_hours` clamps an
/// out-of-range *global* default instead of failing (see
/// `test_out_of_range_operator_setting_is_clamped` in
/// `docker_cleanup_service`). The *per-project* override validated here
/// is a different, intentional behavior: it rejects rather than clamps,
/// because it comes straight from an operator-typed API/CLI/form value
/// rather than a settings row an admin edited once.
#[tokio::test]
async fn test_update_project_settings_rejects_out_of_range_image_retention_hours() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let inserted_project = temps_entities::projects::ActiveModel {
        name: Set("Retention Validation Project".to_string()),
        slug: Set("retention-validation-project".to_string()),
        repo_name: Set("retention-validation-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set(".".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::DockerCompose),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let update_with_hours = |hours: i32| {
        project_service.update_project_settings(
            inserted_project.id,
            UpdateProjectSettingsParams {
                image_retention_hours: Some(Some(hours)),
                ..Default::default()
            },
        )
    };

    let below_range = update_with_hours(0).await;
    assert!(
        matches!(below_range, Err(ProjectError::InvalidInput(_))),
        "0 hours must be rejected, not clamped"
    );

    let above_range = update_with_hours(8761).await;
    assert!(
        matches!(above_range, Err(ProjectError::InvalidInput(_))),
        "8761 hours must be rejected, not clamped"
    );

    let stored = temps_entities::projects::Entity::find_by_id(inserted_project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.image_retention_hours, None,
        "a rejected update must never reach the database"
    );
}

#[tokio::test]
async fn test_update_project_settings_log_ingest_override_set_lift_reset_and_reject() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let inserted_project = temps_entities::projects::ActiveModel {
        name: Set("Ingest Override Project".to_string()),
        slug: Set("ingest-override-project".to_string()),
        repo_name: Set("ingest-override-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set(".".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::DockerCompose),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let id = inserted_project.id;
    let stored = || async {
        let p = temps_entities::projects::Entity::find_by_id(id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        (p.log_ingest_lines_per_sec, p.log_ingest_kib_per_sec)
    };

    project_service
        .update_project_settings(
            id,
            UpdateProjectSettingsParams {
                log_ingest_lines_per_sec: Some(Some(2_000)),
                log_ingest_kib_per_sec: Some(Some(0)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        stored().await,
        (Some(2_000), Some(0)),
        "0 = unlimited is stored"
    );

    // Omitting a key leaves it; an explicit null returns to the default.
    project_service
        .update_project_settings(
            id,
            UpdateProjectSettingsParams {
                log_ingest_lines_per_sec: Some(None),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stored().await, (None, Some(0)));

    for (lines, kib) in [(Some(Some(-1)), None), (None, Some(Some(1_048_577)))] {
        let rejected = project_service
            .update_project_settings(
                id,
                UpdateProjectSettingsParams {
                    log_ingest_lines_per_sec: lines,
                    log_ingest_kib_per_sec: kib,
                    ..Default::default()
                },
            )
            .await;
        match rejected {
            Err(ProjectError::InvalidInput(msg)) => {
                assert!(msg.contains(&format!("Project {id}")), "{msg}")
            }
            Err(other) => panic!("expected InvalidInput, got {other:?}"),
            Ok(_) => panic!("out-of-range override must be rejected"),
        }
    }
    assert_eq!(
        stored().await,
        (None, Some(0)),
        "rejected updates never write"
    );
}

#[tokio::test]
async fn test_update_git_settings_normalizes_blank_directory() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let inserted_project = temps_entities::projects::ActiveModel {
        name: Set("Blank Git Dir Project".to_string()),
        slug: Set("blank-git-dir-project".to_string()),
        repo_name: Set("blank-git-dir-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("apps/web".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::DockerCompose),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    project_service
        .update_git_settings(
            inserted_project.id,
            None,
            "main".to_string(),
            "test-owner".to_string(),
            "blank-git-dir-repo".to_string(),
            None,
            "/".to_string(), // absolute root, equally invalid downstream
            None,
            Some("https://github.com/test-owner/blank-git-dir-repo".to_string()),
            Some(true),
            None,
            DeployCaller::Platform,
        )
        .await
        .expect("update_git_settings should succeed");

    let stored = temps_entities::projects::Entity::find_by_id(inserted_project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.directory, ".");
    assert!(
        !stored.pull_only_root_directory,
        "root directory must clear the sparse-checkout flag"
    );
}

#[tokio::test]
async fn test_update_git_settings_persists_pull_only_root_directory() {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let inserted_project = temps_entities::projects::ActiveModel {
        name: Set("Sparse Git Dir Project".to_string()),
        slug: Set("sparse-git-dir-project".to_string()),
        repo_name: Set("sparse-git-dir-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set(".".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::DockerCompose),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    project_service
        .update_git_settings(
            inserted_project.id,
            None,
            "main".to_string(),
            "test-owner".to_string(),
            "sparse-git-dir-repo".to_string(),
            None,
            "apps/web".to_string(),
            None,
            Some("https://github.com/test-owner/sparse-git-dir-repo".to_string()),
            Some(true),
            Some(true),
            DeployCaller::Platform,
        )
        .await
        .expect("update_git_settings should persist the sparse-checkout flag");

    let stored = temps_entities::projects::Entity::find_by_id(inserted_project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.directory, "apps/web");
    assert!(stored.pull_only_root_directory);

    project_service
        .update_git_settings(
            inserted_project.id,
            None,
            "main".to_string(),
            "test-owner".to_string(),
            "sparse-git-dir-repo".to_string(),
            None,
            ".".to_string(),
            None,
            Some("https://github.com/test-owner/sparse-git-dir-repo".to_string()),
            Some(true),
            Some(true),
            DeployCaller::Platform,
        )
        .await
        .expect("resetting directory to root should succeed");

    let stored = temps_entities::projects::Entity::find_by_id(inserted_project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.directory, ".");
    assert!(
        !stored.pull_only_root_directory,
        "checking the box at repository root must not persist"
    );
}

#[tokio::test]
async fn changing_compose_public_ports_requests_a_route_reload() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let mock_queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), mock_queue.clone()).await;

    let inserted_project = temps_entities::projects::ActiveModel {
        name: Set("Compose route reload".to_string()),
        slug: Set("compose-route-reload".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set(".".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::DockerCompose),
        preset_config: Set(Some(temps_entities::preset::PresetConfig::DockerCompose(
            temps_entities::preset::DockerComposeConfig {
                public_ports: vec![temps_entities::preset::ComposePublicPort {
                    service: "web".to_string(),
                    port: 80,
                    ..Default::default()
                }],
                ..Default::default()
            },
        ))),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    project_service
        .update_git_settings(
            inserted_project.id,
            None,
            "main".to_string(),
            "owner".to_string(),
            "repo".to_string(),
            None,
            ".".to_string(),
            Some(serde_json::json!({
                "publicPorts": [{ "service": "web", "port": 8080 }]
            })),
            None,
            None,
            None,
            DeployCaller::Platform,
        )
        .await
        .expect("compose port save should succeed");

    let jobs = mock_queue.get_jobs().await;
    assert!(jobs.iter().any(|job| matches!(
        job,
        Job::ForceRouteReload(ForceRouteReloadJob {
            environment_id: None,
            deployment_id: None,
            request_id: None,
        })
    )));
}

/// Assert that the row `id` was free when the code under test returned,
/// before this test's runtime ran anything else.
///
/// `probe`, a `FOR UPDATE NOWAIT` select of that row, runs from another
/// thread on its own connection while this runtime is blocked, as it is in
/// `TestDatabase`'s drop; a transaction left for the pool to roll back
/// still holds its row lock then. On failure this lets the pool roll it
/// back before panicking, so the test reports why instead of hanging in
/// that drop.
async fn assert_row_released(test_db: &TestDatabase, probe: &'static str, id: i32) {
    let Err(reason) = row_lockable_while_blocked(&test_db.database_url, probe, id) else {
        return;
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while test_db
            .db
            .execute(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                probe,
                [id.into()],
            ))
            .await
            .is_err()
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    panic!("the row was still locked when the call returned: {reason}");
}

/// Run `probe` for the row `id` on another thread with its own runtime
/// and connection, blocking the caller until it completes.
fn row_lockable_while_blocked(
    database_url: &str,
    probe: &'static str,
    id: i32,
) -> Result<(), String> {
    let database_url = database_url.to_string();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("lock probe runtime: {error}"))?;
        runtime.block_on(async move {
            let connection = sea_orm::Database::connect(&database_url)
                .await
                .map_err(|error| format!("lock probe connection: {error}"))?;
            let locked = connection
                .execute(Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    probe,
                    [id.into()],
                ))
                .await
                .map(|_| ())
                .map_err(|error| format!("{probe} ({id}): {error}"));
            let _ = connection.close().await;
            locked
        })
    })
    .join()
    .map_err(|_| "lock probe thread panicked".to_string())?
}

#[tokio::test]
async fn deletion_refuses_projects_and_environments_with_delivery_bindings() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations()
        .await
        .expect("test database");
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = temps_entities::projects::ActiveModel {
        name: Set("Delivered Project".to_string()),
        slug: Set("delivered-project".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        preset: Set(Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        source_type: Set(temps_entities::source_type::SourceType::Git),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert project");
    db.execute(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "INSERT INTO environments (name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) VALUES ('staging', 'staging', 'staging', 'staging.example.test', '[]', now(), now(), $1)",
        [project.id.into()],
    ))
    .await
    .expect("insert environment");
    let environment = temps_entities::environments::Entity::find()
        .filter(temps_entities::environments::Column::ProjectId.eq(project.id))
        .one(db.as_ref())
        .await
        .expect("select environment")
        .expect("environment row");
    let provider = dns_providers::ActiveModel {
        name: Set("Manual".into()),
        provider_type: Set("manual".into()),
        credentials: Set("{}".into()),
        is_active: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert DNS provider");
    let profile = delivery_profiles::ActiveModel {
        name: Set("Direct".into()),
        provider_kind: Set("direct".into()),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert delivery profile");
    let custom_domain = temps_entities::project_custom_domains::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        domain: Set("app.example.test".into()),
        status: Set("active".into()),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert custom domain");
    let binding = domain_delivery_bindings::ActiveModel {
        hostname: Set("app.example.test".into()),
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        custom_domain_id: Set(custom_domain.id),
        profile_id: Set(profile.id),
        profile_source: Set("project".into()),
        dns_provider_id: Set(provider.id),
        zone: Set("example.test".into()),
        origin_target: Set("192.0.2.42".into()),
        record_type: Set("A".into()),
        proxied: Set(false),
        status: Set("dns_configured".into()),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert delivery binding");

    let error = service
        .begin_project_deletion(project.id)
        .await
        .expect_err("a project with delivery bindings must not be fenced for deletion");
    assert!(
        matches!(
            &error,
            ProjectError::DeliveryBindingsExist { project_id, binding_count: 1, hostnames, binding_ids }
                if *project_id == project.id
                    && hostnames == &vec!["app.example.test".to_string()]
                    && binding_ids == &vec![binding.id]
        ),
        "unexpected error: {error}"
    );
    let message = error.to_string();
    assert!(
        message.contains(&format!("app.example.test (binding {})", binding.id)),
        "{message}"
    );
    assert!(message.contains("DNS management permissions"), "{message}");
    // The refusal ended its transaction before returning.
    assert_row_released(
        &test_db,
        "SELECT id FROM projects WHERE id = $1 FOR UPDATE NOWAIT",
        project.id,
    )
    .await;
    let unfenced = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .expect("select project")
        .expect("project row");
    assert!(
        !unfenced.is_deleted,
        "the guard must run before the deletion fence"
    );
    assert!(matches!(
        service.delete_project(project.id, &project.name).await,
        Err(ProjectError::DeliveryBindingsExist { .. })
    ));

    let environment_service =
        temps_environments::EnvironmentService::new(db.clone(), service.config_service.clone());
    let env_error = environment_service
        .delete_environment(project.id, environment.id)
        .await
        .expect_err("an environment with delivery bindings must not be soft-deleted");
    assert!(matches!(
        env_error,
        temps_environments::EnvironmentError::DeliveryBindingsExist { environment_id, .. }
            if environment_id == environment.id
    ));
    assert_row_released(
        &test_db,
        "SELECT id FROM environments WHERE id = $1 FOR UPDATE NOWAIT",
        environment.id,
    )
    .await;
    let problem = temps_core::problemdetails::Problem::from(error);
    assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
}

#[tokio::test]
async fn cloudflare_capability_reports_setup_and_future_default() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations()
        .await
        .expect("test database");
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let missing = service
        .cloudflare_project_capability()
        .await
        .expect("capability query");
    assert!(!missing.configured);
    assert!(!missing.default_enabled);
    assert_eq!(missing.setup_path.as_deref(), Some("/dns-providers"));

    let app_settings = temps_config::AppSettings {
        cloudflare_new_projects: true,
        ..Default::default()
    };
    settings::ActiveModel {
        id: Set(1),
        data: Set(app_settings.to_json()),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
    }
    .insert(db.as_ref())
    .await
    .expect("save future-project default");
    dns_providers::ActiveModel {
        name: Set("Cloudflare".into()),
        provider_type: Set("cloudflare".into()),
        credentials: Set("{}".into()),
        is_active: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("save active DNS provider");
    let no_profile = service
        .cloudflare_project_capability()
        .await
        .expect("capability query");
    assert!(!no_profile.configured);
    assert!(no_profile.default_enabled);
    assert_eq!(no_profile.setup_path.as_deref(), Some("/delivery-profiles"));

    delivery_profiles::ActiveModel {
        name: Set("Cloudflare".into()),
        provider_kind: Set("cloudflare".into()),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("save delivery profile");
    let ready = service
        .cloudflare_project_capability()
        .await
        .expect("capability query");
    assert!(ready.configured);
    assert!(ready.default_enabled);
    assert!(ready.reason.is_none());

    settings::Entity::update_many()
        .col_expr(
            settings::Column::Data,
            sea_orm::sea_query::Expr::value(
                temps_config::AppSettings {
                    bunny_new_projects: true,
                    ..Default::default()
                }
                .to_json(),
            ),
        )
        .filter(settings::Column::Id.eq(1))
        .exec(db.as_ref())
        .await
        .expect("switch future default to Bunny");
    let no_bunny = service
        .cloudflare_project_capability()
        .await
        .expect("capability query");
    assert!(!no_bunny.bunny_configured);
    assert!(no_bunny.bunny_default_enabled);
    delivery_profiles::ActiveModel {
        name: Set("Bunny".into()),
        provider_kind: Set("bunny".into()),
        bunny_pull_zone_id: Set(Some(42)),
        bunny_hostname: Set(Some("temps-edge.b-cdn.net".into())),
        bunny_api_key_encrypted: Set(Some("encrypted-test-key".into())),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("save Bunny profile");
    let bunny_ready = service
        .cloudflare_project_capability()
        .await
        .expect("capability query");
    assert!(bunny_ready.bunny_configured);
    assert!(bunny_ready.bunny_default_enabled);
    assert!(!bunny_ready.default_enabled);
}

/// An instance default that points at a provider that is not set up must
/// not make project creation fail: importers and the starter project never
/// mention delivery. An explicit request for the same provider still fails.
#[tokio::test]
async fn create_project_degrades_an_unusable_inherited_delivery_default() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations()
        .await
        .expect("test database");
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let set_defaults = |cloudflare: bool, bunny: bool| {
        let db = db.clone();
        async move {
            let data = temps_config::AppSettings {
                cloudflare_new_projects: cloudflare,
                bunny_new_projects: bunny,
                ..Default::default()
            }
            .to_json();
            settings::Entity::delete_many()
                .exec(db.as_ref())
                .await
                .expect("clear settings");
            settings::ActiveModel {
                id: Set(1),
                data: Set(data),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
            }
            .insert(db.as_ref())
            .await
            .expect("save delivery defaults");
        }
    };
    let delivery_profile_of = |project_id: i32| {
        let db = db.clone();
        async move {
            project_delivery_settings::Entity::find_by_id(project_id)
                .one(db.as_ref())
                .await
                .expect("select delivery settings")
                .and_then(|row| row.default_profile_id)
        }
    };

    set_defaults(true, false).await;
    let inherited = service
        .create_project(create_request("Inherited Cloudflare"))
        .await
        .expect("an unusable inherited Cloudflare default must not block creation");
    assert_eq!(delivery_profile_of(inherited.id).await, None);

    let mut explicit = create_request("Explicit Cloudflare");
    explicit.delivery_provider = Some("cloudflare".into());
    match service.create_project(explicit).await {
        Err(ProjectError::InvalidInput(message)) => {
            assert!(message.contains("Cloudflare DNS provider"), "{message}");
            assert!(message.contains("Explicit Cloudflare"), "{message}");
        }
        Err(other) => panic!("expected InvalidInput for explicit Cloudflare, got {other:?}"),
        Ok(project) => panic!(
            "explicit Cloudflare without a provider created project {}",
            project.id
        ),
    }
    let mut legacy_explicit = create_request("Legacy Cloudflare");
    legacy_explicit.cloudflare_enabled = Some(true);
    assert!(matches!(
        service.create_project(legacy_explicit).await,
        Err(ProjectError::InvalidInput(_))
    ));

    set_defaults(false, true).await;
    let inherited_bunny = service
        .create_project(create_request("Inherited Bunny"))
        .await
        .expect("an unusable inherited Bunny default must not block creation");
    assert_eq!(delivery_profile_of(inherited_bunny.id).await, None);
    let mut explicit_bunny = create_request("Explicit Bunny");
    explicit_bunny.delivery_provider = Some("bunny".into());
    match service.create_project(explicit_bunny).await {
        Err(ProjectError::InvalidInput(message)) => {
            assert!(message.contains("Bunny delivery profile"), "{message}");
        }
        Err(other) => panic!("expected InvalidInput for explicit Bunny, got {other:?}"),
        Ok(project) => panic!(
            "explicit Bunny without a profile created project {}",
            project.id
        ),
    }

    // Once Bunny is usable, the legacy Cloudflare opt-out keeps the Bunny
    // default instead of switching delivery off entirely.
    let bunny_profile = delivery_profiles::ActiveModel {
        name: Set("Bunny".into()),
        provider_kind: Set("bunny".into()),
        bunny_pull_zone_id: Set(Some(42)),
        bunny_hostname: Set(Some("edge.example.com".into())),
        bunny_api_key_encrypted: Set(Some("encrypted-test-key".into())),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("save Bunny profile");
    let mut opted_out_of_cloudflare = create_request("Legacy Opt Out");
    opted_out_of_cloudflare.cloudflare_enabled = Some(false);
    let with_bunny = service
        .create_project(opted_out_of_cloudflare)
        .await
        .expect("create with Bunny default");
    assert_eq!(
        delivery_profile_of(with_bunny.id).await,
        Some(bunny_profile.id)
    );
}

// ── GroupFilter enum tests ──────────────────────────────────────────────

#[test]
fn group_filter_ungrouped_and_in_group_are_distinct_variants() {
    // Regression: ensure GroupFilter::Ungrouped and InGroup(id) are
    // distinct and don't accidentally match each other.
    assert!(
        !matches!(GroupFilter::Ungrouped, GroupFilter::InGroup(_)),
        "Ungrouped must not match InGroup"
    );
    assert!(
        !matches!(GroupFilter::InGroup(1), GroupFilter::Ungrouped),
        "InGroup must not match Ungrouped"
    );
    // InGroup preserves the group id.
    assert!(
        matches!(GroupFilter::InGroup(42), GroupFilter::InGroup(42)),
        "InGroup(42) must match InGroup(42)"
    );
}

/// Until post-migration maintenance has dropped the telemetry foreign keys, a
/// project delete is refused before anything is fenced or torn down: the
/// cascade would lock every chunk of the telemetry tables in one transaction.
/// Once they are gone the same delete goes through.
#[tokio::test]
async fn project_deletion_waits_for_the_telemetry_foreign_keys_to_be_dropped() {
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = temps_entities::projects::ActiveModel {
        name: Set("Detach Pending".to_string()),
        slug: Set("detach-pending".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    // The state between the migration and the post-migration step.
    db.execute_unprepared(
        "ALTER TABLE request_logs ADD CONSTRAINT fk_request_logs_project_id \
         FOREIGN KEY (project_id) REFERENCES projects(id) ON DELETE CASCADE NOT VALID",
    )
    .await
    .unwrap();

    let refused = service.begin_project_deletion(project.id).await;
    match &refused {
        Err(ProjectError::TelemetryDetachPending {
            project_id,
            foreign_keys,
        }) => {
            assert_eq!(*project_id, project.id);
            assert_eq!(
                foreign_keys,
                &vec!["request_logs.fk_request_logs_project_id".to_string()]
            );
        }
        other => panic!("expected TelemetryDetachPending, got {other:?}"),
    }
    let message = refused.unwrap_err().to_string();
    assert!(message.contains("temps migrate"), "{message}");
    let untouched = temps_entities::projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("a refused delete leaves the project in place");
    assert!(!untouched.is_deleted, "a refused delete must not fence");
    assert!(matches!(
        service.delete_project(project.id, &project.name).await,
        Err(ProjectError::TelemetryDetachPending { .. })
    ));

    db.execute_unprepared("ALTER TABLE request_logs DROP CONSTRAINT fk_request_logs_project_id")
        .await
        .unwrap();
    service.begin_project_deletion(project.id).await.unwrap();
    service
        .delete_project(project.id, &project.name)
        .await
        .unwrap();
    assert!(temps_entities::projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn routing_defaults_require_admin_for_a_socket_granted_project() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![project_for_hosting_lock_test("node-daemon")]])
            .into_connection(),
    );
    let service = create_test_services(db, Arc::new(MockJobQueue::new()))
        .await
        .with_docker_socket_grant(temps_core::docker_socket_grant::DockerSocketGrant::parse(
            Some("node-daemon"),
        ));
    let config = serde_json::from_value(
        serde_json::json!({"loadBalancing": {"strategy": "preferred_nodes"}}),
    )
    .unwrap();
    let error = service
        .update_project_deployment_config(
            10,
            config,
            temps_config::CeilingEnforcement::Bypass,
            DeployCaller::ProjectWriter,
        )
        .await
        .err()
        .expect("project writer must be denied");
    assert!(
        matches!(error, ProjectError::DockerSocketWriteRequiresAdmin { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn deployment_config_writers_lock_before_merging_and_commit_before_returning() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_entities::deployment_config::{DeploymentConfig, LoadBalancingConfig};
    for writer in [
        "config",
        "automatic",
        "resources_by_id",
        "resources_by_slug",
    ] {
        let mut project = project_for_hosting_lock_test("concurrent-settings");
        project.deployment_config = Some(DeploymentConfig {
            load_balancing: Some(LoadBalancingConfig {
                preferred_node_ids: vec![7, 0],
                ..Default::default()
            }),
            ..Default::default()
        });
        let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
        if writer != "automatic" {
            mock = mock.append_query_results([Vec::<temps_entities::settings::Model>::new()]);
        }
        let db = Arc::new(
            mock.append_query_results([vec![project.clone()], vec![project]])
                .into_connection(),
        );
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        match writer {
            "config" => {
                service
                    .update_project_deployment_config(
                        10,
                        serde_json::from_value(serde_json::json!({"memoryLimit": 512})).unwrap(),
                        temps_config::CeilingEnforcement::Enforce,
                        DeployCaller::ProjectWriter,
                    )
                    .await
                    .unwrap();
            }
            "automatic" => {
                service
                    .update_automatic_deploy(10, true, DeployCaller::ProjectWriter)
                    .await
                    .unwrap();
            }
            _ => {
                service
                    .update_deployment_settings(
                        if writer == "resources_by_id" {
                            "10"
                        } else {
                            "concurrent-settings"
                        },
                        UpdateDeploymentSettingsRequest {
                            cpu_request: None,
                            cpu_limit: None,
                            memory_request: None,
                            memory_limit: Some(512),
                        },
                        temps_config::CeilingEnforcement::Enforce,
                    )
                    .await
                    .unwrap();
            }
        }
        drop(service);
        let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
        if writer != "automatic" {
            let first = transactions[0].statements();
            assert_eq!(
                first.len(),
                1,
                "settings must be read outside the transaction"
            );
            assert!(first[0].sql.contains("settings"));
        }
        let writes = transactions
            .iter()
            .map(|txn| format!("{txn:?}"))
            .filter(|txn| txn.contains("UPDATE "))
            .collect::<Vec<_>>();
        assert_eq!(writes.len(), 1, "{writer}: {transactions:?}");
        let write = &writes[0];
        assert!(
            write.contains("BEGIN") && write.contains("FOR UPDATE") && write.contains("COMMIT"),
            "{writer} must merge and save in the same locked transaction: {write}"
        );
        let update = transactions
            .iter()
            .flat_map(|txn| txn.statements())
            .find(|statement| statement.sql.starts_with("UPDATE "))
            .unwrap();
        let config = update
            .values
            .as_ref()
            .unwrap()
            .0
            .iter()
            .find_map(|value| {
                if let sea_orm::Value::Json(Some(json)) = value {
                    json.get("loadBalancing")
                        .map(|policy| policy["preferredNodeIds"].clone())
                } else {
                    None
                }
            })
            .expect("UPDATE must bind the routing config");
        assert_eq!(config, serde_json::json!([7, 0]), "{writer}");
    }
}

/// `PUT /projects/{id}` without `repo_owner`/`repo_name` used to store the
/// literal "unknown" for both, detaching the project from its repository.
#[tokio::test]
async fn update_project_keeps_the_repository_when_it_is_omitted() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = temps_entities::projects::ActiveModel {
        name: Set("Repo Project".to_string()),
        slug: Set("repo-project".to_string()),
        repo_name: Set("service-repo".to_string()),
        repo_owner: Set("service-owner".to_string()),
        directory: Set("/".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let request = |repo_owner: Option<&str>, repo_name: Option<&str>| CreateProjectRequest {
        cloudflare_enabled: None,
        delivery_provider: None,
        deployment_api_access: None,
        name: "Repo Project Renamed".to_string(),
        expected_slug: None,
        repo_name: repo_name.map(str::to_string),
        repo_owner: repo_owner.map(str::to_string),
        directory: "/".to_string(),
        main_branch: "main".to_string(),
        preset: Preset::Nixpacks.to_string(),
        preset_config: None,
        environment_variables: None,
        git_url: None,
        git_provider_connection_id: None,
        automatic_deploy: false,
        exposed_port: None,
        cpu_request: None,
        cpu_limit: None,
        memory_request: None,
        memory_limit: None,
        is_public_repo: None,
        storage_service_ids: vec![],
        storage_service_claim_ids: vec![],
        storage_service_claim_user_id: None,
        storage_service_env_aliases: Default::default(),
        source_type: temps_entities::source_type::SourceType::Git,
        template_slug: None,
        hosting: Default::default(),
    };

    project_service
        .update_project(
            project.id,
            request(None, None),
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .expect("an update that omits the repository succeeds");
    let stored = temps_entities::projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.name, "Repo Project Renamed");
    assert_eq!(stored.repo_owner, "service-owner");
    assert_eq!(stored.repo_name, "service-repo");

    // A repository that is sent is still applied.
    project_service
        .update_project(
            project.id,
            request(Some("other-owner"), Some("other-repo")),
            temps_core::docker_socket_grant::DeployCaller::default(),
        )
        .await
        .expect("an update that names the repository succeeds");
    let stored = temps_entities::projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.repo_owner, "other-owner");
    assert_eq!(stored.repo_name, "other-repo");
}

/// `PUT /projects/{id}` with only a top-level `build_command` and no
/// `preset_config` must keep the stored install command and output
/// directory; it used to replace the stored configuration with just the
/// build command.
#[tokio::test]
async fn update_project_with_only_a_build_command_keeps_the_stored_build_settings() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    use temps_presets::stored_preset::StoredPresetConfigExt;
    let stored_config = temps_entities::preset::PresetConfig::parse_for_preset(
        &Preset::Vite,
        &serde_json::json!({
            "buildCommand": "npm run build",
            "installCommand": "npm ci",
            "outputDir": "dist",
        }),
    )
    .unwrap();
    let project = temps_entities::projects::ActiveModel {
        name: Set("Vite Project".to_string()),
        slug: Set("vite-project".to_string()),
        repo_name: Set("web".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        git_provider_connection_id: Set(None),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Vite),
        preset_config: Set(Some(stored_config)),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    project_service
        .update_project_with_build_settings(
            project.id,
            CreateProjectRequest {
                cloudflare_enabled: None,
                delivery_provider: None,
                deployment_api_access: None,
                name: "Vite Project".to_string(),
                expected_slug: None,
                repo_name: None,
                repo_owner: None,
                directory: "/".to_string(),
                main_branch: "main".to_string(),
                preset: Preset::Vite.to_string(),
                preset_config: None,
                environment_variables: None,
                git_url: None,
                git_provider_connection_id: None,
                automatic_deploy: false,
                exposed_port: None,
                cpu_request: None,
                cpu_limit: None,
                memory_request: None,
                memory_limit: None,
                is_public_repo: None,
                storage_service_ids: vec![],
                storage_service_claim_ids: vec![],
                storage_service_claim_user_id: None,
                storage_service_env_aliases: Default::default(),
                source_type: temps_entities::source_type::SourceType::Git,
                template_slug: None,
                hosting: Default::default(),
            },
            TopLevelBuildSettings {
                build_command: Some("pnpm build".to_string()),
                install_command: None,
                output_dir: None,
            },
            temps_core::docker_socket_grant::DeployCaller::default(),
            GitSourceGrant::trusted(),
        )
        .await
        .expect("an update with only a build command succeeds");

    let stored = temps_entities::projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let config = serde_json::to_value(stored.preset_config.expect("config kept")).unwrap();
    assert_eq!(config["buildCommand"], "pnpm build");
    assert_eq!(config["installCommand"], "npm ci");
    assert_eq!(config["outputDir"], "dist");
}

/// A project update keeps its storage links, so it refuses variable aliases
/// for them instead of answering success and dropping them, whichever caller
/// reaches the update path, and before touching the database.
#[tokio::test]
async fn a_project_update_refuses_storage_aliases_instead_of_dropping_them() {
    use sea_orm::{DatabaseBackend, MockDatabase};

    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let service = create_test_services(db, Arc::new(MockJobQueue::new())).await;
    let request = |aliases: BTreeMap<i32, BTreeMap<String, String>>| CreateProjectRequest {
        cloudflare_enabled: None,
        delivery_provider: None,
        deployment_api_access: None,
        name: "Updated".to_string(),
        expected_slug: None,
        repo_name: None,
        repo_owner: None,
        directory: "/".to_string(),
        main_branch: "main".to_string(),
        preset: Preset::Nixpacks.to_string(),
        preset_config: None,
        environment_variables: None,
        git_url: None,
        git_provider_connection_id: None,
        automatic_deploy: false,
        exposed_port: None,
        cpu_request: None,
        cpu_limit: None,
        memory_request: None,
        memory_limit: None,
        is_public_repo: None,
        storage_service_ids: vec![12],
        storage_service_env_aliases: aliases,
        storage_service_claim_ids: vec![],
        storage_service_claim_user_id: None,
        source_type: temps_entities::source_type::SourceType::Git,
        template_slug: None,
        hosting: Default::default(),
    };

    let asked = BTreeMap::from([
        (
            12,
            BTreeMap::from([("DATABASE_URL".to_string(), "POSTGRES_URL".to_string())]),
        ),
        (13, BTreeMap::new()),
    ]);
    let Err(error) = service
        .update_project(4, request(asked), DeployCaller::default())
        .await
    else {
        panic!("aliases on an update are refused");
    };
    match &error {
        ProjectError::StorageAliasesOnUpdate {
            project_id,
            service_ids,
        } => {
            assert_eq!(*project_id, 4);
            assert_eq!(service_ids, &vec![12]);
        }
        other => panic!("expected StorageAliasesOnUpdate, got {other:?}"),
    }
    assert!(error.to_string().contains("temps services link"), "{error}");

    // No aliases, or only empty ones, pass the check (and reach the
    // database, which this mock has nothing for).
    let empty = BTreeMap::from([(12, BTreeMap::new())]);
    for aliases in [BTreeMap::new(), empty] {
        assert!(!matches!(
            service
                .update_project(4, request(aliases), DeployCaller::default())
                .await,
            Err(ProjectError::StorageAliasesOnUpdate { .. })
        ));
    }
}

/// An invalid storage alias on a new project is the caller's mistake: a
/// 400 before anything is written, not a 500 after the project exists.
#[tokio::test]
async fn a_new_project_refuses_an_invalid_storage_alias_before_writing() {
    use sea_orm::{DatabaseBackend, MockDatabase};

    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let service = create_test_services(db, Arc::new(MockJobQueue::new())).await;
    let request = |aliases: BTreeMap<i32, BTreeMap<String, String>>| CreateProjectRequest {
        cloudflare_enabled: None,
        delivery_provider: None,
        deployment_api_access: None,
        name: "shop".to_string(),
        expected_slug: None,
        repo_name: None,
        repo_owner: None,
        directory: "/".to_string(),
        main_branch: "main".to_string(),
        preset: Preset::Nixpacks.to_string(),
        preset_config: None,
        environment_variables: None,
        git_url: None,
        git_provider_connection_id: None,
        automatic_deploy: false,
        exposed_port: None,
        cpu_request: None,
        cpu_limit: None,
        memory_request: None,
        memory_limit: None,
        is_public_repo: None,
        storage_service_ids: vec![12],
        storage_service_env_aliases: aliases,
        storage_service_claim_ids: vec![],
        storage_service_claim_user_id: None,
        source_type: temps_entities::source_type::SourceType::Git,
        template_slug: None,
        hosting: Default::default(),
    };
    for aliases in [
        // Not a variable name.
        BTreeMap::from([(
            12,
            BTreeMap::from([("BAD-NAME".to_string(), "POSTGRES_URL".to_string())]),
        )]),
        // A service the project does not link.
        BTreeMap::from([(
            13,
            BTreeMap::from([("DATABASE_URL".to_string(), "POSTGRES_URL".to_string())]),
        )]),
    ] {
        let Err(error) = service.create_project(request(aliases)).await else {
            panic!("an invalid alias is refused");
        };
        assert!(
            matches!(error, ProjectError::InvalidInput(_)),
            "a 400, not {error:?}"
        );
    }
}

/// Makes the next `failures` deletes of a project row fail with a real
/// PostgreSQL deadlock error, as a delete aborted by a concurrent deployment
/// would. A sequence counts the attempts because it is not rolled back with
/// the aborted transaction.
async fn fail_project_deletes_with_a_deadlock(db: &sea_orm::DatabaseConnection, failures: i64) {
    db.execute_unprepared(&format!(
        "CREATE SEQUENCE project_delete_attempts; \
         CREATE FUNCTION fail_project_delete() RETURNS trigger AS $$ \
         BEGIN \
           IF nextval('project_delete_attempts') <= {failures} THEN \
             RAISE EXCEPTION 'deadlock detected' USING ERRCODE = '40P01'; \
           END IF; \
           RETURN OLD; \
         END $$ LANGUAGE plpgsql; \
         CREATE TRIGGER fail_project_delete BEFORE DELETE ON projects \
           FOR EACH ROW EXECUTE FUNCTION fail_project_delete();"
    ))
    .await
    .unwrap();
}

async fn insert_project_to_delete(db: &sea_orm::DatabaseConnection, slug: &str) -> projects::Model {
    temps_entities::projects::ActiveModel {
        name: Set(format!("Delete {slug}")),
        slug: Set(slug.to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        main_branch: Set("main".to_string()),
        directory: Set("/".to_string()),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

async fn purge_rows(db: &sea_orm::DatabaseConnection, project_id: i32) -> i64 {
    db.query_one(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT count(*) AS count FROM project_data_purges WHERE project_id = $1",
        [project_id.into()],
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get::<i64>("", "count")
    .unwrap()
}

/// A project delete that meets a deadlock on its first attempt is retried in
/// a fresh transaction and ends with the project fully gone, its background
/// purge queued exactly once.
#[tokio::test]
async fn a_project_delete_that_meets_a_deadlock_is_retried_to_completion() {
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = insert_project_to_delete(db.as_ref(), "deadlocked-once").await;
    fail_project_deletes_with_a_deadlock(db.as_ref(), 1).await;

    service.begin_project_deletion(project.id).await.unwrap();
    service
        .delete_project(project.id, &project.name)
        .await
        .unwrap();

    assert!(projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .is_none());
    assert_eq!(purge_rows(db.as_ref(), project.id).await, 1);
}

/// When every attempt meets a deadlock, the delete gives up with a typed
/// error naming the project, and nothing is removed: the project row is
/// there and no purge was queued, so a later delete can finish it.
#[tokio::test]
async fn a_project_delete_that_keeps_meeting_deadlocks_removes_nothing_and_names_the_project() {
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = insert_project_to_delete(db.as_ref(), "deadlocked-always").await;
    fail_project_deletes_with_a_deadlock(db.as_ref(), i64::from(i32::MAX)).await;

    service.begin_project_deletion(project.id).await.unwrap();
    let result = service.delete_project(project.id, &project.name).await;
    match &result {
        Err(ProjectError::DeleteContended {
            project_id,
            attempts,
            ..
        }) => {
            assert_eq!(*project_id, project.id);
            assert_eq!(*attempts, 4);
        }
        other => panic!("expected DeleteContended, got {other:?}"),
    }
    let message = result.unwrap_err().to_string();
    assert!(
        message.contains(&format!("Project {}", project.id)),
        "{message}"
    );

    let kept = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("every attempt rolled back, so the project row is still there");
    assert!(kept.is_deleted, "the project stays fenced for a retry");
    assert_eq!(purge_rows(db.as_ref(), project.id).await, 0);
    assert!(
        message.contains("deleting it again will finish the delete"),
        "{message}"
    );

    // Until a delete finishes it, every read answers the half-deleted project
    // as gone, so nothing can find, list or deploy it while it is half there.
    assert!(
        matches!(
            service.get_project(project.id).await,
            Err(ProjectError::NotFound(_))
        ),
        "by ID"
    );
    assert!(
        matches!(
            service.get_project_by_slug(&project.slug).await,
            Err(ProjectError::NotFound(_))
        ),
        "by slug"
    );
    let (listed, total) = service
        .get_projects_paginated_filtered(
            1,
            100,
            ProjectVisibility::default(),
            None,
            None,
            Default::default(),
        )
        .await
        .unwrap();
    assert!(
        listed.iter().all(|listed| listed.id != project.id) && total == 0,
        "lists leave it out"
    );
    assert!(
        service.get_projects().await.unwrap().is_empty(),
        "the unpaginated list leaves it out"
    );
    assert!(
        matches!(
            service
                .trigger_pipeline(project.id, 1, None, None, None)
                .await,
            Err(ProjectError::NotFound(_))
        ),
        "a deploy to it is refused as not found"
    );
    assert_eq!(
        service
            .get_project_for_deletion(project.id)
            .await
            .unwrap()
            .id,
        project.id,
        "only a delete still finds it, to finish it"
    );

    // Once the conflict is gone, the same delete finishes it.
    db.execute_unprepared("DROP TRIGGER fail_project_delete ON projects")
        .await
        .unwrap();
    service
        .delete_project(project.id, &project.name)
        .await
        .unwrap();
    assert!(projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .is_none());
}

// --- One call: a project with its managed services and variables ---------

/// A short random suffix, so the names of the services (and so of their
/// containers and volumes) these tests create are their own.
fn one_call_suffix() -> String {
    Uuid::new_v4().simple().to_string()[..10].to_string()
}

fn new_managed_service(
    name: &str,
    service_type: temps_providers::externalsvc::ServiceType,
    parameters: serde_json::Value,
    env_aliases: &[(&str, &str)],
) -> crate::services::types::NewManagedService {
    crate::services::types::NewManagedService {
        request: temps_providers::CreateExternalServiceRequest {
            name: name.to_string(),
            service_type,
            version: None,
            parameters: serde_json::from_value(parameters).expect("parameters are an object"),
            node_id: None,
            topology: "standalone".to_string(),
            members: Vec::new(),
        },
        env_aliases: env_aliases
            .iter()
            .map(|(app, injected)| (app.to_string(), injected.to_string()))
            .collect(),
    }
}

fn managed_services(
    services: Vec<crate::services::types::NewManagedService>,
) -> crate::services::types::NewManagedServices {
    crate::services::types::NewManagedServices {
        services,
        created_by_user_id: None,
    }
}

/// Names of the containers and volumes on this Docker whose name contains
/// `suffix`, i.e. those created for the services of one test.
/// Names of the running containers whose names carry `suffix`; a stopped one
/// is left out.
async fn running_containers_named(suffix: &str) -> Vec<String> {
    let docker = bollard::Docker::connect_with_local_defaults()
        .expect("a Docker client for the daemon these tests run against");
    let filters = std::collections::HashMap::from([
        ("name".to_string(), vec![suffix.to_string()]),
        ("status".to_string(), vec!["running".to_string()]),
    ]);
    docker
        .list_containers(Some(
            bollard::query_parameters::ListContainersOptionsBuilder::new()
                .all(false)
                .filters(&filters)
                .build(),
        ))
        .await
        .expect("listing running containers")
        .into_iter()
        .flat_map(|container| container.names.unwrap_or_default())
        .collect()
}

async fn docker_resources_named(suffix: &str) -> (Vec<String>, Vec<String>) {
    let docker = bollard::Docker::connect_with_local_defaults()
        .expect("a Docker client for the daemon these tests run against");
    let filters = std::collections::HashMap::from([("name".to_string(), vec![suffix.to_string()])]);
    let containers = docker
        .list_containers(Some(
            bollard::query_parameters::ListContainersOptionsBuilder::new()
                .all(true)
                .filters(&filters)
                .build(),
        ))
        .await
        .expect("listing containers")
        .into_iter()
        .flat_map(|container| container.names.unwrap_or_default())
        .collect();
    let volumes = docker
        .list_volumes(Some(
            bollard::query_parameters::ListVolumesOptionsBuilder::new()
                .filters(&filters)
                .build(),
        ))
        .await
        .expect("listing volumes")
        .volumes
        .unwrap_or_default()
        .into_iter()
        .map(|volume| volume.name)
        .collect();
    (containers, volumes)
}

/// Success: one call creates the project, its managed service (running, in a
/// container), the link with its aliases, and the variables.
#[tokio::test]
async fn one_call_creates_the_project_its_managed_service_link_and_variables() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let suffix = one_call_suffix();
    let cache_name = format!("onecall-cache-{suffix}");
    let mut request = create_request(&format!("One Call {suffix}"));
    request.environment_variables = Some(vec![CreateProjectEnvVar::plain(
        "API_URL",
        "https://api.example.com",
    )]);

    let created = project_service
        .create_project_with_services_as(
            request,
            managed_services(vec![new_managed_service(
                &cache_name,
                temps_providers::externalsvc::ServiceType::Redis,
                serde_json::json!({}),
                &[("REDIS_URL", "CACHE_URL")],
            )]),
            &SlugClaimCaller::project_writer(),
            GitSourceGrant::trusted(),
        )
        .await;

    // Gather what exists, then remove it before asserting, so a failed
    // assertion leaves no container behind.
    let (project, services) = match created {
        Ok(created) => created,
        Err(error) => {
            let leftovers = docker_resources_named(&suffix).await;
            panic!("one-call creation failed: {error}; Docker resources left: {leftovers:?}");
        }
    };
    let links = project_services::Entity::find()
        .filter(project_services::Column::ProjectId.eq(project.id))
        .all(db.as_ref())
        .await
        .unwrap();
    let variables = env_vars::Entity::find()
        .filter(env_vars::Column::ProjectId.eq(project.id))
        .all(db.as_ref())
        .await
        .unwrap();
    let running = running_containers_named(&suffix).await;
    projects::Entity::delete_by_id(project.id)
        .exec(db.as_ref())
        .await
        .unwrap();
    for service in &services {
        project_service
            .external_service_manager
            .delete_service_and_links(service.id, &[project.id])
            .await
            .expect("removing the test's service");
    }

    assert_eq!(services.len(), 1, "{services:?}");
    let cache = &services[0];
    assert_eq!(cache.name, cache_name);
    assert_eq!(links.len(), 1, "the new service is linked: {links:?}");
    assert_eq!(links[0].service_id, cache.id);
    assert_eq!(
        links[0].env_aliases,
        serde_json::json!({"REDIS_URL": "CACHE_URL"}),
        "the link carries the aliases sent with the service"
    );
    assert_eq!(
        variables.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(),
        vec!["API_URL"]
    );
    assert!(
        !running.is_empty(),
        "the service runs in a container named for it, still running when checked"
    );
}

/// All or nothing: the second service fails to start after the project row
/// and the first service (with its container) exist. Nothing is left: no
/// project, environment, variable or link, and neither service nor any
/// container or volume they had; a service the request only linked by id is
/// untouched.
#[tokio::test]
async fn a_service_that_fails_to_start_leaves_nothing_the_call_created() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let suffix = one_call_suffix();
    let cache_name = format!("onecall-cache-{suffix}");
    let database_name = format!("onecall-db-{suffix}");
    let now = chrono::Utc::now();
    // Linked by id only: never this call's to remove. No container behind it.
    let existing = external_services::ActiveModel {
        name: Set(format!("onecall-existing-{suffix}")),
        service_type: Set("mongodb".to_string()),
        status: Set("running".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let project_name = format!("One Call {suffix}");
    let mut request = create_request(&project_name);
    request.storage_service_ids = vec![existing.id];
    request.environment_variables = Some(vec![CreateProjectEnvVar::plain(
        "API_URL",
        "https://api.example.com",
    )]);

    let error = project_service
        .create_project_with_services_as(
            request,
            managed_services(vec![
                new_managed_service(
                    &cache_name,
                    temps_providers::externalsvc::ServiceType::Redis,
                    serde_json::json!({}),
                    &[],
                ),
                // An image that cannot be pulled: valid input, fails to start.
                new_managed_service(
                    &database_name,
                    temps_providers::externalsvc::ServiceType::Postgres,
                    serde_json::json!({"docker_image": "registry.invalid/temps-test/none:never"}),
                    &[],
                ),
            ]),
            &SlugClaimCaller::project_writer(),
            GitSourceGrant::trusted(),
        )
        .await
        .map(|(project, _)| project.id)
        .expect_err("the second service cannot start");

    let (containers, volumes) = docker_resources_named(&suffix).await;
    assert!(
        matches!(
            &error,
            ProjectError::ManagedServiceCreationFailed { service_name, .. }
                if service_name == &database_name
        ),
        "{error}"
    );
    assert!(
        containers.is_empty() && volumes.is_empty(),
        "no container or volume of the call's services is left: {containers:?} {volumes:?}"
    );
    assert_eq!(
        projects::Entity::find()
            .filter(projects::Column::Name.eq(&project_name))
            .count(db.as_ref())
            .await
            .unwrap(),
        0,
        "the project row is gone"
    );
    let remaining_services = external_services::Entity::find()
        .all(db.as_ref())
        .await
        .unwrap();
    assert_eq!(
        remaining_services
            .iter()
            .map(|service| service.id)
            .collect::<Vec<_>>(),
        vec![existing.id],
        "only the service linked by id remains: {remaining_services:?}"
    );
    assert_eq!(
        project_services::Entity::find()
            .count(db.as_ref())
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        env_vars::Entity::find().count(db.as_ref()).await.unwrap(),
        0
    );
    assert_eq!(
        environments::Entity::find()
            .count(db.as_ref())
            .await
            .unwrap(),
        0
    );
}

/// Invalid managed services are refused before anything is written: no
/// project row, no service row, nothing started.
#[tokio::test]
async fn invalid_managed_services_are_refused_before_anything_is_created() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let now = chrono::Utc::now();
    let taken = external_services::ActiveModel {
        name: Set("onecall-taken".to_string()),
        service_type: Set("mongodb".to_string()),
        status: Set("running".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    use temps_providers::externalsvc::ServiceType;

    let attempt = |request: CreateProjectRequest,
                   services: Vec<crate::services::types::NewManagedService>| {
        let project_service = &project_service;
        async move {
            project_service
                .create_project_with_services_as(
                    request,
                    managed_services(services),
                    &SlugClaimCaller::project_writer(),
                    GitSourceGrant::trusted(),
                )
                .await
                .map(|(project, _)| project.id)
                .expect_err("the request is refused")
        }
    };

    // A parameter the engine refuses.
    let error = attempt(
        create_request("Refused One"),
        vec![new_managed_service(
            "onecall-bad-params",
            ServiceType::Redis,
            serde_json::json!({"container_name": "someone-elses"}),
            &[],
        )],
    )
    .await;
    assert!(
        matches!(&error, ProjectError::ManagedServiceInvalid { service_name, .. } if service_name == "onecall-bad-params"),
        "{error}"
    );

    // Two services of one engine: a project links one per engine.
    let error = attempt(
        create_request("Refused Two"),
        vec![
            new_managed_service("onecall-a", ServiceType::Redis, serde_json::json!({}), &[]),
            new_managed_service("onecall-b", ServiceType::Redis, serde_json::json!({}), &[]),
        ],
    )
    .await;
    assert!(
        matches!(&error, ProjectError::ManagedServiceInvalid { reason, .. } if reason.contains("one service per engine")),
        "{error}"
    );

    // A name another service has.
    let error = attempt(
        create_request("Refused Three"),
        vec![new_managed_service(
            "onecall-taken",
            ServiceType::Redis,
            serde_json::json!({}),
            &[],
        )],
    )
    .await;
    assert!(
        matches!(&error, ProjectError::ManagedServiceNameTaken { existing_service_id, .. } if *existing_service_id == taken.id),
        "{error}"
    );

    // An invalid alias.
    let error = attempt(
        create_request("Refused Four"),
        vec![new_managed_service(
            "onecall-alias",
            ServiceType::Redis,
            serde_json::json!({}),
            &[("REDIS_URL", "not a variable name")],
        )],
    )
    .await;
    assert!(
        matches!(&error, ProjectError::ManagedServiceInvalid { .. }),
        "{error}"
    );

    // A variable given twice would otherwise fail after services exist.
    let mut duplicate_variables = create_request("Refused Five");
    duplicate_variables.environment_variables = Some(vec![
        CreateProjectEnvVar::plain("API_URL", "https://one.example.com"),
        CreateProjectEnvVar::plain("API_URL", "https://two.example.com"),
    ]);
    let error = attempt(
        duplicate_variables,
        vec![new_managed_service(
            "onecall-dup-vars",
            ServiceType::Redis,
            serde_json::json!({}),
            &[],
        )],
    )
    .await;
    assert!(
        matches!(&error, ProjectError::InvalidInput(reason) if reason.contains("API_URL")),
        "{error}"
    );

    assert_eq!(
        projects::Entity::find().count(db.as_ref()).await.unwrap(),
        0
    );
    assert_eq!(
        external_services::Entity::find()
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|service| service.id)
            .collect::<Vec<_>>(),
        vec![taken.id],
        "no service was created"
    );
}

/// Two requests that both find a managed service name free before creating
/// their projects: the one that loses the race to create the service gets
/// the same 409 conflict as the check, naming the service that took it.
/// Two existing services of one engine are refused with the managed
/// services, before anything is provisioned, rather than by the link step
/// after the new services exist. Nothing is read: the mock has no results.
#[tokio::test]
async fn two_linked_services_of_one_engine_are_refused_before_provisioning() {
    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let service = create_test_services(db, Arc::new(MockJobQueue::new())).await;
    let requested = managed_services(vec![new_managed_service(
        "shop-db",
        temps_providers::externalsvc::ServiceType::Postgres,
        serde_json::json!({}),
        &[],
    )]);

    let error = service
        .validate_managed_services(
            "shop",
            &requested,
            &["redis".to_string(), "redis".to_string()],
        )
        .await
        .expect_err("two linked redis services are refused");

    match error {
        ProjectError::InvalidInput(message) => {
            assert!(message.contains("'shop'"), "{message}");
            assert!(message.contains("more than one redis service"), "{message}");
        }
        other => panic!("expected InvalidInput, got {other:?}"),
    }
}

#[tokio::test]
async fn a_failed_rollback_names_the_project_it_left_behind() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_errors([DbErr::Custom("connection reset".to_string())])
            .into_connection(),
    );
    let service = create_test_services(db, Arc::new(MockJobQueue::new())).await;
    let cause = ProjectError::InvalidInput("variable name is empty".to_string());

    let error = service.roll_back_project_creation(73, &[], cause).await;

    match &error {
        ProjectError::CreationRollbackIncomplete {
            project_id: 73,
            cause,
            leftovers,
        } => {
            assert!(
                matches!(cause.as_ref(), ProjectError::InvalidInput(_)),
                "{cause:?}"
            );
            assert!(leftovers.contains("project 73"), "{leftovers}");
            assert!(leftovers.contains("connection reset"), "{leftovers}");
        }
        other => panic!("expected CreationRollbackIncomplete, got {other:?}"),
    }
    let message = error.to_string();
    assert!(message.contains("variable name is empty"), "{message}");
    assert!(message.contains("project 73"), "{message}");
}

#[tokio::test]
async fn a_complete_rollback_returns_the_original_error() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let service = create_test_services(db, Arc::new(MockJobQueue::new())).await;
    let cause = ProjectError::InvalidInput("variable name is empty".to_string());

    let error = service.roll_back_project_creation(73, &[], cause).await;

    assert!(matches!(error, ProjectError::InvalidInput(_)), "{error:?}");
}

#[test]
fn a_managed_service_name_taken_by_a_racing_request_is_a_conflict() {
    let raced = super::create::managed_service_creation_error(
        12,
        "shop",
        "shop-db",
        temps_providers::ExternalServiceError::ServiceNameConflict {
            name: "shop-db".to_string(),
            existing_service_id: 40,
        },
    );
    assert!(
        matches!(
            &raced,
            ProjectError::ManagedServiceNameTaken {
                service_name,
                existing_service_id: 40,
                ..
            } if service_name == "shop-db"
        ),
        "{raced:?}"
    );

    let failed = super::create::managed_service_creation_error(
        12,
        "shop",
        "shop-db",
        temps_providers::ExternalServiceError::ServiceNotFound { id: 3 },
    );
    assert!(
        matches!(
            failed,
            ProjectError::ManagedServiceCreationFailed { project_id: 12, .. }
        ),
        "{failed:?}"
    );

    // Another name, but the same container.
    let clash = super::create::managed_service_creation_error(
        12,
        "shop",
        "shop-1",
        temps_providers::ServiceIdentityReservationError::ContainerNameTaken {
            name: "shop-1".to_string(),
            container: "postgres-shop-1".to_string(),
            owner: temps_providers::ContainerNameOwner::Service {
                id: 40,
                name: "shop".to_string(),
            },
        }
        .into(),
    );
    assert!(
        matches!(
            &clash,
            ProjectError::ManagedServiceContainerNameTaken { .. }
        ),
        "{clash:?}"
    );
    let message = clash.to_string();
    for part in ["'shop-1'", "another service", "Choose another name"] {
        assert!(message.contains(part), "{message}");
    }
    assert!(!message.contains("id 40"), "{message}");

    // The answer of the check, if it only comes now.
    let refused = super::create::managed_service_creation_error(
        12,
        "shop",
        "shop-db",
        temps_providers::ExternalServiceError::SourceRefused(
            temps_core::WorkloadSourceError::Refused {
                reason: "not this one".to_string(),
            },
        ),
    );
    assert!(
        matches!(refused, ProjectError::SourceRefused(_)),
        "{refused:?}"
    );
}

/// A signed-in caller is recorded as the project's creator, which is what
/// lets them share it while it is open to everyone; a creation with no
/// caller behind it (an importer) records nobody.
#[tokio::test]
async fn create_project_records_the_signed_in_creator() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let writer = SlugClaimSession::project_writer(&db).await;

    let project = project_service
        .create_project_as(create_request("Shared App"), &writer.caller())
        .await
        .expect("a project writer may create a project");
    let creator = temps_entities::project_creators::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("the creator is recorded");
    assert_eq!(creator.user_id, writer.auth.user_id());

    let imported = project_service
        .create_project(create_request("Imported App"))
        .await
        .expect("an internal creation succeeds");
    assert!(
        temps_entities::project_creators::Entity::find_by_id(imported.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .is_none(),
        "nobody created an imported project through a session"
    );

    // A path with no step-up session (an application's starter project)
    // still records the signed-in user it knows.
    let starter = project_service
        .create_project_as(
            create_request("Starter App"),
            &SlugClaimCaller::project_writer().created_by(Some(writer.auth.user_id())),
        )
        .await
        .expect("a starter project is created");
    let creator = temps_entities::project_creators::Entity::find_by_id(starter.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("the starter project's creator is recorded");
    assert_eq!(creator.user_id, writer.auth.user_id());
}

/// The project list says which environments are online; the single-project
/// responses, which never compute it, leave the field out rather than
/// claiming an empty list.
#[test]
fn only_the_project_list_carries_environment_status() {
    let detail = crate::handlers::ProjectResponse::map_from_project(
        ProjectService::map_db_project_to_project(project_for_hosting_lock_test("listed")),
    );
    let detail = serde_json::to_value(detail).unwrap();
    assert!(detail.get("environment_status").is_none(), "{detail}");

    let listed = crate::handlers::ProjectResponse::map_from_project(
        ProjectService::map_db_project_to_project(project_for_hosting_lock_test("listed")),
    )
    .with_environment_status(vec![EnvironmentLiveStatus {
        environment_id: 3,
        environment_slug: "production".to_string(),
        environment_name: "production".to_string(),
        production: true,
        online: true,
        sleeping: false,
        deployment_id: Some(30),
        deployment_state: Some("completed".to_string()),
        live_since: Some(
            chrono::DateTime::parse_from_rfc3339("2026-12-08T09:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        ),
    }]);
    let listed = serde_json::to_value(listed).unwrap();
    assert_eq!(
        listed["environment_status"],
        serde_json::json!([{
            "environment_id": 3,
            "environment_slug": "production",
            "environment_name": "production",
            "production": true,
            "online": true,
            "sleeping": false,
            "deployment_id": 30,
            "deployment_state": "completed",
            "live_since": "2026-12-08T09:00:00Z",
        }])
    );

    let never_deployed = crate::handlers::ProjectResponse::map_from_project(
        ProjectService::map_db_project_to_project(project_for_hosting_lock_test("listed")),
    )
    .with_environment_status(Vec::new());
    let never_deployed = serde_json::to_value(never_deployed).unwrap();
    assert_eq!(never_deployed["environment_status"], serde_json::json!([]));
}

/// Against PostgreSQL: the list's live status reads each long-lived
/// environment's current deployment, leaves preview and deleted environments
/// out, and keeps projects apart.
#[tokio::test]
async fn environment_live_status_reads_current_deployments_from_the_database() {
    use temps_entities::upstream_config::UpstreamList;
    let Ok(test_db) = TestDatabase::with_migrations().await else {
        eprintln!("Test database unavailable, skipping");
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let online = insert_reinstall_test_project(db.as_ref(), "live-status-online", None).await;
    let offline = insert_reinstall_test_project(db.as_ref(), "live-status-offline", None).await;
    let environment = |project_id: i32, name: &str, is_preview: bool| environments::ActiveModel {
        project_id: Set(project_id),
        name: Set(name.to_string()),
        slug: Set(format!("{name}-{project_id}")),
        subdomain: Set(format!("{name}-{project_id}")),
        host: Set(format!("{name}-{project_id}.example.com")),
        upstreams: Set(UpstreamList::default()),
        is_preview: Set(is_preview),
        ..Default::default()
    };
    let staging = environment(online.id, "staging", false)
        .insert(db.as_ref())
        .await
        .unwrap();
    let production = environment(online.id, "production", false)
        .insert(db.as_ref())
        .await
        .unwrap();
    environment(online.id, "preview", true)
        .insert(db.as_ref())
        .await
        .unwrap();
    let mut deleted = environment(online.id, "removed", false);
    deleted.deleted_at = Set(Some(chrono::Utc::now()));
    deleted.insert(db.as_ref()).await.unwrap();
    let paused_production = environment(offline.id, "production", false)
        .insert(db.as_ref())
        .await
        .unwrap();

    let ready_at = chrono::DateTime::parse_from_rfc3339("2026-12-08T09:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let deployment = |project_id: i32, environment_id: i32, state: &str| {
        temps_entities::deployments::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            slug: Set(format!("live-status-{environment_id}")),
            state: Set(state.to_string()),
            metadata: Set(Some(Default::default())),
            ready_at: Set(Some(ready_at)),
            ..Default::default()
        }
    };
    let live = deployment(online.id, production.id, "completed")
        .insert(db.as_ref())
        .await
        .unwrap();
    let paused = deployment(offline.id, paused_production.id, "paused")
        .insert(db.as_ref())
        .await
        .unwrap();
    for (environment_id, deployment_id) in
        [(production.id, live.id), (paused_production.id, paused.id)]
    {
        environments::ActiveModel {
            id: Set(environment_id),
            current_deployment_id: Set(Some(deployment_id)),
            ..Default::default()
        }
        .update(db.as_ref())
        .await
        .unwrap();
    }

    let status = service
        .environment_live_status(&[online.id, offline.id])
        .await
        .unwrap();

    let online_status = &status[&online.id];
    let listed: Vec<_> = online_status
        .iter()
        .map(|status| (status.environment_id, status.production, status.online))
        .collect();
    assert_eq!(
        listed,
        vec![(production.id, true, true), (staging.id, false, false)],
        "preview and deleted environments are left out"
    );
    assert_eq!(online_status[0].deployment_id, Some(live.id));
    assert_eq!(online_status[0].live_since, Some(ready_at));
    let offline_status = &status[&offline.id];
    assert_eq!(offline_status.len(), 1);
    assert!(!offline_status[0].online);
    assert_eq!(
        offline_status[0].deployment_state.as_deref(),
        Some("paused")
    );
}

/// A key a container cannot take (#2457) is refused before the project row
/// exists, and a valid key surrounded by spaces is stored trimmed.
#[tokio::test]
async fn project_creation_refuses_environment_variable_keys_a_container_cannot_use() {
    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let project_service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    for (index, key) in ["", "A B", "A=B", "1ABC", "export API_URL"]
        .into_iter()
        .enumerate()
    {
        let name = format!("Bad Key {index}");
        let mut request = create_request(&name);
        request.environment_variables = Some(vec![CreateProjectEnvVar::plain(key, "v")]);
        match project_service.create_project(request).await {
            Err(ProjectError::InvalidInput(message)) => {
                assert!(message.contains("key"), "{key:?}: {message}");
            }
            Err(other) => panic!("{key:?} should be refused as invalid input, got {other}"),
            Ok(project) => panic!("{key:?} should be refused, created project {}", project.id),
        }
        let stored = projects::Entity::find()
            .filter(projects::Column::Name.eq(name.as_str()))
            .count(db.as_ref())
            .await
            .unwrap();
        assert_eq!(stored, 0, "{key:?} left a project behind");
    }

    let mut request = create_request("Trimmed Key");
    request.environment_variables = Some(vec![CreateProjectEnvVar::plain(" API_URL ", "v")]);
    let project = project_service.create_project(request).await.unwrap();
    let keys: Vec<String> = env_vars::Entity::find()
        .filter(env_vars::Column::ProjectId.eq(project.id))
        .all(db.as_ref())
        .await
        .unwrap()
        .into_iter()
        .map(|variable| variable.key)
        .collect();
    assert_eq!(keys, vec!["API_URL".to_string()]);
}

// -- ADR-136: source writes compare the source the caller checked ---------------

/// What the mocked database answers to `lock_project_protection`.
fn protection_lock() -> sea_orm::MockExecResult {
    sea_orm::MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }
}

#[tokio::test]
async fn a_source_type_change_checked_against_another_source_is_refused() {
    if !temps_test_utils::docker_available().await {
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let queue = Arc::new(MockJobQueue::new());
    let service = create_test_services(db.clone(), queue.clone()).await;
    let project = service
        .create_project(create_request("Checked source type"))
        .await
        .unwrap();
    // Checked while the branch was `release`; it is `main` now.
    let mut checked = CheckedSource::of_project(&project);
    checked.main_branch = "release".to_string();

    let error = service
        .set_source_type_checked(
            project.id,
            temps_entities::source_type::SourceType::DockerImage,
            DeployCaller::default(),
            &SourceCheck::Against(checked),
        )
        .await
        .err()
        .expect("a stale check refuses the write");

    assert!(
        matches!(error, ProjectError::SourceChangedWhileSaving { project_id } if project_id == project.id),
        "{error:?}"
    );
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.source_type,
        temps_entities::source_type::SourceType::Git
    );

    // Checked against the source as it is, the same change is written.
    service
        .set_source_type_checked(
            project.id,
            temps_entities::source_type::SourceType::DockerImage,
            DeployCaller::default(),
            &SourceCheck::Against(CheckedSource::of_project(&project)),
        )
        .await
        .expect("an up-to-date check writes");
}

#[tokio::test]
async fn a_settings_save_checked_against_another_source_writes_no_source() {
    if !temps_test_utils::docker_available().await {
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let queue = Arc::new(MockJobQueue::new());
    let service = create_test_services(db.clone(), queue.clone()).await;
    let project = service
        .create_project(create_request("Checked settings"))
        .await
        .unwrap();
    // The save was let through as "no change" against branch `release`; an
    // approved change has since set `main`. Writing `release` now would
    // revert it without a second person.
    let mut checked = CheckedSource::of_project(&project);
    checked.main_branch = "release".to_string();

    let error = service
        .update_project_settings(
            project.id,
            UpdateProjectSettingsParams {
                main_branch: Some("release".to_string()),
                checked_source: SourceCheck::Against(checked),
                ..Default::default()
            },
        )
        .await
        .err()
        .expect("a stale check refuses the source write");

    assert!(
        matches!(error, ProjectError::SourceChangedWhileSaving { project_id } if project_id == project.id),
        "{error:?}"
    );
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.main_branch, "main");
}

#[tokio::test]
async fn a_source_write_compares_the_locked_row_not_the_first_read() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let mut read = project_for_hosting_lock_test("checked-lock");
    read.source_type = temps_entities::source_type::SourceType::Git;
    // The first read still shows the checked branch; by the time the write
    // holds the row lock, another change has set `release`.
    let mut locked = read.clone();
    locked.main_branch = "release".to_string();
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![read.clone()], vec![locked]])
            .append_exec_results([protection_lock()])
            .into_connection(),
    );
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let error = service
        .set_source_type_checked(
            read.id,
            temps_entities::source_type::SourceType::DockerImage,
            DeployCaller::default(),
            &SourceCheck::Against(CheckedSource::of_row(&read)),
        )
        .await
        .err()
        .expect("the locked row decides");

    assert!(
        matches!(error, ProjectError::SourceChangedWhileSaving { project_id } if project_id == read.id),
        "{error:?}"
    );
    drop(service);
    let log = format!(
        "{:?}",
        Arc::try_unwrap(db)
            .expect("the service held the only other handle")
            .into_transaction_log()
    );
    assert!(log.contains("FOR UPDATE"), "{log}");
    assert!(!log.contains(" SET "), "{log}");
}

#[tokio::test]
async fn a_settings_save_refused_in_its_source_step_leaves_its_connection_unsaved() {
    // The connection and the rest of the source are one write: when the
    // source step refuses, the connection this request carried is not left
    // behind on its own (it used to commit in a transaction of its own first).
    if !temps_test_utils::docker_available().await {
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = service
        .create_project(create_request("Atomic source save"))
        .await
        .unwrap();
    let mut row: projects::ActiveModel = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .into();
    row.git_url = Set(Some("https://git.example.test/owner/repo.git".to_string()));
    row.update(db.as_ref()).await.unwrap();
    let connection = insert_github_connection(&db, "pat").await;

    // Repointing the repository without the clone URL is refused in the
    // source step.
    let error = service
        .update_project_settings(
            project.id,
            UpdateProjectSettingsParams {
                git_provider_connection_id: Some(connection),
                repo_owner: Some("other-owner".to_string()),
                ..Default::default()
            },
        )
        .await
        .err()
        .expect("the source step refuses the save");

    assert!(matches!(error, ProjectError::InvalidInput(_)), "{error:?}");
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.git_provider_connection_id, None);
    assert_eq!(stored.repo_owner, "owner");
}

#[tokio::test]
async fn a_settings_save_refused_in_its_source_step_leaves_preview_environments_off() {
    // Preview environments decide what a branch push runs, so the toggle is
    // saved with the source: a source step that refuses leaves it unsaved
    // (it used to commit in a transaction of its own first).
    if !temps_test_utils::docker_available().await {
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = service
        .create_project(create_request("Atomic preview save"))
        .await
        .unwrap();
    let mut row: projects::ActiveModel = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .into();
    row.git_url = Set(Some("https://git.example.test/owner/repo.git".to_string()));
    row.enable_preview_environments = Set(false);
    row.update(db.as_ref()).await.unwrap();

    let error = service
        .update_project_settings(
            project.id,
            UpdateProjectSettingsParams {
                repo_owner: Some("other-owner".to_string()),
                enable_preview_environments: Some(true),
                image_retention_hours: Some(Some(48)),
                ..Default::default()
            },
        )
        .await
        .err()
        .expect("the source step refuses the save");

    assert!(matches!(error, ProjectError::InvalidInput(_)), "{error:?}");
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(!stored.enable_preview_environments);
    assert_eq!(stored.repo_owner, "owner");
    // A setting outside the source still saves on its own.
    assert_eq!(stored.image_retention_hours, Some(48));
}

#[tokio::test]
async fn a_preview_toggle_compares_the_locked_row_not_the_first_read() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let mut read = project_for_hosting_lock_test("checked-preview");
    read.source_type = temps_entities::source_type::SourceType::Git;
    read.enable_preview_environments = false;
    // The first read still shows the checked branch; by the time the preview
    // write holds the row lock, another change has set `release`.
    let mut locked = read.clone();
    locked.main_branch = "release".to_string();
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![read.clone()], vec![locked]])
            .into_connection(),
    );
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let error = service
        .update_project_settings(
            read.id,
            UpdateProjectSettingsParams {
                enable_preview_environments: Some(true),
                checked_source: SourceCheck::Against(CheckedSource::of_row(&read)),
                ..Default::default()
            },
        )
        .await
        .err()
        .expect("the locked row decides");

    assert!(
        matches!(error, ProjectError::SourceChangedWhileSaving { project_id } if project_id == read.id),
        "{error:?}"
    );
    drop(service);
    let log = format!(
        "{:?}",
        Arc::try_unwrap(db)
            .expect("the service held the only other handle")
            .into_transaction_log()
    );
    assert!(log.contains("FOR UPDATE"), "{log}");
    assert!(!log.contains(" SET "), "{log}");
}

#[tokio::test]
async fn a_missing_connection_refuses_the_settings_save_before_any_write() {
    if !temps_test_utils::docker_available().await {
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = service
        .create_project(create_request("Missing connection"))
        .await
        .unwrap();

    let error = service
        .update_project_settings(
            project.id,
            UpdateProjectSettingsParams {
                git_provider_connection_id: Some(999_999),
                main_branch: Some("main".to_string()),
                enable_preview_environments: Some(true),
                ..Default::default()
            },
        )
        .await
        .err()
        .expect("the connection does not exist");

    assert!(
        matches!(
            error,
            ProjectError::GitProviderConnectionNotFound {
                connection_id: 999_999
            }
        ),
        "{error:?}"
    );
    let stored = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    // The preview setting, an independent write, was not committed first.
    assert!(!stored.enable_preview_environments);
}

/// The stored approval settings, with approvals on or off.
fn approvals(enabled: bool) -> temps_entities::approval_settings::Model {
    let now = chrono::Utc::now();
    temps_entities::approval_settings::Model {
        id: temps_entities::approval_settings::SETTINGS_ROW_ID,
        enabled,
        approver_mfa_min_age_hours: 24,
        request_ttl_hours: 24,
        updated_by: None,
        created_at: now,
        updated_at: now,
    }
}

#[tokio::test]
async fn a_source_change_needs_a_second_person_once_approvals_are_on() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let mut read = project_for_hosting_lock_test("approvals-turned-on");
    read.source_type = temps_entities::source_type::SourceType::Git;
    let mut written = read.clone();
    written.source_type = temps_entities::source_type::SourceType::DockerImage;
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![read.clone()], vec![read.clone()], vec![written]])
            .append_query_results([vec![approvals(true)]])
            .append_exec_results([protection_lock()])
            .into_connection(),
    );
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let error = service
        .set_source_type_checked(
            read.id,
            temps_entities::source_type::SourceType::DockerImage,
            DeployCaller::default(),
            &SourceCheck::ApprovalsOff,
        )
        .await
        .err()
        .expect("nobody approved it");

    assert!(
        matches!(error, ProjectError::SourceNeedsSecondPerson { project_id } if project_id == read.id),
        "{error:?}"
    );
    drop(service);
    let log = format!(
        "{:?}",
        Arc::try_unwrap(db)
            .expect("the service held the only other handle")
            .into_transaction_log()
    );
    assert!(log.contains("ROLLBACK") && !log.contains("COMMIT"), "{log}");
}

/// Webhooks move at the provider once the save is committed, so one that needs
/// a second person by now leaves them, and the project, as they were.
#[tokio::test]
async fn a_repository_change_nobody_approved_leaves_its_webhooks() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let mut read = project_for_hosting_lock_test("webhook-kept");
    read.source_type = temps_entities::source_type::SourceType::Git;
    read.git_provider_connection_id = Some(4);
    read.gitlab_webhook_id = Some(12);
    read.git_url = None;
    let mut written = read.clone();
    written.git_provider_connection_id = None;
    written.gitlab_webhook_id = None;
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![read.clone()], vec![read.clone()], vec![written]])
            .append_query_results([vec![approvals(true)]])
            .append_exec_results([protection_lock()])
            .into_connection(),
    );
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;

    let error = service
        .update_git_settings_checked(
            read.id,
            // Disconnected: nothing to verify at a provider, and the old
            // repository's webhook goes.
            Some(0),
            read.main_branch.clone(),
            "example-owner".to_string(),
            "another-repository".to_string(),
            None,
            read.directory.clone(),
            None,
            None,
            None,
            None,
            DeployCaller::default(),
            GitSourceGrant::trusted(),
            &SourceCheck::ApprovalsOff,
        )
        .await
        .err()
        .expect("nobody approved it");

    assert!(
        matches!(error, ProjectError::SourceNeedsSecondPerson { project_id } if project_id == read.id),
        "{error:?}"
    );
    drop(service);
    let log = format!(
        "{:?}",
        Arc::try_unwrap(db)
            .expect("the service held the only other handle")
            .into_transaction_log()
    );
    // Removing a webhook starts with looking up its connection.
    assert!(!log.contains("git_provider_connections"), "{log}");
    assert!(log.contains("ROLLBACK") && !log.contains("COMMIT"), "{log}");
}

/// The gate asks when the request arrives, and checking the repository then
/// takes as long as its host likes. Protection turned on meanwhile is seen by
/// the write: here it waits for the protecting transaction to end.
#[tokio::test]
async fn a_build_change_is_refused_when_an_environment_is_protected_before_it_is_written() {
    if !temps_test_utils::docker_available().await {
        return;
    }
    for (what, approvals_on, protects, refused) in [
        ("protected meanwhile", true, true, true),
        ("nothing protected", true, false, false),
        ("approvals off", false, true, false),
    ] {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let service =
            Arc::new(create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await);
        let project = service
            .create_project(create_request("Protected meanwhile"))
            .await
            .unwrap();
        // The row exists since the migration.
        sea_orm::IntoActiveModel::into_active_model(approvals(approvals_on))
            .reset_all()
            .update(db.as_ref())
            .await
            .unwrap();
        // The gate read a project with no protected environment.
        let checked = match approvals_on {
            true => SourceCheck::Against(CheckedSource::of_project(&project)),
            false => SourceCheck::ApprovalsOff,
        };

        let protecting = db.begin().await.unwrap();
        temps_entities::environments::lock_project_protection(&protecting, project.id)
            .await
            .unwrap();
        let save = tokio::spawn({
            let (service, project_id) = (service.clone(), project.id);
            async move {
                service
                    .update_project_settings(
                        project_id,
                        UpdateProjectSettingsParams {
                            directory: Some("apps/other".to_string()),
                            checked_source: checked,
                            ..Default::default()
                        },
                    )
                    .await
            }
        });
        let mut waits = false;
        for _ in 0..200 {
            let waiting = db
                .query_one(Statement::from_string(
                    sea_orm::DatabaseBackend::Postgres,
                    "SELECT count(*) AS waiting FROM pg_locks l JOIN pg_database d \
                     ON d.oid = l.database WHERE l.locktype = 'advisory' AND NOT l.granted \
                     AND d.datname = current_database()",
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get::<i64>("", "waiting")
                .unwrap();
            waits = waiting > 0;
            if waits || save.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(waits, "{what}: the save did not wait for the protection");
        environments::Entity::update_many()
            .col_expr(
                environments::Column::Protected,
                sea_orm::sea_query::Expr::value(protects),
            )
            .filter(environments::Column::ProjectId.eq(project.id))
            .exec(&protecting)
            .await
            .unwrap();
        protecting.commit().await.unwrap();

        let result = save.await.unwrap();
        let stored = projects::Entity::find_by_id(project.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        if refused {
            assert!(
                matches!(result, Err(ProjectError::SourceNeedsSecondPerson { project_id })
                    if project_id == project.id),
                "{what}: {:?}",
                result.err()
            );
            assert_eq!(stored.directory, project.directory, "{what}");
        } else {
            assert!(result.is_ok(), "{what}: {:?}", result.err());
            assert_eq!(stored.directory, "apps/other", "{what}");
        }
    }
}

/// ADR-136: an approver reads what a pipeline builds. The rows it is queued
/// from have to be the ones they read, and the job carries which project that
/// was, for the deployment made from it later.
#[tokio::test]
async fn an_approved_pipeline_is_queued_only_for_the_project_that_was_approved() {
    if !temps_test_utils::docker_available().await {
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let queue = Arc::new(MockJobQueue::new());
    let service = create_test_services(db.clone(), queue.clone()).await;
    let project = service
        .create_project(create_request("Approved pipeline"))
        .await
        .unwrap();
    let environment = temps_entities::environments::Entity::find()
        .filter(temps_entities::environments::Column::ProjectId.eq(project.id))
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("a new project has an environment");
    let approved = temps_core::Clearance::Approved {
        request_id: 41,
        action: "deploy_to_protected_environment".to_string(),
        held_state: Some(deploy_state(&project, &environment)),
        run: Default::default(),
    };
    let trigger = || {
        service.trigger_pipeline_as(
            project.id,
            environment.id,
            None,
            None,
            None,
            DeployCaller::default(),
            None,
            &approved,
        )
    };
    // A new project queues a first deployment of its own.
    let from_creation = queue.get_jobs().await.len();
    let queued = || async {
        queue
            .get_jobs()
            .await
            .into_iter()
            .skip(from_creation)
            .filter_map(|job| match job {
                Job::GitPushEvent(job) => Some(job.clearance),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    trigger().await.expect("nothing changed");
    let row = projects::Entity::find_by_id(project.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let as_approved = temps_core::QueuedClearance::Approved {
        request_id: 41,
        built_from: row.built_from(),
    };
    assert_eq!(queued().await, std::slice::from_ref(&as_approved));

    let mut elsewhere: projects::ActiveModel = row.into();
    elsewhere.repo_name = Set("elsewhere".to_string());
    let elsewhere = elsewhere.update(db.as_ref()).await.unwrap();
    let refused = trigger().await;
    assert!(
        matches!(refused, Err(ProjectError::Clearance(_))),
        "{refused:?}"
    );
    assert_eq!(queued().await.len(), 1, "nothing more was queued");
    // Changed after it was queued: the consumer can tell from the job.
    assert!(as_approved
        .ensure_built_from(|| elsewhere.built_from())
        .is_err());
}

/// A new project from git is deployed at once. Where that is refused, it is
/// said before anything is created: this database answers nothing.
#[tokio::test]
async fn a_project_from_a_refused_source_is_not_created() {
    use temps_core::{GateDecision, WorkloadSource, WorkloadSourceScope, WorkloadSources};

    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let refusing = |refused: WorkloadSource| {
        let (db, queue) = (db.clone(), Arc::new(MockJobQueue::new()));
        async move {
            create_test_services(db, queue)
                .await
                .with_workload_sources(WorkloadSources::gated_by(Arc::new(
                    move |_: WorkloadSourceScope, sources: &[WorkloadSource]| {
                        if sources.contains(&refused) {
                            GateDecision::Block {
                                reason: format!("refused {refused:?}"),
                            }
                        } else {
                            GateDecision::Allow
                        }
                    },
                )))
        }
    };
    for source in [WorkloadSource::Git, WorkloadSource::SourceBuild] {
        let outcome = refusing(source)
            .await
            .create_project(create_request("Refused project"))
            .await
            .err();
        assert!(
            matches!(outcome, Some(ProjectError::SourceRefused(_))),
            "{outcome:?}"
        );
    }

    // What does not come from git is not asked about here.
    let service = refusing(WorkloadSource::Git).await;
    let mut request = create_request("Image project");
    request.source_type = temps_entities::source_type::SourceType::DockerImage;
    let outcome = service.create_project(request).await.err();
    assert!(
        !matches!(outcome, Some(ProjectError::SourceRefused(_))),
        "{outcome:?}"
    );
    service
        .check_new_git_project(
            &temps_entities::source_type::SourceType::Git,
            temps_entities::types::Hosting::External,
            "dockerfile",
            None,
        )
        .await
        .expect("a project that runs elsewhere is never deployed");
}

/// Refuses the images that contain `refused`, and nothing else.
fn refusing_image(refused: &'static str) -> temps_core::WorkloadSources {
    use temps_core::{GateDecision, WorkloadSource, WorkloadSourceScope};
    temps_core::WorkloadSources::gated_by(Arc::new(
        move |_: WorkloadSourceScope, sources: &[WorkloadSource]| {
            let named = |source: &WorkloadSource| {
                matches!(source, WorkloadSource::Image { reference, .. }
                    if reference.contains(refused))
            };
            if sources.iter().any(named) {
                GateDecision::Block {
                    reason: format!("{refused} is not allowed"),
                }
            } else {
                GateDecision::Allow
            }
        },
    ))
}

/// The services a project is created with start one after another. One that
/// may not run is refused before the first, and before the project exists:
/// this database answers nothing.
#[tokio::test]
async fn a_project_with_a_refused_service_image_is_not_created() {
    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let mut service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    service.external_service_manager = Arc::new(
        temps_providers::ExternalServiceManager::new(
            db.clone(),
            service.encryption_service.clone(),
            Arc::new(
                bollard::Docker::connect_with_http_defaults()
                    .expect("a client is made without connecting"),
            ),
            Arc::new(temps_providers::DnsRegistry::new(db)),
        )
        .with_workload_sources(refusing_image("other.example")),
    );
    let database = |image: &str| {
        managed_services(vec![new_managed_service(
            "shop-db",
            temps_providers::externalsvc::ServiceType::Postgres,
            serde_json::json!({ "docker_image": image }),
            &[],
        )])
    };

    let refused = database("other.example/postgres:18");
    for outcome in [
        service.check_new_managed_services(&refused.services).await,
        service
            .validate_managed_services("shop", &refused, &[])
            .await,
    ] {
        assert!(
            matches!(&outcome, Err(ProjectError::SourceRefused(_))),
            "{outcome:?}"
        );
    }
    let mut unusual = database("example.com/postgres:18");
    service
        .check_new_managed_services(&unusual.services)
        .await
        .expect("an image that may run");
    // Not for this check to report.
    unusual.services[0].request.name = String::new();
    service
        .check_new_managed_services(&unusual.services)
        .await
        .expect("nothing is refused about a name");
}

/// A template's service deploys as it is created, from the image the template
/// names or the one the request replaces it with.
#[tokio::test]
async fn a_template_service_with_a_refused_image_is_not_created() {
    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .with_workload_sources(refusing_image("other.example"));
    let template = stack_app_template();
    let spec = |name: &str| template.service(name).expect("a service of the template");
    let instead = |image: &str| crate::template_creation::TemplateRuntimeOverrides {
        image: Some(format!("{image}@sha256:{}", "a".repeat(64))),
        ..Default::default()
    };
    let as_declared = Default::default();
    let replaced = instead("other.example/cache");

    for allowed in ["api", "web", "cache"] {
        service
            .check_new_template_service(spec(allowed), &as_declared)
            .await
            .unwrap_or_else(|error| panic!("{allowed}: {error}"));
    }
    let outcome = service
        .check_new_template_service(spec("cache"), &replaced)
        .await;
    assert!(
        matches!(outcome, Err(ProjectError::SourceRefused(_))),
        "{outcome:?}"
    );

    // Nor by the creator every template endpoint uses.
    let creator = crate::template_creation::TemplateServiceCreator {
        config_service: service.config_service.clone(),
        project_service: Arc::new(service),
        public_hostname_resolver: Arc::new(temps_core::StandardHostnameResolver),
        audit_service: Arc::new(DiscardingAudit),
        telemetry: Arc::new(temps_core::NoopTelemetryReporter),
    };
    let auth = temps_auth::AuthContext::new_session(
        crate::handlers::operations::tests::test_user(),
        temps_auth::Role::Admin,
    );
    let mut request = stack_app_service_request(&template, "cache", 1);
    request.runtime_overrides = replaced;
    let problem = creator
        .create(
            request,
            &crate::template_creation::TemplateCreationCaller {
                auth: &auth,
                slug_claim: &SlugClaimCaller::project_writer(),
                ip_address: None,
                user_agent: "test".to_string(),
            },
        )
        .await
        .err()
        .expect("the image is refused");
    assert_eq!(problem.status_code, 422, "{problem:?}");
}

/// Whoever asks for a git deployment that is refused is told, before anybody
/// is asked to approve it and with nothing queued.
#[tokio::test]
async fn a_pipeline_of_a_refused_source_queues_nothing() {
    use temps_core::{GateDecision, WorkloadSource, WorkloadSourceScope, WorkloadSources};

    if !temps_test_utils::docker_available().await {
        println!("Docker not available, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let queue = Arc::new(MockJobQueue::new());
    let service = create_test_services(db.clone(), queue.clone()).await;
    let project = service
        .create_project(create_request("Refused pipeline"))
        .await
        .unwrap();
    let environment = temps_entities::environments::Entity::find()
        .filter(temps_entities::environments::Column::ProjectId.eq(project.id))
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("a new project has an environment");
    let from_creation = queue.get_jobs().await.len();

    let (here, there) = (project.id, environment.id);
    let service = service.with_workload_sources(WorkloadSources::gated_by(Arc::new(
        move |scope: WorkloadSourceScope, sources: &[WorkloadSource]| {
            let asked = scope.project_id == Some(here) && scope.environment_id == Some(there);
            if asked && sources.contains(&WorkloadSource::Git) {
                GateDecision::Block {
                    reason: "Git is off in this environment".to_string(),
                }
            } else {
                GateDecision::Allow
            }
        },
    )));

    let asked = service.check_pipeline_sources(here, there).await;
    assert!(
        matches!(asked, Err(ProjectError::SourceRefused(_))),
        "{asked:?}"
    );
    service
        .check_pipeline_sources(here, there + 1)
        .await
        .expect("the rule is for one environment");
    let triggered = service
        .trigger_pipeline_as(
            here,
            there,
            None,
            None,
            None,
            DeployCaller::default(),
            None,
            &temps_core::Clearance::NotAsked {
                action: "deploy_to_protected_environment",
            },
        )
        .await;
    assert!(
        matches!(triggered, Err(ProjectError::SourceRefused(_))),
        "{triggered:?}"
    );
    assert_eq!(queue.get_jobs().await.len(), from_creation);
}
