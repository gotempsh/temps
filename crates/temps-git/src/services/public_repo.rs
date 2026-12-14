// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Public repository service for accessing public repositories without authentication
//!
//! This module provides a generic interface for fetching data from public repositories
//! across different Git providers (GitHub, GitLab, etc.) without requiring authentication.

use crate::services::git_provider::FileContent;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use temps_presets::stored_preset::StoredPresetExt;
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Memory bound on one public branch listing. A repository with more branches
/// than this yields a truncated [`PublicBranchList`], never a list that looks
/// exhaustive.
const MAX_PUBLIC_BRANCHES: usize = 1_000;

/// Errors that can occur when accessing public repositories
#[derive(Error, Debug)]
pub enum PublicRepoError {
    #[error("Repository not found: {context}")]
    NotFound { context: String },

    #[error("Repository is not public: {repository}")]
    RepositoryNotPublic { repository: String },

    #[error("Rate limit exceeded")]
    RateLimitExceeded,

    #[error(
        "Permission denied while trying to {operation}. Required permission: {required_permission}"
    )]
    PermissionDenied {
        operation: String,
        required_permission: String,
    },

    #[error("API error: {0}")]
    ApiError(String),

    #[error("Branch not found: {branch}")]
    BranchNotFound { branch: String },

    /// The provider cannot answer "does branch X exist?" exactly, and the
    /// branch list it can produce was cut short by its safety cap, so the
    /// branch is neither confirmed nor ruled out. Never report this as a
    /// missing branch: it is an unverifiable lookup, not a negative answer.
    #[error("Branch '{branch}' of repository '{repository}' could not be verified: it is absent from a branch list capped at {listed} branches, and this provider offers no single-branch lookup")]
    BranchLookupUnavailable {
        repository: String,
        branch: String,
        listed: usize,
    },

    /// `subject` is the provider's name, or a sentence saying what it cannot do.
    #[error("Provider not supported: {subject}")]
    ProviderNotSupported { subject: String },

    #[error("Internal error: {0}")]
    Internal(String),

    #[error("Provider response for {context} exceeded the {limit_bytes}-byte safety limit")]
    ResponseTooLarge { context: String, limit_bytes: usize },
}

/// Information about a public repository
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicRepoInfo {
    pub owner: String,
    pub name: String,
    pub full_name: String,
    pub description: Option<String>,
    pub default_branch: String,
    pub language: Option<String>,
    pub stars: i32,
    pub forks: i32,
    /// Whether an authenticated provider reported that this repository is
    /// private. Credential-backed public routes must reject these repositories
    /// before their data can enter shared public caches.
    pub is_private: bool,
}

/// Branch information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicBranch {
    pub name: String,
    pub commit_sha: String,
    pub protected: bool,
}

/// Branches as a provider returned them, plus whether its safety cap stopped
/// the walk before the repository ran out of branches.
///
/// The public counterpart of [`crate::services::git_provider::BranchList`],
/// and the same rule holds: a branch absent from a truncated list is not a
/// branch that does not exist. Use [`PublicRepoProvider::get_branch`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicBranchList {
    pub branches: Vec<PublicBranch>,
    /// `true` when the cap cut the list short.
    pub truncated: bool,
}

impl PublicBranchList {
    /// Every branch the repository has.
    pub fn complete(branches: Vec<PublicBranch>) -> Self {
        Self {
            branches,
            truncated: false,
        }
    }

    /// Branches up to a provider's safety cap, with more left unread.
    pub fn truncated(branches: Vec<PublicBranch>) -> Self {
        Self {
            branches,
            truncated: true,
        }
    }
}

/// What a user-supplied ref name turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicRefKind {
    Branch,
    Tag,
    Commit,
}

impl PublicRefKind {
    /// Lowercase noun for logs and error messages.
    pub fn as_str(self) -> &'static str {
        match self {
            PublicRefKind::Branch => "branch",
            PublicRefKind::Tag => "tag",
            PublicRefKind::Commit => "commit",
        }
    }
}

/// A branch, tag or commit of a public repository resolved to the commit it
/// points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPublicRef {
    pub kind: PublicRefKind,
    /// The ref as looked up: the branch or tag name, or the SHA as given.
    pub name: String,
    /// Full object id of the commit the ref points at. A tag is peeled, so an
    /// annotated tag yields its commit, never the tag object.
    pub commit_sha: String,
}

/// Whether `reference` can be an abbreviated or full commit id: 7 to 40
/// hexadecimal characters (the abbreviation floor Git itself uses).
pub fn looks_like_commit_sha(reference: &str) -> bool {
    (7..=40).contains(&reference.len()) && reference.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Splits `refs/heads/x` and `refs/tags/x` into the kind they pin and the
/// bare name; any other ref is returned untouched with no kind pinned.
fn split_qualified_ref(reference: &str) -> (Option<PublicRefKind>, &str) {
    if let Some(name) = reference.strip_prefix("refs/heads/") {
        (Some(PublicRefKind::Branch), name)
    } else if let Some(name) = reference.strip_prefix("refs/tags/") {
        (Some(PublicRefKind::Tag), name)
    } else {
        (None, reference)
    }
}

/// Detected preset information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedPreset {
    pub path: String,
    pub preset: String,
    pub preset_label: String,
    pub exposed_port: Option<i32>,
    pub icon_url: Option<String>,
    pub project_type: String,
    pub compose_files: Option<Vec<String>>,
    /// Repository-root-relative path to the Dockerfile, when it does not
    /// live directly under `{path}/Dockerfile`. See
    /// [`temps_presets::DetectedPreset::dockerfile_path`] for the full
    /// explanation.
    pub dockerfile_path: Option<String>,
}

/// Trait for public repository providers
#[async_trait]
pub trait PublicRepoProvider: Send + Sync {
    /// Get the provider name (e.g., "github", "gitlab")
    fn provider_name(&self) -> &'static str;

    /// Get repository information
    async fn get_repository(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<PublicRepoInfo, PublicRepoError>;

    /// List branches for a repository, up to the provider's safety cap.
    ///
    /// The result says whether that cap cut the list short, because a capped
    /// list is not evidence that a branch missing from it does not exist.
    async fn list_branches(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<PublicBranchList, PublicRepoError>;

    /// Look up one branch by name; `Ok(None)` when the repository has no
    /// such branch. Providers answer this with a single request, so it works
    /// for repositories with thousands of branches, where
    /// [`Self::list_branches`] stops at its safety cap and would report an
    /// existing branch as missing.
    ///
    /// The default implementation scans that list and refuses to answer from
    /// a truncated one, rather than turning "unread" into "absent".
    async fn get_branch(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
    ) -> Result<Option<PublicBranch>, PublicRepoError> {
        let listed = self.list_branches(owner, repo).await?;
        if let Some(found) = listed
            .branches
            .iter()
            .find(|candidate| candidate.name == branch)
        {
            return Ok(Some(found.clone()));
        }
        if listed.truncated {
            return Err(PublicRepoError::BranchLookupUnavailable {
                repository: format!("{owner}/{repo}"),
                branch: branch.to_string(),
                listed: listed.branches.len(),
            });
        }
        Ok(None)
    }

    /// The commit a tag points at, with annotated tags peeled; `Ok(None)`
    /// when the repository has no such tag.
    async fn get_tag_commit(
        &self,
        _owner: &str,
        _repo: &str,
        _tag: &str,
    ) -> Result<Option<String>, PublicRepoError> {
        Err(PublicRepoError::ProviderNotSupported {
            subject: format!(
                "{} public repositories cannot look up tags",
                self.provider_name()
            ),
        })
    }

    /// The full object id of a commit given its full or abbreviated id;
    /// `Ok(None)` when the repository has no such commit.
    async fn get_commit_sha(
        &self,
        _owner: &str,
        _repo: &str,
        _sha: &str,
    ) -> Result<Option<String>, PublicRepoError> {
        Err(PublicRepoError::ProviderNotSupported {
            subject: format!(
                "{} public repositories cannot look up commits",
                self.provider_name()
            ),
        })
    }

    /// Resolve a branch, tag or commit to the commit it points at.
    ///
    /// Order is branch, then tag, then (for a 7 to 40 character hexadecimal
    /// string) commit, the same order Git itself prefers, so a branch always
    /// wins over a tag or abbreviated id of the same spelling. `refs/heads/x`
    /// and `refs/tags/x` pin the kind. `Ok(None)` means the repository has no
    /// such ref; provider failures (rate limit, outage) are errors, never
    /// "missing".
    async fn resolve_ref(
        &self,
        owner: &str,
        repo: &str,
        reference: &str,
    ) -> Result<Option<ResolvedPublicRef>, PublicRepoError> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Ok(None);
        }
        let (pinned, name) = split_qualified_ref(reference);
        let resolved = |kind: PublicRefKind, commit_sha: String| {
            Some(ResolvedPublicRef {
                kind,
                name: name.to_string(),
                commit_sha,
            })
        };

        if pinned.is_none_or(|kind| kind == PublicRefKind::Branch) {
            if let Some(branch) = self.get_branch(owner, repo, name).await? {
                return Ok(resolved(PublicRefKind::Branch, branch.commit_sha));
            }
        }
        if pinned.is_none_or(|kind| kind == PublicRefKind::Tag) {
            if let Some(sha) = self.get_tag_commit(owner, repo, name).await? {
                return Ok(resolved(PublicRefKind::Tag, sha));
            }
        }
        if pinned.is_none() && looks_like_commit_sha(name) {
            if let Some(sha) = self.get_commit_sha(owner, repo, name).await? {
                return Ok(resolved(PublicRefKind::Commit, sha));
            }
        }
        Ok(None)
    }

    /// Get the file tree for preset detection
    async fn get_file_tree(
        &self,
        owner: &str,
        repo: &str,
        reference: &str,
    ) -> Result<Vec<String>, PublicRepoError>;

    /// Get the raw content of a single file (e.g. a `.env.example` path
    /// found via [`Self::get_file_tree`]).
    async fn get_file_content(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        reference: &str,
    ) -> Result<FileContent, PublicRepoError>;

    /// List one directory level at `path` (`""` is the root) at `reference`.
    ///
    /// Used to check a configured root directory before it is saved. Providers
    /// without an implementation answer `ProviderNotSupported`, which callers
    /// treat as "cannot verify", never as "missing".
    async fn list_directory(
        &self,
        _owner: &str,
        _repo: &str,
        _path: &str,
        _reference: &str,
    ) -> Result<Vec<crate::services::repository_directory::DirectoryListingEntry>, PublicRepoError>
    {
        Err(PublicRepoError::ProviderNotSupported {
            subject: format!(
                "{} public repositories cannot list directories",
                self.provider_name()
            ),
        })
    }
}

/// Check that `directory` exists in a public repository at `reference`,
/// bounded by `REPOSITORY_DIRECTORY_CHECK_TIMEOUT`. Never fails; see
/// [`crate::services::repository_directory`] for when it refuses.
pub async fn check_public_repository_directory(
    provider: &dyn PublicRepoProvider,
    owner: &str,
    repo: &str,
    reference: &str,
    directory: &str,
) -> crate::services::repository_directory::RepositoryDirectoryCheck {
    use crate::services::repository_directory::{
        check_repository_directory, RepositoryDirectoryCheck, REPOSITORY_DIRECTORY_CHECK_TIMEOUT,
    };
    let walk = check_repository_directory(directory, |path| async move {
        provider.list_directory(owner, repo, &path, reference).await
    });
    match tokio::time::timeout(REPOSITORY_DIRECTORY_CHECK_TIMEOUT, walk).await {
        Ok(check) => check,
        Err(_) => RepositoryDirectoryCheck::Unverified {
            reason: format!(
                "listing public repository {owner}/{repo} at '{reference}' did not finish \
                 within {}s",
                REPOSITORY_DIRECTORY_CHECK_TIMEOUT.as_secs()
            ),
        },
    }
}

/// GitHub public repository provider
pub struct GitHubPublicProvider {
    client: reqwest::Client,
    api_url: String,
    /// Optional auth token to avoid rate limits. Callers must only provide a
    /// credential owned by the authenticated request user.
    token: Option<String>,
}

