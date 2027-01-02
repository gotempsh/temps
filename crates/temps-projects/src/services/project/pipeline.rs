// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Manual pipeline triggers.

use super::*;

/// Why a manual trigger could not resolve its ref in a public repository.
enum PublicTriggerRefError {
    /// The repository has no such branch, tag or commit; carries the
    /// user-facing explanation.
    Missing(String),
    /// The provider could not answer (rate limit, outage, not supported).
    Provider(PublicRepoError),
}

/// Resolve what a manual trigger deploys in a public repository to the commit
/// it points at.
///
/// An explicit `tag` is looked up as a tag only, so a branch of the same name
/// can never answer for it, and the deployment gets that tag's commit rather
/// than the branch tip. Without a tag, `reference` (the branch field) is
/// resolved as a branch, then a tag, then a full or abbreviated commit id,
/// because group repositories and templates pin a release tag or a commit in
/// the same field.
async fn resolve_public_trigger_ref(
    provider: &dyn temps_git::services::public_repo::PublicRepoProvider,
    owner: &str,
    repo: &str,
    reference: &str,
    tag: Option<&str>,
) -> Result<ResolvedPublicRef, PublicTriggerRefError> {
    let (lookup, missing) = match tag {
        Some(tag) => (
            format!("refs/tags/{tag}"),
            format!("Tag '{tag}' not found in public repo {owner}/{repo}"),
        ),
        None => (
            reference.to_string(),
            format!("'{reference}' is not a branch, tag or commit of public repo {owner}/{repo}"),
        ),
    };
    provider
        .resolve_ref(owner, repo, &lookup)
        .await
        .map_err(PublicTriggerRefError::Provider)?
        .ok_or(PublicTriggerRefError::Missing(missing))
}

/// What a manual trigger asked to deploy, as named in its errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TriggerRefKind {
    Branch,
    Tag,
    Commit,
}

impl TriggerRefKind {
    fn label(self) -> &'static str {
        match self {
            TriggerRefKind::Branch => "Branch",
            TriggerRefKind::Tag => "Tag",
            TriggerRefKind::Commit => "Commit",
        }
    }
}

/// Whether a commit the caller named may be deployed, given what the
/// project's git provider answered when asked for it. A commit the repository
/// does not have is refused before any deployment is created; a provider that
/// cannot look commits up (a generic Git host) leaves it to the clone, as
/// before.
fn explicit_commit_check(
    project_id: i32,
    commit: &str,
    owner: &str,
    repo: &str,
    lookup: Result<
        temps_git::services::git_provider::Commit,
        temps_git::services::git_provider_manager::GitProviderManagerError,
    >,
) -> Result<(), ProjectError> {
    use temps_git::services::git_provider::GitProviderError;
    use temps_git::services::git_provider_manager::GitProviderManagerError;

    match lookup {
        Ok(_) => Ok(()),
        Err(GitProviderManagerError::ProviderError(GitProviderError::NotImplemented)) => {
            warn!(
                project_id,
                commit,
                repository = %format!("{owner}/{repo}"),
                "The project's git provider cannot look commits up; deploying the commit as given"
            );
            Ok(())
        }
        Err(error) => Err(ref_lookup_error(
            project_id,
            TriggerRefKind::Commit,
            commit,
            owner,
            repo,
            &error,
        )),
    }
}

/// The error for a ref the git provider could not resolve when a pipeline is
/// triggered. A ref the repository does not have is the caller's mistake (400,
/// naming the branch, tag or commit they asked for). Any other failure is ours
/// or the provider's: its raw message can carry internal detail, so it is
/// logged here and the caller gets a generic message.
fn ref_lookup_error(
    project_id: i32,
    kind: TriggerRefKind,
    lookup_ref: &str,
    owner: &str,
    repo: &str,
    error: &temps_git::services::git_provider_manager::GitProviderManagerError,
) -> ProjectError {
    use temps_git::services::git_provider::GitProviderError;
    use temps_git::services::git_provider_manager::GitProviderManagerError;

    if let GitProviderManagerError::ProviderError(GitProviderError::CommitNotFound { .. }) = error {
        return ProjectError::InvalidInput(format!(
            "{} '{lookup_ref}' not found in {owner}/{repo}",
            kind.label()
        ));
    }
    error!(
        project_id,
        git_ref = lookup_ref,
        repository = %format!("{owner}/{repo}"),
        error = %error,
        "Failed to resolve ref on the git provider before triggering the pipeline"
    );
    ProjectError::Other("Could not resolve the ref on the git provider; try again".to_string())
}

