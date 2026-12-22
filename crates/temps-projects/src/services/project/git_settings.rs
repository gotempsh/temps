// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Git source updates for a project.

use super::*;

/// Whether changing `repo_owner`/`repo_name` would leave `git_url` pointing at
/// a different repository.
///
/// Returns `Some((old, new))` — both as `owner/name` — only when the stored URL
/// demonstrably identifies the *current* repo and the requested change moves
/// away from it. A URL that doesn't carry a recognisable `owner/name` tail
/// (self-hosted layouts, ssh remotes with unusual paths) returns `None`: we
/// can't prove a desync, so we don't block the operator.
pub(super) fn would_desync_git_url(
    git_url: &Option<String>,
    current: (&str, &str),
    requested: (Option<&str>, Option<&str>),
) -> Option<(String, String)> {
    let (new_owner, new_name) = (
        requested.0.unwrap_or(current.0),
        requested.1.unwrap_or(current.1),
    );
    let old_pair = format!("{}/{}", current.0, current.1);
    let new_pair = format!("{}/{}", new_owner, new_name);
    if old_pair == new_pair {
        return None;
    }

    let url = git_url.as_deref()?;
    // Compare on the `owner/name` tail, ignoring a `.git` suffix and any
    // trailing slash, so https/ssh and with/without `.git` all match.
    let tail = url
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .rsplit(['/', ':'])
        .take(2)
        .collect::<Vec<_>>();
    if tail.len() < 2 {
        return None;
    }
    let url_pair = format!("{}/{}", tail[1], tail[0]);

    (url_pair.eq_ignore_ascii_case(&old_pair)).then_some((url_pair, new_pair))
}

impl ProjectService {
    #[allow(clippy::too_many_arguments)]
    pub async fn update_git_settings(
        &self,
        project_id: i32,
        git_provider_connection_id: Option<i32>,
        main_branch: String,
        repo_owner: String,
        repo_name: String,
        preset: Option<String>,
        directory: String,
        preset_config: Option<serde_json::Value>,
        git_url: Option<String>,
        is_public_repo: Option<bool>,
        pull_only_root_directory: Option<bool>,
        caller: DeployCaller,
    ) -> Result<Project, ProjectError> {
        self.update_git_settings_checked(
            project_id,
            git_provider_connection_id,
            main_branch,
            repo_owner,
            repo_name,
            preset,
            directory,
            preset_config,
            git_url,
            is_public_repo,
            pull_only_root_directory,
            caller,
            None,
        )
        .await
    }

