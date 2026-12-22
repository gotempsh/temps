// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a caller may point a project at a git connection and repository.
//!
//! A project deploys through its connection's credential, so attaching one, or
//! choosing another repository for the one it has, is using it: the caller
//! must be allowed to read repositories through it
//! ([`temps_git::GitProviderManager::authorize`]). Keeping both is not a
//! change and is never checked, so a project on someone else's personal
//! connection keeps deploying and stays editable by everyone with access to
//! the project, for the one repository it was set up with.

use super::*;
use temps_git::{ConnectionAccess, ConnectionCaller};

/// The git source a request asks a project to use. A `None` field keeps what
/// the project has.
#[derive(Debug, Clone, Copy, Default)]
pub struct RequestedGitSource<'a> {
    /// `Some(0)` detaches the connection.
    pub connection_id: Option<i32>,
    pub repo_owner: Option<&'a str>,
    pub repo_name: Option<&'a str>,
}

impl ProjectService {
    /// Refuse a git source for project `project_id` (`None` while the project
    /// is being created) unless `caller` may read through the connection the
    /// project ends up with. A project left without a connection, or left on
    /// the connection and repository it already has, needs no check.
    pub async fn authorize_git_source_change(
        &self,
        caller: &ConnectionCaller,
        project_id: Option<i32>,
        requested: RequestedGitSource<'_>,
    ) -> Result<(), ProjectError> {
        let current: Option<(Option<i32>, String, String)> = match project_id {
            Some(project_id) => {
                projects::Entity::find_by_id(project_id)
                    .select_only()
                    .column(projects::Column::GitProviderConnectionId)
                    .column(projects::Column::RepoOwner)
                    .column(projects::Column::RepoName)
                    .into_tuple()
                    .one(self.db.as_ref())
                    .await?
            }
            None => None,
        };
        let current_connection = current.as_ref().and_then(|(id, _, _)| *id);
        let Some(connection_id) = requested
            .connection_id
            .or(current_connection)
            .filter(|id| *id > 0)
        else {
            return Ok(());
        };
        let keeps_source = current.is_some_and(|(connection, owner, name)| {
            connection == Some(connection_id)
                && requested.repo_owner.is_none_or(|wanted| wanted == owner)
                && requested.repo_name.is_none_or(|wanted| wanted == name)
        });
        if keeps_source {
            return Ok(());
        }
        self.git_provider_manager
            .authorize(caller, connection_id, ConnectionAccess::Read)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{create_test_services, MockJobQueue};
    use super::*;
    use sea_orm::{ActiveModelTrait, Set};
    use temps_entities::git_provider_connections::GitConnectionScope;
    use temps_git::ConnectionAccessError;
    use temps_test_utils::TestDatabase;

    const OWNER: &str = "connection-owner";

    /// Distinct names within one test's schema.
    fn unique(prefix: &str) -> String {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("{prefix}-{n}")
    }
    const TEAMMATE: &str = "teammate";

    async fn insert_user(db: &temps_database::DbConnection, name: &str) -> i32 {
        temps_entities::users::ActiveModel {
            name: Set(name.to_string()),
            email: Set(format!("{}@example.com", unique(name))),
            email_verified: Set(true),
            must_change_password: Set(false),
            mfa_enabled: Set(false),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("user inserts")
        .id
    }

    /// A token connection (no installation) owned by `user_id`, with `scope`.
    async fn insert_connection(
        db: &temps_database::DbConnection,
        user_id: i32,
        scope: GitConnectionScope,
    ) -> i32 {
        let provider = temps_entities::git_providers::ActiveModel {
            name: Set(unique("github")),
            provider_type: Set("github".to_string()),
            auth_method: Set("pat".to_string()),
            auth_config: Set(serde_json::json!({})),
            is_active: Set(true),
            is_default: Set(false),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("provider inserts");
        temps_entities::git_provider_connections::ActiveModel {
            provider_id: Set(provider.id),
            user_id: Set(Some(user_id)),
            account_name: Set("example-account".to_string()),
            account_type: Set("User".to_string()),
            is_active: Set(true),
            is_expired: Set(false),
            syncing: Set(false),
            synced_repository_count: Set(0),
            health_status: Set("unknown".to_string()),
            consecutive_health_failures: Set(0),
            scope: Set(scope),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("connection inserts")
        .id
    }

    async fn insert_project(
        db: &temps_database::DbConnection,
        slug: &str,
        connection_id: i32,
    ) -> i32 {
        temps_entities::projects::ActiveModel {
            name: Set(slug.to_string()),
            slug: Set(slug.to_string()),
            repo_name: Set("example-repository".to_string()),
            repo_owner: Set("example-owner".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            main_branch: Set("main".to_string()),
            directory: Set("/".to_string()),
            git_provider_connection_id: Set(Some(connection_id)),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("project inserts")
        .id
    }

    fn attach(connection_id: i32) -> RequestedGitSource<'static> {
        RequestedGitSource {
            connection_id: Some(connection_id),
            ..Default::default()
        }
    }

    fn reader(user_id: i32) -> ConnectionCaller {
        ConnectionCaller::with_checked_permission(user_id, ConnectionAccess::Read)
    }

    #[tokio::test]
    async fn a_new_project_cannot_use_someone_elses_personal_token() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                eprintln!("skipping: no test database available: {error}");
                return;
            }
        };
        let db = test_db.db.clone();
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        let owner = insert_user(db.as_ref(), OWNER).await;
        let teammate = insert_user(db.as_ref(), TEAMMATE).await;
        let personal = insert_connection(db.as_ref(), owner, GitConnectionScope::Personal).await;

        let refused = service
            .authorize_git_source_change(&reader(teammate), None, attach(personal))
            .await;
        assert!(
            matches!(
                refused,
                Err(ProjectError::GitConnectionAccess(ConnectionAccessError::NotShared {
                    connection_id,
                    ref owner,
                    ..
                })) if connection_id == personal && owner.as_deref() == Some(OWNER)
            ),
            "{refused:?}"
        );

        service
            .authorize_git_source_change(&reader(owner), None, attach(personal))
            .await
            .expect("the owner attaches their own token");
    }

    #[tokio::test]
    async fn a_new_project_may_use_a_connection_shared_with_the_team() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                eprintln!("skipping: no test database available: {error}");
                return;
            }
        };
        let db = test_db.db.clone();
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        let owner = insert_user(db.as_ref(), OWNER).await;
        let teammate = insert_user(db.as_ref(), TEAMMATE).await;
        let shared = insert_connection(db.as_ref(), owner, GitConnectionScope::Team).await;

