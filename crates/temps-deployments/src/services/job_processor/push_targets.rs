// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which environments a git push job deploys to.

use super::find_environments_for_branch;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use std::sync::Arc;
use temps_database::DbConnection;
use temps_entities::environments;
use tracing::{info, warn};

/// Resolve which environment(s) a `GitPushEvent` should deploy to.
///
/// When the job carries an explicit `target_environment_id` (a manual trigger
/// that named a specific environment — e.g. the AI's `trigger_project_pipeline`
/// with `environment_id`, or the "Deploy to this environment" action), deploy to
/// exactly that environment and SKIP branch → environment matching. This is what
/// makes "redeploy to production" actually target production instead of falling
/// through to whichever environment happens to track (or not track) the branch.
///
/// Otherwise infer the target(s): from the branch
/// ([`find_environments_for_branch`]), or, when the job names none (most
/// providers' tag pushes), with [`find_environment_without_branch`].
pub(super) async fn resolve_target_environments(
    db: Arc<DbConnection>,
    project: &temps_entities::projects::Model,
    job: &temps_core::GitPushEventJob,
) -> Result<Vec<temps_entities::environments::Model>, String> {
    if let Some(target_id) = job.target_environment_id {
        let env = environments::Entity::find_by_id(target_id)
            .filter(environments::Column::ProjectId.eq(project.id))
            .filter(environments::Column::DeletedAt.is_null())
            .one(db.as_ref())
            .await
            .map_err(|e| format!("Database error finding target environment {target_id}: {e}"))?
            .ok_or_else(|| {
                format!(
                    "Target environment {} not found or does not belong to project {}",
                    target_id, project.id
                )
            })?;
        info!(
            "Manual trigger targets environment {} ({}) directly — bypassing branch matching",
            env.id, env.name
        );
        return Ok(vec![env]);
    }

    match job.branch.as_deref() {
        Some(branch) => find_environments_for_branch(db, project, branch).await,
        None => find_environment_without_branch(db.as_ref(), project, job).await,
    }
}