    /// [`Self::update_git_settings`], refused when the locked project no
    /// longer has the source `checked_source` (ADR-136).
    #[allow(clippy::too_many_arguments)]
    pub async fn update_git_settings_checked(
        &self,
        project_id: i32,
        git_provider_connection_id: Option<i32>,
        main_branch: String,
        repo_owner: String,
        repo_name: String,
        preset: Option<String>,
        directory: String,
        preset_config: Option<serde_json::Value>,
        git_url: Option<String>,
        is_public_repo: Option<bool>,
        pull_only_root_directory: Option<bool>,
        caller: DeployCaller,
        checked_source: Option<&super::CheckedSource>,
    ) -> Result<Project, ProjectError> {
        // Get the current project
        let project = projects::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(ProjectError::NotFound(format!(
                "Project {} not found",
                project_id
            )))?;
        // Refused before any provider call when already stale; compared again
        // under the row lock below, which is what makes it hold.
        super::source_check::ensure_source_unchanged(checked_source, &project)?;
        // ADR 045: the other half of the source-definition gate (see
        // `update_project_settings_as`). This endpoint owns `git_url` — the
        // URL the deployment actually clones — and always rewrites the owner,
        // name, branch and directory, so on a declared project every call
        // decides what the next git push builds and runs as host root.
        self.guard_granted_project_write(&project.slug, "the source repository", caller)?;
        if project.project_type == ProjectType::Service {
            return Err(ProjectError::InvalidInput(
                "A service project cannot be converted to a Git source; update its applied template or runtime instead"
                    .to_string(),
            ));
        }

        // Verify git provider connection if provided.
        //
        // Connections are scoped to the installation (workspace-wide), not to
        // the user who created them: a GitHub App installation is shared by
        // design, and PAT connections are intended to be usable by anyone
        // with write access to the project, not just their creator. Access
        // control for this endpoint is enforced by `permission_guard!` and
        // `project_scope_guard!` in the handler, not by connection ownership.
        if let Some(connection_id) = git_provider_connection_id {
            if connection_id > 0 {
                use temps_entities::git_provider_connections;
                let connection = git_provider_connections::Entity::find_by_id(connection_id)
                    .one(self.db.as_ref())
                    .await?
                    .ok_or(ProjectError::GitProviderConnectionNotFound { connection_id })?;

                if !connection.is_active {
                    return Err(ProjectError::Other(format!(
                        "Git provider connection {} is not active",
                        connection_id
                    )));
                }

                // Verify that the branch exists in the repository
                match self
                    .git_provider_manager
                    .get_branch_latest_commit(connection_id, &repo_owner, &repo_name, &main_branch)
                    .await
                {
                    Ok(_) => {
                        // Branch exists and we got its latest commit
                    }
                    Err(e) => {
                        return Err(ProjectError::GitHubError(format!(
                            "Branch '{}' does not exist in repository {}/{} or failed to verify: {}",
                            main_branch, repo_owner, repo_name, e
                        )));
                    }
                }
            }
        }

        // The branch exists; now the root directory on it (issue #1350).
        // This endpoint always makes the project a Git source, so the check
        // applies whatever the project was before.
        {
            let normalized_directory = normalize_project_directory(&directory)?;
            let target = SourceDirectoryTarget {
                connection_id: match git_provider_connection_id {
                    Some(id) if id > 0 => Some(id),
                    Some(_) => None,
                    None => project.git_provider_connection_id,
                },
                is_public_repo: is_public_repo.unwrap_or(project.is_public_repo),
                git_url: git_url.as_deref().or(project.git_url.as_deref()),
                repo_owner: &repo_owner,
                repo_name: &repo_name,
                branch: &main_branch,
                directory: &normalized_directory,
            };
            if target.differs_from(&project)
                || project.source_type != temps_entities::source_type::SourceType::Git
            {
                self.verify_root_directory_in_repository(Some(project_id), target)
                    .await?;
            }
        }

        let request = GitSettingsWrite {
            connection_id: git_provider_connection_id,
            main_branch,
            repo_owner,
            repo_name,
            preset,
            directory: normalize_project_directory(&directory)?,
            preset_config,
            git_url,
            is_public_repo,
            pull_only_root_directory,
        };
        if let Some(ref url) = request.git_url {
            // SSRF guard: validate before persisting (Fix #12).
            validate_git_url(url).map_err(|e| ProjectError::InvalidGitUrl {
                url: redact_url_password(url),
                reason: e.to_string(),
            })?;
        }
        // The same write the transaction makes, from the row just read: what
        // it refuses is refused before a webhook is created for it.
        request.write_to(project.clone())?;

        // The checks above and the webhook below are for the source just
        // read, so the save holds only while that is the one stored.
        let read_source = super::CheckedSource::of_row(&project);
        let webhook = self
            .webhooks
            .prepare(
                &project,
                RepositoryTarget {
                    connection_id: request.target_connection(&project),
                    owner: &request.repo_owner,
                    name: &request.repo_name,
                },
                // Naming the connection again repairs a missing webhook.
                git_provider_connection_id.is_some_and(|id| id > 0),
            )
            .await?;
        let saved = self
            .save_git_settings(
                project_id,
                request,
                caller,
                checked_source.unwrap_or(&read_source),
                &webhook,
            )
            .await;
        let SavedGitSettings {
            project: updated_project,
            enable_hosting,
            ports_changed,
        } = self.webhooks.finish(project_id, webhook, saved).await?;
        if enable_hosting {
            self.notify_hosting_enabled(project_id).await;
        }
        if ports_changed {
            self.enqueue_route_reload(project_id).await;
        }

        Ok(self.map_written_project(updated_project).await)
    }

