// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The webhook side of saving a project: decided and created before the
//! save's transaction, applied inside it, finished once its outcome is known.

use super::providers::{HookKind, HookProvider, HookRepository, WebhookError};
use super::registrations::{self, Registration};
use super::*;
use temps_git::services::generic_provider::generate_generic_webhook_token;

/// Registrations tried when the provider does not say whether it created the
/// webhook.
const REGISTER_ATTEMPTS: u32 = 2;

/// Where a project's code comes from, as far as its webhook is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::services::project) struct RepositoryTarget<'a> {
    pub(in crate::services::project) connection_id: Option<i32>,
    pub(in crate::services::project) owner: &'a str,
    pub(in crate::services::project) name: &'a str,
}

impl<'a> RepositoryTarget<'a> {
    pub(in crate::services::project) fn of(project: &'a projects::Model) -> Self {
        Self {
            connection_id: project.git_provider_connection_id,
            owner: &project.repo_owner,
            name: &project.repo_name,
        }
    }
}

/// Whether a webhook registered for `old` must be replaced for `new`.
fn repository_target_changed(old: RepositoryTarget<'_>, new: RepositoryTarget<'_>) -> bool {
    old != new
}

/// A webhook created at the provider and not used by its project yet.
#[derive(Debug)]
struct StagedWebhook {
    registration_id: i64,
    provider: HookProvider,
    hook_id: String,
    encrypted_secret: String,
}

/// What saving a project does to its webhook. [`RepositoryWebhooks::prepare`]
/// makes one, [`RepositoryWebhooks::apply`] writes it in the save's
/// transaction, and [`RepositoryWebhooks::finish`] must be given it back with
/// the outcome.
#[derive(Debug, Default)]
pub(in crate::services::project) struct WebhookChange {
    /// Stop using every webhook the project has.
    replace: bool,
    staged: Option<StagedWebhook>,
    encrypted_generic_token: Option<String>,
}

impl WebhookChange {
    /// The project keeps the webhook it has.
    pub(in crate::services::project) fn keep() -> Self {
        Self::default()
    }

    /// Whether saving this writes anything.
    pub(in crate::services::project) fn changes_webhook(&self) -> bool {
        self.replace
    }
}

/// Whether the project's own columns name a webhook or its secret.
fn has_recorded_webhook(project: &projects::Model) -> bool {
    project.github_webhook_id.is_some()
        || project.github_webhook_signing_token.is_some()
        || project.gitlab_webhook_id.is_some()
        || project.gitlab_webhook_signing_token.is_some()
        || project.gitea_webhook_signing_token.is_some()
        || project.bitbucket_webhook_hook_id.is_some()
        || project.bitbucket_webhook_token.is_some()
        || project.generic_webhook_token.is_some()
}

impl StagedWebhook {
    fn write_to(&self, project: &mut projects::ActiveModel) -> Result<(), std::num::ParseIntError> {
        let secret = Set(Some(self.encrypted_secret.clone()));
        match self.provider {
            HookProvider::GitHub => {
                project.github_webhook_id = Set(Some(self.hook_id.parse()?));
                project.github_webhook_signing_token = secret;
            }
            HookProvider::GitLab => {
                project.gitlab_webhook_id = Set(Some(self.hook_id.parse()?));
                project.gitlab_webhook_signing_token = secret;
            }
            HookProvider::Gitea => project.gitea_webhook_signing_token = secret,
            HookProvider::Bitbucket => {
                project.bitbucket_webhook_hook_id = Set(Some(self.hook_id.clone()));
                project.bitbucket_webhook_token = secret;
            }
        }
        Ok(())
    }
}

