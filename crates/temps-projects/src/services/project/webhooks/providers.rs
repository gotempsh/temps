// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One webhook at one Git provider: create, find and delete, the same way for
//! GitHub, GitLab, Gitea and Bitbucket Cloud.

use super::*;
use temps_git::services::git_provider::{
    GitProviderError, GitProviderService, WebhookConfig, WebhookDeletion,
};
use temps_git::services::gitlab_webhook::{
    GitLabWebhookClient, GitLabWebhookError, WebhookAuthMethod,
};

/// Longest reason kept from a failed provider call.
const MAX_REASON_CHARS: usize = 500;

/// GitLab's Maintainer role, the lowest that may manage webhooks.
const GITLAB_MAINTAINER: i32 = 40;

/// A provider where Temps registers a webhook for each project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HookProvider {
    GitHub,
    GitLab,
    Gitea,
    Bitbucket,
}

impl HookProvider {
    pub(super) const ALL: [Self; 4] = [Self::GitHub, Self::GitLab, Self::Gitea, Self::Bitbucket];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::GitLab => "gitlab",
            Self::Gitea => "gitea",
            Self::Bitbucket => "bitbucket",
        }
    }

    pub(super) fn parse(provider_type: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|provider| provider.as_str() == provider_type)
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::GitHub => "GitHub",
            Self::GitLab => "GitLab",
            Self::Gitea => "Gitea",
            Self::Bitbucket => "Bitbucket",
        }
    }

    fn events(self) -> Vec<String> {
        let events: &[&str] = match self {
            Self::GitHub => &["push", "pull_request"],
            // Set by `GitLabWebhookClient`.
            Self::GitLab => &[],
            Self::Gitea => &["push", "pull_request", "delete"],
            Self::Bitbucket => &[
                "repo:push",
                "pullrequest:created",
                "pullrequest:updated",
                "pullrequest:fulfilled",
                "pullrequest:rejected",
            ],
        };
        events.iter().map(|event| event.to_string()).collect()
    }

    /// A new secret for a webhook: the token in Bitbucket's delivery URL, the
    /// signing secret of the others.
    pub(super) fn new_secret(self) -> Result<String, WebhookError> {
        let generated = match self {
            Self::GitHub => temps_git::services::github_provider::generate_github_webhook_secret(),
            Self::GitLab => temps_git::services::gitlab_webhook::generate_signing_token(),
            Self::Gitea => temps_git::services::gitea_provider::generate_gitea_signing_token(),
            Self::Bitbucket => {
                temps_git::services::bitbucket_provider::generate_bitbucket_webhook_token()
            }
        };
        generated.map_err(|error| WebhookError::Secret {
            provider: self.label(),
            reason: error.to_string(),
        })
    }

    /// Where the provider delivers to.
    ///
    /// `registration` is random and belongs to one webhook: it lets Temps find
    /// a webhook whose ID it never received, and gives every webhook a URL of
    /// its own, since GitHub refuses a second one with the same URL on a
    /// repository. Receivers ignore the query; they identify the project by
    /// the secret.
    pub(super) fn delivery_url(
        self,
        base_url: &str,
        project_id: i32,
        secret: &str,
        registration: &str,
    ) -> String {
        use temps_git::handlers::github::GITHUB_REPO_WEBHOOK_PATH;
        match self {
            Self::GitHub => format!(
                "{base_url}/api{GITHUB_REPO_WEBHOOK_PATH}?project_id={project_id}&registration={registration}"
            ),
            Self::GitLab => {
                format!("{base_url}/api/webhook/git/gitlab/events?registration={registration}")
            }
            Self::Gitea => {
                format!("{base_url}/api/webhook/git/gitea/events?registration={registration}")
            }
            Self::Bitbucket => format!(
                "{base_url}/api/webhook/git/bitbucket/events/{secret}?registration={registration}"
            ),
        }
    }
}

/// What a project on a Git connection needs to hear about pushes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HookKind {
    /// A webhook registered by Temps on the repository.
    Repository(HookProvider),
    /// A token only: the operator configures the webhook by hand.
    GenericToken,
    /// Nothing: a GitHub App delivers through its own webhook.
    None,
}

impl HookKind {
    pub(super) fn of(provider_type: &str, auth_method: &str) -> Self {
        match HookProvider::parse(provider_type) {
            Some(HookProvider::GitHub) if auth_method == "github_app" => Self::None,
            Some(provider) => Self::Repository(provider),
            None if provider_type == "generic" => Self::GenericToken,
            None => Self::None,
        }
    }
}