    /// Save the Git settings, and the webhook change that goes with them, in
    /// one transaction. Returns the webhooks to remove at the provider now
    /// that it has committed.
    async fn save_git_settings(
        &self,
        project_id: i32,
        request: GitSettingsWrite,
        caller: DeployCaller,
        source: &super::CheckedSource,
        webhook: &WebhookChange,
    ) -> Result<(SavedGitSettings, Vec<webhooks::Registration>), ProjectError> {
        let txn = self.db.begin().await?;
        let locked_project = projects::Entity::find_by_id(project_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| ProjectError::NotFound(format!("Project {project_id} not found")))?;
        self.guard_granted_project_write(&locked_project.slug, "the source repository", caller)?;
        super::source_check::ensure_source_unchanged(Some(source), &locked_project)?;
        if locked_project.project_type == ProjectType::Service {
            return Err(ProjectError::InvalidInput(
                "A service project cannot be converted to a Git source; update its applied template or runtime instead"
                    .to_string(),
            ));
        }
        let enable_hosting =
            locked_project.source_type == temps_entities::source_type::SourceType::External;
        let mut active_project = request.write_to(locked_project.clone())?;
        let retired_webhooks = self
            .webhooks
            .apply(&txn, &locked_project, &mut active_project, webhook)
            .await?;
        let updated_project = active_project.update(&txn).await?;
        if enable_hosting {
            self.activate_hosting_domains(&txn, project_id).await?;
            // Telemetry environments start without a repository. Attach the
            // production environment to the selected branch when hosting is added.
            environments::Entity::update_many()
                .col_expr(
                    environments::Column::Branch,
                    sea_orm::sea_query::Expr::value(Some(request.main_branch)),
                )
                .filter(environments::Column::ProjectId.eq(project_id))
                .filter(environments::Column::Name.eq("production"))
                .filter(environments::Column::DeletedAt.is_null())
                .exec(&txn)
                .await?;
        } else {
            production_branch::follow_project_branch(
                &txn,
                project_id,
                &locked_project.main_branch,
                &request.main_branch,
            )
            .await?;
        }

        let ports_changed = compose_public_ports(locked_project.preset_config.as_ref())
            != compose_public_ports(updated_project.preset_config.as_ref());
        if ports_changed {
            // On the transaction that carries the write, so a failure to
            // signal leaves nothing saved.
            self.publish_route_reload(&txn, project_id, "Nothing was saved.")
                .await?;
        }
        txn.commit().await?;
        Ok((
            SavedGitSettings {
                project: updated_project,
                enable_hosting,
                ports_changed,
            },
            retired_webhooks,
        ))
    }
}

/// What a Git settings save changed.
struct SavedGitSettings {
    project: projects::Model,
    enable_hosting: bool,
    ports_changed: bool,
}

/// A validated Git settings request.
struct GitSettingsWrite {
    /// `None` keeps the connection, zero or less removes it.
    connection_id: Option<i32>,
    main_branch: String,
    repo_owner: String,
    repo_name: String,
    preset: Option<String>,
    /// Normalized.
    directory: String,
    preset_config: Option<serde_json::Value>,
    git_url: Option<String>,
    is_public_repo: Option<bool>,
    pull_only_root_directory: Option<bool>,
}

impl GitSettingsWrite {
    /// The connection `project` has once this is saved.
    fn target_connection(&self, project: &projects::Model) -> Option<i32> {
        match self.connection_id {
            Some(connection_id) => (connection_id > 0).then_some(connection_id),
            None => project.git_provider_connection_id,
        }
    }