impl ProjectService {
    /// Load an active environment under the project the caller authorized.
    pub async fn get_pipeline_environment(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<temps_entities::environments::Model, ProjectError> {
        temps_entities::environments::Entity::find_by_id(environment_id)
            .filter(temps_entities::environments::Column::ProjectId.eq(project_id))
            .filter(temps_entities::environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(|source| ProjectError::PipelineEnvironmentLookup {
                project_id,
                environment_id,
                source,
            })?
            .ok_or(ProjectError::PipelineEnvironmentNotFound {
                project_id,
                environment_id,
            })
    }

    /// Trigger a pipeline for a specific project and environment
    pub async fn trigger_pipeline(
        &self,
        project_id: i32,
        environment_id: i32,
        branch: Option<String>,
        tag: Option<String>,
        commit: Option<String>,
    ) -> Result<(i32, i32, Option<String>, Option<String>, Option<String>), ProjectError> {
        self.trigger_pipeline_as(
            project_id,
            environment_id,
            branch,
            tag,
            commit,
            DeployCaller::default(),
            None,
            &temps_core::Clearance::NotAsked {
                action: "deploy_to_protected_environment",
            },
        )
        .await
    }

    /// May `project` be deployed from its repository to `environment_id`?
    async fn check_git_sources(
        &self,
        project: &temps_entities::projects::Model,
        environment_id: i32,
    ) -> Result<(), ProjectError> {
        let scope = temps_core::WorkloadSourceScope {
            project_id: Some(project.id),
            environment_id: Some(environment_id),
        };
        Ok(self
            .workload_sources
            .check(scope, &temps_git::sources_of_git_deployment(project))
            .await?)
    }

    /// May a new project be deployed from its repository? Asked before a
    /// second person is, and before anything is created: the first deployment
    /// starts with the project, where nobody would see it refused. Settings
    /// that are not valid are left to the creation to report.
    pub async fn check_new_git_project(
        &self,
        source_type: &temps_entities::source_type::SourceType,
        hosting: temps_entities::types::Hosting,
        preset: &str,
        preset_config: Option<&serde_json::Value>,
    ) -> Result<(), ProjectError> {
        if !self.workload_sources.has_gate()
            || !source_type.requires_git_info()
            || hosting == temps_entities::types::Hosting::External
        {
            return Ok(());
        }
        let builds = super::presets::resolve_preset_selection(preset, preset_config, None)
            .is_ok_and(|resolved| {
                temps_presets::builds_an_image(resolved.preset, resolved.config.as_ref())
            });
        Ok(self
            .workload_sources
            .check_for_server(&temps_git::sources_of_git(builds))
            .await?)
    }

    /// [`Self::check_new_git_project`] for a service of a template, which
    /// deploys an image or builds from a repository. An image reference that
    /// is not valid is left to the creation to report.
    pub async fn check_new_template_service(
        &self,
        service: &temps_presets::templates::TemplateServiceSpec,
        overrides: &crate::template_creation::TemplateRuntimeOverrides,
    ) -> Result<(), ProjectError> {
        if !self.workload_sources.has_gate() {
            return Ok(());
        }
        if !service.is_image() {
            return self
                .check_new_git_project(
                    &temps_entities::source_type::SourceType::Git,
                    temps_entities::types::Hosting::Hosted,
                    &service.preset,
                    service.preset_config.as_ref(),
                )
                .await;
        }
        let Ok(Some(runtime)) =
            crate::template_creation::resolve_image_template_runtime(service, overrides)
        else {
            return Ok(());
        };
        Ok(self
            .workload_sources
            .check_for_server(&[temps_core::WorkloadSource::Image {
                reference: runtime.image_ref,
                role: temps_core::ImageRole::Application,
            }])
            .await?)
    }

    /// May the managed services a new project asks for run their images?
    /// Asked before a second person is. What else is wrong with a request is
    /// left to the creation to report.
    pub async fn check_new_managed_services(
        &self,
        services: &[crate::services::types::NewManagedService],
    ) -> Result<(), ProjectError> {
        for service in services {
            if let Err(temps_providers::ExternalServiceError::SourceRefused(refusal)) = self
                .external_service_manager
                .validate_create_request(&service.request)
                .await
            {
                return Err(ProjectError::SourceRefused(refusal));
            }
        }
        Ok(())
    }

    /// The check [`Self::trigger_pipeline_as`] makes of where the deployment
    /// comes from, for asking before a second person is.
    pub async fn check_pipeline_sources(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<(), ProjectError> {
        if !self.workload_sources.has_gate() {
            return Ok(());
        }
        let project = temps_entities::projects::Entity::find_by_id(project_id)
            .filter(temps_entities::projects::Column::IsDeleted.eq(false))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| ProjectError::NotFound(format!("project {project_id} not found")))?;
        self.check_git_sources(&project, environment_id).await
    }

    /// [`Self::trigger_pipeline`] for a caller whose authority is known.
    ///
    /// ADR 045: deploying a project that holds host Docker access runs the
    /// deployed image and command as host root, so it is admin-only — deploy
    /// permission on the project is not sufficient. Every other project is
    /// unaffected.
    ///
    /// `clearance` is what the approval gate answered (ADR-136). An approval
    /// is compared again with the project and environment read here; the
    /// queued job carries it on, for the deployment to be compared with this
    /// project where it is planned.
    #[allow(clippy::too_many_arguments)]
    pub async fn trigger_pipeline_as(
        &self,
        project_id: i32,
        environment_id: i32,
        branch: Option<String>,
        tag: Option<String>,
        commit: Option<String>,
        caller: DeployCaller,
        github_user_id: Option<i32>,
        clearance: &temps_core::Clearance,
    ) -> Result<(i32, i32, Option<String>, Option<String>, Option<String>), ProjectError> {
        // Get the project to validate it exists and get repository information.
        // A project marked deleted is answered as not found, like every read.
        let project = temps_entities::projects::Entity::find_by_id(project_id)
            .filter(temps_entities::projects::Column::IsDeleted.eq(false))
            .one(self.db.as_ref())
            .await
            .map_err(|e| ProjectError::Other(e.to_string()))?
            .ok_or_else(|| ProjectError::NotFound(format!("project {project_id} not found")))?;
        self.guard_granted_project_deploy(&project.slug, caller)?;

        // Validate environment belongs to this project and is not soft-deleted
        let environment = temps_entities::environments::Entity::find_by_id(environment_id)
            .filter(temps_entities::environments::Column::ProjectId.eq(project_id))
            .filter(temps_entities::environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(|e| ProjectError::Other(e.to_string()))?
            .ok_or_else(|| {
                ProjectError::NotFound(
                    "Environment not found or doesn't belong to project".to_string(),
                )
            })?;

        // Only looked at: the run starts where the deployment is queued.
        clearance.still_current(|| {
            super::source_check::deploy_state(
                &Self::map_db_project_to_project(project.clone()),
                &environment,
            )
        })?;

        // Validate project has repository information
        if project.repo_owner.is_empty() || project.repo_name.is_empty() {
            return Err(ProjectError::InvalidInput(
                "Project must have repository information to trigger pipeline".to_string(),
            ));
        }

        self.check_git_sources(&project, environment_id).await?;

        // Use provided branch/commit or fall back to project defaults
        let branch_to_use = branch.unwrap_or(project.main_branch.clone());

        // An empty tag is no tag. A tag names the commit to deploy: it is
        // resolved to that commit below, never ignored in favour of the
        // branch tip.
        let mut tag = tag.filter(|tag| !tag.trim().is_empty());

        // A commit the caller named is deployed as given, once the repository
        // is known to have it; otherwise the branch or tag is resolved to its
        // commit.
        let commit = commit.filter(|commit| !commit.trim().is_empty());

        let commit_to_use = if let (Some(commit), Some(connection_id)) =
            (commit.as_ref(), project.git_provider_connection_id)
        {
            let lookup = self
                .git_provider_manager
                .get_commit_info(
                    connection_id,
                    &project.repo_owner,
                    &project.repo_name,
                    commit,
                )
                .await;
            explicit_commit_check(
                project_id,
                commit,
                &project.repo_owner,
                &project.repo_name,
                lookup,
            )?;
            commit.clone()
        } else if let Some(connection_id) = project.git_provider_connection_id {
            // The ref to resolve: the tag when one was asked for, otherwise
            // the branch. Providers resolve a branch, tag or commit id here.
            let lookup_ref = tag.as_deref().unwrap_or(&branch_to_use);
            // Fetch latest commit from the ref using authenticated git provider
            match self
                .git_provider_manager
                .get_branch_latest_commit(
                    connection_id,
                    &project.repo_owner,
                    &project.repo_name,
                    lookup_ref,
                )
                .await
            {
                Ok(commit_info) => {
                    info!(
                        "Fetched latest commit from ref {}: {} ({})",
                        lookup_ref, commit_info.sha, commit_info.message
                    );
                    commit_info.sha
                }
                Err(e) => {
                    return Err(ref_lookup_error(
                        project_id,
                        if tag.is_some() {
                            TriggerRefKind::Tag
                        } else {
                            TriggerRefKind::Branch
                        },
                        lookup_ref,
                        &project.repo_owner,
                        &project.repo_name,
                        &e,
                    ));
                }
            }
        } else if project.is_public_repo {
            // For public repos without git provider connection, fetch from public API
            let provider_name = if let Some(ref git_url) = project.git_url {
                if git_url.contains("github.com") {
                    "github"
                } else if git_url.contains("gitlab.com") {
                    "gitlab"
                } else {
                    return Err(ProjectError::InvalidInput(format!(
                        "Unknown git provider for public repo URL: {}. Only GitHub and GitLab public repos are supported.",
                        git_url
                    )));
                }
            } else {
                // No git_url, try to infer from repo structure (assume GitHub for public repos)
                "github"
            };

            // Use only the requesting user's GitHub credential. A provider
            // configured by another user cannot be borrowed by this project.
            let token = if provider_name == "github" {
                match github_user_id {
                    Some(user_id) => {
                        self.git_provider_manager
                            .get_valid_github_token_for_user(user_id)
                            .await
                    }
                    None => None,
                }
            } else {
                None
            };
            let provider = PublicRepoProviderFactory::create_with_token(provider_name, token)
                .map_err(|e| {
                    ProjectError::Other(format!(
                        "Failed to create public repo provider for {}: {}",
                        provider_name, e
                    ))
                })?;

            // A shared credential may be able to see private repositories.
            // `is_public_repo` must never turn that credential into a private
            // repository oracle, so verify visibility before reading branches.
            provider
                .get_repository(&project.repo_owner, &project.repo_name)
                .await
                .map_err(|e| match e {
                    PublicRepoError::RateLimitExceeded => ProjectError::PublicRepoRateLimited {
                        project_id,
                        project_slug: project.slug.clone(),
                        provider: provider_name.to_string(),
                    },
                    e => ProjectError::Other(format!(
                        "Failed to verify that repository {}/{} is public: {}",
                        project.repo_owner, project.repo_name, e
                    )),
                })?;

            // The tag when one was asked for, otherwise the branch field,
            // which may hold a tag or a commit id (group repositories and
            // templates pin either). One lookup per kind by name: listing
            // every branch stops at a safety cap and reports existing
            // branches of large repositories as missing.
            // A named commit is looked up as given, without the tag: it is
            // what gets deployed.
            let (lookup_ref, lookup_tag) = match commit.as_deref() {
                Some(commit) => (commit, None),
                None => (branch_to_use.as_str(), tag.as_deref()),
            };
            let resolved = resolve_public_trigger_ref(
                provider.as_ref(),
                &project.repo_owner,
                &project.repo_name,
                lookup_ref,
                lookup_tag,
            )
            .await
            .map_err(|e| match e {
                PublicTriggerRefError::Provider(PublicRepoError::RateLimitExceeded) => {
                    ProjectError::PublicRepoRateLimited {
                        project_id,
                        project_slug: project.slug.clone(),
                        provider: provider_name.to_string(),
                    }
                }
                PublicTriggerRefError::Provider(e) => ProjectError::Other(format!(
                    "Failed to resolve '{}' in public repo {}/{}: {}. The repository may not exist, be private, or the provider API may be unavailable.",
                    lookup_tag.unwrap_or(lookup_ref),
                    project.repo_owner,
                    project.repo_name,
                    e
                )),
                PublicTriggerRefError::Missing(message) => ProjectError::NotFound(message),
            })?;

            info!(
                "Resolved {} '{}' of public repo {}/{} to commit {}",
                resolved.kind.as_str(),
                resolved.name,
                project.repo_owner,
                project.repo_name,
                resolved.commit_sha
            );
            match commit {
                // The named commit is deployed as given.
                Some(commit) => commit,
                None => {
                    // Keep the tag on the deployment when the ref turned out
                    // to be one.
                    if resolved.kind == PublicRefKind::Tag && tag.is_none() {
                        tag = Some(resolved.name.clone());
                    }
                    resolved.commit_sha
                }
            }
        } else if let Some(commit) = commit {
            // No provider to ask: the clone is the first to look it up.
            commit
        } else {
            warn!("No git provider connection found for project, using placeholder commit");
            format!("manual-trigger-{}", chrono::Utc::now().timestamp())
        };

        // Create GitPushEvent job to trigger pipeline
        let git_push_job = temps_core::GitPushEventJob {
            owner: project.repo_owner.clone(),
            repo: project.repo_name.clone(),
            branch: Some(branch_to_use.clone()),
            tag: tag.clone(),
            commit: commit_to_use.clone(),
            project_id, // Include project_id
            // `trigger_pipeline` on the projects service is hit by the
            // "Deploy" button and the CLI — both are user-initiated.
            manual_trigger: true,
            deploy_caller: caller,
            rollback_from_deployment_id: None,
            // The caller explicitly chose this environment — deploy there
            // directly rather than re-inferring the target from the branch
            // (which would fall through to a preview/named-preview env when the
            // environment doesn't have the branch configured).
            target_environment_id: Some(environment_id),
            recovery_of_deployment_id: None,
            continues_deployment_id: None,
            commits: Vec::new(),
            clearance: clearance.queued(|| project.built_from()),
        };

        // Send the job to the queue, unless the approval's time ran out while
        // the Git provider answered.
        clearance.start()?;
        self.queue_service
            .send(temps_core::Job::GitPushEvent(git_push_job))
            .await
            .map_err(|e| {
                ProjectError::Other(format!("Failed to queue pipeline trigger job: {}", e))
            })?;

        info!(
            "Triggered pipeline for project {} ({}), environment {} ({}), branch: {}",
            project_id, project.name, environment_id, environment.name, branch_to_use
        );

        // Return the details for the response
        Ok((
            project_id,
            environment_id,
            Some(branch_to_use),
            tag,
            Some(commit_to_use),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Git provider is asked between the comparison and the queue, and may
    /// take long to answer. A trigger that had started by then could no longer
    /// be stopped (ADR-136).
    #[test]
    fn an_approved_trigger_starts_where_it_is_queued() {
        let source = include_str!("pipeline.rs");
        let from = source.find("pub async fn trigger_pipeline_as(").unwrap();
        let to = source.find("#[cfg(test)]").unwrap();
        let trigger = &source[from..to];
        let position = |text: &str| trigger.find(text).unwrap_or_else(|| panic!("{text}"));
        let compared = position("clearance.still_current(");
        let asked = position(".get_branch_latest_commit(");
        let started = position("clearance.start()?;");
        let queued = position(".send(temps_core::Job::GitPushEvent(");
        assert!(compared < asked && asked < started && started < queued);
        assert!(!trigger[started..queued].contains(".await"));
        assert!(!trigger.contains("ensure_current("));
    }

    #[tokio::test]
    async fn pipeline_environment_lookup_is_project_bound_and_contextual() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::environments::Model>::new()])
            .into_connection();
        let service = super::super::tests::create_test_services(
            Arc::new(db),
            Arc::new(super::super::tests::MockJobQueue::new()),
        )
        .await;
        let error = service.get_pipeline_environment(7, 9).await.unwrap_err();
        assert!(matches!(
            error,
            ProjectError::PipelineEnvironmentNotFound {
                project_id: 7,
                environment_id: 9
            }
        ));
        assert!(error.to_string().contains("project 7"));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("database unavailable".into())])
            .into_connection();
        let service = super::super::tests::create_test_services(
            Arc::new(db),
            Arc::new(super::super::tests::MockJobQueue::new()),
        )
        .await;
        assert!(matches!(
            service.get_pipeline_environment(7, 9).await.unwrap_err(),
            ProjectError::PipelineEnvironmentLookup {
                project_id: 7,
                environment_id: 9,
                ..
            }
        ));
    }

    mod ref_lookup_errors {
        use super::*;
        use temps_git::services::git_provider::GitProviderError;
        use temps_git::services::git_provider_manager::GitProviderManagerError;

        #[test]
        fn a_missing_ref_is_a_400_naming_the_branch_or_tag() {
            let missing =
                GitProviderManagerError::ProviderError(GitProviderError::CommitNotFound {
                    repository: "o/r".into(),
                    commit_sha: "no-such-branch".into(),
                });
            let error = ref_lookup_error(
                1,
                TriggerRefKind::Branch,
                "no-such-branch",
                "o",
                "r",
                &missing,
            );
            assert!(
                matches!(&error, ProjectError::InvalidInput(m) if m == "Branch 'no-such-branch' not found in o/r"),
                "{error:?}"
            );
            let error = ref_lookup_error(1, TriggerRefKind::Tag, "v9.9.9", "o", "r", &missing);
            assert!(
                matches!(&error, ProjectError::InvalidInput(m) if m == "Tag 'v9.9.9' not found in o/r"),
                "{error:?}"
            );
        }

        #[test]
        fn a_missing_commit_is_a_400_naming_the_commit_and_the_repository() {
            let missing =
                GitProviderManagerError::ProviderError(GitProviderError::CommitNotFound {
                    repository: "o/r".into(),
                    commit_sha: "deadbeef".into(),
                });
            let error = explicit_commit_check(1, "deadbeef", "o", "r", Err(missing))
                .expect_err("a commit the repository does not have must be refused");
            assert!(
                matches!(&error, ProjectError::InvalidInput(m) if m == "Commit 'deadbeef' not found in o/r"),
                "{error:?}"
            );
        }

        #[test]
        fn a_commit_the_provider_has_or_cannot_look_up_is_deployed() {
            let found = temps_git::services::git_provider::Commit {
                sha: "0123456789abcdef0123456789abcdef01234567".into(),
                message: "a commit".into(),
                author: "someone".into(),
                author_email: "someone@example.test".into(),
                date: chrono::Utc::now(),
            };
            assert!(explicit_commit_check(1, "0123456", "o", "r", Ok(found)).is_ok());
            // A generic Git host has no API to ask; the clone looks it up.
            let unsupported =
                GitProviderManagerError::ProviderError(GitProviderError::NotImplemented);
            assert!(explicit_commit_check(1, "0123456", "o", "r", Err(unsupported)).is_ok());
        }

        #[test]
        fn a_failed_commit_lookup_is_generic_and_hides_the_provider_message() {
            let failure = GitProviderManagerError::ProviderError(GitProviderError::ApiError(
                "internal-host.example:8443 refused".into(),
            ));
            let error = explicit_commit_check(1, "deadbeef", "o", "r", Err(failure))
                .expect_err("a failed lookup must not deploy");
            assert!(
                matches!(&error, ProjectError::Other(m)
                    if m == "Could not resolve the ref on the git provider; try again"),
                "{error:?}"
            );
        }

        #[test]
        fn any_other_lookup_failure_is_generic_and_hides_the_provider_message() {
            let failure = GitProviderManagerError::ProviderError(GitProviderError::ApiError(
                "internal-host.example:8443 refused".into(),
            ));
            let error = ref_lookup_error(1, TriggerRefKind::Branch, "main", "o", "r", &failure);
            let ProjectError::Other(message) = error else {
                panic!("expected a generic error, got {error:?}");
            };
            assert_eq!(
                message,
                "Could not resolve the ref on the git provider; try again"
            );
        }
    }

    mod rejected_refs_queue_no_job {
        use super::super::super::tests::{
            create_test_services, project_for_hosting_lock_test, MockJobQueue,
        };
        use super::*;
        use sea_orm::{DatabaseBackend, MockDatabase};

        fn environment(project_id: i32) -> temps_entities::environments::Model {
            serde_json::from_value(serde_json::json!({
                "id": 3, "name": "production", "slug": "production",
                "subdomain": "production.example.test", "host": "production.example.test",
                "upstreams": [], "created_at": chrono::Utc::now(),
                "updated_at": chrono::Utc::now(), "project_id": project_id,
                "is_preview": false, "protected": false, "sleeping": false,
                "shield_exempt_paths": [], "egress_recording": false,
                "ingress_mode": "legacy", "workload_mode": "legacy"
            }))
            .expect("valid environment fixture")
        }

        async fn trigger(
            project: temps_entities::projects::Model,
            extra_results: Vec<Vec<temps_entities::git_provider_connections::Model>>,
        ) -> (
            Result<(i32, i32, Option<String>, Option<String>, Option<String>), ProjectError>,
            usize,
        ) {
            trigger_commit(project, extra_results, None).await
        }

        async fn trigger_commit(
            project: temps_entities::projects::Model,
            extra_results: Vec<Vec<temps_entities::git_provider_connections::Model>>,
            commit: Option<&str>,
        ) -> (
            Result<(i32, i32, Option<String>, Option<String>, Option<String>), ProjectError>,
            usize,
        ) {
            let mut mock = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![project.clone()]])
                .append_query_results([vec![environment(project.id)]]);
            for result in extra_results {
                mock = mock.append_query_results([result]);
            }
            let queue = Arc::new(MockJobQueue::new());
            let service =
                create_test_services(Arc::new(mock.into_connection()), queue.clone()).await;
            let result = service
                .trigger_pipeline(
                    project.id,
                    3,
                    Some("no-such-branch".into()),
                    None,
                    commit.map(str::to_string),
                )
                .await;
            (result, queue.get_jobs().await.len())
        }

