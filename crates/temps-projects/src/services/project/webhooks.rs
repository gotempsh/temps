// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Git provider webhook lifecycle shared by every provider, plus the
//! generic webhook token.

use super::*;

mod bitbucket;
mod gitea;
mod github;
mod gitlab;
mod turn;

pub(super) use github::repository_target_changed;
pub(super) use turn::WebhookTurns;

/// Resolve the git webhook delivery base from the settings row:
/// `public_ingress_url` when set, `external_url` otherwise, and the local
/// development address when neither is configured.
fn git_webhook_base_url(settings: Option<&temps_config::AppSettings>) -> String {
    settings
        .and_then(temps_config::AppSettings::configured_public_ingress_url)
        .unwrap_or_else(|| "http://localhost:8080".to_string())
}

/// Forget the webhooks a project had on a repository it is leaving.
pub(super) fn clear_webhooks(project: &mut projects::ActiveModel) {
    project.gitlab_webhook_id = Set(None);
    project.gitlab_webhook_signing_token = Set(None);
    project.bitbucket_webhook_hook_id = Set(None);
    project.bitbucket_webhook_token = Set(None);
    project.github_webhook_id = Set(None);
    project.github_webhook_signing_token = Set(None);
    project.gitea_webhook_signing_token = Set(None);
    project.generic_webhook_token = Set(None);
}

impl ProjectService {
    /// Base URL a git provider is told to deliver webhooks to, with no
    /// trailing slash.
    ///
    /// The provider calls from its own infrastructure, so this is the public
    /// ingress URL (ADR-051) and not necessarily where operators reach the
    /// console. An unreadable settings row falls back like an unconfigured
    /// one: a failed read must not abort a project's git setup.
    async fn git_webhook_base_url(&self) -> String {
        let settings = self.config_service.get_settings().await.ok();
        git_webhook_base_url(settings.as_ref())
    }

