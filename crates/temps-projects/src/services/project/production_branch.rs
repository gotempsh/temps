// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keeping the production environment on the project's branch (#2411).
//!
//! A project's branch and its production environment's branch are stored
//! separately. Production is created tracking the project's branch, so when
//! the project's branch changes, production follows it, unless someone
//! pinned production to a different branch on purpose: then it is left
//! alone.

use super::*;

/// Move the production environment of `project_id` from `old_branch` to
/// `new_branch`, on the caller's connection (the transaction that writes the
/// project's new branch), so both changes commit or roll back together.
///
/// Only a production environment that still tracks `old_branch`, or tracks no
/// branch at all, is moved. Preview and other environments are never touched.
/// Returns the number of environments moved (0 or 1).
pub(super) async fn follow_project_branch<C: ConnectionTrait>(
    conn: &C,
    project_id: i32,
    old_branch: &str,
    new_branch: &str,
) -> Result<u64, ProjectError> {
    if old_branch == new_branch {
        return Ok(0);
    }
    let result = environments::Entity::update_many()
        .col_expr(
            environments::Column::Branch,
            sea_orm::sea_query::Expr::value(Some(new_branch.to_string())),
        )
        .filter(environments::Column::ProjectId.eq(project_id))
        .filter(environments::Column::Name.eq("production"))
        .filter(environments::Column::DeletedAt.is_null())
        .filter(
            Condition::any()
                .add(environments::Column::Branch.eq(old_branch))
                .add(environments::Column::Branch.is_null()),
        )
        .exec(conn)
        .await?;
    if result.rows_affected > 0 {
        info!(
            project_id,
            old_branch, new_branch, "Moved the production environment to the project's new branch"
        );
    }
    Ok(result.rows_affected)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{create_request, create_test_services, MockJobQueue};
    use super::*;
    use std::sync::Arc;
    use temps_entities::upstream_config::UpstreamList;
    use temps_test_utils::TestDatabase;

    async fn insert_project(db: &temps_database::DbConnection, slug: &str) -> projects::Model {
        projects::ActiveModel {
            name: Set(slug.to_string()),
            slug: Set(slug.to_string()),
            repo_name: Set("example-repository".to_string()),
            repo_owner: Set("example-owner".to_string()),
            preset: Set(temps_entities::preset::Preset::Nixpacks),
            main_branch: Set("main".to_string()),
            directory: Set(".".to_string()),
            source_type: Set(temps_entities::source_type::SourceType::Git),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
    }

    async fn insert_environment(
        db: &temps_database::DbConnection,
        project_id: i32,
        name: &str,
        branch: Option<&str>,
    ) -> environments::Model {
        environments::ActiveModel {
            project_id: Set(project_id),
            name: Set(name.to_string()),
            slug: Set(format!("{name}-{project_id}")),
            subdomain: Set(format!("{name}-{project_id}")),
            host: Set(format!("{name}-{project_id}.example.com")),
            upstreams: Set(UpstreamList::default()),
            branch: Set(branch.map(str::to_string)),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
    }

    async fn branch_of(db: &temps_database::DbConnection, id: i32) -> Option<String> {
        environments::Entity::find_by_id(id)
            .one(db)
            .await
            .unwrap()
            .unwrap()
            .branch
    }

    #[tokio::test]
    async fn production_follows_only_when_it_tracked_the_old_branch() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("No test database available, skipping");
            return;
        };
        let db = test_db.db.as_ref();
        let project = insert_project(db, "follows-branch").await;
        let production = insert_environment(db, project.id, "production", Some("main")).await;
        let staging = insert_environment(db, project.id, "staging", Some("main")).await;
        let neighbour = insert_project(db, "follows-branch-neighbour").await;
        let neighbour_production =
            insert_environment(db, neighbour.id, "production", Some("main")).await;

        assert_eq!(
            follow_project_branch(db, project.id, "main", "release")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            branch_of(db, production.id).await.as_deref(),
            Some("release")
        );
        // Only production follows, and only this project's.
        assert_eq!(branch_of(db, staging.id).await.as_deref(), Some("main"));
        assert_eq!(
            branch_of(db, neighbour_production.id).await.as_deref(),
            Some("main")
        );
    }

    #[tokio::test]
    async fn a_pinned_production_branch_is_left_alone() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("No test database available, skipping");
            return;
        };
        let db = test_db.db.as_ref();
        let project = insert_project(db, "pinned-branch").await;
        let production = insert_environment(db, project.id, "production", Some("stable")).await;

        assert_eq!(
            follow_project_branch(db, project.id, "main", "release")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            branch_of(db, production.id).await.as_deref(),
            Some("stable")
        );
    }

    #[tokio::test]
    async fn a_production_without_a_branch_follows_and_an_unchanged_branch_is_a_no_op() {
        let Ok(test_db) = TestDatabase::with_migrations().await else {
            println!("No test database available, skipping");
            return;
        };
        let db = test_db.db.as_ref();
        let project = insert_project(db, "unset-branch").await;
        let production = insert_environment(db, project.id, "production", None).await;

        assert_eq!(
            follow_project_branch(db, project.id, "main", "main")
                .await
                .unwrap(),
            0
        );
        assert_eq!(branch_of(db, production.id).await, None);
        follow_project_branch(db, project.id, "main", "release")
            .await
            .unwrap();
        assert_eq!(
            branch_of(db, production.id).await.as_deref(),
            Some("release")
        );
    }

    /// Each of the three ways to change a project's branch moves production
    /// with it (#2411): the settings update, the full project update and the
    /// Git settings update.
    #[tokio::test]
    async fn every_branch_write_path_moves_production() {
        // create_test_services needs a Docker daemon; skip where there is none.
        if !temps_test_utils::docker_available().await {
            println!("Docker not available, skipping");
            return;
        }
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
        let project = insert_project(db.as_ref(), "write-paths").await;
        let production =
            insert_environment(db.as_ref(), project.id, "production", Some("main")).await;
        let pinned = insert_project(db.as_ref(), "write-paths-pinned").await;
        let pinned_production =
            insert_environment(db.as_ref(), pinned.id, "production", Some("stable")).await;

        for project_id in [project.id, pinned.id] {
            service
                .update_project_settings(
                    project_id,
                    UpdateProjectSettingsParams {
                        main_branch: Some("develop".to_string()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        assert_eq!(
            branch_of(db.as_ref(), production.id).await.as_deref(),
            Some("develop")
        );

        let mut request = create_request("write-paths");
        request.directory = ".".to_string();
        request.repo_owner = Some("example-owner".to_string());
        request.repo_name = Some("example-repository".to_string());
        request.main_branch = "release".to_string();
        service
            .update_project_with_build_settings(
                project.id,
                request,
                TopLevelBuildSettings::default(),
                DeployCaller::default(),
                GitSourceGrant::trusted(),
            )
            .await
            .unwrap();
        assert_eq!(
            branch_of(db.as_ref(), production.id).await.as_deref(),
            Some("release")
        );

        service
            .update_git_settings(
                project.id,
                None,
                "hotfix".to_string(),
                "example-owner".to_string(),
                "example-repository".to_string(),
                None,
                ".".to_string(),
                None,
                None,
                None,
                None,
                DeployCaller::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            branch_of(db.as_ref(), production.id).await.as_deref(),
            Some("hotfix")
        );

        // A production pinned to another branch never moved.
        assert_eq!(
            branch_of(db.as_ref(), pinned_production.id)
                .await
                .as_deref(),
            Some("stable")
        );
    }
}