/// Find the environment for a job that names no branch: the project's oldest
/// one, which is a stable choice.
///
/// An automatic push (a tag) only ever gets an environment that branch pushes
/// may reach too, so protected environments and previews are left out, and
/// nothing deploys when no other environment exists. A manual trigger keeps
/// every environment: a person asked for the deployment.
async fn find_environment_without_branch(
    db: &DbConnection,
    project: &temps_entities::projects::Model,
    job: &temps_core::GitPushEventJob,
) -> Result<Vec<temps_entities::environments::Model>, String> {
    let mut query = environments::Entity::find()
        .filter(environments::Column::ProjectId.eq(project.id))
        .filter(environments::Column::DeletedAt.is_null());
    if !job.manual_trigger {
        query = query
            .filter(environments::Column::IsPreview.eq(false))
            .filter(environments::Column::Protected.eq(false));
    }
    let environment = query
        .order_by_asc(environments::Column::Id)
        .one(db)
        .await
        .map_err(|e| {
            format!(
                "Database error finding an environment for a push without a branch in project {}: {e}",
                project.id
            )
        })?;

    match environment {
        Some(environment) => Ok(vec![environment]),
        None if job.manual_trigger => {
            Err(format!("No environment found for project {}", project.id))
        }
        None => {
            warn!(
                "Not deploying push without a branch (tag: {:?}, commit: {}) of project {} ({}): it has no environment that is neither protected nor a preview. Promote a deployment to a protected environment, or deploy to it manually.",
                job.tag, job.commit, project.id, project.slug
            );
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, PaginatorTrait, Set};
    use temps_entities::{preset::Preset, upstream_config::UpstreamList};
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    /// A migrated database, or `None` when no container runtime can start one.
    async fn database_or_skip() -> anyhow::Result<Option<TestDatabase>> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Ok(Some(database)),
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping database test: {error}");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn insert_push_test_project(
        db: &DbConnection,
        slug: &str,
    ) -> Result<temps_entities::projects::Model, sea_orm::DbErr> {
        temps_entities::projects::ActiveModel {
            name: Set(slug.to_string()),
            slug: Set(slug.to_string()),
            repo_owner: Set("test-owner".to_string()),
            repo_name: Set("test-repo".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            enable_preview_environments: Set(true),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
    }

    async fn insert_push_test_environment(
        db: &DbConnection,
        project: &temps_entities::projects::Model,
        name: &str,
        is_preview: bool,
        protected: bool,
    ) -> Result<temps_entities::environments::Model, sea_orm::DbErr> {
        temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set(name.to_string()),
            slug: Set(name.to_string()),
            host: Set(String::new()),
            branch: Set(Some(name.to_string())),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set(format!("{}-{name}", project.slug)),
            is_preview: Set(is_preview),
            protected: Set(protected),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
    }

    fn branchless_job(project_id: i32, manual_trigger: bool) -> temps_core::GitPushEventJob {
        temps_core::GitPushEventJob {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
            branch: None,
            tag: (!manual_trigger).then(|| "v1.2.3".to_string()),
            commit: "abc123".to_string(),
            project_id,
            manual_trigger,
            deploy_caller: temps_core::docker_socket_grant::DeployCaller::ProjectWriter,
            rollback_from_deployment_id: None,
            target_environment_id: None,
            recovery_of_deployment_id: None,
            commits: Vec::new(),
        }
    }

    /// A tag push goes to the oldest environment that is neither protected nor
    /// a preview, whatever order the database holds the rows in. A manual
    /// trigger without a branch keeps the project's first environment.
    #[tokio::test]
    async fn test_tag_push_skips_protected_and_preview_environments(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(test_db) = database_or_skip().await? else {
            return Ok(());
        };
        let db = test_db.connection_arc();
        let project = insert_push_test_project(db.as_ref(), "tag-push").await?;

        let production =
            insert_push_test_environment(db.as_ref(), &project, "production", false, true).await?;
        insert_push_test_environment(db.as_ref(), &project, "feature-x", true, false).await?;
        let staging =
            insert_push_test_environment(db.as_ref(), &project, "staging", false, false).await?;
        insert_push_test_environment(db.as_ref(), &project, "qa", false, false).await?;

        // An update moves a row to the end of the table, so without an explicit
        // order "qa" would now come first.
        for environment in [&production, &staging] {
            let mut touched: temps_entities::environments::ActiveModel = environment.clone().into();
            touched.updated_at = Set(Utc::now() + chrono::Duration::seconds(1));
            touched.update(db.as_ref()).await?;
        }

        let tag_push = branchless_job(project.id, false);
        let found = resolve_target_environments(db.clone(), &project, &tag_push).await?;
        assert_eq!(
            found.iter().map(|env| env.id).collect::<Vec<_>>(),
            vec![staging.id],
            "a tag push must deploy to the oldest unprotected, non-preview environment"
        );

        let manual = branchless_job(project.id, true);
        let found = resolve_target_environments(db.clone(), &project, &manual).await?;
        assert_eq!(
            found.iter().map(|env| env.id).collect::<Vec<_>>(),
            vec![production.id],
            "a person's deploy without a branch still gets the first environment"
        );

        Ok(())
    }

    /// With only protected and preview environments a tag push deploys nothing
    /// and is not an error, so the job is not retried.
    #[tokio::test]
    async fn test_tag_push_without_eligible_environment_deploys_nothing(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(test_db) = database_or_skip().await? else {
            return Ok(());
        };
        let db = test_db.connection_arc();
        let project = insert_push_test_project(db.as_ref(), "tag-push-none").await?;
        let tag_push = branchless_job(project.id, false);

        insert_push_test_environment(db.as_ref(), &project, "production", false, true).await?;
        insert_push_test_environment(db.as_ref(), &project, "feature-x", true, false).await?;

        let found = resolve_target_environments(db.clone(), &project, &tag_push).await?;
        assert!(
            found.is_empty(),
            "a tag push must not reach {:?}",
            found.iter().map(|env| &env.name).collect::<Vec<_>>()
        );

        Ok(())
    }

    /// A push to a branch whose preview is protected neither deploys to that
    /// preview nor creates another one. Other branches keep their previews.
    #[tokio::test]
    async fn test_branch_push_skips_protected_preview() -> Result<(), Box<dyn std::error::Error>> {
        let Some(test_db) = database_or_skip().await? else {
            return Ok(());
        };
        let db = test_db.connection_arc();
        let project = insert_push_test_project(db.as_ref(), "protected-preview").await?;

        insert_push_test_environment(db.as_ref(), &project, "feature-x", true, true).await?;
        let open =
            insert_push_test_environment(db.as_ref(), &project, "feature-y", true, false).await?;

        let found = find_environments_for_branch(db.clone(), &project, "feature-x").await?;
        assert!(
            found.is_empty(),
            "a push must not deploy to a protected preview"
        );
        let found = find_environments_for_branch(db.clone(), &project, "feature-y").await?;
        assert_eq!(
            found.iter().map(|env| env.id).collect::<Vec<_>>(),
            vec![open.id]
        );

        let environments = temps_entities::environments::Entity::find()
            .filter(temps_entities::environments::Column::ProjectId.eq(project.id))
            .count(db.as_ref())
            .await?;
        assert_eq!(environments, 2, "no replacement preview is created");

        Ok(())
    }
}