        #[tokio::test]
        async fn a_ref_lookup_that_fails_on_the_provider_connection_is_generic_and_queues_nothing()
        {
            let mut project = project_for_hosting_lock_test("ordinary-app");
            project.git_provider_connection_id = Some(5);
            let (result, queued) = trigger(project, vec![Vec::new()]).await;
            assert!(
                matches!(&result, Err(ProjectError::Other(m))
                    if m == "Could not resolve the ref on the git provider; try again"),
                "{result:?}"
            );
            assert_eq!(queued, 0, "a rejected ref must not queue a pipeline job");
        }

        /// A named commit is looked up on the project's provider before
        /// anything is queued, like a branch or a tag; it used to be queued
        /// unchecked and fail later in the clone.
        #[tokio::test]
        async fn a_named_commit_is_checked_on_the_provider_before_anything_is_queued() {
            let mut project = project_for_hosting_lock_test("ordinary-app");
            project.git_provider_connection_id = Some(5);
            let (result, queued) =
                trigger_commit(project, vec![Vec::new()], Some("deadbeef")).await;
            assert!(
                matches!(&result, Err(ProjectError::Other(m))
                    if m == "Could not resolve the ref on the git provider; try again"),
                "{result:?}"
            );
            assert_eq!(
                queued, 0,
                "an unchecked commit must not queue a pipeline job"
            );
        }