impl RepositoryWebhooks {
    /// Decide what a save that moves `project` to `target` does to its
    /// webhook, and create the new one. Calls the provider, so no transaction
    /// may be open.
    ///
    /// `refresh` also replaces the webhook of an unchanged repository, which
    /// is how saving the Git settings repairs one deleted at the provider.
    ///
    /// A provider that refuses the webhook does not fail the save: a project
    /// whose repository stays the same keeps the webhook it has, and one that
    /// moves is saved without.
    pub(in crate::services::project) async fn prepare(
        &self,
        project: &projects::Model,
        target: RepositoryTarget<'_>,
        refresh: bool,
    ) -> Result<WebhookChange, ProjectError> {
        let moves = repository_target_changed(RepositoryTarget::of(project), target);
        if !moves && !refresh {
            return Ok(WebhookChange::keep());
        }
        let kind = match target.connection_id {
            Some(connection_id) => self.hook_kind(connection_id).await?,
            None => HookKind::None,
        };
        let without_new = WebhookChange {
            replace: moves,
            ..WebhookChange::default()
        };
        match (kind, target.connection_id) {
            (HookKind::Repository(provider), Some(connection_id)) => {
                if target.owner.is_empty() || target.name.is_empty() {
                    return Ok(without_new);
                }
                // Replacing GitHub's on every save would end its delivery
                // history over an unrelated edit; it has its own reinstall.
                if !moves && provider == HookProvider::GitHub && project.github_webhook_id.is_some()
                {
                    return Ok(WebhookChange::keep());
                }
                match self
                    .register(project.id, connection_id, provider, target)
                    .await
                {
                    Ok(staged) => Ok(WebhookChange {
                        replace: true,
                        staged: Some(staged),
                        encrypted_generic_token: None,
                    }),
                    // The database the save itself needs.
                    Err(WebhookError::Database { source, .. }) => Err(ProjectError::from(source)),
                    Err(error) => {
                        warn!(
                            project_id = project.id,
                            %error,
                            keeps_current = !moves,
                            "Could not register the project's repository webhook; saving without it"
                        );
                        Ok(without_new)
                    }
                }
            }
            (HookKind::GenericToken, _) => {
                if !moves && project.generic_webhook_token.is_some() {
                    return Ok(WebhookChange::keep());
                }
                let encrypted = generate_generic_webhook_token()
                    .map_err(|error| error.to_string())
                    .and_then(|token| {
                        self.encryption_service
                            .encrypt_string(&token)
                            .map_err(|error| error.to_string())
                    });
                match encrypted {
                    Ok(token) => Ok(WebhookChange {
                        replace: true,
                        staged: None,
                        encrypted_generic_token: Some(token),
                    }),
                    Err(error) => {
                        warn!(
                            project_id = project.id,
                            error, "Could not create the project's generic webhook token"
                        );
                        Ok(without_new)
                    }
                }
            }
            (HookKind::Repository(_) | HookKind::None, _) => Ok(without_new),
        }
    }

    /// Create a webhook that replaces the project's, or fail without changing
    /// anything.
    pub(super) async fn prepare_replacement(
        &self,
        project: &projects::Model,
        connection_id: i32,
        provider: HookProvider,
    ) -> Result<WebhookChange, WebhookError> {
        let target = RepositoryTarget::of(project);
        let staged = self
            .register(project.id, connection_id, provider, target)
            .await?;
        Ok(WebhookChange {
            replace: true,
            staged: Some(staged),
            encrypted_generic_token: None,
        })
    }

