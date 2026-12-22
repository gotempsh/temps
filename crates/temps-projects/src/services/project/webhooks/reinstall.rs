// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Replacing a project's webhook on request, for when it was deleted at the
//! provider or could not be registered.

use super::providers::{HookKind, HookProvider, WebhookError};
use super::*;

impl ProjectService {
    /// Install (or replace) the GitHub repository webhook for a project on a
    /// non-App GitHub connection. Called by
    /// `POST /projects/{id}/github/reinstall-webhook`, for when automatic
    /// registration failed (e.g. the token lacked webhook permission) or the
    /// hook was deleted on GitHub.
    pub async fn reinstall_github_webhook(&self, project_id: i32) -> Result<i64, ProjectError> {
        let project = self
            .reinstall_webhook(project_id, HookProvider::GitHub)
            .await?;
        project
            .github_webhook_id
            .ok_or_else(|| ProjectError::SourceChangedWhileSaving { project_id })
    }

    /// Reinstall (or install for the first time) a GitLab webhook for a project.
    /// Called by `POST /projects/{id}/gitlab/reinstall-webhook`.
    pub async fn reinstall_gitlab_webhook(&self, project_id: i32) -> Result<i32, ProjectError> {
        let project = self
            .reinstall_webhook(project_id, HookProvider::GitLab)
            .await?;
        project
            .gitlab_webhook_id
            .ok_or_else(|| ProjectError::SourceChangedWhileSaving { project_id })
    }

    /// The new webhook is registered before the old one is given up, so a
    /// failure leaves the project with the webhook and secret it had.
    async fn reinstall_webhook(
        &self,
        project_id: i32,
        provider: HookProvider,
    ) -> Result<projects::Model, ProjectError> {
        let label = provider.label();
        let project = projects::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| ProjectError::NotFound(format!("Project {project_id} not found")))?;

        // A caller mistake, not a server fault: the project was created from a
        // public repository (or its connection was removed), so there is no
        // repository to install a webhook on.
        let connection_id = project.git_provider_connection_id.ok_or_else(|| {
            ProjectError::InvalidInput(format!(
                "Project {project_id} has no git provider connection, so there is no repository \
                 to install a {label} webhook on; connect a {label} provider to the project first"
            ))
        })?;
        if project.repo_owner.is_empty() || project.repo_name.is_empty() {
            return Err(ProjectError::InvalidInput(format!(
                "Project {project_id} has no repository configured, so there is nothing to \
                 install a {label} webhook on"
            )));
        }
        let kind = self.webhooks.hook_kind(connection_id).await?;
        if kind != HookKind::Repository(provider) {
            return Err(ProjectError::InvalidInput(match provider {
                HookProvider::GitHub => format!(
                    "Project {project_id} is not connected through a GitHub personal access \
                     token or OAuth connection (connection {connection_id}). GitHub App \
                     connections receive pushes through the App webhook and need no repository \
                     webhook"
                ),
                HookProvider::GitLab | HookProvider::Gitea | HookProvider::Bitbucket => format!(
                    "Project {project_id} is not connected through a {label} connection \
                     (connection {connection_id})"
                ),
            }));
        }

        let change = self
            .webhooks
            .prepare_replacement(&project, connection_id, provider)
            .await
            .map_err(|error| match (error, provider) {
                (
                    WebhookError::Database {
                        operation: _,
                        project_id: _,
                        source,
                    },
                    _,
                ) => ProjectError::from(source),
                (error, HookProvider::GitHub) => ProjectError::GitHubError(error.to_string()),
                (error, _) => ProjectError::Other(error.to_string()),
            })?;
        let saved = self.save_webhook_change(&project, change).await?;
        info!(
            project_id,
            provider = provider.as_str(),
            "Reinstalled the repository webhook"
        );
        Ok(saved)
    }
}
