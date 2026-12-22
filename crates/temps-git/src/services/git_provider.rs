// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::DatabaseConnection;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_core::UtcDateTime;
use thiserror::Error;
use utoipa::ToSchema;

#[derive(Error, Debug)]
pub enum GitProviderError {
    #[error("Database error: {0}")]
    DatabaseError(#[from] sea_orm::DbErr),

    #[error("Provider not found: {0}")]
    ProviderNotFound(String),

    #[error("Connection not found: {0}")]
    ConnectionNotFound(String),

    #[error("Authentication failed: {0}")]
    AuthenticationFailed(String),

    /// The provider's token endpoint answered 400 `invalid_grant`: it will never
    /// accept this refresh token again, so retrying cannot help. Any other
    /// refresh failure (5xx, 429, a network error, `invalid_client`) says nothing
    /// about the token and must not use this variant.
    #[error("{provider} rejected the stored refresh token (invalid_grant); the connection must be reauthorized")]
    RefreshTokenRejected { provider: String },

    #[error(
        "Permission denied while trying to {operation}. Required permission: {required_permission}. Git provider response: {provider_message}"
    )]
    PermissionDenied {
        operation: String,
        required_permission: String,
        provider_message: String,
    },

    #[error("API error: {0}")]
    ApiError(String),

    #[error("Commit '{commit_sha}' not found in repository '{repository}'")]
    CommitNotFound {
        repository: String,
        commit_sha: String,
    },

    #[error("A repository named '{name}' already exists on this account")]
    RepositoryAlreadyExists { name: String },

    /// The provider cannot answer "does branch X exist?" exactly, and the
    /// branch list it can produce was cut short by its safety cap, so the
    /// branch is neither confirmed nor ruled out. Never report this as a
    /// missing branch: it is an unverifiable lookup, not a negative answer.
    #[error("{provider} could not verify branch '{branch}' of repository '{repository}': it is absent from a branch list capped at {listed} branches, and this provider offers no single-branch lookup")]
    BranchLookupUnavailable {
        provider: String,
        repository: String,
        branch: String,
        listed: usize,
    },

    /// The provider answered that the file does not exist at the revision.
    /// Distinct from [`Self::ApiError`] so callers can tell a missing file
    /// from an unavailable provider.
    #[error("File '{path}' was not found in repository '{repository}' at '{git_ref}'")]
    FileNotFound {
        repository: String,
        path: String,
        git_ref: String,
    },

    /// The provider answered a webhook registration with a refusal, so it
    /// created nothing. Any other failure of that call leaves it open whether
    /// the webhook exists (see [`Self::webhook_may_exist`]).
    #[error("The Git provider refused to register a webhook on '{repository}' (HTTP {status})")]
    WebhookRejected { repository: String, status: u16 },

    #[error("Not implemented for this provider")]
    NotImplemented,

    #[error("Invalid configuration: {0}")]
    InvalidConfiguration(String),

    #[error("Rate limit exceeded")]
    RateLimitExceeded,

    #[error("Failed to build the {provider} {purpose} HTTP client: {reason}")]
    HttpClientBuild {
        provider: String,
        purpose: String,
        reason: String,
    },

    #[error("Other error: {0}")]
    Other(String),
}

impl GitProviderError {
    /// Whether a webhook registration that failed with this error may still
    /// have created the webhook: the request was sent and never answered, or
    /// the provider failed while handling it. `false` only when it certainly
    /// was not created.
    pub fn webhook_may_exist(&self) -> bool {
        match self {
            Self::ApiError(_) | Self::Other(_) => true,
            Self::DatabaseError(_)
            | Self::ProviderNotFound(_)
            | Self::ConnectionNotFound(_)
            | Self::AuthenticationFailed(_)
            | Self::RefreshTokenRejected { .. }
            | Self::PermissionDenied { .. }
            | Self::CommitNotFound { .. }
            | Self::RepositoryAlreadyExists { .. }
            | Self::BranchLookupUnavailable { .. }
            | Self::FileNotFound { .. }
            | Self::WebhookRejected { .. }
            | Self::NotImplemented
            | Self::InvalidConfiguration(_)
            | Self::RateLimitExceeded
            | Self::HttpClientBuild { .. } => false,
        }
    }
}

/// Pages of webhooks read while looking for one by its URL. Providers allow
/// far fewer webhooks per repository than this holds.
pub(crate) const MAX_WEBHOOK_PAGES: u32 = 20;

/// Send a webhook registration once and return the provider's answer.
///
/// The provider's reply is never quoted: it can echo the webhook's URL or
/// secret back.
pub(crate) async fn send_webhook_creation(
    request: reqwest::RequestBuilder,
    owner: &str,
    repo: &str,
) -> Result<reqwest::Response, GitProviderError> {
    let response = request.send().await.map_err(|error| {
        GitProviderError::ApiError(format!(
            "No answer to the webhook registration on '{owner}/{repo}': {}",
            error.without_url()
        ))
    })?;
    let status = response.status();
    if status.is_server_error() {
        return Err(GitProviderError::ApiError(format!(
            "The Git provider failed while registering a webhook on '{owner}/{repo}' (HTTP {status})"
        )));
    }
    Ok(response)
}

/// Send a request about a repository's existing webhooks, retried while the
/// provider is failing.
///
/// The reply to a failure is never read: it can carry a delivery URL or
/// signing secret, and every failed attempt is logged.
pub(crate) async fn send_webhook_request<F>(
    retry: temps_core::retry::RetryConfig,
    mut build_request: F,
) -> Result<reqwest::Response, GitProviderError>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    retry
        .retry(|| {
            let request = build_request();
            async move {
                let response = request.send().await.map_err(|error| {
                    GitProviderError::ApiError(format!(
                        "The Git provider did not answer: {}",
                        error.without_url()
                    ))
                })?;
                let status = response.status();
                if status.is_server_error() || status.as_u16() == 429 {
                    return Err(GitProviderError::ApiError(format!("HTTP {status}")));
                }
                Ok(response)
            }
        })
        .await
}

/// The refusal of a webhook registration on `owner/repo`.
pub(crate) fn webhook_rejected(
    owner: &str,
    repo: &str,
    status: reqwest::StatusCode,
) -> GitProviderError {
    GitProviderError::WebhookRejected {
        repository: format!("{owner}/{repo}"),
        status: status.as_u16(),
    }
}