/// Why a webhook could not be registered or removed. Reasons carry no
/// credential: see [`redact`].
#[derive(Debug, thiserror::Error)]
pub(super) enum WebhookError {
    /// Nothing to call the provider with, now or on a retry.
    #[error("no Git connection can manage the webhook on {repository} any more: {reason}")]
    NoAccess { repository: String, reason: String },

    #[error("Git connection {connection_id} has no usable access token: {reason}")]
    AccessToken { connection_id: i32, reason: String },

    #[error("{provider} did not {operation} the webhook on {repository}: {reason}")]
    Provider {
        provider: &'static str,
        operation: &'static str,
        repository: String,
        reason: String,
        /// Whether a creation that failed this way may have happened anyway.
        may_exist: bool,
    },

    #[error("the webhook on {repository} was not removed within {seconds} seconds")]
    RemovalTimedOut { repository: String, seconds: u64 },

    #[error("could not create a secret for a {provider} webhook: {reason}")]
    Secret {
        provider: &'static str,
        reason: String,
    },

    #[error("could not {operation} for project {project_id}: {source}")]
    Database {
        operation: &'static str,
        project_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },
}

impl WebhookError {
    pub(super) fn may_exist(&self) -> bool {
        matches!(
            self,
            Self::Provider {
                may_exist: true,
                ..
            }
        )
    }
}

/// `reason` with every one of `secrets` replaced, in at most
/// [`MAX_REASON_CHARS`] characters.
pub(super) fn redact(reason: &str, secrets: &[&str]) -> String {
    let mut reason = reason.to_string();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        reason = reason.replace(secret, "***");
    }
    if reason.chars().count() > MAX_REASON_CHARS {
        reason = reason.chars().take(MAX_REASON_CHARS).collect();
        reason.push('…');
    }
    reason
}

/// A Git connection resolved to what a webhook call needs.
pub(super) struct ProviderAccess {
    provider: HookProvider,
    client: ProviderClient,
    token: String,
}

enum ProviderClient {
    GitLab(GitLabWebhookClient),
    Service(Arc<dyn GitProviderService>),
}

/// The repository a webhook is on.
#[derive(Debug, Clone, Copy)]
pub(super) struct HookRepository<'a> {
    pub(super) owner: &'a str,
    pub(super) name: &'a str,
}

impl std::fmt::Display for HookRepository<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

impl ProviderAccess {
    fn git_error(
        &self,
        operation: &'static str,
        repository: HookRepository<'_>,
        secrets: &[&str],
        error: GitProviderError,
    ) -> WebhookError {
        self.failed(
            operation,
            repository,
            secrets,
            error.webhook_may_exist(),
            &error.to_string(),
        )
    }

    fn gitlab_error(
        &self,
        operation: &'static str,
        repository: HookRepository<'_>,
        secrets: &[&str],
        error: GitLabWebhookError,
    ) -> WebhookError {
        self.failed(
            operation,
            repository,
            secrets,
            error.webhook_may_exist(),
            &error.without_reply(),
        )
    }

    fn failed(
        &self,
        operation: &'static str,
        repository: HookRepository<'_>,
        secrets: &[&str],
        may_exist: bool,
        reason: &str,
    ) -> WebhookError {
        let mut hidden = vec![self.token.as_str()];
        hidden.extend(secrets);
        WebhookError::Provider {
            provider: self.provider.label(),
            operation,
            repository: repository.to_string(),
            reason: redact(reason, &hidden),
            may_exist,
        }
    }

    /// Refuse, before anything is recorded or sent, a webhook the provider is
    /// known to refuse.
    pub(super) async fn check(&self, repository: HookRepository<'_>) -> Result<(), WebhookError> {
        let ProviderClient::GitLab(client) = &self.client else {
            return Ok(());
        };
        let access_level = client
            .get_project_access_level(repository.owner, repository.name)
            .await
            .map_err(|error| self.gitlab_error("allow access to", repository, &[], error))?;
        if access_level < GITLAB_MAINTAINER {
            return Err(self.failed(
                "allow access to",
                repository,
                &[],
                false,
                &format!(
                    "access level {access_level}, need at least {GITLAB_MAINTAINER} (Maintainer)"
                ),
            ));
        }
        Ok(())
    }