fn github_rate_limit_remaining(response: &reqwest::Response) -> Option<u64> {
    response
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

fn ensure_repository_is_public(
    is_public: bool,
    owner: &str,
    repo: &str,
) -> Result<(), PublicRepoError> {
    if is_public {
        Ok(())
    } else {
        Err(PublicRepoError::RepositoryNotPublic {
            repository: format!("{}/{}", owner, repo),
        })
    }
}

/// Validate a GitHub rename redirect target and return it normalised.
///
/// `original` is the GET request that was answered with the redirect, always
/// `{api}/repos/{owner}/{repo}[/{rest}][?{query}]`. GitHub redirects a renamed
/// repository to the same call on its numeric id, so the target must be
/// exactly `{api}/repositories/{digits}[/{rest}][?{query}]` with the very
/// same `rest` and query as the original request. Nothing is inferred from
/// the redirect itself: no new segment, query, fragment or userinfo can be
/// introduced, and the encoded or dot segments of `rest` were the caller's own.
///
/// The target is parsed with the `url` crate (which resolves encoded dot
/// segments and lowercases the host) and its scheme, host and port must equal
/// the configured API URL.
fn checked_rename_target(api_url: &str, original: &url::Url, location: &str) -> Option<String> {
    let api = url::Url::parse(api_url).ok()?;
    let target = url::Url::parse(location).ok()?;
    let same_origin = |url: &url::Url| {
        url.scheme() == api.scheme()
            && url.host_str() == api.host_str()
            && url.port_or_known_default() == api.port_or_known_default()
    };
    if !same_origin(original)
        || !same_origin(&target)
        || !target.username().is_empty()
        || target.password().is_some()
        || target.fragment().is_some()
        || target.query() != original.query()
    {
        return None;
    }
    // `/repos/{owner}/{repo}` and whatever the request asked for after it.
    let mut original_parts = original.path().strip_prefix("/repos/")?.splitn(3, '/');
    let (_owner, _repo) = (original_parts.next()?, original_parts.next()?);
    let rest = original_parts.next().map(|rest| format!("/{rest}"));
    let id_and_rest = target.path().strip_prefix("/repositories/")?;
    let (id, target_rest) = match id_and_rest.split_once('/') {
        Some((id, rest)) => (id, Some(format!("/{rest}"))),
        None => (id_and_rest, None),
    };
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) || target_rest != rest {
        return None;
    }
    Some(target.to_string())
}

impl GitHubPublicProvider {
    pub fn new() -> Result<Self, PublicRepoError> {
        let client = reqwest::Client::builder()
            .user_agent("Temps-Engine/1.0")
            .timeout(std::time::Duration::from_secs(30))
            // GitHub API URLs are known-safe origins, but never follow
            // redirects: a compromised or SSRF-susceptible redirect target
            // could reach internal services (GitHub tokens sent via auth header
            // would follow the redirect too).
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                PublicRepoError::Internal(format!(
                    "Failed to create HTTP client for the GitHub public API: {error}"
                ))
            })?;

        Ok(Self {
            client,
            api_url: "https://api.github.com".to_string(),
            token: None,
        })
    }

    /// Create a provider with an authentication token (increases rate limit from 60 to 5000/hr)
    pub fn with_token(token: String) -> Result<Self, PublicRepoError> {
        let client = reqwest::Client::builder()
            .user_agent("Temps-Engine/1.0")
            .timeout(std::time::Duration::from_secs(30))
            // Same redirect guard as `new()`: the auth token follows the
            // request; never allow a redirect to carry it to a third party.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                PublicRepoError::Internal(format!(
                    "Failed to create HTTP client for the GitHub public API: {error}"
                ))
            })?;

        Ok(Self {
            client,
            api_url: "https://api.github.com".to_string(),
            token: Some(token),
        })
    }

    #[cfg(test)]
    fn with_token_and_api_url(token: String, api_url: String) -> Self {
        let mut provider = Self::with_token(token).expect("build test GitHub provider");
        provider.api_url = api_url;
        provider
    }

    /// Apply auth header if token is available
    fn auth_request(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(ref token) = self.token {
            req.header("Authorization", format!("token {}", token))
        } else {
            req
        }
    }

    /// The `Location` of a GitHub rename redirect worth following: a 301 or
    /// 308 whose target passes [`checked_rename_target`] for the `original`
    /// request. Anything else is not followed, so the auth header stays
    /// confined to the API host.
    ///
    /// This is the first of two layers of token confinement: the target must
    /// be exactly `/repositories/<id>` (plus the original remainder and query)
    /// on the API origin. The second layer is [`Self::redirect_hop_request`],
    /// which re-attaches the token only on an identical scheme, host and port.
    fn rename_redirect_target(
        &self,
        original: &url::Url,
        response: &reqwest::Response,
    ) -> Option<String> {
        if !matches!(
            response.status(),
            reqwest::StatusCode::MOVED_PERMANENTLY | reqwest::StatusCode::PERMANENT_REDIRECT
        ) {
            return None;
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)?
            .to_str()
            .ok()?;
        checked_rename_target(&self.api_url, original, location)
    }

    /// The request for the single rename-redirect hop: the original request's
    /// headers (so `Accept: application/vnd.github.sha` survives) on the
    /// validated `target`. The original `Authorization` is dropped and the
    /// configured token is attached only when `target` is on the API origin
    /// ([`checked_rename_target`] already guarantees it; this keeps the
    /// credential from ever leaving that host even if the check is loosened).
    ///
    /// This is the second of two layers of token confinement; the first is the
    /// exact `/repositories/<id>` target on the API origin chosen by
    /// [`Self::rename_redirect_target`].
    fn redirect_hop_request(
        &self,
        target: String,
        mut headers: reqwest::header::HeaderMap,
    ) -> reqwest::RequestBuilder {
        headers.remove(reqwest::header::AUTHORIZATION);
        let request = self.client.get(&target).headers(headers);
        let same_host = url::Url::parse(&target)
            .ok()
            .zip(url::Url::parse(&self.api_url).ok())
            .is_some_and(|(target, api)| {
                target.scheme() == api.scheme()
                    && target.host_str() == api.host_str()
                    && target.port_or_known_default() == api.port_or_known_default()
            });
        if same_host {
            self.auth_request(request)
        } else {
            request
        }
    }

    /// Send an HTTP request with retry logic for transient failures.
    ///
    /// Renamed repositories: every lookup of this provider (repository,
    /// branch, tag, commit, tree, file, directory) goes through here and
    /// follows the rename redirect on its own, with its original headers. The
    /// stored `owner/name` therefore keeps working for each later call without
    /// carrying the canonical identity from the first redirect into the next
    /// request: the callers (branch handler, public pipeline) hold only the
    /// stored name, and rewriting it per call would add a second source of
    /// truth that can go stale. Persisting the new name is a separate,
    /// user-visible change to the project and is deliberately not done here.
    async fn send_with_retry<F>(
        &self,
        mut build_request: F,
    ) -> Result<reqwest::Response, PublicRepoError>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        temps_core::retry::RetryConfig::new(3)
            .with_base_delay(std::time::Duration::from_secs(1))
            .with_max_delay(std::time::Duration::from_secs(10))
            .retry(|| {
                let request = self.auth_request(build_request());
                async move {
                    // Only a plain GET can be answered by a rename redirect.
                    let original = request
                        .try_clone()
                        .and_then(|request| request.build().ok())
                        .filter(|built| built.method() == reqwest::Method::GET)
                        .map(|built| (built.url().clone(), built.headers().clone()));
                    let mut response = request.send().await.map_err(Self::map_error)?;

                    // GitHub answers a renamed or transferred repository with
                    // a 301/308 to `/repositories/{id}` on the same API host.
                    // Follow that single hop; any other redirect target is
                    // refused (see the client's redirect policy).
                    if let Some((target, headers)) =
                        original.as_ref().and_then(|(original, headers)| {
                            self.rename_redirect_target(original, &response)
                                .map(|target| (target, headers.clone()))
                        })
                    {
                        response = self
                            .redirect_hop_request(target, headers)
                            .send()
                            .await
                            .map_err(Self::map_error)?;
                    }

                    let status = response.status();
                    if status.is_server_error() {
                        let error_text = response.text().await.unwrap_or_default();
                        return Err(PublicRepoError::ApiError(format!(
                            "HTTP {}: {}",
                            status, error_text
                        )));
                    }

                    Ok(response)
                }
            })
            .await
    }

    fn map_error(e: reqwest::Error) -> PublicRepoError {
        let error_str = e.to_string();
        if error_str.contains("404") {
            PublicRepoError::NotFound { context: error_str }
        } else if error_str.contains("403") || error_str.contains("rate limit") {
            PublicRepoError::RateLimitExceeded
        } else {
            PublicRepoError::ApiError(error_str)
        }
    }

    fn check_response_status(
        status: reqwest::StatusCode,
        rate_limit_remaining: Option<u64>,
        authenticated: bool,
        context: &str,
    ) -> Result<(), PublicRepoError> {
        match status.as_u16() {
            200..=299 => Ok(()),
            404 => Err(PublicRepoError::NotFound {
                context: context.to_string(),
            }),
            429 => Err(PublicRepoError::RateLimitExceeded),
            403 if rate_limit_remaining == Some(0) => Err(PublicRepoError::RateLimitExceeded),
            403 => Err(PublicRepoError::PermissionDenied {
                operation: context.to_string(),
                required_permission: if authenticated {
                    "Contents: read and access to the target repository".to_string()
                } else {
                    "authenticate with a token that has Contents: read and access to the target repository"
                        .to_string()
                },
            }),
            _ => Err(PublicRepoError::ApiError(format!(
                "{}: HTTP {}",
                context, status
            ))),
        }
    }

    async fn validate_response(
        response: reqwest::Response,
        authenticated: bool,
        context: &str,
    ) -> Result<reqwest::Response, PublicRepoError> {
        let status = response.status();
        let remaining = github_rate_limit_remaining(&response);
        if status == reqwest::StatusCode::FORBIDDEN && remaining != Some(0) {
            let retry_after = response
                .headers()
                .contains_key(reqwest::header::RETRY_AFTER);
            let message = response.text().await.unwrap_or_default();
            if retry_after || message.to_ascii_lowercase().contains("rate limit") {
                return Err(PublicRepoError::RateLimitExceeded);
            }
            return Err(PublicRepoError::PermissionDenied {
                operation: context.to_string(),
                required_permission: if authenticated {
                    "Contents: read and access to the target repository".to_string()
                } else {
                    "authenticate with a token that has Contents: read and access to the target repository".to_string()
                },
            });
        }
        Self::check_response_status(status, remaining, authenticated, context)?;
        Ok(response)
    }
}

impl GitHubPublicProvider {
    /// The commit `reference` (a branch, tag, or full or abbreviated commit
    /// id; slashes allowed) points at, in one request: the `sha` media type
    /// answers with the bare object id, peels annotated tags, and expands
    /// abbreviated ids. `Ok(None)` for a reference GitHub cannot resolve (404,
    /// or 422 for an id it has no commit for).
    async fn commit_sha_for(
        &self,
        owner: &str,
        repo: &str,
        reference: &str,
    ) -> Result<Option<String>, PublicRepoError> {
        let encoded_reference = reference
            .split('/')
            .map(|segment| urlencoding::encode(segment).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let url = format!(
            "{}/repos/{}/{}/commits/{}",
            self.api_url,
            urlencoding::encode(owner),
            urlencoding::encode(repo),
            encoded_reference
        );
        let response = self
            .send_with_retry(|| {
                self.client
                    .get(&url)
                    .header(reqwest::header::ACCEPT, "application/vnd.github.sha")
            })
            .await?;
        if matches!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::UNPROCESSABLE_ENTITY
        ) {
            return Ok(None);
        }
        let response = Self::validate_response(
            response,
            self.token.is_some(),
            &format!("resolve {} in {}/{}", reference, owner, repo),
        )
        .await?;
        let sha = response
            .text()
            .await
            .map_err(|e| {
                PublicRepoError::ApiError(format!(
                    "Failed to read the commit of {} in {}/{}: {}",
                    reference, owner, repo, e
                ))
            })?
            .trim()
            .to_string();
        if sha.len() < 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(PublicRepoError::ApiError(format!(
                "GitHub answered '{}' for the commit of {} in {}/{}, which is not an object id",
                sha.chars().take(64).collect::<String>(),
                reference,
                owner,
                repo
            )));
        }
        Ok(Some(sha))
    }
}