    /// Point the provider's webhooks at the repository project `after` was
    /// saved with, taking them off the one `before` had, and store the new
    /// ones. Returns the project as stored.
    ///
    /// Runs after the save is committed, so a save that is refused never
    /// touches the provider, and within the save's [`Self::webhook_turn`], so
    /// no other save's calls are mixed with these. Best-effort: the save stands whatever happens
    /// here, and a webhook that could not be installed can be reinstalled
    /// from the project's settings.
    pub(super) async fn move_webhooks(
        &self,
        before: &projects::Model,
        after: projects::Model,
        connection_requested: bool,
    ) -> projects::Model {
        let project_id = after.id;
        let old_connection_id = before.git_provider_connection_id;
        let old_repo_owner = before.repo_owner.as_str();
        let old_repo_name = before.repo_name.as_str();
        let old_gitlab_webhook_id = before.gitlab_webhook_id;
        let old_bitbucket_hook_id = before.bitbucket_webhook_hook_id.as_deref();
        let old_github_webhook_id = before.github_webhook_id;
        // Gitea: no separate hook_id column — we clear gitea_webhook_signing_token
        // on repo change / disconnect. The orphaned remote hook on Gitea is
        // acceptable for v1 (no stored ID to call DELETE with).
        // Generic: no remote API at all — just regenerate the token.
        let new_connection_id = after.git_provider_connection_id;
        let repo_owner = after.repo_owner.as_str();
        let repo_name = after.repo_name.as_str();
        let mut moved = <projects::ActiveModel as Default>::default();

        // ── GitLab webhook lifecycle ──────────────────────────────────────────
        //
        // We detect a "repo change" when either the connection or the repo path
        // differs from what was previously stored.  A change triggers:
        //   • Delete the old webhook from GitLab (best-effort, idempotent on 404).
        //   • Install a new webhook on the new repo (GitLab connections only).
        //
        // Failures here are non-fatal: we log warnings and continue so that the
        // project save always succeeds.

        let repo_changed =
            connection_requested || repo_owner != old_repo_owner || repo_name != old_repo_name;

        if repo_changed {
            // Step 1: Remove old webhook if the old connection was GitLab.
            if let (Some(old_hook_id), Some(old_conn_id)) =
                (old_gitlab_webhook_id, old_connection_id)
            {
                if let Err(e) = self
                    .delete_gitlab_webhook_for_connection(
                        old_conn_id,
                        old_repo_owner,
                        old_repo_name,
                        old_hook_id,
                    )
                    .await
                {
                    warn!(
                        "Failed to remove old GitLab webhook {} for project {}: {}",
                        old_hook_id, project_id, e
                    );
                }
                // Clear stale hook fields unconditionally — even if delete failed
                // (it may already be gone on GitLab's side).
                moved.gitlab_webhook_id = Set(None);
                moved.gitlab_webhook_signing_token = Set(None);
            }

            // Step 2: Install a new webhook if the new connection is GitLab.
            if let Some(conn_id) = new_connection_id {
                match self
                    .install_gitlab_webhook_for_connection(
                        project_id, conn_id, repo_owner, repo_name,
                    )
                    .await
                {
                    Ok((hook_id, encrypted_token)) => {
                        moved.gitlab_webhook_id = Set(Some(hook_id as i32));
                        moved.gitlab_webhook_signing_token = Set(Some(encrypted_token));
                    }
                    Err(e) => {
                        // Non-fatal: the project connects without the webhook.
                        warn!(
                            "Failed to install GitLab webhook for project {}: {}",
                            project_id, e
                        );
                        moved.gitlab_webhook_id = Set(None);
                        moved.gitlab_webhook_signing_token = Set(None);
                    }
                }
            }
        }

        // ── Bitbucket Cloud webhook lifecycle ────────────────────────────────
        //
        // Mirrors the GitLab block above: delete the old hook when the repo
        // changes and install a new one on the new repo (best-effort, non-fatal).

        if repo_changed {
            // Step 1: Remove old webhook if the old connection was Bitbucket.
            if let (Some(old_hook_uuid), Some(old_conn_id)) =
                (old_bitbucket_hook_id, old_connection_id)
            {
                if let Err(e) = self
                    .delete_bitbucket_webhook_for_connection(
                        old_conn_id,
                        old_repo_owner,
                        old_repo_name,
                        old_hook_uuid,
                    )
                    .await
                {
                    warn!(
                        "Failed to remove old Bitbucket webhook {} for project {}: {}",
                        old_hook_uuid, project_id, e
                    );
                }
                // Clear stale hook fields unconditionally.
                moved.bitbucket_webhook_hook_id = Set(None);
                moved.bitbucket_webhook_token = Set(None);
            }

            // Step 2: Install a new webhook if the new connection is Bitbucket.
            if let Some(conn_id) = new_connection_id {
                match self
                    .install_bitbucket_webhook_for_connection(
                        project_id, conn_id, repo_owner, repo_name,
                    )
                    .await
                {
                    Ok((hook_uuid, encrypted_token)) => {
                        moved.bitbucket_webhook_hook_id = Set(Some(hook_uuid));
                        moved.bitbucket_webhook_token = Set(Some(encrypted_token));
                    }
                    Err(e) => {
                        // Non-fatal: project connects without the webhook.
                        warn!(
                            "Failed to install Bitbucket webhook for project {}: {}",
                            project_id, e
                        );
                        moved.bitbucket_webhook_hook_id = Set(None);
                        moved.bitbucket_webhook_token = Set(None);
                    }
                }
            }
        }

        // ── GitHub repository webhook lifecycle ─────────────────────────────
        //
        // Mirrors the GitLab block above for non-App GitHub connections:
        // delete the old repository hook when the repo changes and register
        // one on the new repo (best-effort, non-fatal).
        //
        // Unlike `repo_changed`, this compares against the stored values: the
        // console sends `git_provider_connection_id` with every Git settings
        // save (branch, preset, directory), and replacing a working hook on
        // each of those would rotate its secret and, if the new registration
        // failed, silently stop push deploys over an unrelated edit.
        let github_repo_changed = repository_target_changed(
            (old_connection_id, old_repo_owner, old_repo_name),
            (new_connection_id, repo_owner, repo_name),
        );

        if github_repo_changed {
            if let (Some(old_hook_id), Some(old_conn_id)) =
                (old_github_webhook_id, old_connection_id)
            {
                if let Err(e) = self
                    .delete_github_webhook_for_connection(
                        old_conn_id,
                        old_repo_owner,
                        old_repo_name,
                        old_hook_id,
                    )
                    .await
                {
                    warn!(
                        "Failed to remove old GitHub webhook {} for project {}: {}",
                        old_hook_id, project_id, e
                    );
                }
            }
            // Clear stale hook fields unconditionally — even if delete failed
            // (it may already be gone on GitHub's side).
            moved.github_webhook_id = Set(None);
            moved.github_webhook_signing_token = Set(None);

            if let Some(conn_id) = new_connection_id {
                match self
                    .install_github_webhook_for_connection(
                        project_id, conn_id, repo_owner, repo_name, None,
                    )
                    .await
                {
                    Ok(Some((hook_id, encrypted_secret))) => {
                        moved.github_webhook_id = Set(Some(hook_id));
                        moved.github_webhook_signing_token = Set(Some(encrypted_secret));
                    }
                    Ok(None) => {
                        // Not a non-App GitHub connection — nothing to do.
                    }
                    Err(e) => {
                        warn!(
                            "Failed to install GitHub webhook for project {}: {}",
                            project_id, e
                        );
                    }
                }
            }
        }

        // ── Gitea webhook lifecycle ──────────────────────────────────────────
        //
        // BLOCKER 1 fix: gitea_webhook_signing_token is now written here.
        // There is no stored hook_id for remote deletion in v1 — on repo
        // change we clear the token (orphaning the remote hook) and re-install.
        // On explicit disconnect we clear the token.

        if repo_changed {
            // Clear the old Gitea signing token unconditionally.
            moved.gitea_webhook_signing_token = Set(None);

            // Install a new webhook if the new connection is Gitea.
            if let Some(conn_id) = new_connection_id {
                match self
                    .install_gitea_webhook_for_connection(
                        project_id, conn_id, repo_owner, repo_name,
                    )
                    .await
                {
                    Ok(encrypted_token) => {
                        moved.gitea_webhook_signing_token = Set(Some(encrypted_token));
                    }
                    Err(e) => {
                        warn!(
                            "Failed to install Gitea webhook for project {}: {}",
                            project_id, e
                        );
                        moved.gitea_webhook_signing_token = Set(None);
                    }
                }
            }
        }

        // ── Generic webhook token lifecycle ─────────────────────────────────
        //
        // BLOCKER 2 fix: generic_webhook_token is now written here.
        // Generic has no remote API to deregister; we simply regenerate.

        if repo_changed {
            // Clear the old token.
            moved.generic_webhook_token = Set(None);

            if let Some(conn_id) = new_connection_id {
                match self
                    .install_generic_webhook_token(project_id, conn_id)
                    .await
                {
                    Ok(Some(encrypted_token)) => {
                        moved.generic_webhook_token = Set(Some(encrypted_token));
                    }
                    Ok(None) => {
                        // Not a Generic connection — nothing to do.
                    }
                    Err(e) => {
                        warn!(
                            "Failed to install Generic webhook token for project {}: {}",
                            project_id, e
                        );
                        moved.generic_webhook_token = Set(None);
                    }
                }
            }
        }

        if moved.is_changed() {
            self.store_moved_webhooks(after, moved).await
        } else {
            after
        }
    }