        #[tokio::test]
        async fn a_public_repo_on_an_unsupported_host_is_rejected_and_queues_nothing() {
            let mut project = project_for_hosting_lock_test("ordinary-app");
            project.is_public_repo = true;
            project.git_url = Some("https://git.example.test/owner/repo.git".into());
            let (result, queued) = trigger(project, Vec::new()).await;
            assert!(
                matches!(&result, Err(ProjectError::InvalidInput(m)) if m.contains("Unknown git provider")),
                "{result:?}"
            );
            assert_eq!(queued, 0);
        }
    }

    // ------------------------------------------------------------------
    // Manual triggers resolve branches, tags and commits of public repos
    // ------------------------------------------------------------------

    mod public_trigger_ref {
        use super::*;
        use temps_core::async_trait::async_trait;
        use temps_git::services::git_provider::FileContent;
        use temps_git::services::public_repo::{
            PublicBranch, PublicBranchList, PublicRepoInfo, PublicRepoProvider,
        };

        const BRANCH_TIP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const TAG_COMMIT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        const OLD_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

        struct FakePublicRepo {
            rate_limited: bool,
        }

        #[async_trait]
        impl PublicRepoProvider for FakePublicRepo {
            fn provider_name(&self) -> &'static str {
                "fake"
            }

            async fn get_repository(
                &self,
                _owner: &str,
                _repo: &str,
            ) -> Result<PublicRepoInfo, PublicRepoError> {
                Err(PublicRepoError::Internal("not used".into()))
            }

            async fn list_branches(
                &self,
                _owner: &str,
                _repo: &str,
            ) -> Result<PublicBranchList, PublicRepoError> {
                Ok(PublicBranchList::complete(Vec::new()))
            }

            async fn get_branch(
                &self,
                _owner: &str,
                _repo: &str,
                branch: &str,
            ) -> Result<Option<PublicBranch>, PublicRepoError> {
                if self.rate_limited {
                    return Err(PublicRepoError::RateLimitExceeded);
                }
                // `v2` is both a branch and a tag in this repository.
                Ok(["master", "v2"].contains(&branch).then(|| PublicBranch {
                    name: branch.to_string(),
                    commit_sha: BRANCH_TIP.to_string(),
                    protected: false,
                }))
            }

            async fn get_tag_commit(
                &self,
                _owner: &str,
                _repo: &str,
                tag: &str,
            ) -> Result<Option<String>, PublicRepoError> {
                Ok(["v1.2.3", "v2"]
                    .contains(&tag)
                    .then(|| TAG_COMMIT.to_string()))
            }

            async fn get_commit_sha(
                &self,
                _owner: &str,
                _repo: &str,
                sha: &str,
            ) -> Result<Option<String>, PublicRepoError> {
                Ok(OLD_COMMIT.starts_with(sha).then(|| OLD_COMMIT.to_string()))
            }

            async fn get_file_tree(
                &self,
                _owner: &str,
                _repo: &str,
                _reference: &str,
            ) -> Result<Vec<String>, PublicRepoError> {
                Err(PublicRepoError::Internal("not used".into()))
            }

            async fn get_file_content(
                &self,
                _owner: &str,
                _repo: &str,
                _path: &str,
                _reference: &str,
            ) -> Result<FileContent, PublicRepoError> {
                Err(PublicRepoError::Internal("not used".into()))
            }
        }

        async fn resolve(
            reference: &str,
            tag: Option<&str>,
        ) -> Result<ResolvedPublicRef, PublicTriggerRefError> {
            resolve_public_trigger_ref(
                &FakePublicRepo {
                    rate_limited: false,
                },
                "acme",
                "shop",
                reference,
                tag,
            )
            .await
        }

        fn expect_ok(
            result: Result<ResolvedPublicRef, PublicTriggerRefError>,
        ) -> ResolvedPublicRef {
            match result {
                Ok(resolved) => resolved,
                Err(PublicTriggerRefError::Missing(message)) => {
                    panic!("expected a resolved ref, got missing: {message}")
                }
                Err(PublicTriggerRefError::Provider(error)) => {
                    panic!("expected a resolved ref, got provider error: {error}")
                }
            }
        }

        #[tokio::test]
        async fn a_branch_resolves_to_its_tip() {
            let resolved = expect_ok(resolve("master", None).await);
            assert_eq!(resolved.kind, PublicRefKind::Branch);
            assert_eq!(resolved.commit_sha, BRANCH_TIP);
        }

        #[tokio::test]
        async fn a_tag_in_the_branch_field_resolves_to_the_tag_commit() {
            let resolved = expect_ok(resolve("v1.2.3", None).await);
            assert_eq!(resolved.kind, PublicRefKind::Tag);
            assert_eq!(resolved.name, "v1.2.3");
            assert_eq!(resolved.commit_sha, TAG_COMMIT);
        }

        #[tokio::test]
        async fn a_commit_in_the_branch_field_resolves_full_or_abbreviated() {
            for reference in [OLD_COMMIT, &OLD_COMMIT[..7], &OLD_COMMIT[..12]] {
                let resolved = expect_ok(resolve(reference, None).await);
                assert_eq!(resolved.kind, PublicRefKind::Commit, "{reference}");
                assert_eq!(resolved.commit_sha, OLD_COMMIT, "{reference}");
            }
        }

        #[tokio::test]
        async fn the_tag_parameter_deploys_the_tags_commit_not_the_branch_tip() {
            // `{"branch":"master","tag":"v1.2.3"}` used to deploy master's tip.
            let resolved = expect_ok(resolve("master", Some("v1.2.3")).await);
            assert_eq!(resolved.kind, PublicRefKind::Tag);
            assert_eq!(resolved.commit_sha, TAG_COMMIT);
            assert_ne!(resolved.commit_sha, BRANCH_TIP);
        }

        #[tokio::test]
        async fn the_tag_parameter_is_never_answered_by_a_branch_of_the_same_name() {
            // `v2` is a branch and a tag; the explicit tag must win.
            let resolved = expect_ok(resolve("master", Some("v2")).await);
            assert_eq!(resolved.kind, PublicRefKind::Tag);
            assert_eq!(resolved.commit_sha, TAG_COMMIT);
            // Without the tag parameter the branch field prefers the branch.
            let resolved = expect_ok(resolve("v2", None).await);
            assert_eq!(resolved.kind, PublicRefKind::Branch);
            assert_eq!(resolved.commit_sha, BRANCH_TIP);
        }

        #[tokio::test]
        async fn a_missing_ref_names_the_repository_and_the_ref() {
            let Err(PublicTriggerRefError::Missing(message)) = resolve("nope", None).await else {
                panic!("an unknown ref must be reported missing");
            };
            assert_eq!(
                message,
                "'nope' is not a branch, tag or commit of public repo acme/shop"
            );

            let Err(PublicTriggerRefError::Missing(message)) =
                resolve("master", Some("v9.9.9")).await
            else {
                panic!("an unknown tag must be reported missing");
            };
            assert_eq!(message, "Tag 'v9.9.9' not found in public repo acme/shop");

            // A branch name is not a tag.
            assert!(matches!(
                resolve("master", Some("master")).await,
                Err(PublicTriggerRefError::Missing(_))
            ));
        }

        #[tokio::test]
        async fn a_provider_failure_is_not_a_missing_ref() {
            let result = resolve_public_trigger_ref(
                &FakePublicRepo { rate_limited: true },
                "acme",
                "shop",
                "v1.2.3",
                None,
            )
            .await;
            assert!(matches!(
                result,
                Err(PublicTriggerRefError::Provider(
                    PublicRepoError::RateLimitExceeded
                ))
            ));
        }
    }
}