    /// The write that applies this to `project`. What merges with a stored
    /// value merges with `project`'s.
    fn write_to(&self, project: projects::Model) -> Result<projects::ActiveModel, ProjectError> {
        let resolved_preset = resolve_preset_patch(
            project.preset,
            project.preset_config.as_ref(),
            self.preset.as_deref(),
            self.preset_config.as_ref(),
        )?;
        let connection_id = self.target_connection(&project);
        let pull_only_root_directory = pull_only_root_directory_value(
            &self.directory,
            self.pull_only_root_directory,
            project.pull_only_root_directory,
        );
        let mut write: projects::ActiveModel = project.into();
        write.main_branch = Set(self.main_branch.clone());
        write.repo_owner = Set(self.repo_owner.clone());
        write.repo_name = Set(self.repo_name.clone());
        write.directory = Set(self.directory.clone());
        write.pull_only_root_directory = Set(pull_only_root_directory);
        // Configuring a Git repository makes this a Git-source project — this is
        // how a docker_image / static_files project is converted to Git (the
        // reverse conversion goes through `set_source_type`).
        write.source_type = Set(temps_entities::source_type::SourceType::Git);
        if self.connection_id.is_some() {
            write.git_provider_connection_id = Set(connection_id);
        }
        if let Some(git_url) = &self.git_url {
            write.git_url = Set(Some(git_url.clone()));
        }
        if let Some(is_public) = self.is_public_repo {
            write.is_public_repo = Set(is_public);
        }
        if let Some(resolved) = resolved_preset {
            apply_resolved_preset(&mut write, resolved)?;
        }
        Ok(write)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── git_url / repo identity consistency ─────────────────────────────

    /// The failure this guards: the repo identity was changed through
    /// `/settings`, the clone URL was left behind, and the next deploy
    /// resolved a commit from the new repo while cloning the old one.
    #[test]
    fn test_repo_change_that_strands_git_url_is_detected() {
        let url = Some("https://github.com/acme/old-repo.git".to_string());
        let desync = would_desync_git_url(&url, ("acme", "old-repo"), (None, Some("new-repo")));

        let (old, new) = desync.expect("changing the name strands the URL");
        assert_eq!(old, "acme/old-repo");
        assert_eq!(new, "acme/new-repo");
    }

    /// Changing the owner counts too.
    #[test]
    fn test_owner_change_is_detected() {
        let url = Some("https://github.com/acme/app.git".to_string());
        assert!(would_desync_git_url(&url, ("acme", "app"), (Some("other"), None)).is_some());
    }

    /// No repo change means nothing to desync, whatever the URL looks like.
    #[test]
    fn test_no_repo_change_is_allowed() {
        let url = Some("https://github.com/acme/app.git".to_string());
        assert!(would_desync_git_url(&url, ("acme", "app"), (None, None)).is_none());
        assert!(
            would_desync_git_url(&url, ("acme", "app"), (Some("acme"), Some("app"))).is_none(),
            "restating the same values is not a change"
        );
    }

    /// A URL that doesn't identify the current repo can't be proven stale, so
    /// the operator isn't blocked — self-hosted layouts and unusual remotes
    /// must keep working.
    #[test]
    fn test_unrelated_or_unparsable_url_does_not_block() {
        // Points somewhere that isn't the current repo: not our call to make.
        let other = Some("https://git.internal/mirrors/vendored.git".to_string());
        assert!(would_desync_git_url(&other, ("acme", "app"), (None, Some("app2"))).is_none());

        // No URL at all.
        assert!(would_desync_git_url(&None, ("acme", "app"), (None, Some("app2"))).is_none());
    }

    /// ssh remotes and missing `.git` must match the same way https does,
    /// or the guard would fire on projects it shouldn't.
    #[test]
    fn test_matching_is_scheme_and_suffix_insensitive() {
        for url in [
            "git@github.com:acme/app.git",
            "https://github.com/acme/app",
            "https://github.com/acme/app/",
            "https://github.com/ACME/App.git",
        ] {
            assert!(
                would_desync_git_url(
                    &Some(url.to_string()),
                    ("acme", "app"),
                    (None, Some("app2"))
                )
                .is_some(),
                "should recognise {url} as the current repo"
            );
        }
    }
}
