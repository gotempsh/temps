// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::services::git_provider_manager::test_support::*;
use crate::services::git_provider_manager::{ConnectionAccess, ConnectionCaller};
use temps_entities::git_provider_connections::GitConnectionScope;

fn writer(user_id: i32) -> ConnectionCaller {
    ConnectionCaller::with_checked_permission(user_id, ConnectionAccess::Write)
}

#[tokio::test]
async fn commit_files_refuses_provider_local_and_internal_clone_urls() {
    for url in [
        "file:///etc/passwd",
        "https://127.0.0.1/repository.git",
        r"https://8.8.8.8\@127.0.0.1/repository.git",
        "\thttps://8.8.8.8/repository.git",
    ] {
        let (manager, _server, request) = manager_with_clone_url(url).await;
        let error = manager
            .commit_files_for_user(
                11,
                &writer(5),
                "owner",
                "repository",
                None,
                None,
                None,
                one_file("README.md"),
                "Update readme",
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                GitProviderManagerError::UnsafeCloneUrl {
                    connection_id: 11,
                    ..
                }
            ),
            "{error:?}"
        );
        request.assert_async().await;
    }
}

/// The owner takes the connection back, or replaces its credential, while
/// the repository is being looked up. Nothing is written with the token.
#[tokio::test]
async fn a_connection_taken_back_during_the_lookup_writes_nothing() {
    let mut shared = connection_fixture(11, Some(5));
    shared.scope = GitConnectionScope::Team;
    let mut taken_back = shared.clone();
    taken_back.scope = GitConnectionScope::Personal;
    let mut replaced = shared.clone();
    replaced.credential_generation += 1;
    let refused = |error: &GitProviderManagerError, was_replaced: bool| {
        if was_replaced {
            matches!(
                error,
                GitProviderManagerError::ConnectionGrantReplaced { connection_id: 11 }
            )
        } else {
            matches!(
                error,
                GitProviderManagerError::ConnectionAccess(
                    crate::services::git_provider_manager::ConnectionAccessError::NotShared {
                        connection_id: 11,
                        ..
                    }
                )
            )
        }
    };

    for (now, was_replaced) in [(taken_back, false), (replaced, true)] {
        let after_lookup = now.clone();
        let (manager, mut server, lookup) = manager_with_repository(
            "https://8.8.8.8/owner/repository.git",
            shared.clone(),
            |database, _| {
                database
                    .append_query_results([[after_lookup]])
                    .append_query_results([Vec::<temps_entities::users::Model>::new()])
            },
        )
        .await;
        let opened = server
            .mock("POST", "/repos/owner/repository/pulls")
            .expect(0)
            .create_async()
            .await;
        let error = manager
            .open_pull_request_for_user(
                11,
                &writer(8),
                "owner",
                "repository",
                "Title",
                "",
                "feature",
                None,
            )
            .await
            .expect_err("the connection is no longer the caller's to use");
        assert!(refused(&error, was_replaced), "{error:?}");
        lookup.assert_async().await;
        opened.assert_async().await;

        let (manager, _server, lookup) = manager_with_repository(
            "https://8.8.8.8/owner/repository.git",
            shared.clone(),
            |database, provider| {
                database
                    .append_query_results([[provider]])
                    .append_query_results([[now]])
                    .append_query_results([Vec::<temps_entities::users::Model>::new()])
            },
        )
        .await;
        let error = manager
            .commit_files_for_user(
                11,
                &writer(8),
                "owner",
                "repository",
                None,
                None,
                None,
                one_file("README.md"),
                "Update readme",
            )
            .await
            .expect_err("the connection is no longer the caller's to use");
        assert!(refused(&error, was_replaced), "{error:?}");
        lookup.assert_async().await;
    }
}