#[async_trait]
impl PublicRepoProvider for GitHubPublicProvider {
    fn provider_name(&self) -> &'static str {
        "github"
    }

    async fn get_repository(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<PublicRepoInfo, PublicRepoError> {
        let url = format!(
            "{}/repos/{}/{}",
            self.api_url,
            urlencoding::encode(owner),
            urlencoding::encode(repo)
        );

        let response = Self::validate_response(
            self.send_with_retry(|| self.client.get(&url)).await?,
            self.token.is_some(),
            &format!("read repository {}/{}", owner, repo),
        )
        .await?;

        #[derive(Deserialize)]
        struct GitHubRepo {
            name: String,
            full_name: String,
            description: Option<String>,
            default_branch: Option<String>,
            language: Option<serde_json::Value>,
            stargazers_count: Option<u32>,
            forks_count: Option<u32>,
            owner: Option<GitHubOwner>,
            #[serde(default)]
            private: bool,
        }

        #[derive(Deserialize)]
        struct GitHubOwner {
            login: String,
        }

        let repo_data: GitHubRepo = response
            .json()
            .await
            .map_err(|e| PublicRepoError::ApiError(format!("Failed to parse response: {}", e)))?;

        ensure_repository_is_public(!repo_data.private, owner, repo)?;

        Ok(PublicRepoInfo {
            owner: repo_data
                .owner
                .map(|o| o.login)
                .unwrap_or_else(|| owner.to_string()),
            name: repo_data.name,
            full_name: repo_data.full_name,
            description: repo_data.description,
            default_branch: repo_data
                .default_branch
                .unwrap_or_else(|| "main".to_string()),
            language: repo_data
                .language
                .and_then(|v| v.as_str().map(|s| s.to_string())),
            stars: repo_data.stargazers_count.unwrap_or(0) as i32,
            forks: repo_data.forks_count.unwrap_or(0) as i32,
            is_private: repo_data.private,
        })
    }

    async fn list_branches(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<PublicBranchList, PublicRepoError> {
        #[derive(Deserialize)]
        struct GitHubBranch {
            name: String,
            commit: GitHubCommit,
            protected: bool,
        }

        #[derive(Deserialize)]
        struct GitHubCommit {
            sha: String,
        }

        let mut all_branches = Vec::new();
        let mut page = 1u32;
        let per_page = 100;

        loop {
            let url = format!(
                "{}/repos/{}/{}/branches?per_page={}&page={}",
                self.api_url,
                urlencoding::encode(owner),
                urlencoding::encode(repo),
                per_page,
                page
            );

            let response = Self::validate_response(
                self.send_with_retry(|| self.client.get(&url)).await?,
                self.token.is_some(),
                &format!("list branches for {}/{}", owner, repo),
            )
            .await?;

            let branches: Vec<GitHubBranch> = response.json().await.map_err(|e| {
                PublicRepoError::ApiError(format!("Failed to parse branches: {}", e))
            })?;

            let count = branches.len();
            // Keep the cap a real memory bound whatever the page size the
            // provider actually answers with.
            let remaining = MAX_PUBLIC_BRANCHES.saturating_sub(all_branches.len());
            let dropped_by_cap = count > remaining;
            all_branches.extend(branches.into_iter().take(remaining).map(|b| PublicBranch {
                name: b.name,
                commit_sha: b.commit.sha,
                protected: b.protected,
            }));

            // The cap dropped part of this page, so the repository certainly
            // has branches this listing never saw.
            if dropped_by_cap {
                return Ok(PublicBranchList::truncated(all_branches));
            }
            // Fewer results than requested means this was the last page, so
            // the list is complete.
            if count < per_page {
                break;
            }
            // A full page with no budget left: more may follow, and saying so
            // costs one exact lookup where claiming completeness would cost a
            // false "branch not found".
            if all_branches.len() >= MAX_PUBLIC_BRANCHES {
                return Ok(PublicBranchList::truncated(all_branches));
            }
            page += 1;
        }

        Ok(PublicBranchList::complete(all_branches))
    }

    async fn get_branch(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
    ) -> Result<Option<PublicBranch>, PublicRepoError> {
        #[derive(Deserialize)]
        struct GitHubBranch {
            name: String,
            commit: GitHubCommit,
            protected: bool,
        }

        #[derive(Deserialize)]
        struct GitHubCommit {
            sha: String,
        }

        let url = format!(
            "{}/repos/{}/{}/branches/{}",
            self.api_url,
            urlencoding::encode(owner),
            urlencoding::encode(repo),
            urlencoding::encode(branch)
        );
        let response = self.send_with_retry(|| self.client.get(&url)).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = Self::validate_response(
            response,
            self.token.is_some(),
            &format!("get branch {} of {}/{}", branch, owner, repo),
        )
        .await?;
        let b: GitHubBranch = response
            .json()
            .await
            .map_err(|e| PublicRepoError::ApiError(format!("Failed to parse branch: {}", e)))?;
        Ok(Some(PublicBranch {
            name: b.name,
            commit_sha: b.commit.sha,
            protected: b.protected,
        }))
    }

    async fn get_tag_commit(
        &self,
        owner: &str,
        repo: &str,
        tag: &str,
    ) -> Result<Option<String>, PublicRepoError> {
        // `refs/tags/` pins the lookup to tags, so a branch of the same name
        // can never answer for it.
        let qualified = format!("refs/tags/{tag}");
        self.commit_sha_for(owner, repo, &qualified).await
    }

    async fn get_commit_sha(
        &self,
        owner: &str,
        repo: &str,
        sha: &str,
    ) -> Result<Option<String>, PublicRepoError> {
        let full = self.commit_sha_for(owner, repo, sha).await?;
        // The commits endpoint also answers for branch and tag names; only an
        // id that really starts with what was asked for is a commit lookup.
        Ok(full.filter(|full| {
            full.to_ascii_lowercase()
                .starts_with(&sha.to_ascii_lowercase())
        }))
    }

    async fn get_file_tree(
        &self,
        owner: &str,
        repo: &str,
        reference: &str,
    ) -> Result<Vec<String>, PublicRepoError> {
        let url = format!(
            "{}/repos/{}/{}/git/trees/{}?recursive=1",
            self.api_url,
            urlencoding::encode(owner),
            urlencoding::encode(repo),
            urlencoding::encode(reference)
        );

        let response = Self::validate_response(
            self.send_with_retry(|| self.client.get(&url)).await?,
            self.token.is_some(),
            &format!("read the file tree for {}/{} at {}", owner, repo, reference),
        )
        .await?;

        #[derive(Deserialize)]
        struct TreeResponse {
            tree: Vec<TreeEntry>,
        }

        #[derive(Deserialize)]
        struct TreeEntry {
            path: String,
            #[serde(rename = "type")]
            entry_type: String,
        }

        let tree_response: TreeResponse = response
            .json()
            .await
            .map_err(|e| PublicRepoError::ApiError(format!("Failed to parse tree: {}", e)))?;

        // Filter only files (blobs)
        Ok(tree_response
            .tree
            .into_iter()
            .filter(|entry| entry.entry_type == "blob")
            .map(|entry| entry.path)
            .collect())
    }

    async fn get_file_content(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        reference: &str,
    ) -> Result<FileContent, PublicRepoError> {
        // Percent-encode each path segment individually so the `/` separators
        // are preserved (mirrors the authenticated GitHubProvider impl).
        let encoded_path = path
            .split('/')
            .map(|segment| urlencoding::encode(segment).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let url = format!(
            "{}/repos/{}/{}/contents/{}?ref={}",
            self.api_url,
            urlencoding::encode(owner),
            urlencoding::encode(repo),
            encoded_path,
            urlencoding::encode(reference)
        );

        let response = Self::validate_response(
            self.send_with_retry(|| self.client.get(&url)).await?,
            self.token.is_some(),
            &format!("read file {} in {}/{} at {}", path, owner, repo, reference),
        )
        .await?;

        #[derive(Deserialize)]
        struct GitHubFile {
            path: String,
            content: String,
            encoding: String,
        }

        let file: GitHubFile = response.json().await.map_err(|e| {
            PublicRepoError::ApiError(format!("Failed to parse file content: {}", e))
        })?;

        Ok(FileContent {
            path: file.path,
            content: file.content,
            encoding: file.encoding,
        })
    }

    async fn list_directory(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        reference: &str,
    ) -> Result<Vec<crate::services::repository_directory::DirectoryListingEntry>, PublicRepoError>
    {
        let encoded_path = path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(|segment| urlencoding::encode(segment).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let url = format!(
            "{}/repos/{}/{}/contents/{}?ref={}",
            self.api_url,
            owner,
            repo,
            encoded_path,
            urlencoding::encode(reference)
        );
        let display_path = if path.is_empty() { "/" } else { path };
        let response = Self::validate_response(
            self.send_with_retry(|| self.client.get(&url)).await?,
            self.token.is_some(),
            &format!(
                "list directory '{}' in {}/{} at {}",
                display_path, owner, repo, reference
            ),
        )
        .await?;

        // A directory is a JSON array; anything else (a file's object) is not
        // a directory listing.
        #[derive(Deserialize)]
        struct GitHubContentItem {
            name: String,
            #[serde(rename = "type")]
            item_type: String,
        }
        let items: Vec<GitHubContentItem> = response.json().await.map_err(|e| {
            PublicRepoError::ApiError(format!(
                "Failed to parse the listing of '{}' in {}/{} at {}: {}",
                display_path, owner, repo, reference, e
            ))
        })?;
        Ok(items
            .into_iter()
            .map(
                |item| crate::services::repository_directory::DirectoryListingEntry {
                    is_dir: item.item_type == "dir",
                    name: item.name,
                },
            )
            .collect())
    }
}

/// GitLab public repository provider
pub struct GitLabPublicProvider {
    client: reqwest::Client,
    base_url: String,
    custom_egress_limiter: Option<Arc<Semaphore>>,
}

fn custom_gitlab_egress_limiter() -> Arc<Semaphore> {
    static LIMITER: OnceLock<Arc<Semaphore>> = OnceLock::new();
    LIMITER.get_or_init(|| Arc::new(Semaphore::new(16))).clone()
}

impl GitLabPublicProvider {
    const MAX_METADATA_BYTES: usize = 1024 * 1024;
    const MAX_LIST_BYTES: usize = 4 * 1024 * 1024;
    const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
    const MAX_TREE_FILES: usize = 100_000;
    const MAX_TREE_ENTRIES: usize = 100_000;
    const MAX_TREE_PATH_BYTES: usize = 4 * 1024;
    const MAX_TREE_TOTAL_PATH_BYTES: usize = 8 * 1024 * 1024;
    const MAX_TREE_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

    pub fn new() -> Result<Self, PublicRepoError> {
        let client = reqwest::Client::builder()
            .user_agent("Temps-Engine/1.0")
            .timeout(std::time::Duration::from_secs(30))
            // Public repository URLs are user-controlled. Never allow an
            // otherwise safe GitLab origin to redirect requests into an
            // internal network.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                PublicRepoError::Internal(format!(
                    "Failed to create HTTP client for gitlab.com: {error}"
                ))
            })?;

        Ok(Self {
            client,
            base_url: "https://gitlab.com".to_string(),
            custom_egress_limiter: None,
        })
    }

    #[cfg(test)]
    fn with_test_base_url(base_url: String) -> Self {
        let mut provider = Self::new().expect("build test GitLab provider");
        provider.base_url = base_url;
        provider
    }

    /// Build a provider for a validated self-hosted GitLab origin and pin its
    /// hostname to the addresses checked by the caller. Pinning closes the
    /// DNS-rebinding window between validation and the outbound request.
    pub fn with_resolved_base_url(
        base_url: String,
        hostname: &str,
        addresses: &[SocketAddr],
    ) -> Result<Self, PublicRepoError> {
        let client = reqwest::Client::builder()
            .user_agent("Temps-Engine/1.0")
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            // `resolve_to_addrs` only pins direct connections. A system HTTPS
            // proxy would resolve the hostname itself and reopen the DNS-
            // rebinding window, so custom origins must bypass proxy settings.
            .no_proxy()
            .resolve_to_addrs(hostname, addresses)
            .build()
            .map_err(|error| {
                PublicRepoError::Internal(format!(
                    "Failed to create HTTP client for GitLab instance {base_url}: {error}"
                ))
            })?;

        Ok(Self {
            client,
            base_url,
            custom_egress_limiter: Some(custom_gitlab_egress_limiter()),
        })
    }

    /// Send an HTTP request with retry logic for transient failures.
    async fn send_with_retry<F>(
        &self,
        mut build_request: F,
    ) -> Result<reqwest::Response, PublicRepoError>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        temps_core::retry::RetryConfig::new(3)
            .with_base_delay(std::time::Duration::from_secs(1))
            .with_max_delay(std::time::Duration::from_secs(10))
            .retry(|| {
                let request = build_request();
                async move {
                    let response = request.send().await.map_err(Self::map_error)?;

                    let status = response.status();
                    if status.is_server_error() {
                        // Do not buffer or log an attacker-controlled response
                        // body. Status is sufficient to drive the retry.
                        return Err(PublicRepoError::ApiError(format!("HTTP {status}")));
                    }

                    Ok(response)
                }
            })
            .await
    }

    fn map_error(e: reqwest::Error) -> PublicRepoError {
        let error_str = e.to_string();
        if error_str.contains("404") {
            PublicRepoError::NotFound { context: error_str }
        } else if error_str.contains("403")
            || error_str.contains("429")
            || error_str.contains("rate limit")
        {
            PublicRepoError::RateLimitExceeded
        } else {
            PublicRepoError::ApiError(error_str)
        }
    }

    fn check_response_status(
        status: reqwest::StatusCode,
        context: &str,
    ) -> Result<(), PublicRepoError> {
        match status.as_u16() {
            200..=299 => Ok(()),
            404 => Err(PublicRepoError::NotFound {
                context: context.to_string(),
            }),
            403 => Err(PublicRepoError::PermissionDenied {
                operation: context.to_string(),
                required_permission: "read_api and read_repository".to_string(),
            }),
            429 => Err(PublicRepoError::RateLimitExceeded),
            _ => Err(PublicRepoError::ApiError(format!(
                "{}: HTTP {}",
                context, status
            ))),
        }
    }

    fn encode_project_path(owner: &str, repo: &str) -> String {
        urlencoding::encode(&format!("{}/{}", owner, repo)).to_string()
    }

    async fn acquire_custom_egress_permit(
        &self,
    ) -> Result<Option<OwnedSemaphorePermit>, PublicRepoError> {
        match &self.custom_egress_limiter {
            Some(limiter) => limiter
                .clone()
                .acquire_owned()
                .await
                .map(Some)
                .map_err(|error| {
                    PublicRepoError::Internal(format!(
                        "Custom GitLab request limiter is unavailable: {error}"
                    ))
                }),
            None => Ok(None),
        }
    }

    async fn decode_bounded_json<T>(
        response: reqwest::Response,
        limit_bytes: usize,
        context: &str,
    ) -> Result<(T, usize), PublicRepoError>
    where
        T: serde::de::DeserializeOwned,
    {
        if response
            .content_length()
            .is_some_and(|length| length > limit_bytes as u64)
        {
            return Err(PublicRepoError::ResponseTooLarge {
                context: context.to_string(),
                limit_bytes,
            });
        }

        let mut body = Vec::with_capacity(
            response
                .content_length()
                .unwrap_or(0)
                .min(limit_bytes as u64) as usize,
        );
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                PublicRepoError::ApiError(format!(
                    "Failed to read provider response for {context}: {error}"
                ))
            })?;
            if body.len().saturating_add(chunk.len()) > limit_bytes {
                return Err(PublicRepoError::ResponseTooLarge {
                    context: context.to_string(),
                    limit_bytes,
                });
            }
            body.extend_from_slice(&chunk);
        }

        let body_len = body.len();
        serde_json::from_slice(&body)
            .map(|value| (value, body_len))
            .map_err(|error| {
                PublicRepoError::ApiError(format!(
                    "Failed to parse provider response for {context}: {error}"
                ))
            })
    }

    fn append_bounded_tree_paths<I>(
        files: &mut Vec<String>,
        retained_path_bytes: &mut usize,
        paths: I,
        max_files: usize,
        max_path_bytes: usize,
        max_total_path_bytes: usize,
    ) -> Result<(), PublicRepoError>
    where
        I: IntoIterator<Item = String>,
    {
        for path in paths {
            let path_bytes = path.len();
            if path_bytes > max_path_bytes
                || files.len() >= max_files
                || retained_path_bytes.saturating_add(path_bytes) > max_total_path_bytes
            {
                return Err(PublicRepoError::ResponseTooLarge {
                    context: "repository tree paths".to_string(),
                    limit_bytes: max_total_path_bytes,
                });
            }
            *retained_path_bytes += path_bytes;
            files.push(path);
        }
        Ok(())
    }

    fn record_tree_page_budget(
        total_entries: &mut usize,
        total_response_bytes: &mut usize,
        page_entries: usize,
        page_response_bytes: usize,
        max_entries: usize,
        max_response_bytes: usize,
    ) -> Result<(), PublicRepoError> {
        *total_entries = total_entries.saturating_add(page_entries);
        *total_response_bytes = total_response_bytes.saturating_add(page_response_bytes);
        if *total_entries > max_entries || *total_response_bytes > max_response_bytes {
            return Err(PublicRepoError::ResponseTooLarge {
                context: "repository tree operation".to_string(),
                limit_bytes: max_response_bytes,
            });
        }
        Ok(())
    }
}