    /// Store the webhooks installed for `project` on its row, unless the
    /// project was deleted or its settings moved it to another repository
    /// since: then they are removed again. GitHub refuses a second hook with the same URL, so one
    /// left behind without its ID could not be replaced later.
    async fn store_moved_webhooks(
        &self,
        project: projects::Model,
        moved: projects::ActiveModel,
    ) -> projects::Model {
        let project_id = project.id;
        let connection_id = project.git_provider_connection_id;
        let (owner, name) = (project.repo_owner.as_str(), project.repo_name.as_str());
        let connection = projects::Column::GitProviderConnectionId;
        let stored = projects::Entity::update_many()
            .set(moved.clone())
            .filter(projects::Column::Id.eq(project_id))
            .filter(match connection_id {
                Some(id) => connection.eq(id),
                None => connection.is_null(),
            })
            .filter(projects::Column::RepoOwner.eq(owner))
            .filter(projects::Column::RepoName.eq(name))
            .exec(self.db.as_ref())
            .await;
        let failure = match stored {
            Ok(result) if result.rows_affected > 0 => None,
            Ok(_) => Some("the project changed repository meanwhile".to_string()),
            Err(error) => Some(error.to_string()),
        };
        if let Some(reason) = failure {
            warn!(
                project_id,
                reason,
                "Removing the webhooks installed on {owner}/{name}: they could not be stored"
            );
            if let Some(connection_id) = connection_id {
                self.remove_installed_webhooks(connection_id, owner, name, moved)
                    .await;
            }
        }
        match projects::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(stored)) => stored,
            _ => project,
        }
    }

    /// Take the webhooks in `installed` off `owner/name` again. Best-effort.
    async fn remove_installed_webhooks(
        &self,
        connection_id: i32,
        owner: &str,
        name: &str,
        mut installed: projects::ActiveModel,
    ) {
        let mut failures = Vec::new();
        if let Some(hook_id) = installed.gitlab_webhook_id.take().flatten() {
            failures.extend(
                self.delete_gitlab_webhook_for_connection(connection_id, owner, name, hook_id)
                    .await
                    .err(),
            );
        }
        if let Some(hook_id) = installed.bitbucket_webhook_hook_id.take().flatten() {
            failures.extend(
                self.delete_bitbucket_webhook_for_connection(connection_id, owner, name, &hook_id)
                    .await
                    .err(),
            );
        }
        if let Some(hook_id) = installed.github_webhook_id.take().flatten() {
            failures.extend(
                self.delete_github_webhook_for_connection(connection_id, owner, name, hook_id)
                    .await
                    .err(),
            );
        }
        for error in failures {
            warn!(
                connection_id,
                error, "A webhook left on {owner}/{name} has to be removed by hand"
            );
        }
    }

    // ── Generic webhook token install ────────────────────────────────────────────
    //
    // BLOCKER 2 fix: the Generic provider has no REST API to auto-register a
    // hook.  We generate a token and store it encrypted.  The webhook URL
    // (`{public ingress URL}/api/webhook/git/generic/events/{token}`) is surfaced to
    // the operator for manual configuration.
    //
    // Returns `Ok(Some(encrypted_token))` for Generic connections,
    // `Ok(None)` for non-Generic connections, `Err` on failure.

    /// Generate and store a generic webhook delivery token for `project_id`.
    ///
    /// Returns `Ok(Some(encrypted_token))` when `connection_id` is a Generic
    /// provider; `Ok(None)` when it's any other provider type (caller skips).
    pub(super) async fn install_generic_webhook_token(
        &self,
        project_id: i32,
        connection_id: i32,
    ) -> Result<Option<String>, String> {
        use temps_entities::{git_provider_connections, git_providers};
        use temps_git::services::generic_provider::generate_generic_webhook_token;

        let connection = git_provider_connections::Entity::find_by_id(connection_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| format!("DB error fetching connection {connection_id}: {e}"))?
            .ok_or_else(|| format!("Connection {connection_id} not found"))?;

        let provider = git_providers::Entity::find_by_id(connection.provider_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| format!("DB error fetching provider {}: {e}", connection.provider_id))?
            .ok_or_else(|| format!("Provider {} not found", connection.provider_id))?;

        if provider.provider_type != "generic" {
            // Not a Generic connection — nothing to do.
            return Ok(None);
        }

        let token = generate_generic_webhook_token()
            .map_err(|error| format!("Failed to generate Generic webhook token: {error}"))?;

        let encrypted_token = self
            .encryption_service
            .encrypt_string_in("projects.generic_webhook_token", &token)
            .map_err(|e| format!("Failed to encrypt Generic webhook token: {e}"))?;

        info!(
            "Generated and encrypted Generic webhook token for project {} (conn {})",
            project_id, connection_id
        );

        Ok(Some(encrypted_token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ADR-051 D2: provider webhooks are delivered to the public ingress URL.
    #[test]
    fn git_webhooks_are_delivered_to_the_public_ingress_url_when_set() {
        let settings = temps_config::AppSettings {
            external_url: Some("https://console.example.com".to_string()),
            public_ingress_url: Some("https://hooks.example.com/".to_string()),
            ..Default::default()
        };
        assert_eq!(
            git_webhook_base_url(Some(&settings)),
            "https://hooks.example.com"
        );
    }

    #[test]
    fn git_webhooks_fall_back_to_the_external_url_then_the_local_default() {
        let settings = temps_config::AppSettings {
            external_url: Some("https://console.example.com".to_string()),
            ..Default::default()
        };
        assert_eq!(
            git_webhook_base_url(Some(&settings)),
            "https://console.example.com"
        );
        assert_eq!(
            git_webhook_base_url(Some(&temps_config::AppSettings::default())),
            "http://localhost:8080"
        );
        // An unreadable settings row behaves like an unconfigured one.
        assert_eq!(git_webhook_base_url(None), "http://localhost:8080");
    }
}
