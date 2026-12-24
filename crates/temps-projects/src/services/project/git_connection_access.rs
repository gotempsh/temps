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
use temps_git::{recheck_connection_access, ConnectionAccess, ConnectionCaller};

/// The git source a request asks a project to use. A `None` field keeps what
/// the project has.
#[derive(Debug, Clone, Copy, Default)]
pub struct RequestedGitSource<'a> {
    /// `Some(0)` detaches the connection.
    pub connection_id: Option<i32>,
    pub repo_owner: Option<&'a str>,
    pub repo_name: Option<&'a str>,
}

/// What [`ProjectService::authorize_git_source_change`] allowed, checked again
/// by the write against the rows it has locked: since then another request may
/// have changed the project's connection or repository, and the connection's
/// owner may have taken it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSourceGrant(Grant);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Grant {
    /// The caller may attach a connection they can read through, with any
    /// repository.
    Reader(ConnectionCaller),
    /// The caller may only leave the connection and repository as they are, or
    /// leave the project without a connection.
    KeepSource,
    /// Not on behalf of a request: the change was authorized elsewhere.
    Trusted,
}

impl GitSourceGrant {
    /// For writes whose source was authorized by another check, such as a
    /// group writing its repository to the projects that follow it.
    pub fn trusted() -> Self {
        Self(Grant::Trusted)
    }

    /// Attach only what `caller` may still read through when it is written.
    pub fn reader(caller: ConnectionCaller) -> Self {
        Self(Grant::Reader(caller))
    }

    /// Refuse creating a project on `connection_id` unless this grant covers
    /// it. The connection stays locked until `txn`, which inserts the
    /// project, ends.
    pub(super) async fn check_new(
        &self,
        txn: &DatabaseTransaction,
        connection_id: Option<i32>,
    ) -> Result<(), ProjectError> {
        let Some(connection_id) = connection_id.filter(|id| *id > 0) else {
            return Ok(());
        };
        match &self.0 {
            Grant::Trusted => Ok(()),
            Grant::Reader(caller) => {
                recheck_connection_access(txn, caller, connection_id, ConnectionAccess::Read)
                    .await?;
                Ok(())
            }
            Grant::KeepSource => Err(ProjectError::InvalidInput(format!(
                "The new project's git connection {connection_id} was not checked"
            ))),
        }
    }

    /// Refuse writing `connection_id` and the repository to `locked`, the
    /// project row as locked by `txn`, unless this grant covers it. A
    /// connection being attached stays locked until `txn` ends.
    pub(super) async fn check(
        &self,
        txn: &DatabaseTransaction,
        locked: &projects::Model,
        connection_id: Option<i32>,
        repo_owner: &str,
        repo_name: &str,
    ) -> Result<(), ProjectError> {
        let Some(connection_id) = connection_id.filter(|id| *id > 0) else {
            return Ok(());
        };
        let keeps_source = locked.git_provider_connection_id == Some(connection_id)
            && locked.repo_owner == repo_owner
            && locked.repo_name == repo_name;
        if keeps_source {
            return Ok(());
        }
        match &self.0 {
            Grant::Trusted => Ok(()),
            Grant::Reader(caller) => {
                recheck_connection_access(txn, caller, connection_id, ConnectionAccess::Read)
                    .await?;
                Ok(())
            }
            Grant::KeepSource => Err(ProjectError::GitSourceChangedMeanwhile {
                project_id: locked.id,
                connection_id,
            }),
        }
    }
}