    /// Register a webhook and return its ID. Sent once.
    pub(super) async fn create(
        &self,
        repository: HookRepository<'_>,
        delivery_url: &str,
        secret: &str,
    ) -> Result<String, WebhookError> {
        let HookRepository { owner, name } = repository;
        match &self.client {
            ProviderClient::GitLab(client) => client
                .install_webhook(owner, name, delivery_url, secret)
                .await
                .map(|hook_id| hook_id.to_string())
                .map_err(|error| {
                    self.gitlab_error("register", repository, &[delivery_url, secret], error)
                }),
            ProviderClient::Service(service) => service
                .create_webhook(
                    &self.token,
                    owner,
                    name,
                    WebhookConfig {
                        url: delivery_url.to_string(),
                        // Bitbucket's secret is part of the URL.
                        secret: (self.provider != HookProvider::Bitbucket)
                            .then(|| secret.to_string()),
                        events: self.provider.events(),
                    },
                )
                .await
                .map_err(|error| {
                    self.git_error("register", repository, &[delivery_url, secret], error)
                }),
        }
    }

    /// IDs of the webhooks whose URL carries `registration`.
    pub(super) async fn find(
        &self,
        repository: HookRepository<'_>,
        registration: &str,
    ) -> Result<Vec<String>, WebhookError> {
        let HookRepository { owner, name } = repository;
        match &self.client {
            ProviderClient::GitLab(client) => client
                .find_webhooks(owner, name, registration)
                .await
                .map(|ids| ids.into_iter().map(|id| id.to_string()).collect())
                .map_err(|error| self.gitlab_error("look up", repository, &[], error)),
            ProviderClient::Service(service) => service
                .find_webhooks(&self.token, owner, name, registration)
                .await
                .map_err(|error| self.git_error("look up", repository, &[], error)),
        }
    }

    /// Delete a webhook. One the provider does not find counts as deleted only
    /// when it still lists the repository's webhooks: a credential that lost
    /// the repository gets the same 404, and the webhook is still there.
    pub(super) async fn delete(
        &self,
        repository: HookRepository<'_>,
        hook_id: &str,
    ) -> Result<(), WebhookError> {
        let HookRepository { owner, name } = repository;
        let deletion = match &self.client {
            ProviderClient::GitLab(client) => {
                let numeric = hook_id.parse().map_err(|_| {
                    self.failed(
                        "delete",
                        repository,
                        &[],
                        false,
                        &format!("the recorded webhook ID '{hook_id}' is not a number"),
                    )
                })?;
                client
                    .delete_webhook(owner, name, numeric)
                    .await
                    .map_err(|error| self.gitlab_error("delete", repository, &[], error))?
            }
            ProviderClient::Service(service) => service
                .delete_webhook(&self.token, owner, name, hook_id)
                .await
                .map_err(|error| self.git_error("delete", repository, &[], error))?,
        };
        match deletion {
            WebhookDeletion::Deleted => Ok(()),
            WebhookDeletion::NotFound => match self.find(repository, hook_id).await {
                Ok(_) => Ok(()),
                Err(error) => Err(self.failed(
                    "delete",
                    repository,
                    &[],
                    false,
                    &format!(
                        "it did not find webhook {hook_id}, and the repository's webhooks cannot \
                         be listed to confirm that it is gone. The connection may have lost \
                         access to the repository, or the repository was deleted ({error})"
                    ),
                )),
            },
        }
    }
}

impl RepositoryWebhooks {
    async fn connection_provider(
        &self,
        connection_id: i32,
    ) -> Result<Option<git_providers::Model>, sea_orm::DbErr> {
        let Some(connection) = git_provider_connections::Entity::find_by_id(connection_id)
            .one(self.db.as_ref())
            .await?
        else {
            return Ok(None);
        };
        git_providers::Entity::find_by_id(connection.provider_id)
            .one(self.db.as_ref())
            .await
    }

    /// What a project on `connection_id` needs to hear about pushes.
    pub(super) async fn hook_kind(&self, connection_id: i32) -> Result<HookKind, sea_orm::DbErr> {
        Ok(self
            .connection_provider(connection_id)
            .await?
            .map_or(HookKind::None, |provider| {
                HookKind::of(&provider.provider_type, &provider.auth_method)
            }))
    }