/// The owner takes the connection back while the template is downloaded:
/// its files are not pushed with the owner's token.
#[tokio::test]
async fn a_connection_taken_back_during_the_template_download_pushes_nothing() {
    let mut shared = connection_fixture(11, Some(5));
    shared.scope = GitConnectionScope::Team;
    let mut taken_back = shared.clone();
    taken_back.scope = GitConnectionScope::Personal;
    let (manager, mut server, _) = manager_with_repository(
        "https://8.8.8.8/owner/copy.git",
        shared,
        |database, provider| {
            database
                .append_query_results([[provider]])
                .append_query_results([[taken_back]])
                .append_query_results([Vec::<temps_entities::users::Model>::new()])
        },
    )
    .await;
    let created = server
        .mock("POST", "/user/repos")
        .with_status(201)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": 2, "name": "copy", "full_name": "owner/copy",
                "owner": {"login": "owner"}, "private": true,
                "default_branch": "main",
                "clone_url": "https://8.8.8.8/owner/copy.git",
                "ssh_url": "", "html_url": "https://example.com/owner/copy",
                "size": 0, "stargazers_count": 0, "forks_count": 0,
                "created_at": "2026-09-11T00:00:00Z",
                "updated_at": "2026-09-11T00:00:00Z"
            })
            .to_string(),
        )
        .create_async()
        .await;
    let archive = {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        let content = b"# Template";
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "template-main/README.md", &content[..])
            .expect("the file is archived");
        builder
            .into_inner()
            .and_then(|encoder| encoder.finish())
            .expect("the archive is written")
    };
    let downloaded = server
        .mock("GET", "/repos/example/template/tarball/main")
        .with_status(200)
        .with_body(archive)
        .create_async()
        .await;

    let error = manager
        .create_repository_and_push_template(
            11,
            &writer(8),
            "copy",
            None,
            None,
            true,
            "https://github.com/example/template",
            "main",
            None,
        )
        .await
        .expect_err("the connection is no longer the caller's to use");
    assert!(
        matches!(
            error,
            GitProviderManagerError::ConnectionAccess(
                crate::services::git_provider_manager::ConnectionAccessError::NotShared {
                    connection_id: 11,
                    ..
                }
            )
        ),
        "{error:?}"
    );
    created.assert_async().await;
    downloaded.assert_async().await;
}

#[tokio::test]
async fn commit_and_pull_request_reject_bad_input_before_any_connection_lookup() {
    use sea_orm::{DatabaseBackend, MockDatabase};

    // No query results are queued: reaching the database would fail with a
    // different (database) error, so an InvalidConfiguration proves the
    // input was refused first.
    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let manager = GitProviderManager::new(
        db.clone(),
        Arc::new(
            temps_core::EncryptionService::new(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )
            .expect("test encryption key should be valid"),
        ),
        Arc::new(MockJobQueue) as Arc<dyn JobQueue>,
        create_test_config_service(db),
        Arc::new(temps_core::NoopAuditLogger),
    );

    let commit = manager
        .commit_files_for_user(
            9,
            &writer(5),
            "acme",
            "app",
            None,
            None,
            None,
            one_file("../x"),
            "m",
        )
        .await
        .expect_err("path traversal must be refused");
    assert!(matches!(
        commit,
        GitProviderManagerError::InvalidConfiguration(_)
    ));

    let same_branch = manager
        .open_pull_request_for_user(
            9,
            &writer(5),
            "acme",
            "app",
            "Title",
            "",
            "bad branch",
            None,
        )
        .await
        .expect_err("bad head branch must be refused");
    assert!(matches!(
        same_branch,
        GitProviderManagerError::InvalidConfiguration(_)
    ));

    let no_title = manager
        .open_pull_request_for_user(9, &writer(5), "acme", "app", "  ", "", "feature", None)
        .await
        .expect_err("blank title must be refused");
    assert!(matches!(
        no_title,
        GitProviderManagerError::InvalidConfiguration(_)
    ));
}

fn manager_over(db: Arc<sea_orm::DatabaseConnection>) -> GitProviderManager {
    GitProviderManager::new(
        db.clone(),
        Arc::new(
            temps_core::EncryptionService::new(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )
            .expect("test encryption key should be valid"),
        ),
        Arc::new(MockJobQueue) as Arc<dyn JobQueue>,
        create_test_config_service(db),
        Arc::new(temps_core::NoopAuditLogger),
    )
}