impl ProjectService {
    /// Refuse a git source for project `project_id` (`None` while the project
    /// is being created) unless `caller` may read through the connection the
    /// project ends up with. A project left without a connection, or left on
    /// the connection and repository it already has, needs no check. Pass the
    /// grant to the write, which holds the project to it under its lock.
    pub async fn authorize_git_source_change(
        &self,
        caller: &ConnectionCaller,
        project_id: Option<i32>,
        requested: RequestedGitSource<'_>,
    ) -> Result<GitSourceGrant, ProjectError> {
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
            return Ok(GitSourceGrant(Grant::KeepSource));
        };
        let keeps_source = current.is_some_and(|(connection, owner, name)| {
            connection == Some(connection_id)
                && requested.repo_owner.is_none_or(|wanted| wanted == owner)
                && requested.repo_name.is_none_or(|wanted| wanted == name)
        });
        if keeps_source {
            return Ok(GitSourceGrant(Grant::KeepSource));
        }
        self.git_provider_manager
            .authorize(caller, connection_id, ConnectionAccess::Read)
            .await?;
        Ok(GitSourceGrant::reader(caller.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        create_test_services, migrated_test_database, template_service_request, MockJobQueue,
    };
    use super::*;
    use crate::services::types::{SlugClaimCaller, UpdateProjectSettingsParams};
    use sea_orm::{ActiveModelTrait, Set};
    use temps_entities::git_provider_connections::GitConnectionScope;
    use temps_git::ConnectionAccessError;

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
        let Some(test_db) = migrated_test_database().await else {
            return;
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
        let Some(test_db) = migrated_test_database().await else {
            return;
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
        let Some(test_db) = migrated_test_database().await else {
            return;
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
        let Some(test_db) = migrated_test_database().await else {
            return;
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

    /// Two requests by the same teammate: one repeats the current connection
    /// and is not checked, the other detaches it and picks another
    /// repository. Written in that order, the first would put the owner's
    /// token on a repository nobody was allowed to read with it.
    #[tokio::test]
    async fn an_overlapping_save_cannot_reattach_a_token_to_another_repository() {
        let Some(test_db) = migrated_test_database().await else {
            return;
        };
        let db = test_db.db.clone();
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        let owner = insert_user(db.as_ref(), OWNER).await;
        let teammate = insert_user(db.as_ref(), TEAMMATE).await;
        let personal = insert_connection(db.as_ref(), owner, GitConnectionScope::Personal).await;
        let project = insert_project(db.as_ref(), "on-a-personal-token", personal).await;
        let settings = |connection_id, repo_name: Option<&str>| UpdateProjectSettingsParams {
            git_provider_connection_id: connection_id,
            repo_name: repo_name.map(str::to_string),
            ..Default::default()
        };
        let caller = SlugClaimCaller::project_writer();

        let stale = service
            .authorize_git_source_change(&reader(teammate), Some(project), attach(personal))
            .await
            .expect("repeating the current connection is not checked");
        let detach = service
            .authorize_git_source_change(&reader(teammate), Some(project), attach(0))
            .await
            .expect("detaching is not checked");
        service
            .update_project_settings_as(
                project,
                settings(Some(0), Some("private-repository")),
                &caller,
                detach,
            )
            .await
            .expect("the other request is written first");

        let refused = service
            .update_project_settings_as(project, settings(Some(personal), None), &caller, stale)
            .await;
        assert!(
            matches!(
                refused,
                Err(ProjectError::GitSourceChangedMeanwhile { project_id, connection_id })
                    if project_id == project && connection_id == personal
            ),
            "the stale save must not reattach the token"
        );
        let row = projects::Entity::find_by_id(project)
            .one(db.as_ref())
            .await
            .expect("project reads")
            .expect("project exists");
        assert_eq!(row.git_provider_connection_id, None);
        assert_eq!(row.repo_name, "private-repository");
    }

    async fn set_scope(
        db: &impl sea_orm::ConnectionTrait,
        connection_id: i32,
        scope: GitConnectionScope,
    ) {
        temps_entities::git_provider_connections::ActiveModel {
            id: Set(connection_id),
            scope: Set(scope),
            ..Default::default()
        }
        .update(db)
        .await
        .expect("scope changes");
    }

    fn not_shared<T>(result: Result<T, ProjectError>) -> bool {
        matches!(
            result,
            Err(ProjectError::GitConnectionAccess(
                ConnectionAccessError::NotShared { .. }
            ))
        )
    }

    /// One request changes the connection and the repository, and the
    /// connection is taken back before it is written. Neither may stick: the
    /// project would otherwise be left on a connection the caller was refused.
    #[tokio::test]
    async fn a_refused_connection_and_repository_change_leaves_both() {
        let Some(test_db) = migrated_test_database().await else {
            return;
        };
        let db = test_db.db.clone();
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        let owner = insert_user(db.as_ref(), OWNER).await;
        let teammate = insert_user(db.as_ref(), TEAMMATE).await;
        let own = insert_connection(db.as_ref(), teammate, GitConnectionScope::Personal).await;
        let shared = insert_connection(db.as_ref(), owner, GitConnectionScope::Team).await;
        let project = insert_project(db.as_ref(), "both-change", own).await;
        let caller = SlugClaimCaller::project_writer();
        let settings = |connection_id, repo_name: &str| UpdateProjectSettingsParams {
            git_provider_connection_id: Some(connection_id),
            repo_name: Some(repo_name.to_string()),
            ..Default::default()
        };
        let stored = || async {
            let row = projects::Entity::find_by_id(project)
                .one(db.as_ref())
                .await
                .expect("project reads")
                .expect("project exists");
            (row.git_provider_connection_id, row.repo_name)
        };

        service
            .update_project_settings_as(
                project,
                settings(shared, "first-repository"),
                &caller,
                GitSourceGrant::reader(reader(teammate)),
            )
            .await
            .expect("both change together while it is shared");
        assert_eq!(
            stored().await,
            (Some(shared), "first-repository".to_string())
        );

        // The project is allowed to keep `shared` with the repository it has,
        // so the connection alone would pass: only the two together do not.
        set_scope(db.as_ref(), shared, GitConnectionScope::Personal).await;
        let refused = service
            .update_project_settings_as(
                project,
                settings(shared, "second-repository"),
                &caller,
                GitSourceGrant::reader(reader(teammate)),
            )
            .await;
        assert!(not_shared(refused));
        service
            .update_project_settings_as(
                project,
                settings(own, "example-repository"),
                &caller,
                GitSourceGrant::reader(reader(teammate)),
            )
            .await
            .expect("back to their own connection");

        // The caller may use `own` but not `shared`; and an unusable
        // connection is found out before anything is written.
        temps_entities::git_provider_connections::ActiveModel {
            id: Set(shared),
            scope: Set(GitConnectionScope::Team),
            is_active: Set(false),
            ..Default::default()
        }
        .update(db.as_ref())
        .await
        .expect("deactivated");
        let refused = service
            .update_project_settings_as(
                project,
                settings(shared, "second-repository"),
                &caller,
                GitSourceGrant::trusted(),
            )
            .await;
        assert!(refused.is_err());
        assert_eq!(
            stored().await,
            (Some(own), "example-repository".to_string())
        );
    }

    /// Forking a template takes a while: the repository is created and the
    /// template pushed to it. The connection is taken back meanwhile, so the
    /// service is not created on it.
    #[tokio::test]
    async fn a_template_service_is_not_created_on_a_connection_taken_back() {
        let Some(test_db) = migrated_test_database().await else {
            return;
        };
        let db = test_db.db.clone();
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        let owner = insert_user(db.as_ref(), OWNER).await;
        let teammate = insert_user(db.as_ref(), TEAMMATE).await;
        let shared = insert_connection(db.as_ref(), owner, GitConnectionScope::Team).await;
        let caller = SlugClaimCaller::project_writer();
        let create = |slug: &'static str| {
            let request = crate::services::types::CreateProjectRequest {
                git_provider_connection_id: Some(shared),
                ..template_service_request(slug, slug)
            };
            service.create_template_service_as(
                request,
                None,
                &caller,
                true,
                None,
                GitSourceGrant::reader(reader(teammate)),
            )
        };

        create("while-shared")
            .await
            .expect("the connection is shared");
        set_scope(db.as_ref(), shared, GitConnectionScope::Personal).await;
        assert!(not_shared(create("taken-back").await));
        let slugs: Vec<String> = projects::Entity::find()
            .all(db.as_ref())
            .await
            .expect("projects read")
            .into_iter()
            .map(|project| project.slug)
            .collect();
        assert_eq!(slugs, ["while-shared"]);
    }

    /// The owner takes a shared connection back after a teammate's request
    /// was allowed and before it is written. The write waits for the owner's
    /// change and then sees it.
    #[tokio::test]
    async fn a_connection_taken_back_before_the_write_is_not_attached() {
        let Some(test_db) = migrated_test_database().await else {
            return;
        };
        let db = test_db.db.clone();
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        let owner = insert_user(db.as_ref(), OWNER).await;
        let teammate = insert_user(db.as_ref(), TEAMMATE).await;
        let own = insert_connection(db.as_ref(), teammate, GitConnectionScope::Personal).await;
        let shared = insert_connection(db.as_ref(), owner, GitConnectionScope::Team).await;
        let project = insert_project(db.as_ref(), "on-their-own-token", own).await;
        let grant = service
            .authorize_git_source_change(&reader(teammate), Some(project), attach(shared))
            .await
            .expect("shared when the request starts");

        let owners_change = db.begin().await.expect("transaction");
        set_scope(&owners_change, shared, GitConnectionScope::Personal).await;
        let caller = SlugClaimCaller::project_writer();
        let (refused, ()) = tokio::join!(
            service.update_project_settings_as(
                project,
                UpdateProjectSettingsParams {
                    git_provider_connection_id: Some(shared),
                    ..Default::default()
                },
                &caller,
                grant.clone(),
            ),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                owners_change.commit().await.expect("the owner's change");
            }
        );
        assert!(not_shared(refused), "the settings save must be refused");

        let new_project = projects::ActiveModel {
            name: Set("Brand new".to_string()),
            slug: Set("brand-new".to_string()),
            repo_name: Set("example-repository".to_string()),
            repo_owner: Set("example-owner".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            main_branch: Set("main".to_string()),
            directory: Set("/".to_string()),
            git_provider_connection_id: Set(Some(shared)),
            ..Default::default()
        };
        let creator = SlugClaimCaller::project_writer();
        let create = super::super::naming::NamedWrite::Create(&creator);
        let refused = service
            .persist_named_project(new_project.clone(), create, grant.clone())
            .await;
        assert!(not_shared(refused), "the creation must be refused");
        assert_eq!(
            projects::Entity::find_by_id(project)
                .one(db.as_ref())
                .await
                .expect("project reads")
                .expect("project exists")
                .git_provider_connection_id,
            Some(own)
        );

        set_scope(db.as_ref(), shared, GitConnectionScope::Team).await;
        service
            .persist_named_project(new_project, create, grant)
            .await
            .expect("shared again, it is attached");
    }

    #[tokio::test]
    async fn attaching_needs_the_repository_read_permission() {
        let Some(test_db) = migrated_test_database().await else {
            return;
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