/// More webhooks than [`MAX_WEBHOOK_PAGES`] holds: the lookup is incomplete,
/// so "not found" must not be concluded from it.
pub(crate) fn too_many_webhooks(owner: &str, repo: &str) -> GitProviderError {
    GitProviderError::ApiError(format!(
        "'{owner}/{repo}' has too many webhooks to look one up by its URL"
    ))
}

/// Tokens issued by one successful call to a provider's OAuth token endpoint.
pub struct RefreshedOAuthToken {
    pub access_token: String,
    /// `None` when the provider did not rotate the refresh token.
    pub refresh_token: Option<String>,
    /// From the provider's `expires_in`; `None` when it reported no usable
    /// lifetime. Never a guessed value, so a recorded expiry is always real.
    pub expires_at: Option<temps_core::UtcDateTime>,
}

// Hand-written so a token cannot reach a log through `{:?}`.
impl std::fmt::Debug for RefreshedOAuthToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshedOAuthToken")
            .field("access_token", &"***")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "***"))
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// When a token issued in a response to a request sent at `requested_at`
/// expires. Counted from before the request, so the recorded expiry errs early.
/// An absent, non-numeric or non-positive `expires_in` gives `None`: a malformed
/// lifetime must not cost the tokens, which the provider has already issued.
pub(crate) fn oauth_token_expiry(
    requested_at: temps_core::UtcDateTime,
    expires_in: Option<&serde_json::Value>,
) -> Option<temps_core::UtcDateTime> {
    let seconds = expires_in.and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    })?;
    if seconds <= 0 {
        return None;
    }
    requested_at.checked_add_signed(chrono::Duration::try_seconds(seconds)?)
}

/// Header value carrying a provider credential. A token that contains bytes
/// not allowed in an HTTP header (a pasted newline, say) is a configuration
/// error; the message names the provider and header but never the token.
pub(crate) fn credential_header_value(
    provider: &str,
    header: &str,
    value: &str,
) -> Result<reqwest::header::HeaderValue, GitProviderError> {
    reqwest::header::HeaderValue::from_str(value).map_err(|_| {
        GitProviderError::InvalidConfiguration(format!(
            "{provider} access token cannot be sent in the {header} header: it contains \
             characters that are not valid in an HTTP header value (check for whitespace or newlines)"
        ))
    })
}

/// [`GitProviderError::FileNotFound`] when a provider answered a file read
/// with HTTP 404, so callers can tell a missing file from a provider that
/// failed to answer. `None` for every other status.
pub(crate) fn file_not_found(
    status: reqwest::StatusCode,
    owner: &str,
    repo: &str,
    path: &str,
    git_ref: Option<&str>,
) -> Option<GitProviderError> {
    (status == reqwest::StatusCode::NOT_FOUND).then(|| GitProviderError::FileNotFound {
        repository: format!("{owner}/{repo}"),
        path: path.to_string(),
        git_ref: git_ref.unwrap_or("HEAD").to_string(),
    })
}

/// Most bytes a provider's answer to a single file read may have. Files are
/// read whole into memory (manifests, Compose files, Dockerfiles), so a
/// repository cannot make the control plane hold an arbitrarily large one.
/// Base64 in a JSON answer adds about a third: about 6 MiB of file.
pub(crate) const MAX_FILE_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// A provider's answer body, refused once it passes `limit` bytes, before
/// the rest is read.
pub(crate) async fn read_body_limited(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, GitProviderError> {
    let too_large = || {
        GitProviderError::ApiError(format!(
            "The file is larger than the {} MiB Temps reads from a repository",
            limit / (1024 * 1024)
        ))
    };
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| GitProviderError::ApiError(format!("Failed to read file content: {e}")))?
    {
        if body.len() + chunk.len() > limit {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// [`read_body_limited`] as JSON.
pub(crate) async fn read_json_limited<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    limit: usize,
) -> Result<T, GitProviderError> {
    let body = read_body_limited(response, limit).await?;
    serde_json::from_slice(&body)
        .map_err(|e| GitProviderError::ApiError(format!("Failed to parse file content: {e}")))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum GitProviderType {
    GitHub,
    GitLab,
    Bitbucket,
    Gitea,
    Generic,
}

impl std::fmt::Display for GitProviderType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitProviderType::GitHub => write!(f, "github"),
            GitProviderType::GitLab => write!(f, "gitlab"),
            GitProviderType::Bitbucket => write!(f, "bitbucket"),
            GitProviderType::Gitea => write!(f, "gitea"),
            GitProviderType::Generic => write!(f, "generic"),
        }
    }
}