    async fn register(
        &self,
        project_id: i32,
        connection_id: i32,
        provider: HookProvider,
        target: RepositoryTarget<'_>,
    ) -> Result<StagedWebhook, WebhookError> {
        let repository = HookRepository {
            owner: target.owner,
            name: target.name,
        };
        let access = self
            .access(project_id, Some(connection_id), provider, repository)
            .await?;
        access.check(repository).await?;
        let base_url = self.git_webhook_base_url().await;
        let mut attempt = 1;
        loop {
            let secret = provider.new_secret()?;
            // Before the provider is called: a webhook whose secret cannot be
            // stored would be useless.
            let encrypted_secret =
                self.encryption_service
                    .encrypt_string(&secret)
                    .map_err(|error| WebhookError::Secret {
                        provider: provider.label(),
                        reason: error.to_string(),
                    })?;
            let marker = uuid_marker();
            let row = registrations::stage(
                self.db.as_ref(),
                project_id,
                connection_id,
                provider,
                repository,
                &marker,
            )
            .await
            .map_err(|source| WebhookError::Database {
                operation: "record a webhook before creating it",
                project_id,
                source,
            })?;
            let url = provider.delivery_url(&base_url, project_id, &secret, &marker);
            let error = match access.create(repository, &url, &secret).await {
                Ok(hook_id) => {
                    if let Err(error) =
                        registrations::record_hook_id(self.db.as_ref(), row.id, &hook_id).await
                    {
                        // Recoverable: the webhook's URL names this row.
                        warn!(
                            project_id,
                            registration_id = row.id,
                            %error,
                            "Could not record the ID of a new repository webhook"
                        );
                    }
                    info!(
                        project_id,
                        registration_id = row.id,
                        provider = provider.as_str(),
                        hook_id,
                        "Registered a repository webhook"
                    );
                    return Ok(StagedWebhook {
                        registration_id: row.id,
                        provider,
                        hook_id,
                        encrypted_secret,
                    });
                }
                Err(error) => error,
            };
            if !error.may_exist() {
                self.forget(&row).await;
                return Err(error);
            }
            // It may have been created. That one is looked up and removed in
            // the background; a retry creates another, never a guess.
            self.give_up(project_id, row.id).await;
            if attempt == REGISTER_ATTEMPTS {
                return Err(error);
            }
            attempt += 1;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    /// Write `change` in the transaction that saves the project: `locked` is
    /// the project's row as that transaction locked it, `project` the write
    /// being built. Returns the webhooks to remove once it has committed.
    pub(in crate::services::project) async fn apply(
        &self,
        txn: &DatabaseTransaction,
        locked: &projects::Model,
        project: &mut projects::ActiveModel,
        change: &WebhookChange,
    ) -> Result<Vec<Registration>, ProjectError> {
        if !change.replace {
            return Ok(Vec::new());
        }
        let retired = if has_recorded_webhook(locked) {
            project.github_webhook_id = Set(None);
            project.github_webhook_signing_token = Set(None);
            project.gitlab_webhook_id = Set(None);
            project.gitlab_webhook_signing_token = Set(None);
            project.gitea_webhook_signing_token = Set(None);
            project.bitbucket_webhook_hook_id = Set(None);
            project.bitbucket_webhook_token = Set(None);
            project.generic_webhook_token = Set(None);
            registrations::retire_all(txn, locked).await?
        } else {
            Vec::new()
        };
        if let Some(staged) = &change.staged {
            let activated =
                registrations::activate(txn, staged.registration_id, &staged.hook_id).await?;
            if !activated {
                return Err(ProjectError::WebhookNoLongerStaged {
                    project_id: locked.id,
                    registration_id: staged.registration_id,
                });
            }
            staged
                .write_to(project)
                .map_err(|_| ProjectError::WebhookIdUnusable {
                    project_id: locked.id,
                    provider: staged.provider.label(),
                    hook_id: staged.hook_id.clone(),
                })?;
        }
        if let Some(token) = &change.encrypted_generic_token {
            project.generic_webhook_token = Set(Some(token.clone()));
        }
        Ok(retired)
    }

    /// Finish a save whose transaction has ended: remove the webhooks it
    /// replaced when it committed, and the one created for it when it did not.
    ///
    /// Removing is best effort here; what fails is already recorded and is
    /// retried in the background, so it never changes the save's outcome.
    pub(in crate::services::project) async fn finish<T>(
        &self,
        project_id: i32,
        change: WebhookChange,
        saved: Result<(T, Vec<Registration>), ProjectError>,
    ) -> Result<T, ProjectError> {
        match saved {
            Ok((value, retired)) => {
                self.remove_now(retired).await;
                Ok(value)
            }
            Err(error) => {
                if let Some(staged) = change.staged {
                    if let Some(row) = self.give_up(project_id, staged.registration_id).await {
                        self.remove_now(vec![row]).await;
                    }
                }
                Err(error)
            }
        }
    }

    /// Mark a staged webhook for removal. `None` when there is nothing to
    /// remove now: a COMMIT whose answer was lost did save the project, or the
    /// database is unavailable, in which case the row stays staged and the
    /// worker takes it once it is overdue.
    async fn give_up(&self, project_id: i32, registration_id: i64) -> Option<Registration> {
        match registrations::give_up_staged(self.db.as_ref(), registration_id).await {
            Ok(row) => row,
            Err(error) => {
                error!(
                    project_id,
                    registration_id,
                    %error,
                    "Could not mark an unused repository webhook for removal; it will be removed \
                     in the background"
                );
                None
            }
        }
    }

    /// Mark every webhook of a project that is being deleted for removal, on
    /// the transaction that deletes it.
    pub(in crate::services::project) async fn retire_for_deletion(
        &self,
        txn: &DatabaseTransaction,
        project_id: i32,
    ) -> Result<Vec<Registration>, sea_orm::DbErr> {
        let project = projects::Entity::find_by_id(project_id)
            .lock_exclusive()
            .one(txn)
            .await?;
        match project {
            Some(project) if has_recorded_webhook(&project) => {
                registrations::retire_all(txn, &project).await
            }
            _ => Ok(Vec::new()),
        }
    }
}

/// An unguessable value for one webhook's URL.
fn uuid_marker() -> String {
    Uuid::new_v4().simple().to_string()
}

impl ProjectService {
    /// Register the webhook of a project that was just created. The project
    /// exists either way: a failure is logged and the project returned as it
    /// is.
    pub(in crate::services::project) async fn install_webhook_of_new_project(
        &self,
        project: projects::Model,
    ) -> projects::Model {
        if project.git_provider_connection_id.is_none() {
            return project;
        }
        let target = RepositoryTarget::of(&project);
        let project_id = project.id;
        let saved = match self.webhooks.prepare(&project, target, true).await {
            Ok(change) if !change.changes_webhook() => return project,
            Ok(change) => self.save_webhook_change(&project, change).await,
            Err(error) => Err(error),
        };
        match saved {
            Ok(saved) => saved,
            Err(error) => {
                warn!(project_id, %error, "Could not register the webhook of a new project");
                project
            }
        }
    }

    /// Save a webhook change on its own, refused when the project moved to
    /// another repository since `project` was read.
    pub(super) async fn save_webhook_change(
        &self,
        project: &projects::Model,
        change: WebhookChange,
    ) -> Result<projects::Model, ProjectError> {
        let saved = self.write_webhook_change(project, &change).await;
        self.webhooks.finish(project.id, change, saved).await
    }

    async fn write_webhook_change(
        &self,
        project: &projects::Model,
        change: &WebhookChange,
    ) -> Result<(projects::Model, Vec<Registration>), ProjectError> {
        let project_id = project.id;
        let txn = self.db.begin().await?;
        let locked = projects::Entity::find_by_id(project_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| ProjectError::NotFound(format!("Project {project_id} not found")))?;
        if repository_target_changed(RepositoryTarget::of(project), RepositoryTarget::of(&locked)) {
            return Err(ProjectError::SourceChangedWhileSaving { project_id });
        }
        let mut active: projects::ActiveModel = locked.clone().into();
        let retired = self
            .webhooks
            .apply(&txn, &locked, &mut active, change)
            .await?;
        let saved = if active.is_changed() {
            active.update(&txn).await?
        } else {
            locked
        };
        txn.commit().await?;
        Ok((saved, retired))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target<'a>(
        connection_id: Option<i32>,
        owner: &'a str,
        name: &'a str,
    ) -> RepositoryTarget<'a> {
        RepositoryTarget {
            connection_id,
            owner,
            name,
        }
    }

    #[test]
    fn a_webhook_is_replaced_only_when_the_repository_changes() {
        let current = target(Some(7), "acme", "web");
        // A branch, preset or directory save resends the same connection.
        assert!(!repository_target_changed(current, current));
        for moved in [
            target(Some(8), "acme", "web"),
            target(Some(7), "other", "web"),
            target(Some(7), "acme", "api"),
            // Disconnecting removes the hook.
            target(None, "acme", "web"),
        ] {
            assert!(repository_target_changed(current, moved), "{moved:?}");
        }
    }
}