        service
            .authorize_git_source_change(&reader(teammate), None, attach(shared))
            .await
            .expect("a shared connection is usable by a teammate");
    }

    #[tokio::test]
    async fn a_project_already_on_someone_elses_token_keeps_it_but_cannot_switch_to_one() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                eprintln!("skipping: no test database available: {error}");
                return;
            }
        };
        let db = test_db.db.clone();
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        let owner = insert_user(db.as_ref(), OWNER).await;
        let teammate = insert_user(db.as_ref(), TEAMMATE).await;
        let personal = insert_connection(db.as_ref(), owner, GitConnectionScope::Personal).await;
        let other_personal =
            insert_connection(db.as_ref(), owner, GitConnectionScope::Personal).await;
        let project = insert_project(db.as_ref(), "on-a-personal-token", personal).await;

        // Saving the project's git settings with its current connection is
        // not attaching anything.
        service
            .authorize_git_source_change(&reader(teammate), Some(project), attach(personal))
            .await
            .expect("keeping the project's connection is never checked");
        // Detaching needs no access to any connection.
        service
            .authorize_git_source_change(&reader(teammate), Some(project), attach(0))
            .await
            .expect("detaching is never checked");
        // Switching to another unshared token is.
        let refused = service
            .authorize_git_source_change(&reader(teammate), Some(project), attach(other_personal))
            .await;
        assert!(
            matches!(
                refused,
                Err(ProjectError::GitConnectionAccess(ConnectionAccessError::NotShared {
                    connection_id,
                    ..
                })) if connection_id == other_personal
            ),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_project_on_someone_elses_token_cannot_be_pointed_at_another_repository() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                eprintln!("skipping: no test database available: {error}");
                return;
            }
        };
        let db = test_db.db.clone();
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        let owner = insert_user(db.as_ref(), OWNER).await;
        let teammate = insert_user(db.as_ref(), TEAMMATE).await;
        let personal = insert_connection(db.as_ref(), owner, GitConnectionScope::Personal).await;
        let project = insert_project(db.as_ref(), "on-a-personal-token", personal).await;
        let source = |connection_id, repo_owner, repo_name| RequestedGitSource {
            connection_id,
            repo_owner: Some(repo_owner),
            repo_name: Some(repo_name),
        };

        service
            .authorize_git_source_change(
                &reader(teammate),
                Some(project),
                source(None, "example-owner", "example-repository"),
            )
            .await
            .expect("the repository the project already has is not checked");

        // Whether the request names the connection or leaves it out, the
        // owner's token would read the other repository.
        for (connection_id, repo_owner, repo_name) in [
            (None, "example-owner", "private-repository"),
            (Some(personal), "example-owner", "private-repository"),
            (Some(personal), "another-owner", "example-repository"),
        ] {
            let refused = service
                .authorize_git_source_change(
                    &reader(teammate),
                    Some(project),
                    source(connection_id, repo_owner, repo_name),
                )
                .await;
            assert!(
                matches!(
                    refused,
                    Err(ProjectError::GitConnectionAccess(
                        ConnectionAccessError::NotShared { connection_id, .. }
                    )) if connection_id == personal
                ),
                "{repo_owner}/{repo_name}: {refused:?}"
            );
        }

        service
            .authorize_git_source_change(
                &reader(owner),
                Some(project),
                source(None, "example-owner", "private-repository"),
            )
            .await
            .expect("the owner may use their token for any repository");
        service
            .authorize_git_source_change(
                &reader(teammate),
                Some(project),
                source(Some(0), "example-owner", "public-repository"),
            )
            .await
            .expect("without a connection there is no credential to protect");
    }

    #[tokio::test]
    async fn attaching_needs_the_repository_read_permission() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                eprintln!("skipping: no test database available: {error}");
                return;
            }
        };
        let db = test_db.db.clone();
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        let owner = insert_user(db.as_ref(), OWNER).await;
        let connection = insert_connection(db.as_ref(), owner, GitConnectionScope::Personal).await;
        let mut auth = temps_auth::AuthContext::new_session(
            temps_entities::users::Entity::find_by_id(owner)
                .one(db.as_ref())
                .await
                .expect("user reads")
                .expect("user exists"),
            temps_auth::Role::ApiReader,
        );
        auth.custom_permissions = Some(vec![temps_auth::Permission::ProjectsCreate]);

        let refused = service
            .authorize_git_source_change(
                &ConnectionCaller::from_auth(&auth),
                None,
                attach(connection),
            )
            .await;
        assert!(
            matches!(
                refused,
                Err(ProjectError::GitConnectionAccess(
                    ConnectionAccessError::MissingPermission { ref permission, .. }
                )) if permission == "git_repositories:read"
            ),
            "{refused:?}"
        );
    }
}