impl TryFrom<&str> for GitProviderType {
    type Error = GitProviderError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value.to_lowercase().as_str() {
            "github" => Ok(GitProviderType::GitHub),
            "gitlab" => Ok(GitProviderType::GitLab),
            "bitbucket" => Ok(GitProviderType::Bitbucket),
            "gitea" => Ok(GitProviderType::Gitea),
            "generic" => Ok(GitProviderType::Generic),
            _ => Err(GitProviderError::InvalidConfiguration(format!(
                "Unknown provider type: {}",
                value
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum AuthMethod {
    GitHubApp {
        app_id: i32,
        client_id: String,
        client_secret: String,
        private_key: String,
        webhook_secret: String,
    },
    GitLabApp {
        app_id: String,
        app_secret: String,
        redirect_uri: String,
    },
    OAuth {
        client_id: String,
        client_secret: String,
        redirect_uri: String,
    },
    PersonalAccessToken {
        token: String,
    },
    BasicAuth {
        username: String,
        password: String,
    },
    SSHKey {
        private_key: String,
        public_key: String,
    },
}

// Custom deserializer to handle both tagged and untagged formats
impl<'de> Deserialize<'de> for AuthMethod {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{self, MapAccess, Visitor};
        use serde_json::Value;

        struct AuthMethodVisitor;

        impl<'de> Visitor<'de> for AuthMethodVisitor {
            type Value = AuthMethod;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("AuthMethod in either tagged or untagged format")
            }

            fn visit_map<V>(self, mut map: V) -> Result<AuthMethod, V::Error>
            where
                V: MapAccess<'de>,
            {
                // First, collect all entries into a serde_json::Value
                let mut json_map = serde_json::Map::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    json_map.insert(key, value);
                }
                let json_value = Value::Object(json_map);

                // Check if it's in tagged format (has a single key that's the variant name)
                if let Value::Object(ref obj) = json_value {
                    // Check for tagged format - single key that matches a variant name
                    if obj.len() == 1 || (obj.len() == 2 && obj.contains_key("ping_received_at")) {
                        if let Some(inner) = obj.get("GitHubApp") {
                            if let Ok(github_app) =
                                serde_json::from_value::<GitHubAppFields>(inner.clone())
                            {
                                return Ok(AuthMethod::GitHubApp {
                                    app_id: github_app.app_id,
                                    client_id: github_app.client_id,
                                    client_secret: github_app.client_secret,
                                    private_key: github_app.private_key,
                                    webhook_secret: github_app.webhook_secret,
                                });
                            }
                        }
                        if let Some(inner) = obj.get("GitLabApp") {
                            if let Ok(gitlab_app) =
                                serde_json::from_value::<GitLabAppFields>(inner.clone())
                            {
                                return Ok(AuthMethod::GitLabApp {
                                    app_id: gitlab_app.app_id,
                                    app_secret: gitlab_app.app_secret,
                                    redirect_uri: gitlab_app.redirect_uri,
                                });
                            }
                        }
                        if let Some(inner) = obj.get("OAuth") {
                            if let Ok(oauth) = serde_json::from_value::<OAuthFields>(inner.clone())
                            {
                                return Ok(AuthMethod::OAuth {
                                    client_id: oauth.client_id,
                                    client_secret: oauth.client_secret,
                                    redirect_uri: oauth.redirect_uri,
                                });
                            }
                        }
                        if let Some(inner) = obj.get("PersonalAccessToken") {
                            if let Ok(pat) =
                                serde_json::from_value::<PersonalAccessTokenFields>(inner.clone())
                            {
                                return Ok(AuthMethod::PersonalAccessToken { token: pat.token });
                            }
                        }
                        if let Some(inner) = obj.get("BasicAuth") {
                            if let Ok(basic) =
                                serde_json::from_value::<BasicAuthFields>(inner.clone())
                            {
                                return Ok(AuthMethod::BasicAuth {
                                    username: basic.username,
                                    password: basic.password,
                                });
                            }
                        }
                        if let Some(inner) = obj.get("SSHKey") {
                            if let Ok(ssh) = serde_json::from_value::<SSHKeyFields>(inner.clone()) {
                                return Ok(AuthMethod::SSHKey {
                                    private_key: ssh.private_key,
                                    public_key: ssh.public_key,
                                });
                            }
                        }
                    }

                    // Try untagged format - fields directly in the object
                    // Try each variant in order
                    if let Ok(github_app) =
                        serde_json::from_value::<GitHubAppFields>(json_value.clone())
                    {
                        return Ok(AuthMethod::GitHubApp {
                            app_id: github_app.app_id,
                            client_id: github_app.client_id,
                            client_secret: github_app.client_secret,
                            private_key: github_app.private_key,
                            webhook_secret: github_app.webhook_secret,
                        });
                    }
                    if let Ok(gitlab_app) =
                        serde_json::from_value::<GitLabAppFields>(json_value.clone())
                    {
                        return Ok(AuthMethod::GitLabApp {
                            app_id: gitlab_app.app_id,
                            app_secret: gitlab_app.app_secret,
                            redirect_uri: gitlab_app.redirect_uri,
                        });
                    }
                    if let Ok(oauth) = serde_json::from_value::<OAuthFields>(json_value.clone()) {
                        return Ok(AuthMethod::OAuth {
                            client_id: oauth.client_id,
                            client_secret: oauth.client_secret,
                            redirect_uri: oauth.redirect_uri,
                        });
                    }
                    if let Ok(pat) =
                        serde_json::from_value::<PersonalAccessTokenFields>(json_value.clone())
                    {
                        return Ok(AuthMethod::PersonalAccessToken { token: pat.token });
                    }
                    if let Ok(basic) = serde_json::from_value::<BasicAuthFields>(json_value.clone())
                    {
                        return Ok(AuthMethod::BasicAuth {
                            username: basic.username,
                            password: basic.password,
                        });
                    }
                    if let Ok(ssh) = serde_json::from_value::<SSHKeyFields>(json_value.clone()) {
                        return Ok(AuthMethod::SSHKey {
                            private_key: ssh.private_key,
                            public_key: ssh.public_key,
                        });
                    }
                }

                Err(de::Error::custom(
                    "data did not match any variant of AuthMethod",
                ))
            }
        }

        deserializer.deserialize_map(AuthMethodVisitor)
    }
}

// Helper structs for deserialization
#[derive(Deserialize)]
struct GitHubAppFields {
    app_id: i32,
    client_id: String,
    client_secret: String,
    private_key: String,
    webhook_secret: String,
}

#[derive(Deserialize)]
struct GitLabAppFields {
    app_id: String,
    app_secret: String,
    redirect_uri: String,
}

#[derive(Deserialize)]
struct OAuthFields {
    client_id: String,
    client_secret: String,
    redirect_uri: String,
}

#[derive(Deserialize)]
struct PersonalAccessTokenFields {
    token: String,
}

#[derive(Deserialize)]
struct BasicAuthFields {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct SSHKeyFields {
    private_key: String,
    public_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repository {
    pub id: String, // Provider-specific ID
    pub name: String,
    pub full_name: String,
    pub owner: String,
    pub description: Option<String>,
    pub private: bool,
    pub default_branch: String,
    pub clone_url: String,
    pub ssh_url: String,
    pub web_url: String,
    pub language: Option<String>,
    pub size: i64,
    pub stars: i32,
    pub forks: i32,
    pub created_at: UtcDateTime,
    pub updated_at: UtcDateTime,
    pub pushed_at: Option<UtcDateTime>,
}

/// A single page of repositories returned by `GitProviderService::list_repositories_page`.
/// `next_page` is `None` when the server has no more pages to return; the
/// caller should stop paginating.
#[derive(Debug, Clone)]
pub struct RepositoryPage {
    pub items: Vec<Repository>,
    pub next_page: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Branch {
    pub name: String,
    pub commit_sha: String,
    pub protected: bool,
}

/// Branches as a provider returned them, plus whether its safety cap stopped
/// the walk before the repository ran out of branches.
///
/// A truncated list says nothing about a branch it omits: a repository with
/// more branches than the cap keeps real branches out of it. No caller may
/// read "absent from a truncated list" as "does not exist" — look the name up
/// with [`GitProviderService::get_branch`] instead.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchList {
    pub branches: Vec<Branch>,
    /// `true` when the cap cut the list short. A repository holding exactly
    /// the cap's worth of branches may report `true` with nothing missing,
    /// which costs one exact lookup and never a false "branch not found".
    pub truncated: bool,
}

impl BranchList {
    /// Every branch the repository has.
    pub fn complete(branches: Vec<Branch>) -> Self {
        Self {
            branches,
            truncated: false,
        }
    }

    /// Branches up to a provider's safety cap, with more left unread.
    pub fn truncated(branches: Vec<Branch>) -> Self {
        Self {
            branches,
            truncated: true,
        }
    }

    pub fn len(&self) -> usize {
        self.branches.len()
    }

    pub fn is_empty(&self) -> bool {
        self.branches.is_empty()
    }

    /// The branch named `name`, as far as this list can tell. `Ok(None)` means
    /// the repository has no such branch; a truncated list that lacks it
    /// cannot tell, and says so with
    /// [`GitProviderError::BranchLookupUnavailable`] instead of guessing.
    pub fn find_branch(
        self,
        provider: &str,
        repository: &str,
        name: &str,
    ) -> Result<Option<Branch>, GitProviderError> {
        let listed = self.branches.len();
        if let Some(found) = self.branches.into_iter().find(|branch| branch.name == name) {
            return Ok(Some(found));
        }
        if self.truncated {
            return Err(GitProviderError::BranchLookupUnavailable {
                provider: provider.to_string(),
                repository: repository.to_string(),
                branch: name.to_string(),
                listed,
            });
        }
        Ok(None)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Commit {
    pub sha: String,
    pub message: String,
    pub author: String,
    pub author_email: String,
    pub date: UtcDateTime,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: i32,
    pub url: String,
    pub title: String,
    pub head_branch: String,
    pub base_branch: String,
    /// The commit SHA at the head of the PR branch.
    pub head_sha: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileContent {
    pub path: String,
    pub content: String,
    pub encoding: String, // base64, utf-8, etc.
}

/// A single entry returned by [`GitProviderService::list_directory`].
///
/// Represents one file or subdirectory at a given path in a repository tree.
/// Entries are non-recursive: only the immediate children of the requested
/// path are returned, not their descendants.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoDirEntry {
    /// The entry's base name (e.g. `"main.rs"`, `"src"`).
    pub name: String,
    /// Repo-relative path from the repository root (e.g. `"src/main.rs"`).
    pub path: String,
    /// `true` for a directory/tree node; `false` for a file/blob or symlink.
    pub is_dir: bool,
    /// File size in bytes when the provider returns it; `None` for directories
    /// and for providers that do not surface size in the tree listing.
    pub size: Option<u64>,
}

/// How a provider answered a request to delete a webhook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookDeletion {
    Deleted,
    /// It answered 404. The webhook is gone, or the credential can no longer
    /// see the repository: providers do not say which.
    NotFound,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookConfig {
    pub url: String,
    pub secret: Option<String>,
    pub events: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub username: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub avatar_url: Option<String>,
}

/// Operation a per-op git credential will be used for. Drives permission
/// narrowing on the minted token: `Fetch` → `contents:read`, `Push` →
/// `contents:write`. Anything that needs more (issues, PRs, releases)
/// uses a separate, fuller-scope flow — these are exclusively for the
/// in-sandbox credential daemon serving git over HTTPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopedTokenOp {
    /// `git clone`, `git fetch`, `git ls-remote`. Read-only.
    Fetch,
    /// `git push`. Write to `contents` only — no other permissions.
    Push,
}

/// A short-lived, narrowly-scoped credential issued by
/// [`GitProviderService::mint_scoped_repo_token`].
///
/// Shape mirrors the git credential helper protocol so the daemon can
/// pass `username`/`password` straight through: git uses HTTP Basic
/// against `https://<username>:<password>@<host>/<repo>`.
#[derive(Debug, Clone)]
pub struct ScopedTokenGrant {
    /// Username for HTTP Basic auth. `x-access-token` for GitHub App
    /// installation tokens (the canonical username GitHub expects), or
    /// the user's login name for PATs.
    pub username: String,
    /// The token itself. Treat as opaque, never log.
    pub password: String,
    /// Provider-reported expiry. `None` only if the provider doesn't
    /// surface one — callers should treat that as "expires soon" and
    /// re-mint on every operation.
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Progress update emitted while streaming a repository archive download.
/// `total_bytes` is `None` when the server streams chunked without a
/// `Content-Length` (GitHub's codeload always does).
#[derive(Debug, Clone, Copy)]
pub struct ArchiveProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

/// Thread-safe sink for [`ArchiveProgress`] updates. The provider sends throttled
/// updates here while streaming; the caller drains the receiver and logs them.
/// Providers `try_send` into it: when a slow logger leaves the buffer full the
/// update is dropped, so progress never backpressures the download and never
/// queues without bound. Callers size the channel with
/// [`ARCHIVE_PROGRESS_CHANNEL_CAPACITY`].
pub type ArchiveProgressSender = tokio::sync::mpsc::Sender<ArchiveProgress>;

/// Progress updates buffered for the logger. Updates are throttled, so this
/// covers minutes of a stalled logger; anything beyond is lossy by design.
pub const ARCHIVE_PROGRESS_CHANNEL_CAPACITY: usize = 32;

/// Trait that all git providers must implement
#[allow(clippy::too_many_arguments)]
#[async_trait]
pub trait GitProviderService: Send + Sync {
    /// Get the provider type
    fn provider_type(&self) -> GitProviderType;

    /// Authenticate and get access token
    async fn authenticate(&self, code: Option<String>) -> Result<String, GitProviderError>;

    /// Get authorization URL for OAuth flow
    async fn get_auth_url(&self, state: &str) -> Result<String, GitProviderError>;

    /// Check if the access token needs to be refreshed (expired or invalid)
    /// Returns true if the token is expired or invalid and should be refreshed
    async fn token_needs_refresh(&self, access_token: &str) -> bool;

    /// Validate an access token by checking with the provider API
    /// Returns true if the token is valid, false otherwise
    async fn validate_token(&self, access_token: &str) -> Result<bool, GitProviderError>;

    /// Validate the access token and refresh if needed
    /// Returns (access_token, Option<refresh_token>) - refresh_token is Some if it was refreshed
    async fn validate_and_refresh_token(
        &self,
        access_token: &str,
        refresh_token: Option<&str>,
    ) -> Result<(String, Option<String>), GitProviderError>;

    /// Exchange a refresh token for new tokens with exactly one request.
    ///
    /// Refresh tokens can be single-use: a repeated POST could use up the token
    /// an earlier attempt already exchanged, so implementations must not retry.
    /// A 400 `invalid_grant` must be reported as
    /// [`GitProviderError::RefreshTokenRejected`], and nothing else may be.
    async fn refresh_oauth_token(
        &self,
        _refresh_token: &str,
    ) -> Result<RefreshedOAuthToken, GitProviderError> {
        Err(GitProviderError::NotImplemented)
    }

    /// Mint a per-operation, narrowly-scoped credential for a single
    /// repository. The returned token MUST live only as long as one
    /// `git clone`/`git push` operation needs and SHOULD be scoped to the
    /// minimum permission necessary (`contents:read` for fetch,
    /// `contents:write` for push). The credential daemon inside a workspace
    /// container calls this for every git operation; the token never gets
    /// reused across operations.
    ///
    /// Returns `(username, password, expires_at)` shaped for direct use as
    /// HTTP Basic credentials in a `https://<username>:<password>@host/`
    /// URL. For GitHub Apps the username is `x-access-token`. For PAT-style
    /// providers the username is the human's login (or whatever the
    /// provider expects).
    ///
    /// # Default
    /// Returns [`GitProviderError::NotImplemented`]. Providers that don't
    /// support per-op narrow tokens (e.g. plain PATs with no scope-down
    /// API) inherit the default and the daemon should fall back to refusing
    /// the request rather than handing out a long-lived token.
    async fn mint_scoped_repo_token(
        &self,
        _installation_id: Option<&str>,
        _owner: &str,
        _repo: &str,
        _operation: ScopedTokenOp,
    ) -> Result<ScopedTokenGrant, GitProviderError> {
        Err(GitProviderError::NotImplemented)
    }

    /// List repositories for authenticated user/organization
    async fn list_repositories(
        &self,
        access_token: &str,
        organization: Option<&str>,
    ) -> Result<Vec<Repository>, GitProviderError>;

    /// List a single page of repositories. Used by streaming sync so the
    /// caller can flush each page to the database before fetching the next —
    /// essential for tenants with thousands of repos where buffering the full
    /// list is not feasible.
    ///
    /// Providers that don't implement this fall back to `list_repositories`
    /// via the default implementation, which returns everything as a single
    /// "page" with no `next_page`. Implementations that do support streaming
    /// (e.g. GitLab) should override this.
    async fn list_repositories_page(
        &self,
        access_token: &str,
        organization: Option<&str>,
        page: u32,
    ) -> Result<RepositoryPage, GitProviderError> {
        // Default: only return items on page 1, empty on any other page. This
        // lets callers uniformly loop until `next_page` is `None` even against
        // providers that buffer internally.
        if page <= 1 {
            let items = self.list_repositories(access_token, organization).await?;
            Ok(RepositoryPage {
                items,
                next_page: None,
            })
        } else {
            Ok(RepositoryPage {
                items: Vec::new(),
                next_page: None,
            })
        }
    }

    /// Get a specific repository
    async fn get_repository(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
    ) -> Result<Repository, GitProviderError>;

    /// List branches for a repository, up to the provider's safety cap.
    ///
    /// The result says whether that cap cut the list short, because a capped
    /// list is not evidence that a branch missing from it does not exist.
    async fn list_branches(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
    ) -> Result<BranchList, GitProviderError>;

    /// Look up one branch by name; `Ok(None)` when the repository has no such
    /// branch.
    ///
    /// Providers answer this with a single request, so it is exact for
    /// repositories with more branches than [`Self::list_branches`] returns.
    /// The default implementation scans that list and refuses to answer from
    /// a truncated one — a provider with a single-branch endpoint overrides it.
    async fn get_branch(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        branch: &str,
    ) -> Result<Option<Branch>, GitProviderError> {
        self.list_branches(access_token, owner, repo)
            .await?
            .find_branch(
                &self.provider_type().to_string(),
                &format!("{owner}/{repo}"),
                branch,
            )
    }

    /// List tags for a repository
    async fn list_tags(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
    ) -> Result<Vec<GitProviderTag>, GitProviderError>;

    /// Get file content from repository
    async fn get_file_content(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        path: &str,
        branch: Option<&str>,
    ) -> Result<FileContent, GitProviderError>;

    /// List the entries (files + subdirectories, one level, non-recursive) at
    /// `path` in the repository at the given `reference` (branch, tag, or
    /// commit SHA). An empty `path` lists the repository root.
    ///
    /// The returned vec is sorted directories-first, then by name within each
    /// group. Providers that do not return size information set
    /// [`RepoDirEntry::size`] to `None`.
    async fn list_directory(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        path: &str,
        reference: Option<&str>,
    ) -> Result<Vec<RepoDirEntry>, GitProviderError>;

    /// List every file in a repository recursively at `reference`.
    ///
    /// Providers with a recursive tree API should override this so callers do
    /// not need to reconstruct provider URLs or authentication headers. That
    /// distinction matters for self-hosted instances and PAT-specific headers.
    async fn list_repository_files(
        &self,
        _access_token: &str,
        _owner: &str,
        _repo: &str,
        _reference: &str,
    ) -> Result<Vec<String>, GitProviderError> {
        Err(GitProviderError::NotImplemented)
    }

    /// Get latest commit for a branch
    async fn get_latest_commit(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        branch: &str,
    ) -> Result<Commit, GitProviderError>;

    /// Get a specific commit by SHA or reference (branch/tag)
    async fn get_commit(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        reference: &str, // Can be commit SHA, branch name, or tag name
    ) -> Result<Commit, GitProviderError>;

    /// Check if a commit exists in the repository
    async fn check_commit_exists(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        commit_sha: &str,
    ) -> Result<bool, GitProviderError>;

    /// List recent commits for a branch
    async fn list_commits(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        branch: &str,
        per_page: u32,
    ) -> Result<Vec<Commit>, GitProviderError>;

    /// Create a webhook for repository. Sent once: repeating a request whose
    /// answer was lost would register a second webhook, so the caller decides
    /// (see [`GitProviderError::webhook_may_exist`]).
    async fn create_webhook(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        config: WebhookConfig,
    ) -> Result<String, GitProviderError>;

    /// IDs of the repository's webhooks whose URL contains `url_marker`.
    ///
    /// Finds a webhook whose creation was never answered, so its ID is not
    /// known. The caller puts an unguessable value in each webhook's URL, which
    /// makes a match its own webhook and no other.
    ///
    /// # Default
    /// Returns [`GitProviderError::NotImplemented`].
    async fn find_webhooks(
        &self,
        _access_token: &str,
        _owner: &str,
        _repo: &str,
        _url_marker: &str,
    ) -> Result<Vec<String>, GitProviderError> {
        Err(GitProviderError::NotImplemented)
    }

    /// Delete a webhook, and say when the provider did not find it.
    async fn delete_webhook(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        webhook_id: &str,
    ) -> Result<WebhookDeletion, GitProviderError>;

    /// Verify webhook signature
    async fn verify_webhook_signature(
        &self,
        payload: &[u8],
        signature: &str,
        secret: &str,
    ) -> Result<bool, GitProviderError>;

    /// Get authenticated user information
    async fn get_user(&self, access_token: &str) -> Result<User, GitProviderError>;

    /// Check if a repository is accessible (for public repos without auth)
    async fn check_repository_accessible(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<bool, GitProviderError>;

    /// Clone repository using git command (for non-API access)
    async fn clone_repository(
        &self,
        clone_url: &str,
        target_dir: &str,
        access_token: Option<&str>,
    ) -> Result<(), GitProviderError>;

    /// Download repository archive (tarball/zip) for a specific ref (branch, tag, or commit).
    ///
    /// When `progress` is `Some`, the implementation sends throttled
    /// [`ArchiveProgress`] updates as it streams the body, so callers can surface
    /// download progress (important on slow links where a large archive can take
    /// minutes). Pass `None` to skip progress reporting.
    async fn download_archive(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        ref_spec: &str, // Can be branch name, tag, or commit SHA
        target_path: &std::path::Path,
        progress: Option<&ArchiveProgressSender>,
    ) -> Result<(), GitProviderError>;

    /// Create a ProjectSource for framework detection and file access
    ///
    /// This method creates a provider-specific ProjectSource that allows
    /// framework detection and configuration without cloning the repository.
    /// The source makes on-demand API calls to fetch files as needed.
    ///
    /// # Arguments
    /// * `access_token` - Access token for authentication
    /// * `owner` - Repository owner (username or organization)
    /// * `repo` - Repository name
    /// * `reference` - Branch name, tag, or commit SHA
    ///
    /// # Example
    /// ```ignore
    /// use temps_git::services::git_provider::{GitProviderService, GitProviderFactory};
    /// use temps_presets::frameworks::async_provider::AsyncProviderRegistry;
    ///
    /// async fn detect_framework(provider: &dyn GitProviderService, access_token: &str) {
    ///     // Create a ProjectSource from the provider
    ///     let source = provider
    ///         .create_source(access_token, "owner", "repo", "main")
    ///         .await
    ///         .unwrap();
    ///
    ///     // Use with framework detection
    ///     let detector = AsyncProviderRegistry::new();
    ///     let detection = detector.detect(source.as_ref()).await;
    ///
    ///     println!("Detected framework: {:?}", detection);
    /// }
    /// ```
    async fn create_source(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        reference: &str,
    ) -> Result<Box<dyn temps_presets::source::ProjectSource>, GitProviderError>;

    /// Create a new repository on the git provider
    ///
    /// # Arguments
    /// * `access_token` - Access token for authentication
    /// * `name` - Name of the repository to create
    /// * `owner` - Owner/organization for the repository (optional, defaults to authenticated user)
    /// * `description` - Optional description for the repository
    /// * `private` - Whether the repository should be private
    ///
    /// # Returns
    /// * `Ok(Repository)` - The created repository
    /// * `Err(GitProviderError)` - If creation fails
    async fn create_repository(
        &self,
        access_token: &str,
        name: &str,
        owner: Option<&str>,
        description: Option<&str>,
        private: bool,
    ) -> Result<Repository, GitProviderError>;

    /// Push files to a repository
    ///
    /// This method creates a commit with the provided files and pushes it to the repository.
    /// It's used for initializing repositories with template content.
    ///
    /// # Arguments
    /// * `access_token` - Access token for authentication
    /// * `owner` - Repository owner
    /// * `repo` - Repository name
    /// * `branch` - Branch to push to (will be created if it doesn't exist)
    /// * `files` - List of files to commit (path, content pairs)
    /// * `commit_message` - Commit message
    ///
    /// # Returns
    /// * `Ok(Commit)` - The created commit
    /// * `Err(GitProviderError)` - If push fails
    async fn push_files_to_repository(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        branch: &str,
        files: Vec<(String, Vec<u8>)>,
        commit_message: &str,
    ) -> Result<Commit, GitProviderError>;

    /// Create a pull request / merge request
    ///
    /// # Arguments
    /// * `access_token` - Access token for authentication
    /// * `owner` - Repository owner
    /// * `repo` - Repository name
    /// * `title` - Pull request title
    /// * `body` - Pull request description body
    /// * `head_branch` - Source branch containing the changes
    /// * `base_branch` - Target branch to merge into
    ///
    /// # Returns
    /// * `Ok(PullRequest)` - The created pull request
    /// * `Err(GitProviderError::NotImplemented)` - If the provider does not support pull requests
    /// * `Err(GitProviderError)` - If creation fails
    async fn create_pull_request(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
        title: &str,
        body: &str,
        head_branch: &str,
        base_branch: &str,
    ) -> Result<PullRequest, GitProviderError>;
}

/// Factory for creating provider instances
pub struct GitProviderFactory;

impl GitProviderFactory {
    pub async fn create_provider(
        provider_type: GitProviderType,
        auth_method: AuthMethod,
        base_url: Option<String>,
        api_url: Option<String>,
        _db: Arc<DatabaseConnection>,
    ) -> Result<Box<dyn GitProviderService>, GitProviderError> {
        match provider_type {
            GitProviderType::GitHub => {
                use crate::services::github_provider::GitHubProvider;
                Ok(Box::new(GitHubProvider::new(api_url, auth_method)))
            }
            GitProviderType::GitLab => {
                use crate::services::gitlab_provider::GitLabProvider;
                Ok(Box::new(GitLabProvider::new(base_url, auth_method)))
            }
            GitProviderType::Bitbucket => {
                use crate::services::bitbucket_provider::BitbucketProvider;
                Ok(Box::new(BitbucketProvider::new(auth_method)))
            }
            GitProviderType::Gitea => {
                use crate::services::gitea_provider::GiteaProvider;
                let url = base_url.ok_or_else(|| {
                    GitProviderError::InvalidConfiguration(
                        "Gitea provider requires a base_url \
                         (e.g. https://git.example.com). \
                         Validate with HTTPS before passing here."
                            .to_string(),
                    )
                })?;
                Ok(Box::new(GiteaProvider::new(url, auth_method)))
            }
            GitProviderType::Generic => {
                use crate::services::generic_provider::GenericProvider;
                Ok(Box::new(GenericProvider::new(base_url, auth_method)))
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GitProviderRepository {
    pub id: String,
    pub name: String,
    pub full_name: String,
    pub owner: String,
    pub description: Option<String>,
    pub private: bool,
    pub default_branch: String,
    pub clone_url: String,
    pub ssh_url: String,
    pub web_url: String,
    pub language: Option<String>,
    pub size: i64,
    pub stars: i32,
    pub forks: i32,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: UtcDateTime,
    #[schema(value_type = String, format = DateTime)]
    pub updated_at: UtcDateTime,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub pushed_at: Option<UtcDateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GitProviderBranch {
    pub name: String,
    pub commit_sha: String,
    pub protected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GitProviderTag {
    pub name: String,
    pub commit_sha: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RepositoryListParams {
    pub page: Option<u64>,
    pub per_page: Option<u64>,
    pub sort: Option<String>,
    pub direction: Option<String>,
    pub organization: Option<String>,
    pub search_term: Option<String>,
}

impl From<Repository> for GitProviderRepository {
    fn from(repo: Repository) -> Self {
        Self {
            id: repo.id,
            name: repo.name,
            full_name: repo.full_name,
            owner: repo.owner,
            description: repo.description,
            private: repo.private,
            default_branch: repo.default_branch,
            clone_url: repo.clone_url,
            ssh_url: repo.ssh_url,
            web_url: repo.web_url,
            language: repo.language,
            size: repo.size,
            stars: repo.stars,
            forks: repo.forks,
            created_at: repo.created_at,
            updated_at: repo.updated_at,
            pushed_at: repo.pushed_at,
        }
    }
}

impl From<Branch> for GitProviderBranch {
    fn from(branch: Branch) -> Self {
        Self {
            name: branch.name,
            commit_sha: branch.commit_sha,
            protected: branch.protected,
        }
    }
}

#[async_trait]
pub trait GitProviderRepositoryService: Send + Sync {
    async fn list_repositories(
        &self,
        access_token: &str,
        params: RepositoryListParams,
    ) -> Result<Vec<GitProviderRepository>, GitProviderError>;

    async fn get_repository(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
    ) -> Result<GitProviderRepository, GitProviderError>;

    async fn list_branches(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
    ) -> Result<Vec<GitProviderBranch>, GitProviderError>;

    async fn list_tags(
        &self,
        access_token: &str,
        owner: &str,
        repo: &str,
    ) -> Result<Vec<GitProviderTag>, GitProviderError>;
}

/// Connect-time SSRF guard for every Git provider API client.
///
/// Self-hosted providers (Gitea/Forgejo, self-managed GitLab, GitHub
/// Enterprise) take a user-supplied `base_url`/`api_url`, and creating or
/// re-validating a connection synchronously calls it with the supplied token.
/// The handlers reject internal IP literals up front, but a public hostname
/// can resolve -- or later rebind -- to `127.0.0.1`, an RFC 1918 address or
/// `169.254.169.254`. Installed as the client's DNS resolver, this validates
/// every address of each lookup with the shared outbound policy
/// (`resolve_and_validate_domain`: public, or inside the operator's trusted
/// private networks, never cloud metadata) and hands exactly those addresses
/// to the connector, so what was checked is what gets dialled -- the same
/// guarantee as `resolve_to_addrs` pinning on the webhook and monitor
/// clients, but for every host a provider talks to (API and archive hops).
///
/// IP-literal URLs never reach a resolver; those are rejected by
/// `validate_external_url` when the provider is created.
#[derive(Debug, Clone, Copy, Default)]
pub struct OutboundGuardResolver;

impl reqwest::dns::Resolve for OutboundGuardResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            // Port is irrelevant to the address check; reqwest overwrites it.
            let addresses = temps_core::url_validation::resolve_and_validate_domain(&host, 0)
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                    tracing::warn!(
                        host = %host,
                        error = %e,
                        "Refusing Git provider connection to a blocked address"
                    );
                    format!("Git provider host '{host}' is not an allowed destination: {e}").into()
                })?;
            let addrs: reqwest::dns::Addrs = Box::new(addresses.into_iter());
            Ok(addrs)
        })
    }
}

/// `reqwest::ClientBuilder` preconfigured for talking to a Git provider:
/// [`OutboundGuardResolver`] for DNS and no automatic redirects (a public
/// host could otherwise 302 to an internal address). Callers add timeouts and
/// the user agent.
pub fn guarded_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(OutboundGuardResolver))
}

#[cfg(test)]
mod oauth_token_expiry_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uses_the_reported_lifetime_and_refuses_to_invent_one() {
        let now = chrono::Utc::now();
        assert_eq!(
            oauth_token_expiry(now, Some(&json!(7200))),
            Some(now + chrono::Duration::seconds(7200))
        );
        assert_eq!(
            oauth_token_expiry(now, Some(&json!("7200"))),
            Some(now + chrono::Duration::seconds(7200))
        );
        for unusable in [
            json!(0),
            json!(-1),
            json!("soon"),
            json!(null),
            json!(i64::MAX),
        ] {
            assert_eq!(oauth_token_expiry(now, Some(&unusable)), None, "{unusable}");
        }
        assert_eq!(oauth_token_expiry(now, None), None);
    }
}

#[cfg(test)]
mod outbound_guard_tests {
    use super::*;
    use reqwest::dns::Resolve;
    use std::str::FromStr;

    #[tokio::test]
    async fn resolver_rejects_internal_literals_and_loopback_names() {
        for host in ["127.0.0.1", "10.0.0.1", "169.254.169.254", "localhost"] {
            let name = reqwest::dns::Name::from_str(host).expect("valid DNS name");
            let result = OutboundGuardResolver.resolve(name).await;
            assert!(result.is_err(), "{host} must be refused");
        }
    }

    #[tokio::test]
    async fn resolver_passes_public_literal() {
        let name = reqwest::dns::Name::from_str("8.8.8.8").expect("valid DNS name");
        let result = OutboundGuardResolver.resolve(name).await;
        let addresses: Vec<_> = match result {
            Ok(addrs) => addrs.collect(),
            Err(e) => panic!("public literal must pass: {e}"),
        };
        assert!(addresses
            .iter()
            .all(|a| a.ip() == std::net::IpAddr::from([8, 8, 8, 8])));
    }
}

#[cfg(test)]
mod file_not_found_tests {
    use super::*;
    use crate::services::git_provider_manager::GitProviderManagerError;

    #[test]
    fn only_a_404_is_a_missing_file() {
        let error = file_not_found(
            reqwest::StatusCode::NOT_FOUND,
            "owner",
            "repo",
            "stack/shared.yaml",
            Some("main"),
        );
        assert!(matches!(
            &error,
            Some(GitProviderError::FileNotFound { repository, path, git_ref })
                if repository == "owner/repo" && path == "stack/shared.yaml" && git_ref == "main"
        ));
        for status in [
            reqwest::StatusCode::OK,
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::StatusCode::BAD_GATEWAY,
        ] {
            assert!(
                file_not_found(status, "owner", "repo", "a.yaml", None).is_none(),
                "{status}"
            );
        }
    }

    #[test]
    fn the_manager_reports_missing_files_apart_from_provider_failures() {
        let missing = GitProviderManagerError::ProviderError(GitProviderError::FileNotFound {
            repository: "owner/repo".to_string(),
            path: "a.yaml".to_string(),
            git_ref: "HEAD".to_string(),
        });
        assert!(missing.is_file_not_found());
        for failure in [
            GitProviderManagerError::ProviderError(GitProviderError::ApiError(
                "HTTP 500".to_string(),
            )),
            GitProviderManagerError::ProviderError(GitProviderError::RateLimitExceeded),
            GitProviderManagerError::ConnectionNotFound("7".to_string()),
            GitProviderManagerError::RepositoryNotFound("owner/repo".to_string()),
        ] {
            assert!(!failure.is_file_not_found(), "{failure}");
        }
    }
}

#[cfg(test)]
mod limited_body_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A server answering every request with `reply`, raw.
    async fn serve(reply: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let reply = reply.clone();
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let _ = stream.read(&mut request).await;
                    let _ = stream.write_all(&reply).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        format!("http://{address}/file")
    }

    async fn fetch(url: &str) -> reqwest::Response {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap()
    }

    /// A body within the limit is read whole; one past it is refused,
    /// whether its length is announced or only found while streaming it.
    #[tokio::test]
    async fn a_file_past_the_limit_is_refused_before_it_is_read_whole() {
        let limit = 1024;
        let within = vec![b'a'; limit];
        let mut announced =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {limit}\r\n\r\n").into_bytes();
        announced.extend_from_slice(&within);
        let url = serve(announced).await;
        assert_eq!(
            read_body_limited(fetch(&url).await, limit).await.unwrap(),
            within
        );

        let too_long = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            limit + 1,
            "a".repeat(limit + 1)
        );
        let url = serve(too_long.into_bytes()).await;
        let refused = read_body_limited(fetch(&url).await, limit).await;
        assert!(
            matches!(&refused, Err(GitProviderError::ApiError(m)) if m.contains("larger than")),
            "{refused:?}"
        );

        // Chunked: no length up front, so the cap applies while reading.
        let mut chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for _ in 0..4 {
            chunked.extend_from_slice(format!("{:x}\r\n", limit / 2).as_bytes());
            chunked.extend_from_slice(&vec![b'a'; limit / 2]);
            chunked.extend_from_slice(b"\r\n");
        }
        chunked.extend_from_slice(b"0\r\n\r\n");
        let url = serve(chunked).await;
        let refused = read_body_limited(fetch(&url).await, limit).await;
        assert!(
            matches!(&refused, Err(GitProviderError::ApiError(m)) if m.contains("larger than")),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn json_is_parsed_from_a_body_within_the_limit() {
        let body = r#"{"content":"aGk="}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let url = serve(reply.into_bytes()).await;
        let parsed: serde_json::Value = read_json_limited(fetch(&url).await, 1024).await.unwrap();
        assert_eq!(parsed["content"], "aGk=");
    }
}

#[cfg(test)]
mod branch_list_tests {
    use super::{Branch, BranchList, GitProviderError};

    fn branch(name: &str) -> Branch {
        Branch {
            name: name.to_string(),
            commit_sha: "a".repeat(40),
            protected: false,
        }
    }

    #[test]
    fn a_complete_list_answers_both_ways() {
        let found = BranchList::complete(vec![branch("main"), branch("topic")])
            .find_branch("github", "temps/example", "topic")
            .expect("a complete list can answer")
            .expect("the branch is in it");
        assert_eq!(found.name, "topic");

        let missing = BranchList::complete(vec![branch("main")])
            .find_branch("github", "temps/example", "gone")
            .expect("a complete list can answer");
        assert!(
            missing.is_none(),
            "a name absent from a complete list does not exist"
        );
    }

    #[test]
    fn a_truncated_list_refuses_to_call_an_unread_branch_missing() {
        let found = BranchList::truncated(vec![branch("main")])
            .find_branch("github", "temps/example", "main")
            .expect("a name present in the prefix is still an answer")
            .expect("the branch is in it");
        assert_eq!(found.name, "main");

        let error = BranchList::truncated(vec![branch("main"), branch("topic")])
            .find_branch("github", "temps/example", "release/2026-01")
            .expect_err("a capped list cannot rule a branch out");

        match error {
            GitProviderError::BranchLookupUnavailable {
                provider,
                repository,
                branch,
                listed,
            } => {
                assert_eq!(provider, "github");
                assert_eq!(repository, "temps/example");
                assert_eq!(branch, "release/2026-01");
                assert_eq!(listed, 2);
            }
            other => panic!("expected an unverifiable lookup, got {other}"),
        }
    }
}