#[async_trait]
impl PublicRepoProvider for GitLabPublicProvider {
    fn provider_name(&self) -> &'static str {
        "gitlab"
    }

    async fn get_repository(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<PublicRepoInfo, PublicRepoError> {
        let _egress_permit = self.acquire_custom_egress_permit().await?;
        let encoded_path = Self::encode_project_path(owner, repo);
        let url = format!("{}/api/v4/projects/{}", self.base_url, encoded_path);

        let response = self.send_with_retry(|| self.client.get(&url)).await?;

        Self::check_response_status(response.status(), &format!("Repository {}/{}", owner, repo))?;

        #[derive(Deserialize)]
        struct GitLabProject {
            name: String,
            path_with_namespace: String,
            description: Option<String>,
            default_branch: Option<String>,
            star_count: Option<i32>,
            forks_count: Option<i32>,
            namespace: Option<GitLabNamespace>,
            visibility: String,
        }

        #[derive(Deserialize)]
        struct GitLabNamespace {
            path: String,
        }

        let (project, _): (GitLabProject, _) =
            Self::decode_bounded_json(response, Self::MAX_METADATA_BYTES, "repository metadata")
                .await?;

        ensure_repository_is_public(project.visibility == "public", owner, repo)?;

        Ok(PublicRepoInfo {
            owner: project
                .namespace
                .map(|n| n.path)
                .unwrap_or_else(|| owner.to_string()),
            name: project.name,
            full_name: project.path_with_namespace,
            description: project.description,
            default_branch: project.default_branch.unwrap_or_else(|| "main".to_string()),
            language: None, // GitLab doesn't return primary language in basic project info
            stars: project.star_count.unwrap_or(0),
            forks: project.forks_count.unwrap_or(0),
            // GitLab's public provider is intentionally unauthenticated, so a
            // successful response cannot represent a private project.
            is_private: false,
        })
    }

    async fn list_branches(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<PublicBranchList, PublicRepoError> {
        let _egress_permit = self.acquire_custom_egress_permit().await?;
        #[derive(Deserialize)]
        struct GitLabBranch {
            name: String,
            commit: GitLabCommit,
            protected: bool,
        }

        #[derive(Deserialize)]
        struct GitLabCommit {
            id: String,
        }

        let encoded_path = Self::encode_project_path(owner, repo);
        let mut all_branches = Vec::new();
        let mut page = 1u32;
        let per_page = 100;

        loop {
            let url = format!(
                "{}/api/v4/projects/{}/repository/branches?per_page={}&page={}",
                self.base_url, encoded_path, per_page, page
            );

            let response = self.send_with_retry(|| self.client.get(&url)).await?;

            Self::check_response_status(
                response.status(),
                &format!("Branches for {}/{}", owner, repo),
            )?;

            let (branches, _): (Vec<GitLabBranch>, _) =
                Self::decode_bounded_json(response, Self::MAX_LIST_BYTES, "repository branches")
                    .await?;

            let count = branches.len();
            // Keep the cap a real memory bound whatever the page size the
            // provider actually answers with.
            let remaining = MAX_PUBLIC_BRANCHES.saturating_sub(all_branches.len());
            let dropped_by_cap = count > remaining;
            all_branches.extend(branches.into_iter().take(remaining).map(|b| PublicBranch {
                name: b.name,
                commit_sha: b.commit.id,
                protected: b.protected,
            }));

            // The cap dropped part of this page, so the repository certainly
            // has branches this listing never saw.
            if dropped_by_cap {
                return Ok(PublicBranchList::truncated(all_branches));
            }
            // Fewer results than requested means this was the last page, so
            // the list is complete.
            if count < per_page {
                break;
            }
            // A full page with no budget left: more may follow, and saying so
            // costs one exact lookup where claiming completeness would cost a
            // false "branch not found".
            if all_branches.len() >= MAX_PUBLIC_BRANCHES {
                return Ok(PublicBranchList::truncated(all_branches));
            }
            page += 1;
        }

        Ok(PublicBranchList::complete(all_branches))
    }

    async fn get_branch(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
    ) -> Result<Option<PublicBranch>, PublicRepoError> {
        let _egress_permit = self.acquire_custom_egress_permit().await?;
        #[derive(Deserialize)]
        struct GitLabBranch {
            name: String,
            commit: GitLabCommit,
            protected: bool,
        }

        #[derive(Deserialize)]
        struct GitLabCommit {
            id: String,
        }

        let url = format!(
            "{}/api/v4/projects/{}/repository/branches/{}",
            self.base_url,
            Self::encode_project_path(owner, repo),
            urlencoding::encode(branch)
        );
        let response = self.send_with_retry(|| self.client.get(&url)).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Self::check_response_status(
            response.status(),
            &format!("Branch {} of {}/{}", branch, owner, repo),
        )?;
        let (b, _): (GitLabBranch, _) =
            Self::decode_bounded_json(response, Self::MAX_LIST_BYTES, "repository branch").await?;
        Ok(Some(PublicBranch {
            name: b.name,
            commit_sha: b.commit.id,
            protected: b.protected,
        }))
    }

    async fn get_tag_commit(
        &self,
        owner: &str,
        repo: &str,
        tag: &str,
    ) -> Result<Option<String>, PublicRepoError> {
        let _egress_permit = self.acquire_custom_egress_permit().await?;
        #[derive(Deserialize)]
        struct GitLabTag {
            commit: GitLabTagCommit,
        }

        #[derive(Deserialize)]
        struct GitLabTagCommit {
            id: String,
        }

        // GitLab reports the commit an annotated tag points at, not the tag
        // object, so no peeling is needed.
        let url = format!(
            "{}/api/v4/projects/{}/repository/tags/{}",
            self.base_url,
            Self::encode_project_path(owner, repo),
            urlencoding::encode(tag)
        );
        let response = self.send_with_retry(|| self.client.get(&url)).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Self::check_response_status(
            response.status(),
            &format!("Tag {} of {}/{}", tag, owner, repo),
        )?;
        let (found, _): (GitLabTag, _) =
            Self::decode_bounded_json(response, Self::MAX_METADATA_BYTES, "repository tag").await?;
        Ok(Some(found.commit.id))
    }

    async fn get_commit_sha(
        &self,
        owner: &str,
        repo: &str,
        sha: &str,
    ) -> Result<Option<String>, PublicRepoError> {
        let _egress_permit = self.acquire_custom_egress_permit().await?;
        #[derive(Deserialize)]
        struct GitLabCommit {
            id: String,
        }

        let url = format!(
            "{}/api/v4/projects/{}/repository/commits/{}",
            self.base_url,
            Self::encode_project_path(owner, repo),
            urlencoding::encode(sha)
        );
        let response = self.send_with_retry(|| self.client.get(&url)).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Self::check_response_status(
            response.status(),
            &format!("Commit {} of {}/{}", sha, owner, repo),
        )?;
        let (found, _): (GitLabCommit, _) =
            Self::decode_bounded_json(response, Self::MAX_LIST_BYTES, "repository commit").await?;
        // The commits endpoint also answers for branch and tag names; only an
        // id that really starts with what was asked for is a commit lookup.
        Ok(Some(found.id).filter(|id| {
            id.to_ascii_lowercase()
                .starts_with(&sha.to_ascii_lowercase())
        }))
    }

    async fn get_file_tree(
        &self,
        owner: &str,
        repo: &str,
        reference: &str,
    ) -> Result<Vec<String>, PublicRepoError> {
        let _egress_permit = self.acquire_custom_egress_permit().await?;
        let encoded_path = Self::encode_project_path(owner, repo);
        let encoded_ref = urlencoding::encode(reference);

        // GitLab requires pagination for tree, fetch all files recursively
        let mut all_files = Vec::new();
        let mut retained_path_bytes = 0usize;
        let mut total_entries = 0usize;
        let mut total_response_bytes = 0usize;
        let mut page = 1;
        let per_page = 100;

        loop {
            let url = format!(
                "{}/api/v4/projects/{}/repository/tree?ref={}&recursive=true&per_page={}&page={}",
                self.base_url, encoded_path, encoded_ref, per_page, page
            );

            let response = self.send_with_retry(|| self.client.get(&url)).await?;

            Self::check_response_status(
                response.status(),
                &format!("File tree for {}/{} at {}", owner, repo, reference),
            )?;

            #[derive(Deserialize)]
            struct TreeEntry {
                path: String,
                #[serde(rename = "type")]
                entry_type: String,
            }

            let (entries, page_response_bytes): (Vec<TreeEntry>, _) =
                Self::decode_bounded_json(response, Self::MAX_LIST_BYTES, "repository tree")
                    .await?;

            let count = entries.len();
            Self::record_tree_page_budget(
                &mut total_entries,
                &mut total_response_bytes,
                count,
                page_response_bytes,
                Self::MAX_TREE_ENTRIES,
                Self::MAX_TREE_RESPONSE_BYTES,
            )?;

            Self::append_bounded_tree_paths(
                &mut all_files,
                &mut retained_path_bytes,
                entries
                    .into_iter()
                    .filter(|entry| entry.entry_type == "blob")
                    .map(|entry| entry.path),
                Self::MAX_TREE_FILES,
                Self::MAX_TREE_PATH_BYTES,
                Self::MAX_TREE_TOTAL_PATH_BYTES,
            )?;

            // If we got fewer entries than per_page, we've reached the end
            if count < per_page {
                break;
            }

            page += 1;

            // Safety limit to prevent infinite loops
            if page > 100 {
                break;
            }
        }

        Ok(all_files)
    }

    async fn get_file_content(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        reference: &str,
    ) -> Result<FileContent, PublicRepoError> {
        let _egress_permit = self.acquire_custom_egress_permit().await?;
        let encoded_project = Self::encode_project_path(owner, repo);
        let encoded_path = urlencoding::encode(path);
        let url = format!(
            "{}/api/v4/projects/{}/repository/files/{}?ref={}",
            self.base_url,
            encoded_project,
            encoded_path,
            urlencoding::encode(reference)
        );

        let response = self.send_with_retry(|| self.client.get(&url)).await?;

        Self::check_response_status(
            response.status(),
            &format!("File {} in {}/{} at {}", path, owner, repo, reference),
        )?;

        #[derive(Deserialize)]
        struct GitLabFile {
            file_path: String,
            content: String,
            encoding: String,
        }

        let (file, _): (GitLabFile, _) =
            Self::decode_bounded_json(response, Self::MAX_FILE_BYTES, "repository file").await?;

        Ok(FileContent {
            path: file.file_path,
            content: file.content,
            encoding: file.encoding,
        })
    }
}

/// Factory for creating public repo providers
pub struct PublicRepoProviderFactory;

impl PublicRepoProviderFactory {
    /// Create a provider for the given provider name
    pub fn create(provider: &str) -> Result<Box<dyn PublicRepoProvider>, PublicRepoError> {
        match provider.to_lowercase().as_str() {
            "github" => Ok(Box::new(GitHubPublicProvider::new()?)),
            "gitlab" => Ok(Box::new(GitLabPublicProvider::new()?)),
            _ => Err(PublicRepoError::ProviderNotSupported {
                subject: provider.to_string(),
            }),
        }
    }

    /// Create a provider with an optional auth token (for higher rate limits)
    pub fn create_with_token(
        provider: &str,
        token: Option<String>,
    ) -> Result<Box<dyn PublicRepoProvider>, PublicRepoError> {
        match provider.to_lowercase().as_str() {
            "github" => match token {
                Some(t) => Ok(Box::new(GitHubPublicProvider::with_token(t)?)),
                None => Ok(Box::new(GitHubPublicProvider::new()?)),
            },
            "gitlab" => Ok(Box::new(GitLabPublicProvider::new()?)),
            _ => Err(PublicRepoError::ProviderNotSupported {
                subject: provider.to_string(),
            }),
        }
    }

    /// Create a provider and optionally target a validated, DNS-pinned
    /// self-hosted GitLab instance.
    pub fn create_with_gitlab_instance(
        provider: &str,
        token: Option<String>,
        gitlab_instance: Option<(String, String, Vec<SocketAddr>)>,
    ) -> Result<Box<dyn PublicRepoProvider>, PublicRepoError> {
        match provider.to_lowercase().as_str() {
            "github" => {
                if gitlab_instance.is_some() {
                    return Err(PublicRepoError::ProviderNotSupported {
                        subject: "Custom base URLs are supported only for GitLab".to_string(),
                    });
                }
                match token {
                    Some(token) => Ok(Box::new(GitHubPublicProvider::with_token(token)?)),
                    None => Ok(Box::new(GitHubPublicProvider::new()?)),
                }
            }
            "gitlab" => match gitlab_instance {
                Some((base_url, hostname, addresses)) => Ok(Box::new(
                    GitLabPublicProvider::with_resolved_base_url(base_url, &hostname, &addresses)?,
                )),
                None => Ok(Box::new(GitLabPublicProvider::new()?)),
            },
            _ => Err(PublicRepoError::ProviderNotSupported {
                subject: provider.to_string(),
            }),
        }
    }
}

/// Detect presets from a file tree
pub fn detect_presets_from_files(files: &[String]) -> Vec<DetectedPreset> {
    let detected = temps_presets::detect_presets_from_file_tree(files);

    detected
        .into_iter()
        .map(|preset| {
            let runtime_preset = temps_presets::get_preset_by_slug(&preset.slug);
            let preset_enum = runtime_preset
                .as_ref()
                .and_then(|preset| preset.stored_preset());

            // Prefer temps-presets metadata (covers nixpacks-* UI slugs); fall back to entity.
            let exposed_port = preset.exposed_port.map(|p| p as i32).or_else(|| {
                preset_enum
                    .as_ref()
                    .and_then(|p| p.exposed_port())
                    .map(|p| p as i32)
            });

            let icon_url = runtime_preset
                .as_ref()
                .map(|preset| preset.icon_url())
                .or_else(|| {
                    preset_enum
                        .as_ref()
                        .and_then(|p| p.icon_url())
                        .map(|s| s.to_string())
                });

            let project_type = runtime_preset
                .as_ref()
                .map(|preset| preset.project_type().to_string())
                .or_else(|| preset_enum.as_ref().map(|p| p.project_type().to_string()))
                .unwrap_or_else(|| "unknown".to_string());

            DetectedPreset {
                path: preset.path,
                preset: preset.slug,
                preset_label: preset.label,
                exposed_port,
                icon_url,
                project_type,
                compose_files: preset.compose_files,
                dockerfile_path: preset.dockerfile_path,
            }
        })
        .collect()
}

#[cfg(test)]
mod branch_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_public_provider_rejects_private_repository_metadata() {
        let error = ensure_repository_is_public(false, "owner", "private")
            .expect_err("private repositories must never pass through public endpoints");
        assert!(matches!(
            error,
            PublicRepoError::RepositoryNotPublic { repository: name } if name == "owner/private"
        ));
    }

    #[tokio::test]
    async fn gitlab_rejects_oversized_metadata_without_decoding_it() {
        let mut server = mockito::Server::new_async().await;
        let response = server
            .mock("GET", "/api/v4/projects/platform%2Fexample-service")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(vec![b' '; GitLabPublicProvider::MAX_METADATA_BYTES + 1])
            .create_async()
            .await;
        let provider = GitLabPublicProvider::with_test_base_url(server.url());

        let error = provider
            .get_repository("platform", "example-service")
            .await
            .expect_err("oversized provider metadata must be rejected before decoding");

        response.assert_async().await;
        assert!(matches!(error, PublicRepoError::ResponseTooLarge { .. }));
    }

    #[test]
    fn gitlab_tree_limits_are_cumulative_across_pages() {
        let mut files = Vec::new();
        let mut retained_path_bytes = 0;
        GitLabPublicProvider::append_bounded_tree_paths(
            &mut files,
            &mut retained_path_bytes,
            ["one".to_string(), "two".to_string()],
            3,
            16,
            32,
        )
        .expect("the first full page should fit");

        let error = GitLabPublicProvider::append_bounded_tree_paths(
            &mut files,
            &mut retained_path_bytes,
            ["three".to_string(), "four".to_string()],
            3,
            16,
            32,
        )
        .expect_err("a later page must share the same cumulative limit");

        assert!(matches!(error, PublicRepoError::ResponseTooLarge { .. }));
        assert_eq!(files, vec!["one", "two", "three"]);
    }

    #[test]
    fn gitlab_tree_budget_counts_directory_only_page_bytes() {
        let mut entries = 0;
        let mut response_bytes = 0;
        GitLabPublicProvider::record_tree_page_budget(
            &mut entries,
            &mut response_bytes,
            100,
            8,
            150,
            15,
        )
        .expect("the first directory-only page should fit");

        let error = GitLabPublicProvider::record_tree_page_budget(
            &mut entries,
            &mut response_bytes,
            100,
            8,
            150,
            15,
        )
        .expect_err("the next directory-only page must share the raw response budget");

        assert!(matches!(error, PublicRepoError::ResponseTooLarge { .. }));
    }

    #[test]
    fn github_forbidden_response_is_not_misreported_as_rate_limit() {
        let error = GitHubPublicProvider::check_response_status(
            reqwest::StatusCode::FORBIDDEN,
            Some(4_999),
            true,
            "list branches for owner/repo",
        )
        .expect_err("a non-rate-limited 403 must report the missing permission");

        assert!(matches!(error, PublicRepoError::PermissionDenied { .. }));
        assert!(error.to_string().contains("Contents: read"));
    }

    #[test]
    fn github_exhausted_rate_limit_remains_rate_limit_error() {
        let error = GitHubPublicProvider::check_response_status(
            reqwest::StatusCode::FORBIDDEN,
            Some(0),
            true,
            "list branches for owner/repo",
        )
        .expect_err("an exhausted GitHub limit must report rate limiting");

        assert!(matches!(error, PublicRepoError::RateLimitExceeded));
    }

    // =============================================================================
    // Unit Tests - Provider Factory
    // =============================================================================

    #[test]
    fn test_factory_creates_github_provider() {
        let provider = PublicRepoProviderFactory::create("github");
        assert!(provider.is_ok());
        assert_eq!(provider.unwrap().provider_name(), "github");
    }

    #[test]
    fn test_factory_creates_gitlab_provider() {
        let provider = PublicRepoProviderFactory::create("gitlab");
        assert!(provider.is_ok());
        assert_eq!(provider.unwrap().provider_name(), "gitlab");
    }

    #[test]
    fn test_factory_case_insensitive() {
        assert!(PublicRepoProviderFactory::create("GitHub").is_ok());
        assert!(PublicRepoProviderFactory::create("GITLAB").is_ok());
        assert!(PublicRepoProviderFactory::create("GiThUb").is_ok());
    }

    #[test]
    fn test_factory_unsupported_provider() {
        let result = PublicRepoProviderFactory::create("bitbucket");
        assert!(result.is_err());
        match result {
            Err(PublicRepoError::ProviderNotSupported { subject: name }) => {
                assert_eq!(name, "bitbucket");
            }
            _ => panic!("Expected ProviderNotSupported error"),
        }
    }

    // =============================================================================
    // Unit Tests - Error Types
    // =============================================================================

    #[test]
    fn test_error_display() {
        let not_found = PublicRepoError::NotFound {
            context: "repo not found".to_string(),
        };
        assert!(not_found.to_string().contains("not found"));

        let rate_limit = PublicRepoError::RateLimitExceeded;
        assert!(rate_limit.to_string().contains("Rate limit"));

        let api_error = PublicRepoError::ApiError("connection failed".to_string());
        assert!(api_error.to_string().contains("connection failed"));
    }

    // =============================================================================
    // Unit Tests - Data Types
    // =============================================================================

    #[test]
    fn test_public_repo_info_serialization() {
        let info = PublicRepoInfo {
            owner: "facebook".to_string(),
            name: "react".to_string(),
            full_name: "facebook/react".to_string(),
            description: Some("A JavaScript library".to_string()),
            default_branch: "main".to_string(),
            language: Some("JavaScript".to_string()),
            stars: 200000,
            forks: 40000,
            is_private: false,
        };

        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("\"owner\":\"facebook\""));
        assert!(json.contains("\"stars\":200000"));

        let deserialized: PublicRepoInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.owner, "facebook");
        assert_eq!(deserialized.stars, 200000);
    }

    #[test]
    fn rename_redirect_target_is_strict() {
        let api = "https://api.github.com";
        let get = |u: &str| url::Url::parse(u).unwrap();
        let repo = get("https://api.github.com/repos/o/old");
        let branch = get("https://api.github.com/repos/o/old/branches/main");
        let commit = get("https://api.github.com/repos/o/old/commits/feature%2Fx?per_page=1");

        // Valid: the same call on the numeric id.
        assert_eq!(
            checked_rename_target(api, &repo, "https://api.github.com/repositories/1234")
                .as_deref(),
            Some("https://api.github.com/repositories/1234")
        );
        assert_eq!(
            checked_rename_target(
                api,
                &branch,
                "https://api.github.com/repositories/1234/branches/main"
            )
            .as_deref(),
            Some("https://api.github.com/repositories/1234/branches/main")
        );
        assert_eq!(
            checked_rename_target(
                api,
                &commit,
                "https://api.github.com/repositories/1234/commits/feature%2Fx?per_page=1"
            )
            .as_deref(),
            Some("https://api.github.com/repositories/1234/commits/feature%2Fx?per_page=1")
        );
        // Uppercase host normalises to the same origin; the normalised URL is used.
        assert_eq!(
            checked_rename_target(api, &repo, "https://API.GITHUB.COM/repositories/1234")
                .as_deref(),
            Some("https://api.github.com/repositories/1234")
        );

        let rejected: [(&url::Url, &str); 22] = [
            // Sub-path the request did not ask for.
            (
                &repo,
                "https://api.github.com/repositories/1234/branches/main",
            ),
            (&repo, "https://api.github.com/repositories/1234/"),
            // Different sub-path than the request.
            (
                &branch,
                "https://api.github.com/repositories/1234/branches/other",
            ),
            (&branch, "https://api.github.com/repositories/1234"),
            (
                &branch,
                "https://api.github.com/repositories/1234/branches/main/x",
            ),
            // Query or fragment the request did not carry.
            (&repo, "https://api.github.com/repositories/1234?x=1"),
            (
                &commit,
                "https://api.github.com/repositories/1234/commits/feature%2Fx",
            ),
            (
                &commit,
                "https://api.github.com/repositories/1234/commits/feature%2Fx?per_page=2",
            ),
            (&repo, "https://api.github.com/repositories/1234#frag"),
            // Dot segments, encoded or not.
            (&repo, "https://api.github.com/repositories/1/%2e%2e/x"),
            (&repo, "https://api.github.com/repositories/1/%2E%2E/user"),
            (
                &branch,
                "https://api.github.com/repositories/1234/branches/../../user",
            ),
            (
                &branch,
                "https://api.github.com/repositories/1234/branches%2fmain",
            ),
            (&repo, "https://api.github.com/repositories/1%2f..%2fuser"),
            (&repo, "https://api.github.com/repositories/%2e%2e/user"),
            // Another authority.
            (&repo, "https://api.github.com@evil.example/repositories/1"),
            (&repo, "https://user:pw@api.github.com/repositories/1"),
            (&repo, "https://api.github.com:8443/repositories/1"),
            (&repo, "http://api.github.com/repositories/1"),
            (&repo, "https://evil.example/repositories/1"),
            // Not a numeric repository id.
            (&repo, "https://api.github.com/repositories/abc"),
            (&repo, "/repositories/1"),
        ];
        for (original, target) in rejected {
            assert_eq!(
                checked_rename_target(api, original, target),
                None,
                "{target}"
            );
        }
        // A request that was not for `/repos/{owner}/{repo}` is never followed.
        assert_eq!(
            checked_rename_target(
                api,
                &get("https://api.github.com/user"),
                "https://api.github.com/repositories/1"
            ),
            None
        );
    }

    /// A renamed public repository answers every request on the old name with
    /// a 301 to the same call on `/repositories/{id}`: each lookup follows it.
    #[tokio::test]
    async fn github_public_lookups_follow_rename_redirects_for_every_call() {
        let mut server = mockito::Server::new_async().await;
        let base = server.url();
        let mut mocks = Vec::new();
        for (old, new, body) in [
            (
                "/repos/o/old/branches/main",
                "/repositories/7/branches/main",
                serde_json::json!({"name":"main","commit":{"sha":"a".repeat(40)},"protected":false}),
            ),
            (
                "/repos/o/old/contents/dir",
                "/repositories/7/contents/dir",
                serde_json::json!([{"name":"f.txt","type":"file"}]),
            ),
            (
                "/repos/o/old/contents/f.txt",
                "/repositories/7/contents/f.txt",
                serde_json::json!({"path":"f.txt","content":"aGk=","encoding":"base64"}),
            ),
        ] {
            mocks.push(
                server
                    .mock("GET", old)
                    .match_query(mockito::Matcher::Any)
                    .with_status(301)
                    // GitHub keeps the request's query on the redirect target.
                    .with_header(
                        "location",
                        &format!(
                            "{base}{new}{}",
                            if old.contains("/contents/") {
                                "?ref=main"
                            } else {
                                ""
                            }
                        ),
                    )
                    .create_async()
                    .await,
            );
            mocks.push(
                server
                    .mock("GET", new)
                    .match_query(mockito::Matcher::Any)
                    .with_status(200)
                    .with_header("content-type", "application/json")
                    .with_body(body.to_string())
                    .create_async()
                    .await,
            );
        }
        let provider = GitHubPublicProvider::with_token_and_api_url("token".to_string(), base);

        // The call `trigger_pipeline` makes for a branch of a renamed repo
        // (`resolve_ref` looks the branch up with `get_branch`).
        let resolved = provider
            .resolve_ref("o", "old", "main")
            .await
            .expect("resolve_ref follows the rename")
            .expect("main resolves");
        assert_eq!(resolved.commit_sha, "a".repeat(40));
        let entries = provider
            .list_directory("o", "old", "dir", "main")
            .await
            .expect("list_directory follows the rename");
        assert_eq!(entries.len(), 1);
        let file = provider
            .get_file_content("o", "old", "f.txt", "main")
            .await
            .expect("get_file_content follows the rename");
        assert_eq!(file.path, "f.txt");
        for mock in &mocks {
            mock.assert_async().await;
        }
    }

    fn renamed_repository_body() -> String {
        serde_json::json!({
            "name": "new-name",
            "full_name": "example/new-name",
            "description": null,
            "default_branch": "main",
            "language": "Rust",
            "stargazers_count": 0,
            "forks_count": 0,
            "private": false,
            "owner": { "login": "example" }
        })
        .to_string()
    }

    #[tokio::test]
    async fn github_repository_lookup_follows_rename_redirect_on_same_api_host() {
        let mut server = mockito::Server::new_async().await;
        let moved = server
            .mock("GET", "/repos/example/old-name")
            .with_status(301)
            .with_header("location", &format!("{}/repositories/4242", server.url()))
            .create_async()
            .await;
        let target = server
            .mock("GET", "/repositories/4242")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(renamed_repository_body())
            .create_async()
            .await;
        let provider =
            GitHubPublicProvider::with_token_and_api_url("token".to_string(), server.url());

        let info = provider
            .get_repository("example", "old-name")
            .await
            .expect("a rename redirect on the API host is followed");

        assert_eq!(info.name, "new-name");
        moved.assert_async().await;
        target.assert_async().await;
    }

    #[tokio::test]
    async fn github_repository_lookup_refuses_redirect_to_another_host() {
        let mut server = mockito::Server::new_async().await;
        let moved = server
            .mock("GET", "/repos/example/old-name")
            .with_status(301)
            .with_header("location", "http://169.254.169.254/repositories/1")
            .create_async()
            .await;
        let provider =
            GitHubPublicProvider::with_token_and_api_url("token".to_string(), server.url());

        let error = provider
            .get_repository("example", "old-name")
            .await
            .expect_err("a redirect off the API host must not be followed");

        assert!(matches!(error, PublicRepoError::ApiError(_)), "{error:?}");
        moved.assert_async().await;
    }

    #[tokio::test]
    async fn rename_redirect_to_another_host_never_receives_the_token_through_send_with_retry() {
        // The API answers from `127.0.0.1`; the redirect points at `localhost`
        // on another port: a different host that a server of ours can observe.
        let mut api = mockito::Server::new_async().await;
        let mut other = mockito::Server::new_async().await;
        let other_port = other.socket_address().port();
        let moved = api
            .mock("GET", "/repos/example/old/commits/refs/tags/v1")
            .match_header("authorization", "token secret-token")
            .with_status(301)
            .with_header(
                "location",
                &format!("http://localhost:{other_port}/repositories/9/commits/refs/tags/v1"),
            )
            .expect(1)
            .create_async()
            .await;
        let leaked = other
            .mock("GET", mockito::Matcher::Any)
            .with_status(200)
            .with_body(TAG_COMMIT)
            .expect(0)
            .create_async()
            .await;
        let provider =
            GitHubPublicProvider::with_token_and_api_url("secret-token".to_string(), api.url());

        let result = provider.get_tag_commit("example", "old", "v1").await;

        assert!(
            !matches!(result, Ok(Some(_))),
            "the target check (first layer) must refuse a cross-host redirect; \
             redirect_hop_request_keeps_headers_and_never_sends_the_token_to_another_host \
             guards the hop-level check: {result:?}"
        );
        moved.assert_async().await;
        leaked.assert_async().await;
    }

    #[tokio::test]
    async fn github_repository_lookup_uses_token_and_rejects_private_repository() {
        let mut server = mockito::Server::new_async().await;
        let repository = server
            .mock("GET", "/repos/example/private-repository")
            .match_header("authorization", "token request-user-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "name": "private-repository",
                    "full_name": "example/private-repository",
                    "description": null,
                    "default_branch": "main",
                    "language": "Rust",
                    "stargazers_count": 0,
                    "forks_count": 0,
                    "private": true,
                    "owner": { "login": "example" }
                })
                .to_string(),
            )
            .create_async()
            .await;
        let provider = GitHubPublicProvider::with_token_and_api_url(
            "request-user-token".to_string(),
            server.url(),
        );

        let error = provider
            .get_repository("example", "private-repository")
            .await
            .expect_err("public repository endpoints must reject private repositories");

        assert!(matches!(
            error,
            PublicRepoError::RepositoryNotPublic { repository: name }
                if name == "example/private-repository"
        ));
        repository.assert_async().await;
    }

    /// Issue #1350: a public GitHub repository's root directory is checked
    /// one listing per component, refused only when a listed parent lacks it,
    /// and never refused because the API is unavailable.
    #[tokio::test]
    async fn github_public_directory_check_lists_each_component() {
        use crate::services::repository_directory::RepositoryDirectoryCheck;
        let mut server = mockito::Server::new_async().await;
        let listing = |entries: &[(&str, &str)]| {
            serde_json::Value::Array(
                entries
                    .iter()
                    .map(|(name, kind)| serde_json::json!({ "name": name, "type": kind }))
                    .collect(),
            )
            .to_string()
        };
        let root = server
            .mock("GET", "/repos/example/monorepo/contents/")
            .match_query(mockito::Matcher::UrlEncoded("ref".into(), "main".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(listing(&[
                ("apps", "dir"),
                ("docs", "dir"),
                ("README.md", "file"),
            ]))
            .expect(2)
            .create_async()
            .await;
        let apps = server
            .mock("GET", "/repos/example/monorepo/contents/apps")
            .match_query(mockito::Matcher::UrlEncoded("ref".into(), "main".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(listing(&[
                ("api", "dir"),
                ("web", "dir"),
                ("shared", "symlink"),
            ]))
            .expect(2)
            .create_async()
            .await;
        let provider =
            GitHubPublicProvider::with_token_and_api_url("unused".to_string(), server.url());

        assert_eq!(
            check_public_repository_directory(&provider, "example", "monorepo", "main", "apps/api")
                .await,
            RepositoryDirectoryCheck::Present
        );
        let RepositoryDirectoryCheck::Missing(missing) = check_public_repository_directory(
            &provider,
            "example",
            "monorepo",
            "main",
            "apps/apii",
        )
        .await
        else {
            panic!("expected the missing component to be reported");
        };
        assert_eq!(
            missing.explanation(),
            "'apps' has no 'apii'; it contains: api, web"
        );
        root.assert_async().await;
        apps.assert_async().await;

        // An unknown branch or a rate limit is not proof of absence.
        let limited = server
            .mock("GET", "/repos/example/monorepo/contents/")
            .match_query(mockito::Matcher::UrlEncoded("ref".into(), "gone".into()))
            .with_status(429)
            .create_async()
            .await;
        assert!(matches!(
            check_public_repository_directory(&provider, "example", "monorepo", "gone", "apps")
                .await,
            RepositoryDirectoryCheck::Unverified { .. }
        ));
        limited.assert_async().await;
    }

    #[tokio::test]
    async fn github_http_429_is_rate_limit_without_retry() {
        let mut server = mockito::Server::new_async().await;
        let response = server
            .mock("GET", "/repos/example/public-repository")
            .with_status(429)
            .expect(1)
            .create_async()
            .await;
        let provider = GitHubPublicProvider::with_token_and_api_url(
            "request-user-token".to_string(),
            server.url(),
        );

        let error = provider
            .get_repository("example", "public-repository")
            .await
            .expect_err("GitHub 429 must be reported as a rate limit");

        assert!(matches!(error, PublicRepoError::RateLimitExceeded));
        response.assert_async().await;
    }

    #[tokio::test]
    async fn github_branch_lookup_is_one_request_by_name() {
        let mut server = mockito::Server::new_async().await;
        let found = server
            .mock("GET", "/repos/example/monorepo/branches/release%2F2026")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "name": "release/2026",
                    "commit": { "sha": "abc123" },
                    "protected": false
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let missing = server
            .mock("GET", "/repos/example/monorepo/branches/nope")
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        // Never page through the branch list.
        let listing = server
            .mock(
                "GET",
                mockito::Matcher::Regex("^/repos/example/monorepo/branches\\?".into()),
            )
            .expect(0)
            .create_async()
            .await;
        let provider =
            GitHubPublicProvider::with_token_and_api_url("token".to_string(), server.url());

        let branch = provider
            .get_branch("example", "monorepo", "release/2026")
            .await
            .unwrap()
            .expect("the branch exists");
        assert_eq!(branch.commit_sha, "abc123");
        assert!(provider
            .get_branch("example", "monorepo", "nope")
            .await
            .unwrap()
            .is_none());

        found.assert_async().await;
        missing.assert_async().await;
        listing.assert_async().await;
    }

    #[tokio::test]
    async fn github_secondary_403_is_rate_limit_even_with_remaining_quota() {
        let mut server = mockito::Server::new_async().await;
        let response = server
            .mock("GET", "/repos/example/public-repository")
            .with_status(403)
            .with_header("x-ratelimit-remaining", "100")
            .with_header("content-type", "application/json")
            .with_body(r#"{"message":"You have exceeded a secondary rate limit"}"#)
            .expect(1)
            .create_async()
            .await;
        let provider = GitHubPublicProvider::with_token_and_api_url(
            "request-user-token".to_string(),
            server.url(),
        );

        let error = provider
            .get_repository("example", "public-repository")
            .await
            .expect_err("secondary limits must not be reported as permission errors");

        assert!(matches!(error, PublicRepoError::RateLimitExceeded));
        response.assert_async().await;
    }

    #[tokio::test]
    async fn gitlab_http_429_is_rate_limit_without_retry() {
        let mut server = mockito::Server::new_async().await;
        let response = server
            .mock("GET", "/api/v4/projects/example%2Frepository")
            .with_status(429)
            .expect(1)
            .create_async()
            .await;
        let provider = GitLabPublicProvider::with_test_base_url(server.url());

        let error = provider
            .get_repository("example", "repository")
            .await
            .expect_err("GitLab 429 must be reported as a rate limit");

        assert!(matches!(error, PublicRepoError::RateLimitExceeded));
        response.assert_async().await;
    }

    // -----------------------------------------------------------------
    // Resolving a branch, tag or commit to the commit it points at
    // -----------------------------------------------------------------

    const TAG_COMMIT: &str = "1111111111111111111111111111111111111111";
    const BRANCH_COMMIT: &str = "2222222222222222222222222222222222222222";
    const OTHER_COMMIT: &str = "abcdef0123456789abcdef0123456789abcdef01";

    /// A provider with fixed branches, tags and commits that records every
    /// lookup, so resolution order and request counts can be asserted.
    struct RefProvider {
        branches: Vec<(&'static str, &'static str)>,
        tags: Vec<(&'static str, &'static str)>,
        commits: Vec<&'static str>,
        calls: std::sync::Mutex<Vec<String>>,
        fail_branch: Option<fn() -> PublicRepoError>,
    }

    impl RefProvider {
        fn new() -> Self {
            Self {
                branches: vec![("main", BRANCH_COMMIT)],
                tags: vec![("v1.2.3", TAG_COMMIT)],
                commits: vec![OTHER_COMMIT],
                calls: Default::default(),
                fail_branch: None,
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl PublicRepoProvider for RefProvider {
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
            self.calls.lock().unwrap().push(format!("branch:{branch}"));
            if let Some(error) = self.fail_branch {
                return Err(error());
            }
            Ok(self
                .branches
                .iter()
                .find(|(name, _)| *name == branch)
                .map(|(name, sha)| PublicBranch {
                    name: (*name).to_string(),
                    commit_sha: (*sha).to_string(),
                    protected: false,
                }))
        }

        async fn get_tag_commit(
            &self,
            _owner: &str,
            _repo: &str,
            tag: &str,
        ) -> Result<Option<String>, PublicRepoError> {
            self.calls.lock().unwrap().push(format!("tag:{tag}"));
            Ok(self
                .tags
                .iter()
                .find(|(name, _)| *name == tag)
                .map(|(_, sha)| (*sha).to_string()))
        }

        async fn get_commit_sha(
            &self,
            _owner: &str,
            _repo: &str,
            sha: &str,
        ) -> Result<Option<String>, PublicRepoError> {
            self.calls.lock().unwrap().push(format!("commit:{sha}"));
            Ok(self
                .commits
                .iter()
                .find(|full| full.starts_with(sha))
                .map(|full| (*full).to_string()))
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

    #[tokio::test]
    async fn a_branch_resolves_without_looking_up_tags_or_commits() {
        let provider = RefProvider::new();
        let resolved = provider
            .resolve_ref("o", "r", "main")
            .await
            .unwrap()
            .expect("branch");
        assert_eq!(resolved.kind, PublicRefKind::Branch);
        assert_eq!(resolved.commit_sha, BRANCH_COMMIT);
        assert_eq!(provider.calls(), ["branch:main"]);
    }

    #[tokio::test]
    async fn a_tag_resolves_to_its_commit_after_the_branch_lookup_misses() {
        let provider = RefProvider::new();
        let resolved = provider
            .resolve_ref("o", "r", "v1.2.3")
            .await
            .unwrap()
            .expect("tag");
        assert_eq!(resolved.kind, PublicRefKind::Tag);
        assert_eq!(resolved.name, "v1.2.3");
        assert_eq!(resolved.commit_sha, TAG_COMMIT);
        assert_eq!(provider.calls(), ["branch:v1.2.3", "tag:v1.2.3"]);
    }

    #[tokio::test]
    async fn a_full_or_abbreviated_commit_resolves_to_the_full_id() {
        let provider = RefProvider::new();
        for reference in [OTHER_COMMIT, "abcdef0", "abcdef0123456789"] {
            let resolved = provider
                .resolve_ref("o", "r", reference)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{reference} must resolve"));
            assert_eq!(resolved.kind, PublicRefKind::Commit);
            assert_eq!(resolved.commit_sha, OTHER_COMMIT);
        }
    }

    #[tokio::test]
    async fn a_branch_wins_over_a_tag_and_a_tag_over_a_commit_of_the_same_spelling() {
        let mut provider = RefProvider::new();
        provider.branches.push(("release", BRANCH_COMMIT));
        provider.tags.push(("release", TAG_COMMIT));
        let resolved = provider.resolve_ref("o", "r", "release").await.unwrap();
        assert_eq!(resolved.unwrap().commit_sha, BRANCH_COMMIT);

        // A tag spelled like an abbreviated commit id stays a tag.
        let mut provider = RefProvider::new();
        provider.tags.push(("abcdef0", TAG_COMMIT));
        let resolved = provider
            .resolve_ref("o", "r", "abcdef0")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.kind, PublicRefKind::Tag);
        assert_eq!(resolved.commit_sha, TAG_COMMIT);
    }

    #[tokio::test]
    async fn qualified_refs_pin_the_kind() {
        let mut provider = RefProvider::new();
        provider.branches.push(("release", BRANCH_COMMIT));
        provider.tags.push(("release", TAG_COMMIT));

        let tag = provider
            .resolve_ref("o", "r", "refs/tags/release")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tag.kind, PublicRefKind::Tag);
        assert_eq!(tag.commit_sha, TAG_COMMIT);
        assert_eq!(tag.name, "release");

        let branch = provider
            .resolve_ref("o", "r", "refs/heads/release")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(branch.kind, PublicRefKind::Branch);

        // A branch is not a tag: pinned to tags it must not match.
        assert!(provider
            .resolve_ref("o", "r", "refs/tags/main")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn an_unknown_ref_is_none_and_short_or_non_hex_refs_skip_the_commit_lookup() {
        let provider = RefProvider::new();
        assert!(provider
            .resolve_ref("o", "r", "v9.9.9")
            .await
            .unwrap()
            .is_none());
        assert!(!provider.calls().iter().any(|c| c.starts_with("commit:")));

        // Fewer than 7 hex characters is not an abbreviated commit id.
        let provider = RefProvider::new();
        assert!(provider
            .resolve_ref("o", "r", "abcdef")
            .await
            .unwrap()
            .is_none());
        assert!(!provider.calls().iter().any(|c| c.starts_with("commit:")));

        assert!(provider
            .resolve_ref("o", "r", "  ")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn provider_failures_are_not_reported_as_a_missing_ref() {
        let mut provider = RefProvider::new();
        provider.fail_branch = Some(|| PublicRepoError::RateLimitExceeded);
        assert!(matches!(
            provider.resolve_ref("o", "r", "v1.2.3").await,
            Err(PublicRepoError::RateLimitExceeded)
        ));
    }

    #[tokio::test]
    async fn a_provider_without_tag_support_reports_it_instead_of_missing_the_ref() {
        struct BranchOnly;
        #[async_trait]
        impl PublicRepoProvider for BranchOnly {
            fn provider_name(&self) -> &'static str {
                "branch-only"
            }
            async fn get_repository(
                &self,
                _: &str,
                _: &str,
            ) -> Result<PublicRepoInfo, PublicRepoError> {
                Err(PublicRepoError::Internal("not used".into()))
            }
            async fn list_branches(
                &self,
                _: &str,
                _: &str,
            ) -> Result<PublicBranchList, PublicRepoError> {
                Ok(PublicBranchList::complete(Vec::new()))
            }
            async fn get_file_tree(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<Vec<String>, PublicRepoError> {
                Ok(Vec::new())
            }
            async fn get_file_content(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<FileContent, PublicRepoError> {
                Err(PublicRepoError::Internal("not used".into()))
            }
        }
        assert!(matches!(
            BranchOnly.resolve_ref("o", "r", "v1").await,
            Err(PublicRepoError::ProviderNotSupported { .. })
        ));
    }

    #[test]
    fn commit_ids_are_seven_to_forty_hex_characters() {
        assert!(looks_like_commit_sha("abcdef0"));
        assert!(looks_like_commit_sha(OTHER_COMMIT));
        assert!(!looks_like_commit_sha("abcdef"));
        assert!(!looks_like_commit_sha(&"a".repeat(41)));
        assert!(!looks_like_commit_sha("v1.2.3x"));
        assert!(!looks_like_commit_sha("ghijklm"));
    }

    #[tokio::test]
    async fn github_tag_lookup_asks_for_the_sha_media_type_of_the_qualified_tag() {
        let mut server = mockito::Server::new_async().await;
        let found = server
            .mock(
                "GET",
                "/repos/example/monorepo/commits/refs/tags/release/1.0",
            )
            .match_header("accept", "application/vnd.github.sha")
            .with_status(200)
            .with_body(format!("{TAG_COMMIT}\n"))
            .expect(1)
            .create_async()
            .await;
        let missing = server
            .mock("GET", "/repos/example/monorepo/commits/refs/tags/gone")
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let provider =
            GitHubPublicProvider::with_token_and_api_url("token".to_string(), server.url());

        assert_eq!(
            provider
                .get_tag_commit("example", "monorepo", "release/1.0")
                .await
                .unwrap()
                .as_deref(),
            Some(TAG_COMMIT)
        );
        assert!(provider
            .get_tag_commit("example", "monorepo", "gone")
            .await
            .unwrap()
            .is_none());
        found.assert_async().await;
        missing.assert_async().await;
    }

    #[tokio::test]
    async fn github_rename_redirect_hop_keeps_the_sha_media_type_for_tag_and_commit_lookups() {
        let mut server = mockito::Server::new_async().await;
        let base = server.url();
        let mut mocks = Vec::new();
        let commit_id = format!("abcdef0{}", "1".repeat(33));
        for (old, new, answer) in [
            (
                "/repos/example/old/commits/refs/tags/v1",
                "/repositories/9/commits/refs/tags/v1",
                TAG_COMMIT.to_string(),
            ),
            (
                "/repos/example/old/commits/abcdef0",
                "/repositories/9/commits/abcdef0",
                commit_id.clone(),
            ),
        ] {
            mocks.push(
                server
                    .mock("GET", old)
                    .with_status(301)
                    .with_header("location", &format!("{base}{new}"))
                    .expect(1)
                    .create_async()
                    .await,
            );
            // Without the Accept header GitHub answers JSON, not a bare id.
            mocks.push(
                server
                    .mock("GET", new)
                    .match_header("accept", "application/vnd.github.sha")
                    .match_header("authorization", "token token")
                    .with_status(200)
                    .with_body(format!("{answer}\n"))
                    .expect(1)
                    .create_async()
                    .await,
            );
        }
        let provider = GitHubPublicProvider::with_token_and_api_url("token".to_string(), base);

        assert_eq!(
            provider
                .get_tag_commit("example", "old", "v1")
                .await
                .unwrap()
                .as_deref(),
            Some(TAG_COMMIT)
        );
        assert_eq!(
            provider
                .get_commit_sha("example", "old", "abcdef0")
                .await
                .unwrap()
                .as_deref(),
            Some(commit_id.as_str())
        );
        for mock in &mocks {
            mock.assert_async().await;
        }
    }

    #[test]
    fn redirect_hop_request_keeps_headers_and_never_sends_the_token_to_another_host() {
        let provider = GitHubPublicProvider::with_token_and_api_url(
            "secret".to_string(),
            "https://api.example.test".to_string(),
        );
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/vnd.github.sha"),
        );
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("token stale"),
        );

        let same = provider
            .redirect_hop_request(
                "https://api.example.test/repositories/1".into(),
                headers.clone(),
            )
            .build()
            .unwrap();
        assert_eq!(same.headers()["accept"], "application/vnd.github.sha");
        assert_eq!(same.headers()["authorization"], "token secret");

        let other = provider
            .redirect_hop_request("https://other.example.test/repositories/1".into(), headers)
            .build()
            .unwrap();
        assert_eq!(other.headers()["accept"], "application/vnd.github.sha");
        assert!(other.headers().get("authorization").is_none());
    }

    #[tokio::test]
    async fn github_commit_lookup_expands_a_short_id_and_treats_422_as_missing() {
        let mut server = mockito::Server::new_async().await;
        let found = server
            .mock("GET", "/repos/example/monorepo/commits/abcdef0")
            .match_header("accept", "application/vnd.github.sha")
            .with_status(200)
            .with_body(OTHER_COMMIT)
            .expect(1)
            .create_async()
            .await;
        let unknown = server
            .mock("GET", "/repos/example/monorepo/commits/0123456789")
            .with_status(422)
            .with_body(r#"{"message":"No commit found for SHA: 0123456789"}"#)
            .expect(1)
            .create_async()
            .await;
        // The commits endpoint also resolves branch names; a branch answer is
        // not a commit-id lookup.
        let branch_name = server
            .mock("GET", "/repos/example/monorepo/commits/deadbeef")
            .with_status(200)
            .with_body(BRANCH_COMMIT)
            .expect(1)
            .create_async()
            .await;
        let provider =
            GitHubPublicProvider::with_token_and_api_url("token".to_string(), server.url());

        assert_eq!(
            provider
                .get_commit_sha("example", "monorepo", "abcdef0")
                .await
                .unwrap()
                .as_deref(),
            Some(OTHER_COMMIT)
        );
        assert!(provider
            .get_commit_sha("example", "monorepo", "0123456789")
            .await
            .unwrap()
            .is_none());
        assert!(provider
            .get_commit_sha("example", "monorepo", "deadbeef")
            .await
            .unwrap()
            .is_none());
        found.assert_async().await;
        unknown.assert_async().await;
        branch_name.assert_async().await;
    }

    #[tokio::test]
    async fn github_ref_lookup_failures_are_errors_not_missing_refs() {
        let mut server = mockito::Server::new_async().await;
        let limited = server
            .mock("GET", "/repos/example/monorepo/commits/refs/tags/v1")
            .with_status(429)
            .expect(1)
            .create_async()
            .await;
        let provider =
            GitHubPublicProvider::with_token_and_api_url("token".to_string(), server.url());
        assert!(matches!(
            provider.get_tag_commit("example", "monorepo", "v1").await,
            Err(PublicRepoError::RateLimitExceeded)
        ));
        limited.assert_async().await;
    }

    #[tokio::test]
    async fn gitlab_tag_and_commit_lookups_read_the_commit_id() {
        let mut server = mockito::Server::new_async().await;
        let tag = server
            .mock(
                "GET",
                "/api/v4/projects/example%2Frepository/repository/tags/release%2F1.0",
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "name": "release/1.0",
                    "target": "9999999999999999999999999999999999999999",
                    "commit": { "id": TAG_COMMIT }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let missing_tag = server
            .mock(
                "GET",
                "/api/v4/projects/example%2Frepository/repository/tags/gone",
            )
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let commit = server
            .mock(
                "GET",
                "/api/v4/projects/example%2Frepository/repository/commits/abcdef0",
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(serde_json::json!({ "id": OTHER_COMMIT }).to_string())
            .expect(1)
            .create_async()
            .await;
        let missing_commit = server
            .mock(
                "GET",
                "/api/v4/projects/example%2Frepository/repository/commits/0123456",
            )
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let provider = GitLabPublicProvider::with_test_base_url(server.url());

        assert_eq!(
            provider
                .get_tag_commit("example", "repository", "release/1.0")
                .await
                .unwrap()
                .as_deref(),
            Some(TAG_COMMIT)
        );
        assert!(provider
            .get_tag_commit("example", "repository", "gone")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            provider
                .get_commit_sha("example", "repository", "abcdef0")
                .await
                .unwrap()
                .as_deref(),
            Some(OTHER_COMMIT)
        );
        assert!(provider
            .get_commit_sha("example", "repository", "0123456")
            .await
            .unwrap()
            .is_none());
        tag.assert_async().await;
        missing_tag.assert_async().await;
        commit.assert_async().await;
        missing_commit.assert_async().await;
    }

    #[test]
    fn test_public_branch_serialization() {
        let branch = PublicBranch {
            name: "main".to_string(),
            commit_sha: "abc123def456".to_string(),
            protected: true,
        };

        let json = serde_json::to_string(&branch).unwrap();
        assert!(json.contains("\"name\":\"main\""));
        assert!(json.contains("\"protected\":true"));
    }

    #[test]
    fn test_detected_preset_serialization() {
        let preset = DetectedPreset {
            path: "apps/web".to_string(),
            preset: "nextjs".to_string(),
            preset_label: "Next.js".to_string(),
            exposed_port: Some(3000),
            icon_url: Some("https://example.com/icon.svg".to_string()),
            project_type: "frontend".to_string(),
            compose_files: None,
            dockerfile_path: None,
        };

        let json = serde_json::to_string(&preset).unwrap();
        assert!(json.contains("\"preset\":\"nextjs\""));
        assert!(json.contains("\"exposed_port\":3000"));
    }

    #[test]
    fn test_detected_preset_serialization_with_dockerfile_path() {
        let preset = DetectedPreset {
            path: "".to_string(),
            preset: "dockerfile".to_string(),
            preset_label: "Dockerfile".to_string(),
            exposed_port: None,
            icon_url: None,
            project_type: "backend".to_string(),
            compose_files: None,
            dockerfile_path: Some("docker/Dockerfile".to_string()),
        };

        let json = serde_json::to_string(&preset).unwrap();
        assert!(json.contains("\"dockerfile_path\":\"docker/Dockerfile\""));

        let round_tripped: DetectedPreset = serde_json::from_str(&json).unwrap();
        assert_eq!(
            round_tripped.dockerfile_path,
            Some("docker/Dockerfile".to_string())
        );
    }

    /// A bare Dockerfile in a `docker/`-named subdirectory, with something
    /// else at the repository root, must be rolled up into a repo-root
    /// candidate that records where the Dockerfile actually lives.
    #[test]
    fn test_detect_presets_from_files_bare_dockerfile_in_docker_dir_roots_at_repo_root() {
        let files = vec!["package.json".to_string(), "docker/Dockerfile".to_string()];

        let detected = detect_presets_from_files(&files);
        let dockerfile_preset = detected
            .iter()
            .find(|p| p.preset == "dockerfile")
            .expect("dockerfile preset should be detected");

        assert_eq!(dockerfile_preset.path, "./");
        assert_eq!(
            dockerfile_preset.dockerfile_path,
            Some("docker/Dockerfile".to_string())
        );
    }

    /// A genuine monorepo service directory (its own Dockerfile plus its own
    /// manifest, in a directory name that isn't a conventional Docker-tooling
    /// name) keeps today's behavior: its own root, `dockerfile_path: None`.
    #[test]
    fn test_detect_presets_from_files_service_dockerfile_keeps_own_root() {
        let files = vec![
            "apps/api/Dockerfile".to_string(),
            "apps/api/package.json".to_string(),
        ];

        let detected = detect_presets_from_files(&files);
        let dockerfile_preset = detected
            .iter()
            .find(|p| p.preset == "dockerfile")
            .expect("dockerfile preset should be detected");

        assert_eq!(dockerfile_preset.path, "apps/api");
        assert_eq!(dockerfile_preset.dockerfile_path, None);
    }

    // =============================================================================
    // Integration Tests - GitHub API
    //
    // The `*_real_api` tests below call github.com / gitlab.com for real, with
    // no credentials, so they are subject to a per-IP rate limit shared with
    // everything else running on the CI fleet. They are EXCLUDED from the
    // unit-b job in .github/workflows/rust-tests.yml for that reason: a
    // throttled provider returns a body these parsers can't decode, which
    // arrives as `ApiError`, not `RateLimitExceeded`, and fails the build on
    // PRs that never touched this crate.
    //
    // They are not dead: `cargo test -p temps-git` runs them, and they still
    // assert strictly there. Keep them that way -- if you add one, expect it
    // to run locally and on demand, not on every PR.
    // =============================================================================

    #[tokio::test]
    async fn test_github_get_repository_real_api() {
        let provider = GitHubPublicProvider::new().unwrap();

        match provider.get_repository("expressjs", "express").await {
            Ok(repo) => {
                assert_eq!(repo.name, "express");
                assert!(!repo.full_name.is_empty());
                assert!(repo.stars > 1000, "Express should have many stars");
            }
            Err(PublicRepoError::RateLimitExceeded) => {
                eprintln!("Skipping test due to rate limit");
            }
            Err(e) => panic!("Unexpected error: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_github_list_branches_real_api() {
        let provider = GitHubPublicProvider::new().unwrap();

        match provider.list_branches("expressjs", "express").await {
            Ok(branches) => {
                assert!(!branches.branches.is_empty());
                let has_master = branches.branches.iter().any(|b| b.name == "master");
                assert!(has_master, "Express should have a master branch");
            }
            Err(PublicRepoError::RateLimitExceeded) => {
                eprintln!("Skipping test due to rate limit");
            }
            Err(e) => panic!("Unexpected error: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_github_get_file_tree_real_api() {
        let provider = GitHubPublicProvider::new().unwrap();

        match provider
            .get_file_tree("expressjs", "express", "master")
            .await
        {
            Ok(files) => {
                assert!(!files.is_empty());
                let has_package_json = files.iter().any(|f| f == "package.json");
                assert!(has_package_json, "Express should have package.json");
            }
            Err(PublicRepoError::RateLimitExceeded) => {
                eprintln!("Skipping test due to rate limit");
            }
            Err(e) => panic!("Unexpected error: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_github_nonexistent_repo_real_api() {
        let provider = GitHubPublicProvider::new().unwrap();

        let result = provider
            .get_repository("this-does-not-exist-12345", "fake-repo")
            .await;

        match result {
            Err(PublicRepoError::NotFound { .. }) => {
                // Expected
            }
            Err(PublicRepoError::RateLimitExceeded) => {
                eprintln!("Skipping test due to rate limit");
            }
            Ok(_) => panic!("Should have failed for non-existent repo"),
            Err(e) => panic!("Expected NotFound error, got: {:?}", e),
        }
    }

    // =============================================================================
    // Integration Tests - GitLab API
    // =============================================================================

    #[tokio::test]
    async fn test_gitlab_get_repository_real_api() {
        let provider = GitLabPublicProvider::new().unwrap();

        // Using gitlab-org/gitlab as a well-known public repo
        match provider.get_repository("gitlab-org", "gitlab").await {
            Ok(repo) => {
                assert_eq!(repo.name, "GitLab");
                assert!(!repo.full_name.is_empty());
                assert!(repo.stars > 1000, "GitLab should have many stars");
            }
            Err(PublicRepoError::RateLimitExceeded) => {
                eprintln!("Skipping test due to rate limit");
            }
            Err(e) => panic!("Unexpected error: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_gitlab_list_branches_real_api() {
        let provider = GitLabPublicProvider::new().unwrap();

        // Using a smaller public GitLab repo for faster testing
        match provider.list_branches("gitlab-org", "gitlab-runner").await {
            Ok(branches) => {
                assert!(
                    !branches.branches.is_empty(),
                    "GitLab Runner should have branches"
                );
                // Verify branch structure - GitLab runner uses stable branches
                let first_branch = &branches.branches[0];
                assert!(
                    !first_branch.name.is_empty(),
                    "Branch name should not be empty"
                );
                assert!(
                    !first_branch.commit_sha.is_empty(),
                    "Commit SHA should not be empty"
                );
            }
            Err(PublicRepoError::RateLimitExceeded) => {
                eprintln!("Skipping test due to rate limit");
            }
            Err(e) => panic!("Unexpected error: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_gitlab_get_file_tree_real_api() {
        let provider = GitLabPublicProvider::new().unwrap();

        // Using a smaller repo for file tree test
        match provider
            .get_file_tree("gitlab-org", "gitlab-runner", "main")
            .await
        {
            Ok(files) => {
                assert!(!files.is_empty());
                // GitLab runner is a Go project, should have go.mod
                let has_go_mod = files.iter().any(|f| f == "go.mod" || f.ends_with("go.mod"));
                assert!(has_go_mod, "GitLab Runner should have go.mod");
            }
            Err(PublicRepoError::RateLimitExceeded) => {
                eprintln!("Skipping test due to rate limit");
            }
            Err(PublicRepoError::BranchNotFound { .. }) => {
                // Try with master instead
                eprintln!("main branch not found, this is expected if the default is master");
            }
            Err(e) => panic!("Unexpected error: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_gitlab_nonexistent_repo_real_api() {
        let provider = GitLabPublicProvider::new().unwrap();

        let result = provider
            .get_repository("this-does-not-exist-12345", "fake-repo")
            .await;

        match result {
            Err(PublicRepoError::NotFound { .. }) => {
                // Expected
            }
            Err(PublicRepoError::RateLimitExceeded) => {
                eprintln!("Skipping test due to rate limit");
            }
            Ok(_) => panic!("Should have failed for non-existent repo"),
            Err(e) => panic!("Expected NotFound error, got: {:?}", e),
        }
    }

    // =============================================================================
    // Integration Tests - Preset Detection
    // =============================================================================

    #[tokio::test]
    async fn test_preset_detection_with_github_real_api() {
        let provider = GitHubPublicProvider::new().unwrap();

        match provider.get_file_tree("vercel", "next.js", "canary").await {
            Ok(files) => {
                let presets = detect_presets_from_files(&files);
                let has_nextjs = presets.iter().any(|p| p.preset.contains("next"));
                assert!(has_nextjs, "Should detect Next.js preset");
            }
            Err(PublicRepoError::RateLimitExceeded) => {
                eprintln!("Skipping test due to rate limit");
            }
            Err(e) => panic!("Unexpected error: {:?}", e),
        }
    }
}