    /// Resolve `connection_id` to call `provider` about a webhook on
    /// `repository`.
    pub(super) async fn access(
        &self,
        project_id: i32,
        connection_id: Option<i32>,
        provider: HookProvider,
        repository: HookRepository<'_>,
    ) -> Result<ProviderAccess, WebhookError> {
        let no_access = |reason: String| WebhookError::NoAccess {
            repository: repository.to_string(),
            reason,
        };
        let connection_id = connection_id
            .ok_or_else(|| no_access("its Git connection was removed from Temps".to_string()))?;
        let row = self
            .connection_provider(connection_id)
            .await
            .map_err(|source| WebhookError::Database {
                operation: "read the Git connection of a webhook",
                project_id,
                source,
            })?
            .ok_or_else(|| no_access(format!("Git connection {connection_id} does not exist")))?;
        if HookKind::of(&row.provider_type, &row.auth_method) != HookKind::Repository(provider) {
            return Err(no_access(format!(
                "Git connection {connection_id} is no longer a {} token connection",
                provider.label()
            )));
        }
        let unusable = |reason: String| WebhookError::AccessToken {
            connection_id,
            reason: redact(&reason, &[]),
        };
        let token = self
            .git_provider_manager
            .get_connection_token(connection_id)
            .await
            .map_err(|error| unusable(error.to_string()))?;
        let client = match provider {
            HookProvider::GitLab => ProviderClient::GitLab(GitLabWebhookClient::new(
                row.base_url
                    .unwrap_or_else(|| "https://gitlab.com".to_string()),
                token.clone(),
                WebhookAuthMethod::from_str(&row.auth_method),
            )),
            HookProvider::GitHub | HookProvider::Gitea | HookProvider::Bitbucket => {
                ProviderClient::Service(
                    self.git_provider_manager
                        .get_provider_service(row.id)
                        .await
                        .map_err(|error| unusable(error.to_string()))?,
                )
            }
        };
        Ok(ProviderAccess {
            provider,
            client,
            token,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // #1596: a GitHub PAT/OAuth connection has no App webhook, so its
    // projects need a repository webhook; an App connection must not get one
    // (the push would arrive twice).
    #[test]
    fn each_connection_gets_the_webhook_its_provider_needs() {
        for (provider_type, auth_method, expected) in [
            ("github", "pat", HookKind::Repository(HookProvider::GitHub)),
            (
                "github",
                "oauth",
                HookKind::Repository(HookProvider::GitHub),
            ),
            ("github", "github_app", HookKind::None),
            ("gitlab", "pat", HookKind::Repository(HookProvider::GitLab)),
            ("gitea", "pat", HookKind::Repository(HookProvider::Gitea)),
            (
                "bitbucket",
                "pat",
                HookKind::Repository(HookProvider::Bitbucket),
            ),
            ("generic", "pat", HookKind::GenericToken),
            ("unknown", "pat", HookKind::None),
        ] {
            assert_eq!(
                HookKind::of(provider_type, auth_method),
                expected,
                "{provider_type}/{auth_method}"
            );
        }
    }

    /// GitHub refuses a second hook with the same URL and events, so every
    /// webhook has a URL of its own, on every provider.
    #[test]
    fn each_webhook_has_its_own_url_on_the_providers_receiver() {
        for (provider, path) in [
            (
                HookProvider::GitHub,
                "/api/webhook/git/github/repo-events?project_id=7&registration=aaa",
            ),
            (
                HookProvider::GitLab,
                "/api/webhook/git/gitlab/events?registration=aaa",
            ),
            (
                HookProvider::Gitea,
                "/api/webhook/git/gitea/events?registration=aaa",
            ),
            (
                HookProvider::Bitbucket,
                "/api/webhook/git/bitbucket/events/s3cret?registration=aaa",
            ),
        ] {
            let url = |registration| {
                provider.delivery_url("https://temps.example.com", 7, "s3cret", registration)
            };
            assert_eq!(url("aaa"), format!("https://temps.example.com{path}"));
            assert_ne!(url("aaa"), url("bbb"));
        }
    }

    #[test]
    fn a_reason_never_carries_a_credential_and_is_bounded() {
        let reason = redact(
            "GET https://git.example.test?token=t0ken refused t0ken",
            &["t0ken", ""],
        );
        assert_eq!(reason, "GET https://git.example.test?token=*** refused ***");
        assert_eq!(redact(&"é".repeat(900), &[]).chars().count(), 501);
    }
}