#[tokio::test]
async fn commit_files_for_user_refuses_another_users_personal_connection() {
    use sea_orm::{DatabaseBackend, MockDatabase};

    let mut owner = super::super::access::tests::test_user();
    owner.id = 6;
    owner.name = "Ana".to_string();
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[connection_fixture(11, Some(6))]])
            .append_query_results([[owner]])
            .into_connection(),
    );
    let manager = manager_over(db);

    let error = manager
        .commit_files_for_user(
            11,
            &writer(5),
            "acme",
            "app",
            None,
            None,
            None,
            one_file("a.txt"),
            "Add file",
        )
        .await
        .expect_err("someone else's personal connection must not be usable");
    assert!(
        matches!(
            error,
            GitProviderManagerError::ConnectionAccess(ConnectionAccessError::NotShared {
                connection_id: 11,
                ref owner,
                ..
            }) if owner.as_deref() == Some("Ana")
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn writing_needs_the_write_permission_before_any_lookup() {
    use sea_orm::{DatabaseBackend, MockDatabase};

    // Nothing queued: a lookup would fail with a database error.
    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let manager = manager_over(db);
    let reader = ConnectionCaller::with_checked_permission(5, ConnectionAccess::Read);
    let error = manager
        .create_repository_for_user(11, &reader, "new-repo", None, None, true)
        .await
        .expect_err("a reader must not write");
    assert!(
        matches!(
            error,
            GitProviderManagerError::ConnectionAccess(
                ConnectionAccessError::MissingPermission { connection_id: 11, ref permission }
            ) if permission == "git_repositories:write"
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn create_repository_for_user_rejects_foreign_and_inactive_connections() {
    use sea_orm::{DatabaseBackend, MockDatabase};

    let mut owner = super::super::access::tests::test_user();
    owner.id = 6;
    let inactive = {
        let mut connection = connection_fixture(11, Some(5));
        connection.is_active = false;
        connection
    };
    let foreign = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([[connection_fixture(11, Some(6))]])
        .append_query_results([[owner]])
        .into_connection();
    let error = manager_over(Arc::new(foreign))
        .create_repository_for_user(11, &writer(5), "new-repo", None, None, true)
        .await
        .expect_err("someone else's personal connection must be rejected");
    assert!(
        matches!(
            error,
            GitProviderManagerError::ConnectionAccess(ConnectionAccessError::NotShared {
                connection_id: 11,
                ..
            })
        ),
        "{error:?}"
    );

    let deactivated = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([[inactive]])
        .into_connection();
    let error = manager_over(Arc::new(deactivated))
        .create_repository_for_user(11, &writer(5), "new-repo", None, None, true)
        .await
        .expect_err("a deactivated connection must be rejected before provider access");
    assert!(
        matches!(
            error,
            GitProviderManagerError::ConnectionAccess(ConnectionAccessError::Inactive {
                connection_id: 11,
                ..
            })
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn create_repository_for_user_uses_owned_connection_and_refreshed_token_path() {
    create_repository_through_connection(5, GitConnectionScope::Personal, |_| {})
        .await
        .expect("a connection the caller may use creates the repository");
}

#[tokio::test]
async fn a_teammate_writes_through_a_shared_connection() {
    create_repository_through_connection(8, GitConnectionScope::Team, |_| {})
        .await
        .expect("a connection the caller may use creates the repository");
}

/// The shared App is given someone's own token between the check and the
/// moment the token is read. The caller must not write with that token.
#[tokio::test]
async fn a_token_that_became_someone_elses_is_not_used() {
    let refused = create_repository_through_connection(8, GitConnectionScope::Team, |connection| {
        connection.scope = GitConnectionScope::Personal;
        connection.credential_generation += 1;
    })
    .await;
    assert!(
        matches!(
            refused,
            Err(GitProviderManagerError::ConnectionAccess(
                crate::services::git_provider_manager::ConnectionAccessError::NotShared { .. }
            ))
        ),
        "{refused:?}"
    );
}

/// The credential was replaced and the connection is still, or again,
/// shared. The token in hand may be the one in between, so it is not used.
#[tokio::test]
async fn a_token_from_another_generation_is_not_used() {
    let refused = create_repository_through_connection(8, GitConnectionScope::Team, |connection| {
        connection.credential_generation += 1;
    })
    .await;
    assert!(
        matches!(
            refused,
            Err(GitProviderManagerError::ConnectionGrantReplaced { connection_id: 11 })
        ),
        "{refused:?}"
    );
}

/// Create a repository as `caller_id` through user 5's connection, which
/// `meanwhile` changes after the caller was authorized. The provider must
/// be reached only when the creation succeeds.
async fn create_repository_through_connection(
    caller_id: i32,
    scope: GitConnectionScope,
    meanwhile: impl FnOnce(&mut git_provider_connections::Model),
) -> Result<crate::services::git_provider::Repository, GitProviderManagerError> {
    use crate::services::git_provider::{AuthMethod, GitProviderService};
    use crate::services::github_provider::GitHubProvider;
    use sea_orm::{DatabaseBackend, MockDatabase};

    let mut server = mockito::Server::new_async().await;
    let create = server
        .mock("POST", "/user/repos")
        .match_header("authorization", "Bearer owned-create-token")
        .match_body(mockito::Matcher::PartialJson(serde_json::json!({
            "name": "new-repo",
            "private": true,
            "auto_init": true
        })))
        .with_status(201)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": 99,
                "name": "new-repo",
                "full_name": "owner/new-repo",
                "owner": {"login": "owner"},
                "description": "created by Temps",
                "private": true,
                "default_branch": "main",
                "clone_url": "https://example.test/owner/new-repo.git",
                "ssh_url": "git@example.test:owner/new-repo.git",
                "html_url": "https://example.test/owner/new-repo",
                "language": null,
                "size": 0,
                "stargazers_count": 0,
                "forks_count": 0,
                "created_at": "2026-09-11T00:00:00Z",
                "updated_at": "2026-09-11T00:00:00Z",
                "pushed_at": null
            })
            .to_string(),
        )
        .create_async()
        .await;
    let encryption_service = Arc::new(
        temps_core::EncryptionService::new(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .expect("test encryption key should be valid"),
    );
    let mut connection = connection_fixture(11, Some(5));
    connection.scope = scope;
    connection.access_token = Some(
        encryption_service
            .encrypt_string("owned-create-token")
            .expect("test token should encrypt"),
    );
    let mut provider_model = github_provider_fixture();
    provider_model.auth_config = serde_json::to_value(AuthMethod::PersonalAccessToken {
        token: "unused-provider-token".to_string(),
    })
    .unwrap();
    let mut after = connection.clone();
    meanwhile(&mut after);
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[connection]])
            .append_query_results([[provider_model.clone()]])
            .append_query_results([[after.clone()]])
            .append_query_results([[provider_model]])
            .append_query_results([[after]])
            // The owner's name, for the refusal.
            .append_query_results([Vec::<temps_entities::users::Model>::new()])
            .into_connection(),
    );
    let manager = GitProviderManager::new(
        db.clone(),
        encryption_service,
        Arc::new(MockJobQueue) as Arc<dyn JobQueue>,
        create_test_config_service(db),
        Arc::new(temps_core::NoopAuditLogger),
    );
    manager.providers_cache.write().await.insert(
        7,
        Arc::new(GitHubProvider::new(
            Some(server.url()),
            AuthMethod::PersonalAccessToken {
                token: "unused-provider-token".to_string(),
            },
        )) as Arc<dyn GitProviderService>,
    );

    let repository = manager
        .create_repository_for_user(
            11,
            &writer(caller_id),
            "new-repo",
            None,
            Some("created by Temps"),
            true,
        )
        .await;
    match &repository {
        Ok(repository) => {
            assert_eq!(repository.full_name, "owner/new-repo");
            assert_eq!(repository.default_branch, "main");
            create.assert_async().await;
        }
        Err(_) => assert!(!create.matched_async().await, "the provider was reached"),
    }
    repository
}

#[test]
fn test_parse_git_url_https_with_git_extension() {
    let url = "https://github.com/owner/repo.git";
    let result = parse_git_url(url);
    assert!(result.is_some());
    let (owner, repo) = result.unwrap();
    assert_eq!(owner, "owner");
    assert_eq!(repo, "repo");
}

#[test]
fn test_parse_git_url_https_without_git_extension() {
    let url = "https://github.com/owner/repo";
    let result = parse_git_url(url);
    assert!(result.is_some());
    let (owner, repo) = result.unwrap();
    assert_eq!(owner, "owner");
    assert_eq!(repo, "repo");
}

#[test]
fn test_parse_git_url_ssh_format() {
    let url = "git@github.com:owner/repo.git";
    let result = parse_git_url(url);
    assert!(result.is_some());
    let (owner, repo) = result.unwrap();
    assert_eq!(owner, "owner");
    assert_eq!(repo, "repo");
}

#[test]
fn test_parse_git_url_ssh_without_git_extension() {
    let url = "git@gitlab.com:myorg/myrepo";
    let result = parse_git_url(url);
    assert!(result.is_some());
    let (owner, repo) = result.unwrap();
    assert_eq!(owner, "myorg");
    assert_eq!(repo, "myrepo");
}

#[test]
fn test_parse_git_url_gitlab_https() {
    let url = "https://gitlab.com/group/project.git";
    let result = parse_git_url(url);
    assert!(result.is_some());
    let (owner, repo) = result.unwrap();
    assert_eq!(owner, "group");
    assert_eq!(repo, "project");
}

#[test]
fn test_parse_git_url_with_nested_groups() {
    // For nested groups, we want the last two components
    let url = "https://gitlab.com/group/subgroup/project.git";
    let result = parse_git_url(url);
    assert!(result.is_some());
    let (owner, repo) = result.unwrap();
    assert_eq!(owner, "subgroup");
    assert_eq!(repo, "project");
}

#[test]
fn test_parse_git_url_invalid_url() {
    let url = "not-a-valid-url";
    let result = parse_git_url(url);
    assert!(result.is_none());
}

#[test]
fn test_extract_template_files_creates_files_from_archive() {
    use flate2::write::GzEncoder;
    use flate2::Compression;

    // Create a temporary directory and archive
    let temp_dir = tempfile::tempdir().unwrap();
    let archive_path = temp_dir.path().join("test.tar.gz");

    // Create a tar.gz archive with test files
    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let encoder = GzEncoder::new(file, Compression::default());
        let mut builder = tar::Builder::new(encoder);

        // Add root directory entry first (like git archive does)
        let mut dir_header = tar::Header::new_gnu();
        dir_header.set_path("repo-main/").unwrap();
        dir_header.set_size(0);
        dir_header.set_mode(0o755);
        dir_header.set_entry_type(tar::EntryType::Directory);
        dir_header.set_cksum();
        builder.append(&dir_header, &[] as &[u8]).unwrap();

        // Add a file inside a root folder (mimicking git archive format)
        let content = b"Hello, World!";
        let mut header = tar::Header::new_gnu();
        header.set_path("repo-main/test.txt").unwrap();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder.append(&header, &content[..]).unwrap();

        // Add src directory
        let mut src_dir_header = tar::Header::new_gnu();
        src_dir_header.set_path("repo-main/src/").unwrap();
        src_dir_header.set_size(0);
        src_dir_header.set_mode(0o755);
        src_dir_header.set_entry_type(tar::EntryType::Directory);
        src_dir_header.set_cksum();
        builder.append(&src_dir_header, &[] as &[u8]).unwrap();

        // Add another file
        let content2 = b"console.log('test');";
        let mut header2 = tar::Header::new_gnu();
        header2.set_path("repo-main/src/index.js").unwrap();
        header2.set_size(content2.len() as u64);
        header2.set_mode(0o644);
        header2.set_entry_type(tar::EntryType::Regular);
        header2.set_cksum();
        builder.append(&header2, &content2[..]).unwrap();

        builder.finish().unwrap();
    }

    // Extract the files
    let files = extract_template_files(&archive_path, None).unwrap();

    assert_eq!(files.len(), 2);

    // Check that the root folder prefix was stripped
    let file_names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    assert!(file_names.contains(&"test.txt"));
    assert!(file_names.contains(&"src/index.js"));

    // Verify content
    let test_file = files.iter().find(|(name, _)| name == "test.txt").unwrap();
    assert_eq!(test_file.1, b"Hello, World!");
}

#[test]
fn test_extract_template_files_with_subfolder() {
    use flate2::write::GzEncoder;
    use flate2::Compression;

    let temp_dir = tempfile::tempdir().unwrap();
    let archive_path = temp_dir.path().join("test.tar.gz");

    // Create archive with multiple folders
    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let encoder = GzEncoder::new(file, Compression::default());
        let mut builder = tar::Builder::new(encoder);

        // Add root directory entry first
        let mut root_dir = tar::Header::new_gnu();
        root_dir.set_path("repo-main/").unwrap();
        root_dir.set_size(0);
        root_dir.set_mode(0o755);
        root_dir.set_entry_type(tar::EntryType::Directory);
        root_dir.set_cksum();
        builder.append(&root_dir, &[] as &[u8]).unwrap();

        // Add files in different subfolders
        let content1 = b"Root file";
        let mut header1 = tar::Header::new_gnu();
        header1.set_path("repo-main/README.md").unwrap();
        header1.set_size(content1.len() as u64);
        header1.set_mode(0o644);
        header1.set_entry_type(tar::EntryType::Regular);
        header1.set_cksum();
        builder.append(&header1, &content1[..]).unwrap();

        // Add templates directory
        let mut templates_dir = tar::Header::new_gnu();
        templates_dir.set_path("repo-main/templates/").unwrap();
        templates_dir.set_size(0);
        templates_dir.set_mode(0o755);
        templates_dir.set_entry_type(tar::EntryType::Directory);
        templates_dir.set_cksum();
        builder.append(&templates_dir, &[] as &[u8]).unwrap();

        // Add template1 directory
        let mut template1_dir = tar::Header::new_gnu();
        template1_dir
            .set_path("repo-main/templates/template1/")
            .unwrap();
        template1_dir.set_size(0);
        template1_dir.set_mode(0o755);
        template1_dir.set_entry_type(tar::EntryType::Directory);
        template1_dir.set_cksum();
        builder.append(&template1_dir, &[] as &[u8]).unwrap();

        let content2 = b"Template 1 content";
        let mut header2 = tar::Header::new_gnu();
        header2
            .set_path("repo-main/templates/template1/index.js")
            .unwrap();
        header2.set_size(content2.len() as u64);
        header2.set_mode(0o644);
        header2.set_entry_type(tar::EntryType::Regular);
        header2.set_cksum();
        builder.append(&header2, &content2[..]).unwrap();

        let content3 = b"Template 1 config";
        let mut header3 = tar::Header::new_gnu();
        header3
            .set_path("repo-main/templates/template1/config.json")
            .unwrap();
        header3.set_size(content3.len() as u64);
        header3.set_mode(0o644);
        header3.set_entry_type(tar::EntryType::Regular);
        header3.set_cksum();
        builder.append(&header3, &content3[..]).unwrap();

        // Add template2 directory
        let mut template2_dir = tar::Header::new_gnu();
        template2_dir
            .set_path("repo-main/templates/template2/")
            .unwrap();
        template2_dir.set_size(0);
        template2_dir.set_mode(0o755);
        template2_dir.set_entry_type(tar::EntryType::Directory);
        template2_dir.set_cksum();
        builder.append(&template2_dir, &[] as &[u8]).unwrap();

        let content4 = b"Template 2 content";
        let mut header4 = tar::Header::new_gnu();
        header4
            .set_path("repo-main/templates/template2/main.py")
            .unwrap();
        header4.set_size(content4.len() as u64);
        header4.set_mode(0o644);
        header4.set_entry_type(tar::EntryType::Regular);
        header4.set_cksum();
        builder.append(&header4, &content4[..]).unwrap();

        builder.finish().unwrap();
    }

    // Extract only files from templates/template1 subfolder
    let files = extract_template_files(&archive_path, Some("templates/template1")).unwrap();

    assert_eq!(files.len(), 2);

    let file_names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    assert!(file_names.contains(&"index.js"));
    assert!(file_names.contains(&"config.json"));

    // Verify the other template's files were not included
    assert!(!file_names.contains(&"main.py"));
    assert!(!file_names.contains(&"README.md"));
}
