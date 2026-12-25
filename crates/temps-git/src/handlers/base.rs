// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::audit::{
    AuditContext, GitConnectionScopeChangedAudit, GitFilesCommittedAudit,
    GitProviderCredentialAudit, GitPullRequestOpenedAudit, GitRepositoryCreatedAudit,
};
use super::compose_preview_problem::ComposePreviewProblemResponse;
use super::connection_audit::{
    audit_context, callback_context, credential_fields, record_connection_change,
    record_provider_change, stored_tokens,
};
use super::repositories::{
    check_commit_exists, get_branches_by_repository_id, get_repository_branch,
    get_repository_branches, get_repository_tags, get_tags_by_repository_id,
    list_commits_by_repository_id,
};
use super::types::GitAppState as AppState;
use super::types::GitAppState;
use crate::services::connection_health::ConnectionHealthError;
use crate::services::git_provider::GitProviderError;
use crate::services::git_provider_manager::{
    summarize_connection_access, ConnectionAccessError, ConnectionCaller, GitProviderManager,
    GitProviderManagerError, ProviderCredentialsUpdate, ScopeChangeError, ScopeChanger,
};
use crate::services::repository::RepositoryServiceError;
use crate::services::{
    git_provider::{AuthMethod, GitProviderType, RepositoryListParams},
    repository::RepositoryFilter,
};
use axum::{
    extract::{DefaultBodyLimit, OriginalUri, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Json},
    Extension,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use temps_auth::{
    permission_check, permission_guard, project_access_guard, project_scope_guard,
    require_sensitive_action, Permission, RequireAuth,
};
use temps_core::detached_write::run_to_completion;
use temps_core::secret_string::SecretString;
use temps_core::telemetry::OperationFailureCode;
use temps_core::RequestMetadata;
use temps_core::SensitiveAction;
use tracing::info;

use temps_core::problemdetails::{new as problem_new, Problem};
use temps_core::UtcDateTime;
use temps_entities::git_provider_connections::GitConnectionScope;
use temps_entities::{git_provider_connections, preset::ComposePortMapping};
use utoipa::ToSchema;

/// Reject self-hosted Git provider URLs that point at internal infrastructure
/// (loopback, RFC1918 private ranges, link-local, cloud metadata 169.254.169.254).
///
/// `GitProvidersCreate` is granted to ordinary users, and the create handlers
/// synchronously probe `{base_url}/api/.../user` with the supplied token.
/// Without this check a user could point `base_url`/`api_url` at an internal
/// service and use the create call as an SSRF oracle (SEC-07).
///
/// Two layers:
/// - here, at create time: literal IPs are checked by `validate_external_url`
///   and a hostname is resolved with `resolve_and_validate_domain`, so a name
///   that resolves to an internal address is refused with a clear 400;
/// - at connect time, every provider client uses
///   `git_provider::guarded_client_builder`, whose DNS resolver re-validates
///   and pins each lookup, so a name that *rebinds* after this check (or
///   later, when a stored connection is used) still cannot reach an internal
///   address. Redirects are never followed.
///
/// Both honour the operator's trusted private networks, which is how a Gitea
/// or GitLab on the LAN is allowed.
async fn reject_ssrf_url(label: &str, url: Option<&String>) -> Result<(), Problem> {
    let Some(url) = url else {
        return Ok(());
    };
    let refuse = |reason: String| {
        problem_new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Provider URL")
            .with_detail(format!(
                "{} '{}' is not allowed: {}",
                label,
                temps_core::url_validation::redact_url_password(url),
                reason
            ))
    };
    let parsed = temps_core::url_validation::validate_external_url(url)
        .map_err(|e| refuse(e.to_string()))?;
    if let Some(url::Host::Domain(domain)) = parsed.host() {
        let port = parsed.port_or_known_default().unwrap_or(443);
        temps_core::url_validation::resolve_and_validate_domain(domain, port)
            .await
            .map_err(|e| refuse(e.to_string()))?;
    }
    Ok(())
}

// Convert RepositoryServiceError to Problem Details
impl From<RepositoryServiceError> for Problem {
    fn from(error: RepositoryServiceError) -> Self {
        match error {
            RepositoryServiceError::DatabaseError(e) => {
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(e.to_string())
            }
            RepositoryServiceError::ConnectionNotFound => problem_new(StatusCode::NOT_FOUND)
                .with_title("Connection Not Found")
                .with_detail("The specified git provider connection was not found"),
        }
    }
}

// A caller that may not use a connection. `code` lets a client tell an
// unshared connection from a missing permission without parsing the text.
impl From<ConnectionAccessError> for Problem {
    fn from(error: ConnectionAccessError) -> Self {
        let connection_id = error.connection_id();
        let detail = error.to_string();
        match error {
            ConnectionAccessError::NotFound { .. } => problem_new(StatusCode::NOT_FOUND)
                .with_title("Connection Not Found")
                .with_detail(detail)
                .with_value("code", "connection_not_found")
                .with_value("connection_id", connection_id),
            ConnectionAccessError::MissingPermission { permission, .. } => {
                problem_new(StatusCode::FORBIDDEN)
                    .with_title("Insufficient Permissions")
                    .with_detail(detail)
                    .with_value("code", "missing_permission")
                    .with_value("connection_id", connection_id)
                    .with_value("required_permission", permission)
            }
            ConnectionAccessError::Inactive { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Connection Inactive")
                .with_detail(detail)
                .with_value("code", "connection_inactive")
                .with_value("connection_id", connection_id),
            ConnectionAccessError::NotShared { owner, .. } => problem_new(StatusCode::FORBIDDEN)
                .with_title("Connection Not Shared")
                .with_detail(detail)
                .with_value("code", "connection_not_shared")
                .with_value("connection_id", connection_id)
                .with_value("owner", owner),
            ConnectionAccessError::Database { .. } => {
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(detail)
                    .with_value("connection_id", connection_id)
            }
        }
    }
}

impl From<ScopeChangeError> for Problem {
    fn from(error: ScopeChangeError) -> Self {
        let detail = error.to_string();
        match error {
            ScopeChangeError::NotFound { connection_id } => problem_new(StatusCode::NOT_FOUND)
                .with_title("Connection Not Found")
                .with_detail(detail)
                .with_value("connection_id", connection_id),
            ScopeChangeError::OnlyOwnerShares { connection_id }
            | ScopeChangeError::NotOwnerOrAdmin { connection_id } => {
                problem_new(StatusCode::FORBIDDEN)
                    .with_title("Cannot Change Connection Scope")
                    .with_detail(detail)
                    .with_value("connection_id", connection_id)
            }
            ScopeChangeError::NoOwner { connection_id } => problem_new(StatusCode::CONFLICT)
                .with_title("Connection Has No Owner")
                .with_detail(detail)
                .with_value("connection_id", connection_id),
            ScopeChangeError::Database { connection_id, .. } => {
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(detail)
                    .with_value("connection_id", connection_id)
            }
        }
    }
}

// Convert GitProviderManagerError to Problem Details
impl From<GitProviderManagerError> for Problem {
    fn from(error: GitProviderManagerError) -> Self {
        match error {
            GitProviderManagerError::ReauthorizationUnsupported { .. } => problem_new(StatusCode::BAD_REQUEST)
                .with_title("OAuth Reauthorization Unsupported").with_detail(error.to_string())
                .with_value("code", "reauthorization_unsupported"),
            GitProviderManagerError::ReauthorizationAccountMismatch { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("OAuth Account Mismatch").with_detail(error.to_string())
                .with_value("code", "reauthorization_account_mismatch"),
            GitProviderManagerError::DatabaseError(e) => {
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(e.to_string())
            }
            GitProviderManagerError::ConnectionAccess(e) => Problem::from(e),
            GitProviderManagerError::SourceRefused(refusal) => Problem::from(refusal),
            GitProviderManagerError::ProviderError(e) => Problem::from(e),
            GitProviderManagerError::ProviderNotFound(msg) => problem_new(StatusCode::NOT_FOUND)
                .with_title("Provider Not Found")
                .with_detail(msg),
            GitProviderManagerError::ConnectionNotFound(msg) => problem_new(StatusCode::NOT_FOUND)
                .with_title("Connection Not Found")
                .with_detail(msg),
            GitProviderManagerError::InvalidConfiguration(msg) => {
                problem_new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Configuration")
                    .with_detail(msg)
            }
            GitProviderManagerError::InvalidCredentials { provider_id, .. } => {
                problem_new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Credentials")
                    .with_detail(error.to_string())
                    .with_value("provider_id", provider_id)
            }
            GitProviderManagerError::ComposePreview { path, source } => {
                problem_new(StatusCode::BAD_REQUEST)
                    .with_title("Compose Preview Failed")
                    .with_detail(format!("Compose preview for '{}' could not be rendered: {}", path, source))
            }
            GitProviderManagerError::JsonError(e) => problem_new(StatusCode::BAD_REQUEST)
                .with_title("JSON Error")
                .with_detail(e.to_string()),
            GitProviderManagerError::SyncInProgress => problem_new(StatusCode::CONFLICT)
                .with_title("Sync Already In Progress")
                .with_detail(
                    "Repository synchronization is already in progress for this connection",
                ),
            GitProviderManagerError::SyncTimeout {
                connection_id,
                deadline_secs,
            } => problem_new(StatusCode::GATEWAY_TIMEOUT)
                .with_title("Sync Timed Out")
                .with_detail(format!(
                    "Repository sync for connection {} exceeded the {}s hard deadline and was aborted; the syncing flag has been reset so you can retry.",
                    connection_id, deadline_secs
                )),
            GitProviderManagerError::RepositoryNotFound(msg) => problem_new(StatusCode::NOT_FOUND)
                .with_title("Repository Not Found")
                .with_detail(msg),
            GitProviderManagerError::ConnectionTokenExpired { connection_id } => {
                problem_new(StatusCode::BAD_REQUEST)
                    .with_title("Connection Token Expired")
                    .with_detail(format!(
                        "The access token for connection {} has expired or is invalid. Use Reauthorize for an OAuth connection, or update your personal access token using /git-connections/{}/update-token.",
                        connection_id, connection_id
                    ))
                    .with_type("https://docs.temps.sh/errors/expired_token")
                    .with_value("code", "expired_token")
                    .with_value("connection_id", connection_id)
            }
            GitProviderManagerError::ConnectionReauthorizationRequired { connection_id } => {
                problem_new(StatusCode::CONFLICT)
                    .with_title("Connection Reauthorization Required")
                    .with_detail(error.to_string())
                    .with_value("code", "reauthorization_required")
                    .with_value("connection_id", connection_id)
            }
            GitProviderManagerError::ConnectionGrantReplaced { connection_id } => {
                problem_new(StatusCode::CONFLICT)
                    .with_title("Connection Credentials Changed")
                    .with_detail(error.to_string())
                    .with_value("connection_id", connection_id)
            }
            GitProviderManagerError::TokenRefreshIncomplete { connection_id } => {
                problem_new(StatusCode::SERVICE_UNAVAILABLE)
                    .with_title("Token Refresh Incomplete")
                    .with_detail(error.to_string())
                    .with_value("connection_id", connection_id)
            }
            GitProviderManagerError::RepositoryCreation {
                connection_id,
                repository_name,
                source,
            } => match source {
                // A taken name is the caller's to fix, not an upstream outage.
                GitProviderError::RepositoryAlreadyExists { .. } => {
                    problem_new(StatusCode::CONFLICT)
                        .with_type("https://docs.temps.sh/errors/repository_already_exists")
                        .with_title("Repository Already Exists")
                        .with_detail(format!(
                            "A repository named '{}' already exists in the target account of connection {}. Choose a different name.",
                            repository_name, connection_id
                        ))
                        .with_value("connection_id", connection_id)
                        .with_value("repository_name", repository_name)
                }
                // Every other cause is the upstream call failing. The cause itself
                // stays out of the response; it can quote the provider's reply.
                GitProviderError::DatabaseError(_)
                | GitProviderError::ProviderNotFound(_)
                | GitProviderError::ConnectionNotFound(_)
                | GitProviderError::AuthenticationFailed(_)
                | GitProviderError::RefreshTokenRejected { .. }
                | GitProviderError::PermissionDenied { .. }
                | GitProviderError::ApiError(_)
                | GitProviderError::CommitNotFound { .. }
                | GitProviderError::BranchLookupUnavailable { .. }
                | GitProviderError::FileNotFound { .. }
                | GitProviderError::NotImplemented
                | GitProviderError::InvalidConfiguration(_)
                | GitProviderError::RateLimitExceeded
                | GitProviderError::HttpClientBuild { .. }
                | GitProviderError::Other(_) => problem_new(StatusCode::BAD_GATEWAY)
                    .with_title("Repository Creation Failed")
                    .with_detail(format!(
                        "The git provider could not create repository '{}' through connection {}.",
                        repository_name, connection_id
                    )),
            },
            GitProviderManagerError::RepositoryOperation {
                connection_id,
                repository,
                operation,
                reason,
            } => problem_new(StatusCode::BAD_GATEWAY)
                .with_title("Git Provider Operation Failed")
                .with_detail(format!(
                    "Failed to {} in '{}' through connection {}: {}",
                    operation, repository, connection_id, reason
                ))
                .with_value("connection_id", connection_id)
                .with_value("repository", repository),
            // The provider, not the caller, chose the URL, so this is the
            // upstream misbehaving rather than a bad request.
            GitProviderManagerError::UnsafeCloneUrl {
                connection_id,
                ref repository,
                ref source,
                ..
            } => problem_new(StatusCode::BAD_GATEWAY)
                .with_title("Unsafe Clone URL")
                .with_detail(format!(
                    "Unsafe clone URL for '{}' through connection {}: {}",
                    repository, connection_id, source
                ))
                .with_value("connection_id", connection_id)
                .with_value("repository", repository.clone()),
            GitProviderManagerError::QueueError(msg) => problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Queue Error")
                .with_detail(msg),
            GitProviderManagerError::OAuthStateInvalid(msg) => problem_new(StatusCode::BAD_REQUEST)
                .with_title("OAuth State Invalid")
                .with_detail(msg),
            GitProviderManagerError::CommitPathRejected {
                connection_id,
                ref repository,
                ref branch,
                ref path,
                ..
            } => problem_new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Commit Path")
                .with_value("connection_id", connection_id)
                .with_value("repository", repository.clone())
                .with_value("branch", branch.clone())
                .with_value("path", path.clone())
                .with_detail(error.to_string()),
            GitProviderManagerError::BaseBranchNotFound {
                connection_id,
                ref repository,
                ref branch,
                ref base_branch,
            } => problem_new(StatusCode::CONFLICT)
                .with_title("Base Branch Not Found")
                .with_value("connection_id", connection_id)
                .with_value("repository", repository.clone())
                .with_value("branch", branch.clone())
                .with_value("base_branch", base_branch.clone())
                .with_detail(error.to_string()),
            GitProviderManagerError::FilesChangedSince {
                connection_id,
                ref repository,
                ref branch,
                ref since_revision,
                ref paths,
            } => problem_new(StatusCode::CONFLICT)
                .with_title("Files Changed Since Revision")
                .with_value("connection_id", connection_id)
                .with_value("repository", repository.clone())
                .with_value("branch", branch.clone())
                .with_value("since_revision", since_revision.clone())
                .with_value("paths", paths.clone())
                .with_detail(error.to_string()),
            GitProviderManagerError::RevisionNotFound {
                connection_id,
                ref repository,
                ref branch,
                ref revision,
            } => problem_new(StatusCode::CONFLICT)
                .with_title("Revision Not Found")
                .with_value("connection_id", connection_id)
                .with_value("repository", repository.clone())
                .with_value("branch", branch.clone())
                .with_value("revision", revision.clone())
                .with_detail(error.to_string()),
            GitProviderManagerError::NothingToCommit {
                connection_id,
                ref repository,
                ref branch,
                ..
            } => problem_new(StatusCode::CONFLICT)
                .with_title("Nothing To Commit")
                .with_value("connection_id", connection_id)
                .with_value("repository", repository.clone())
                .with_value("branch", branch.clone())
                .with_detail(error.to_string()),
            GitProviderManagerError::PushRejected {
                connection_id,
                ref repository,
                ref branch,
                ..
            } => problem_new(StatusCode::CONFLICT)
                .with_title("Push Rejected")
                .with_value("connection_id", connection_id)
                .with_value("repository", repository.clone())
                .with_value("branch", branch.clone())
                .with_detail(error.to_string()),
            GitProviderManagerError::CommitTimedOut {
                connection_id,
                ref repository,
                ref branch,
                push_may_have_completed,
                ..
            } => problem_new(StatusCode::GATEWAY_TIMEOUT)
                .with_title("Commit Timed Out")
                .with_value("connection_id", connection_id)
                .with_value("repository", repository.clone())
                .with_value("branch", branch.clone())
                .with_value("push_may_have_completed", push_may_have_completed)
                .with_detail(error.to_string()),
        }
    }
}

impl From<GitProviderError> for Problem {
    fn from(error: GitProviderError) -> Self {
        match error {
            GitProviderError::DatabaseError(e) => problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_type("https://docs.temps.sh/errors/database_error")
                .with_title("Database Error")
                .with_detail(e.to_string()),
            GitProviderError::ProviderNotFound(msg) => problem_new(StatusCode::NOT_FOUND)
                .with_type("https://docs.temps.sh/errors/provider_not_found")
                .with_title("Provider Not Found")
                .with_detail(msg),
            GitProviderError::ConnectionNotFound(msg) => problem_new(StatusCode::NOT_FOUND)
                .with_type("https://docs.temps.sh/errors/connection_not_found")
                .with_title("Connection Not Found")
                .with_detail(msg),
            GitProviderError::AuthenticationFailed(msg) => problem_new(StatusCode::UNAUTHORIZED)
                .with_type("https://docs.temps.sh/errors/authentication_failed")
                .with_title("Authentication Failed")
                .with_detail(msg),
            GitProviderError::RefreshTokenRejected { .. } => problem_new(StatusCode::CONFLICT)
                .with_type("https://docs.temps.sh/errors/refresh_token_rejected")
                .with_title("Refresh Token Rejected")
                .with_detail(error.to_string()),
            GitProviderError::PermissionDenied {
                operation,
                required_permission,
                provider_message,
            } => problem_new(StatusCode::FORBIDDEN)
                .with_type("https://docs.temps.sh/errors/git_provider_permission_required")
                .with_title("Git Provider Permission Required")
                .with_detail(format!(
                    "The git provider denied permission to {}. Grant '{}' to the credential for the target repository. Provider response: {}",
                    operation, required_permission, provider_message
                ))
                .with_value("operation", operation)
                .with_value("required_permission", required_permission),
            GitProviderError::ApiError(msg) => problem_new(StatusCode::BAD_GATEWAY)
                .with_type("https://docs.temps.sh/errors/api_error")
                .with_title("API Error")
                .with_detail(msg),
            GitProviderError::CommitNotFound {
                repository,
                commit_sha,
            } => problem_new(StatusCode::NOT_FOUND)
                .with_type("https://docs.temps.sh/errors/commit_not_found")
                .with_title("Commit Not Found")
                .with_detail(format!(
                    "Commit '{}' was not found in repository '{}'",
                    commit_sha, repository
                )),
            GitProviderError::RepositoryAlreadyExists { ref name } => {
                problem_new(StatusCode::CONFLICT)
                    .with_type("https://docs.temps.sh/errors/repository_already_exists")
                    .with_title("Repository Already Exists")
                    .with_detail(format!(
                        "A repository named '{}' already exists in the target account. Choose a different name.",
                        name
                    ))
            }
            GitProviderError::FileNotFound { .. } => problem_new(StatusCode::NOT_FOUND)
                .with_type("https://docs.temps.sh/errors/file_not_found")
                .with_title("File Not Found")
                .with_detail(error.to_string()),
            // Deliberately not a 404: the lookup could not be completed, and a
            // 404 here would be read as "this branch does not exist".
            GitProviderError::BranchLookupUnavailable { ref branch, listed, .. } => {
                problem_new(StatusCode::BAD_GATEWAY)
                    .with_type("https://docs.temps.sh/errors/branch_lookup_unavailable")
                    .with_title("Branch Could Not Be Verified")
                    .with_detail(error.to_string())
                    .with_value("branch", branch.clone())
                    .with_value("listed_branches", listed)
            }
            GitProviderError::NotImplemented => problem_new(StatusCode::NOT_IMPLEMENTED)
                .with_type("https://docs.temps.sh/errors/not_implemented")
                .with_title("Not Implemented")
                .with_detail("This operation is not implemented for this provider"),
            GitProviderError::InvalidConfiguration(msg) => problem_new(StatusCode::BAD_REQUEST)
                .with_type("https://docs.temps.sh/errors/invalid_configuration")
                .with_title("Invalid Configuration")
                .with_detail(msg),
            GitProviderError::RateLimitExceeded => problem_new(StatusCode::TOO_MANY_REQUESTS)
                .with_type("https://docs.temps.sh/errors/rate_limit_exceeded")
                .with_title("Rate Limit Exceeded")
                .with_detail("You have exceeded the request rate limit for this provider."),
            GitProviderError::HttpClientBuild { .. } => {
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_type("https://docs.temps.sh/errors/internal_error")
                    .with_title("HTTP Client Unavailable")
                    .with_detail(error.to_string())
            }
            GitProviderError::Other(msg) => problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_type("https://docs.temps.sh/errors/internal_error")
                .with_title("Internal Error")
                .with_detail(msg),
        }
    }
}

impl From<ConnectionHealthError> for Problem {
    fn from(error: ConnectionHealthError) -> Self {
        match error {
            ConnectionHealthError::NotFound { connection_id } => problem_new(StatusCode::NOT_FOUND)
                .with_title("Connection Not Found")
                .with_detail(format!("Git connection {} was not found", connection_id)),
            ConnectionHealthError::Database(e) => problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Database Error")
                .with_detail(e.to_string()),
            ConnectionHealthError::ProviderManager(e) => e.into(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateProviderRequest {
    pub name: String,
    pub provider_type: String, // github, gitlab, bitbucket, gitea, generic
    pub auth_method: String,   // github_app, gitlab_app, oauth, pat, basic, ssh
    pub auth_config: serde_json::Value,
    pub base_url: Option<String>,
    pub api_url: Option<String>,
    pub webhook_secret: Option<String>,
    pub is_default: bool,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateGitHubPATRequest {
    pub name: String,
    pub token: SecretString,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateGitLabPATRequest {
    pub name: String,
    pub token: SecretString,
    pub base_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateGitLabOAuthRequest {
    pub name: String,
    pub client_id: String,
    pub client_secret: SecretString,
    pub redirect_uri: String,
    pub base_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateGiteaPATRequest {
    /// Display name for this provider.
    pub name: String,
    /// Personal access token issued by the Gitea instance.
    pub token: SecretString,
    /// HTTPS base URL of the Gitea instance, e.g. `https://git.example.com`.
    pub base_url: String,
}

/// Authentication input for a Bitbucket Cloud provider. Use `access_token` for
/// a Repository or Workspace Access Token (PAT), or `username` + `app_password`
/// for App Password (HTTP Basic) authentication.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BitbucketAuthInput {
    /// Personal / Workspace / Repository Access Token.
    AccessToken {
        /// The Bitbucket access token value.
        token: SecretString,
    },
    /// HTTP Basic / App Password authentication.
    AppPassword {
        /// Bitbucket account username.
        username: String,
        /// App password generated in Bitbucket security settings.
        password: SecretString,
    },
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateBitbucketRequest {
    /// Display name for this provider.
    pub name: String,
    /// Authentication credentials — either an access token or an app password.
    pub auth: BitbucketAuthInput,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateGenericRequest {
    /// Display name for this provider.
    pub name: String,
    /// HTTPS clone URL for the repository, e.g. `https://git.example.com/org/repo.git`.
    pub clone_url: String,
    /// HTTP Basic username used with the token. Defaults to `x-access-token` when
    /// absent or empty. Ignored for public (unauthenticated) repositories.
    pub token_username: Option<String>,
    /// Access token or password. Omit (or set to `null`) for public repositories.
    pub token: Option<SecretString>,
    /// Optional base URL of the git host for display purposes (no API is called).
    pub base_url: Option<String>,
}

/// Partial-update payload for provider credentials. Every field is optional;
/// only the fields the user re-enters are applied. The server validates that
/// the fields supplied make sense for the provider's current auth_method
/// (e.g. `app_id` + `private_key` only apply to GitHub Apps).
#[derive(Debug, Serialize, Deserialize, ToSchema, Default)]
pub struct UpdateProviderCredentialsRequest {
    /// OAuth client ID (GitLab OAuth, GitHub App).
    pub client_id: Option<String>,
    /// OAuth client secret (GitLab OAuth, GitHub App).
    pub client_secret: Option<SecretString>,
    /// Application ID (GitHub App integer as string; GitLab App string).
    pub app_id: Option<String>,
    /// GitLab App secret (not used by GitHub App — use `client_secret`).
    pub app_secret: Option<SecretString>,
    /// GitHub App private key (PEM).
    pub private_key: Option<SecretString>,
    /// GitHub App webhook secret.
    pub webhook_secret: Option<SecretString>,
    /// OAuth redirect URI (GitLab OAuth / GitLab App).
    pub redirect_uri: Option<String>,
    /// PAT for PAT-type providers.
    pub token: Option<SecretString>,
    /// Username of a basic-auth provider (generic Git server, Bitbucket app
    /// password). Omit to keep the stored username.
    pub username: Option<String>,
    /// Password or app password of a basic-auth provider.
    pub password: Option<SecretString>,
    /// SSH public key (one OpenSSH line) of an SSH-key provider. Replaced
    /// together with `private_key`, which then carries the SSH private key.
    pub public_key: Option<String>,
}

/// Result of a credential update: the provider and the names of the
/// credential fields that were replaced. Credential values are never returned.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateProviderCredentialsResponse {
    #[serde(flatten)]
    pub provider: ProviderResponse,
    /// Names of the fields that were replaced, e.g. `["password"]`. Fields
    /// that do not apply to the provider's auth method are not listed.
    pub updated_fields: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ProviderResponse {
    pub id: i32,
    pub name: String,
    pub provider_type: String,
    pub base_url: Option<String>,
    pub auth_method: String,
    pub is_active: bool,
    pub is_default: bool,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: UtcDateTime,
    #[schema(value_type = String, format = DateTime)]
    pub updated_at: UtcDateTime,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ProjectUsageInfoResponse {
    pub id: i32,
    pub name: String,
    pub slug: String,
    pub connection_id: i32,
    pub connection_name: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ProviderDeletionCheckResponse {
    pub can_delete: bool,
    pub projects_in_use: Vec<ProjectUsageInfoResponse>,
    pub message: String,
}

// A repository row describes its default branch; other cached branches must
// not appear as detections for that row. None means not inspected; [] means
// inspected with no matching preset.
fn convert_preset_json(
    cache: Option<sea_orm::JsonValue>,
    default_branch: &str,
) -> Option<Vec<ProjectPresetResponse>> {
    let json = cache?;
    let branch: temps_entities::repositories::BranchPresetData =
        serde_json::from_value(json.get(default_branch)?.clone()).ok()?;
    Some(
        branch
            .presets
            .into_iter()
            .map(|p| ProjectPresetResponse {
                path: p.path,
                preset: p.preset,
                preset_label: p.preset_label,
                exposed_port: p.exposed_port.map(i32::from),
                icon_url: p.icon_url,
                project_type: p.project_type,
                compose_files: p.compose_files,
                dockerfile_path: p.dockerfile_path,
            })
            .collect(),
    )
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ConnectionResponse {
    pub id: i32,
    pub provider_id: i32,
    pub user_id: Option<i32>,
    pub account_name: String,
    pub account_type: String,
    pub installation_id: Option<String>,
    /// Whether this connection can make authenticated provider requests.
    /// This exposes capability only; credential values are never serialized.
    pub has_authenticated_credentials: bool,
    pub is_active: bool,
    pub is_expired: bool,
    pub syncing: bool,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_synced_at: Option<UtcDateTime>,
    /// Running count of repositories persisted by the current (or most
    /// recent) sync. Resets to 0 when a new sync begins; useful for showing
    /// live progress on large syncs.
    pub synced_repository_count: i32,
    /// Current health status: "healthy", "unhealthy", or "unknown".
    pub health_status: String,
    /// Human-readable reason when health_status is "unhealthy"; null otherwise.
    pub health_message: Option<String>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_health_check_at: Option<UtcDateTime>,
    pub consecutive_health_failures: i32,
    /// Why the most recent repository sync failed or timed out; null once a
    /// sync succeeds.
    pub last_sync_error: Option<String>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_sync_error_at: Option<UtcDateTime>,
    /// Who may use the connection: `personal` (only the person who
    /// connected it) or `team` (everyone on this Temps, within their
    /// permissions).
    pub scope: GitConnectionScope,
    /// What the caller of this request may do through the connection, worked
    /// out by the same check every use goes through. Show it; don't re-derive
    /// it.
    pub access: ConnectionAccessResponse,
    /// The person who connected it, when it is shared with the team; null
    /// for a personal connection or one nobody connected.
    pub shared_by: Option<String>,
    /// The person who connected it, by name; null when nobody did (an
    /// installation created without a signed-in user) or the user is gone.
    pub owner_name: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: UtcDateTime,
    #[schema(value_type = String, format = DateTime)]
    pub updated_at: UtcDateTime,
}

/// What the caller may do through a connection.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct ConnectionAccessResponse {
    /// May read repositories through it (copy, deploy, attach to a project).
    pub read: bool,
    /// May change repositories through it (create, commit, open pull requests).
    pub write: bool,
}

fn has_authenticated_credentials(
    access_token: Option<&str>,
    installation_id: Option<&str>,
) -> bool {
    access_token.is_some_and(|value| !value.trim().is_empty())
        || installation_id.is_some_and(|value| !value.trim().is_empty())
}

impl ConnectionResponse {
    /// The connection as `caller` sees it. `owner_names` maps user ids to
    /// display names ([`GitProviderManager::user_names`]).
    pub fn for_caller(
        conn: git_provider_connections::Model,
        caller: &ConnectionCaller,
        owner_names: &HashMap<i32, String>,
    ) -> Self {
        let access = summarize_connection_access(&conn, caller);
        let owner_name = conn.owner_id().and_then(|id| owner_names.get(&id).cloned());
        let shared_by = match conn.scope {
            GitConnectionScope::Team => owner_name.clone(),
            GitConnectionScope::Personal => None,
        };
        let has_authenticated_credentials = has_authenticated_credentials(
            conn.access_token.as_deref(),
            conn.installation_id.as_deref(),
        );
        Self {
            id: conn.id,
            provider_id: conn.provider_id,
            user_id: conn.user_id,
            account_name: conn.account_name,
            account_type: conn.account_type,
            installation_id: conn.installation_id,
            has_authenticated_credentials,
            is_active: conn.is_active,
            is_expired: conn.is_expired,
            syncing: conn.syncing,
            last_synced_at: conn.last_synced_at,
            synced_repository_count: conn.synced_repository_count,
            health_status: conn.health_status,
            health_message: conn.health_message,
            last_health_check_at: conn.last_health_check_at,
            consecutive_health_failures: conn.consecutive_health_failures,
            last_sync_error: conn.last_sync_error,
            last_sync_error_at: conn.last_sync_error_at,
            scope: conn.scope,
            access: ConnectionAccessResponse {
                read: access.read,
                write: access.write,
            },
            shared_by,
            owner_name,
            created_at: conn.created_at,
            updated_at: conn.updated_at,
        }
    }
}

/// `connections` as `auth` sees them, with every owner's name read in one
/// query.
pub(crate) async fn connection_responses(
    manager: &GitProviderManager,
    auth: &temps_auth::AuthContext,
    connections: Vec<git_provider_connections::Model>,
) -> Result<Vec<ConnectionResponse>, Problem> {
    let caller = ConnectionCaller::from_auth(auth);
    let mut owner_ids: Vec<i32> = connections.iter().filter_map(|c| c.owner_id()).collect();
    owner_ids.sort_unstable();
    owner_ids.dedup();
    let owner_names = manager.user_names(&owner_ids).await.map_err(|error| {
        problem_new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Database Error")
            .with_detail(format!(
                "Failed to read the owners of {} git connection(s): {error}",
                connections.len()
            ))
    })?;
    Ok(connections
        .into_iter()
        .map(|connection| ConnectionResponse::for_caller(connection, &caller, &owner_names))
        .collect())
}

/// Record that `auth` changed who may use a connection. Nothing is recorded
/// when the scope stayed the same.
async fn audit_scope_change(
    state: &GitAppState,
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
    connection_id: i32,
    account_name: &str,
    previous_scope: GitConnectionScope,
    scope: GitConnectionScope,
) {
    if previous_scope == scope {
        return;
    }
    let audit = GitConnectionScopeChangedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        connection_id,
        account_name: account_name.to_string(),
        previous_scope: previous_scope.to_string(),
        scope: scope.to_string(),
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        tracing::error!(
            connection_id,
            user_id = auth.user_id(),
            error = %error,
            "Failed to create audit log for a git connection scope change"
        );
    }
}

/// One connection as `auth` sees it.
pub(crate) async fn connection_response(
    manager: &GitProviderManager,
    auth: &temps_auth::AuthContext,
    connection: git_provider_connections::Model,
) -> Result<ConnectionResponse, Problem> {
    let mut responses = connection_responses(manager, auth, vec![connection]).await?;
    responses.pop().ok_or_else(|| {
        problem_new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Internal Error")
            .with_detail("Building a git connection response produced no connection")
    })
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RepositoryResponse {
    pub id: i32,
    pub owner: String,
    pub name: String,
    pub full_name: String,
    pub description: Option<String>,
    pub private: bool,
    pub default_branch: String,
    pub language: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: UtcDateTime,
    #[schema(value_type = String, format = DateTime)]
    pub updated_at: UtcDateTime,
    #[schema(value_type = String, format = DateTime)]
    pub pushed_at: UtcDateTime,
    pub preset: Option<Vec<ProjectPresetResponse>>,
    /// HTTPS clone URL (e.g., https://github.com/owner/repo.git)
    pub clone_url: Option<String>,
    /// SSH clone URL (e.g., git@github.com:owner/repo.git)
    pub ssh_url: Option<String>,
    /// ID of the git provider connection this repository was synced from.
    pub git_provider_connection_id: i32,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RepositoryListResponse {
    pub repositories: Vec<RepositoryResponse>,
    pub total_count: usize,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RepositorySyncResponse {
    pub repositories: Vec<RepositoryResponse>,
    pub total_count: usize,
    #[schema(value_type = String, format = DateTime)]
    pub synced_at: UtcDateTime,
}

/// Returned by `POST /git-connections/{id}/sync` to acknowledge that a
/// sync has been kicked off in the background. Clients should poll the
/// connection's `syncing` and `synced_repository_count` fields to track
/// progress rather than waiting on this response.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RepositorySyncStartedResponse {
    pub connection_id: i32,
    pub syncing: bool,
    #[schema(value_type = String, format = DateTime)]
    pub started_at: UtcDateTime,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPresetResponse {
    pub path: String,
    pub preset: String,
    pub preset_label: String,
    /// Default exposed port for this preset (e.g., 3000 for Next.js, 8000 for FastAPI)
    pub exposed_port: Option<i32>,
    /// Icon URL for the preset
    pub icon_url: Option<String>,
    /// Project type category (e.g., "frontend", "backend", "fullstack")
    pub project_type: String,
    /// Compose file paths found in the repository (only for docker-compose preset)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compose_files: Option<Vec<String>>,
    /// Repository-root-relative path to the Dockerfile, when it does not
    /// live directly under `{path}/Dockerfile` (e.g. `docker/Dockerfile`
    /// rolled up to a `path` of `"./"`). `None` for a Dockerfile located
    /// directly at `{path}/Dockerfile` and for every non-Dockerfile preset.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub dockerfile_path: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RepositoryPresetResponse {
    pub repository_id: i32,
    pub owner: String,
    pub name: String,
    pub presets: Vec<ProjectPresetResponse>,
    #[schema(value_type = String, format = DateTime)]
    pub calculated_at: UtcDateTime,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct RepositoryListQuery {
    pub page: Option<u64>,
    pub per_page: Option<u64>,
    pub sort: Option<String>,
    pub direction: Option<String>,
    pub search: Option<String>,
    pub owner: Option<String>,
    pub language: Option<String>,
    pub private: Option<bool>,
    /// Cached default-branch preset slug, or __undetected__ for uninspected repositories.
    pub preset: Option<String>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub updated_after: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SyncedRepositoryListQuery {
    pub page: Option<u64>,
    pub per_page: Option<u64>,
    pub sort: Option<String>,
    pub direction: Option<String>,
    pub search: Option<String>,
    pub owner: Option<String>,
    pub language: Option<String>,
    pub private: Option<bool>,
    /// Cached default-branch preset slug, or __undetected__ for uninspected repositories.
    pub preset: Option<String>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub updated_after: Option<chrono::DateTime<chrono::Utc>>,
    pub git_provider_connection_id: Option<i32>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ConnectionListQuery {
    pub page: Option<u64>,
    pub per_page: Option<u64>,
    pub sort: Option<String>,
    pub direction: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ConnectionListResponse {
    pub connections: Vec<ConnectionResponse>,
    pub total_count: usize,
    pub page: u64,
    pub per_page: u64,
}

impl From<RepositoryListQuery> for RepositoryListParams {
    fn from(query: RepositoryListQuery) -> Self {
        Self {
            page: query.page,
            per_page: query.per_page.or(Some(30)), // Default to 30 per page
            sort: query.sort,
            direction: query.direction,
            organization: None, // Will be set from connection data
            search_term: query.search,
        }
    }
}

impl From<crate::services::git_provider_manager::ProjectUsageInfo> for ProjectUsageInfoResponse {
    fn from(info: crate::services::git_provider_manager::ProjectUsageInfo) -> Self {
        Self {
            id: info.id,
            name: info.name,
            slug: info.slug,
            connection_id: info.connection_id,
            connection_name: info.connection_name,
        }
    }
}

impl From<crate::services::git_provider_manager::ProviderDeletionCheck>
    for ProviderDeletionCheckResponse
{
    fn from(check: crate::services::git_provider_manager::ProviderDeletionCheck) -> Self {
        Self {
            can_delete: check.can_delete,
            projects_in_use: check.projects_in_use.into_iter().map(Into::into).collect(),
            message: check.message,
        }
    }
}

/// Create a new git provider configuration
#[utoipa::path(
    post,
    path = "/git-providers",
    request_body = CreateProviderRequest,
    responses(
        (status = 201, description = "Provider created successfully", body = ProviderResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 422, description = "A plugin does not allow source code from git; nothing was created or changed", body = temps_core::problemdetails::ProblemDetails, content_type = "application/problem+json"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn create_git_provider(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    Json(request): Json<CreateProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersCreate);

    // SSRF guard: a self-hosted base_url/api_url must not point at internal infra.
    reject_ssrf_url("base_url", request.base_url.as_ref()).await?;
    reject_ssrf_url("api_url", request.api_url.as_ref()).await?;

    // Parse provider type
    let provider_type = GitProviderType::try_from(request.provider_type.as_str()).map_err(|e| {
        problem_new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Provider Type")
            .with_detail(e.to_string())
    })?;

    // Parse auth method from config
    let auth_method =
        parse_auth_method(&request.auth_method, request.auth_config).map_err(|e| {
            problem_new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Auth Configuration")
                .with_detail(e)
        })?;

    let provider_label = provider_type.to_string();
    let (flow, connects_later) = git_auth_flow(&auth_method);
    let credentials_set = credential_fields(&auth_method, request.webhook_secret.is_some());
    let provider = run_to_completion("create a git provider", async move {
        let result = state
            .git_provider_manager
            .create_provider(
                request.name,
                provider_type,
                auth_method,
                request.base_url,
                request.api_url,
                request.webhook_secret,
                request.is_default,
            )
            .await;
        // OAuth and app providers are only connected once the callback or the
        // app installation completes, which report the outcome themselves.
        if !(connects_later && result.is_ok()) {
            report_git_provider_result(&state, Some(&provider_label), flow, &result);
        }
        let provider = result?;
        record_git_provider_credentials(
            &state,
            &auth,
            &metadata,
            ai_call.is_some(),
            "GIT_PROVIDER_CREATED",
            &provider,
            credentials_set,
        )
        .await;
        Ok(provider)
    })
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(ProviderResponse {
            id: provider.id,
            name: provider.name,
            provider_type: provider.provider_type,
            base_url: provider.base_url,
            auth_method: provider.auth_method,
            is_active: provider.is_active,
            is_default: provider.is_default,
            created_at: provider.created_at,
            updated_at: provider.updated_at,
        }),
    ))
}

/// List all git providers
#[utoipa::path(
    get,
    path = "/git-providers",
    responses(
        (status = 200, description = "List of providers", body = Vec<ProviderResponse>),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn list_git_providers(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersRead);

    let providers = state.git_provider_manager.list_providers().await?;
    let response: Vec<ProviderResponse> = providers
        .into_iter()
        .map(|p| ProviderResponse {
            id: p.id,
            name: p.name,
            provider_type: p.provider_type,
            base_url: p.base_url,
            auth_method: p.auth_method,
            is_active: p.is_active,
            is_default: p.is_default,
            created_at: p.created_at,
            updated_at: p.updated_at,
        })
        .collect();
    Ok(Json(response))
}

/// Get a specific git provider
#[utoipa::path(
    get,
    path = "/git-providers/{provider_id}",
    params(
        ("provider_id" = i32, Path, description = "Provider ID")
    ),
    responses(
        (status = 200, description = "Provider details", body = ProviderResponse),
        (status = 404, description = "Provider not found"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_git_provider(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(provider_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersRead);

    let provider = state.git_provider_manager.get_provider(provider_id).await?;
    Ok(Json(ProviderResponse {
        id: provider.id,
        name: provider.name,
        provider_type: provider.provider_type,
        base_url: provider.base_url,
        auth_method: provider.auth_method,
        is_active: provider.is_active,
        is_default: provider.is_default,
        created_at: provider.created_at,
        updated_at: provider.updated_at,
    }))
}

/// List user's git provider connections
#[utoipa::path(
    get,
    path = "/git-connections",
    params(
        ("page" = Option<u64>, Query, description = "Page number for pagination (default: 1)"),
        ("per_page" = Option<u64>, Query, description = "Number of items per page (default: 30, max: 100)"),
        ("sort" = Option<String>, Query, description = "Sort field (created_at, updated_at, account_name)"),
        ("direction" = Option<String>, Query, description = "Sort direction (asc, desc), default: desc")
    ),
    responses(
        (status = 200, description = "List of connections", body = ConnectionListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn list_connections(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ConnectionListQuery>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitConnectionsRead);

    let page = temps_core::pagination::clamp_page(query.page);
    let per_page = query.per_page.unwrap_or(30).min(100);
    let sort = query.sort.as_deref().unwrap_or("created_at");
    let direction = query.direction.as_deref().unwrap_or("desc");

    let (connections, total_count) = state
        .git_provider_manager
        .get_user_connections_paginated(page, per_page, sort, direction)
        .await?;

    let response_connections =
        connection_responses(&state.git_provider_manager, &auth, connections).await?;

    Ok(Json(ConnectionListResponse {
        connections: response_connections,
        total_count,
        page,
        per_page,
    }))
}

/// Get a single git provider connection
///
/// Returns the connection's account, sync and health state. Credential values
/// are never included; `has_authenticated_credentials` reports only whether
/// the connection can make authenticated provider requests.
#[utoipa::path(
    get,
    path = "/git-connections/{connection_id}",
    params(
        ("connection_id" = i32, Path, description = "Connection ID")
    ),
    responses(
        (status = 200, description = "Connection details", body = ConnectionResponse),
        (status = 404, description = "Connection not found"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_connection(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(connection_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, GitConnectionsRead);

    let connection = state
        .git_provider_manager
        .get_connection(connection_id)
        .await?;

    Ok(Json(
        connection_response(&state.git_provider_manager, &auth, connection).await?,
    ))
}

/// Fields of a git connection that can be changed. Absent fields are left as
/// they are.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateConnectionRequest {
    /// Who may use the connection. The person who connected it may switch it
    /// between `personal` and `team`; an administrator may only set someone
    /// else's connection back to `personal`. Sharing a personal access token
    /// or an OAuth grant lets teammates act with that person's token.
    pub scope: Option<GitConnectionScope>,
}

/// Change a git connection's settings
///
/// Today this sets who may use the connection (`scope`). The person who
/// connected it shares it with the team or takes it back; an administrator may
/// only take someone else's connection back to personal. A connection nobody
/// owns stays shared. Changing the scope is audit-logged.
#[utoipa::path(
    patch,
    path = "/git-connections/{connection_id}",
    params(
        ("connection_id" = i32, Path, description = "Connection ID")
    ),
    request_body = UpdateConnectionRequest,
    responses(
        (status = 200, description = "The connection after the change", body = ConnectionResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not the connection's owner, or an administrator sharing someone else's connection"),
        (status = 404, description = "Connection not found"),
        (status = 409, description = "The connection has no owner and cannot be made personal"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn update_connection(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(connection_id): Path<i32>,
    Json(request): Json<UpdateConnectionRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, GitConnectionsWrite);

    let connection = match request.scope {
        Some(scope) => {
            let changer = ScopeChanger {
                user_id: auth.user_id(),
                is_admin: auth.is_instance_admin(),
            };
            let (state, auth) = (state.clone(), auth.clone());
            let operation = format!("change who may use git connection {connection_id}");
            run_to_completion(operation, async move {
                let (updated, previous_scope) = state
                    .git_provider_manager
                    .set_connection_scope(changer, connection_id, scope)
                    .await?;
                audit_scope_change(
                    &state,
                    &auth,
                    &metadata,
                    connection_id,
                    &updated.account_name,
                    previous_scope,
                    updated.scope,
                )
                .await;
                Ok(updated)
            })
            .await?
        }
        None => {
            state
                .git_provider_manager
                .get_connection(connection_id)
                .await?
        }
    };

    Ok(Json(
        connection_response(&state.git_provider_manager, &auth, connection).await?,
    ))
}

/// Start a repository sync for a connection
///
/// Kicks off a background sync of the connection's repositories from the
/// provider. Returns `202 Accepted` immediately — the caller should poll
/// the connection endpoint for `syncing` / `synced_repository_count`
/// updates rather than waiting on this response. The sync is guarded by
/// a hard deadline and always releases the `syncing` flag on exit, so a
/// client that disconnects mid-sync will not leave the connection stuck.
#[utoipa::path(
    post,
    path = "/git-connections/{connection_id}/sync",
    params(
        ("connection_id" = i32, Path, description = "Connection ID")
    ),
    responses(
        (status = 202, description = "Repository sync started in background", body = RepositorySyncStartedResponse),
        (status = 404, description = "Connection not found"),
        (status = 409, description = "Sync already in progress"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn sync_repositories(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(connection_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitRepositoriesSync);

    // Connections are shared across all authenticated users (single-tenant:
    // "the team is the app" for now), so any user with GitRepositoriesSync
    // may sync any connection -- no per-owner ownership check here.

    // Fire and forget: the manager spawns a detached task owning a drop
    // guard that resets `syncing=false` on every exit path. We can
    // safely respond 202 the moment the `syncing=true` write lands.
    state
        .git_provider_manager
        .clone()
        .spawn_sync_repositories(connection_id)
        .await?;

    Ok((
        StatusCode::ACCEPTED,
        Json(RepositorySyncStartedResponse {
            connection_id,
            syncing: true,
            started_at: chrono::Utc::now(),
        }),
    ))
}

/// Request body for creating an empty repository through a git connection.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateRepositoryRequest {
    /// Repository name: letters, digits, `-`, `_` and `.`, up to 100 characters.
    #[schema(example = "my-app")]
    pub name: String,
    /// Account or organization to create it under. Defaults to the
    /// connection's own account.
    pub owner: Option<String>,
    /// Short description, up to 350 characters.
    pub description: Option<String>,
    /// Whether the repository is private. Defaults to `true`.
    #[serde(default = "default_repository_private")]
    pub private: bool,
}

fn default_repository_private() -> bool {
    true
}

/// The repository that was created. Carries no credentials.
#[derive(Debug, Serialize, ToSchema)]
pub struct CreatedRepositoryResponse {
    pub connection_id: i32,
    pub name: String,
    pub full_name: String,
    pub owner: String,
    pub private: bool,
    pub default_branch: String,
    pub web_url: String,
    pub clone_url: String,
}

/// Create an empty repository through a git connection
///
/// Uses a connection you connected, or one shared with the team, and needs
/// both `git_repositories:create` and `git_repositories:write`. The repository is created with exactly the access
/// that connection's credential has. Someone else's personal connection
/// answers 403 with `code: connection_not_shared`. Pushing code into the new
/// repository is a separate step.
#[utoipa::path(
    post,
    path = "/git-connections/{connection_id}/repositories",
    params(
        ("connection_id" = i32, Path, description = "Connection ID")
    ),
    request_body = CreateRepositoryRequest,
    responses(
        (status = 201, description = "Repository created", body = CreatedRepositoryResponse),
        (status = 400, description = "Invalid name, owner or description, or the connection is expired or its provider inactive"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the connection is someone else's and not shared"),
        (status = 404, description = "Connection not found"),
        (status = 409, description = "A repository with that name already exists, or the connection is deactivated"),
        (status = 502, description = "The git provider rejected or failed the request")
    ),
    tag = "Git Provider Connections",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn create_repository(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(connection_id): Path<i32>,
    Json(request): Json<CreateRepositoryRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, GitRepositoriesCreate);

    // The manager checks the caller may write through the connection: their
    // own, or one shared with the team.
    let repository = state
        .git_provider_manager
        .create_repository_for_user(
            connection_id,
            &ConnectionCaller::from_auth(&auth),
            &request.name,
            request.owner.as_deref(),
            request.description.as_deref(),
            request.private,
        )
        .await?;

    let audit = GitRepositoryCreatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        connection_id,
        repository_full_name: repository.full_name.clone(),
        private: repository.private,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        tracing::error!(
            "Failed to create audit log for repository {} created through connection {}: {}",
            repository.full_name,
            connection_id,
            e
        );
    }

    info!(
        "Repository {} created through git connection {} by user {}",
        repository.full_name,
        connection_id,
        auth.user_id()
    );

    Ok((
        StatusCode::CREATED,
        Json(CreatedRepositoryResponse {
            connection_id,
            name: repository.name,
            full_name: repository.full_name,
            owner: repository.owner,
            private: repository.private,
            default_branch: repository.default_branch,
            web_url: repository.web_url,
            clone_url: repository.clone_url,
        }),
    ))
}

/// How the `content` of a committed file is encoded.
#[derive(Debug, Clone, Copy, Default, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum CommitFileEncoding {
    /// `content` is the file's text, as is.
    #[default]
    Utf8,
    /// `content` is the file's bytes, base64-encoded (for binary files).
    Base64,
}

/// One file in a commit.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CommitFileRequest {
    /// Path inside the repository, relative and without `..` or `.git`
    /// segments, e.g. `cmd/server/main.go`.
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub encoding: CommitFileEncoding,
}

/// Request body for committing files to a repository.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CommitFilesRequest {
    /// Files to add or overwrite (1-100, at most 5 MiB in total). Files not
    /// listed are left as they are.
    pub files: Vec<CommitFileRequest>,
    /// Commit message (at most 500 bytes).
    pub message: String,
    /// Branch to commit to. Defaults to the repository's default branch; a
    /// branch that does not exist is created from the default branch.
    pub branch: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CommitFilesResponse {
    pub connection_id: i32,
    pub repository: String,
    pub branch: String,
    pub commit_sha: String,
    pub file_count: usize,
}

/// Commit files to a repository through a git connection
///
/// Adds a commit on top of the branch with the files given, through a
/// connection you connected or one shared with the team, so the push has
/// exactly the access that connection's credential has. History is never
/// rewritten. Someone else's personal connection answers 403 with
/// `code: connection_not_shared`.
#[utoipa::path(
    post,
    path = "/git-connections/{connection_id}/repositories/{owner}/{repo}/commits",
    params(
        ("connection_id" = i32, Path, description = "Connection ID"),
        ("owner" = String, Path, description = "Repository owner"),
        ("repo" = String, Path, description = "Repository name")
    ),
    request_body = CommitFilesRequest,
    responses(
        (status = 201, description = "Files committed", body = CommitFilesResponse),
        (status = 400, description = "Invalid path (including one through a symlink tracked in the repository), branch, message or file content, or the connection is expired or its provider inactive"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the connection is someone else's and not shared"),
        (status = 404, description = "Connection not found"),
        (status = 409, description = "Nothing to commit (the files already match the branch), or the remote rejected the push (protected branch, hook, non-fast-forward), or the connection is deactivated"),
        (status = 502, description = "The git provider failed the request"),
        (status = 504, description = "The commit timed out; `push_may_have_completed` says whether the branch must be checked before retrying")
    ),
    tag = "Git Provider Connections",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn commit_repository_files(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((connection_id, owner, repo)): Path<(i32, String, String)>,
    Json(request): Json<CommitFilesRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, GitRepositoriesWrite);

    use base64::Engine as _;
    let mut files = Vec::with_capacity(request.files.len());
    for file in request.files {
        let content = match file.encoding {
            CommitFileEncoding::Utf8 => file.content.into_bytes(),
            CommitFileEncoding::Base64 => base64::engine::general_purpose::STANDARD
                .decode(file.content.as_bytes())
                .map_err(|e| {
                    problem_new(StatusCode::BAD_REQUEST)
                        .with_title("Invalid File Content")
                        .with_detail(format!(
                            "File '{}' in a commit to '{}/{}' is not valid base64: {}",
                            file.path.escape_debug(),
                            owner,
                            repo,
                            e
                        ))
                })?,
        };
        files.push((file.path, content));
    }
    let file_count = files.len();

    let (commit_sha, branch) = state
        .git_provider_manager
        .commit_files_for_user(
            connection_id,
            &ConnectionCaller::from_auth(&auth),
            &owner,
            &repo,
            request.branch.as_deref(),
            None,
            None,
            files,
            &request.message,
        )
        .await?;

    let repository = format!("{owner}/{repo}");
    let audit = GitFilesCommittedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        connection_id,
        repository_full_name: repository.clone(),
        branch: branch.clone(),
        commit_sha: commit_sha.clone(),
        file_count,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        tracing::error!(
            "Failed to create audit log for commit {} to {} through connection {}: {}",
            commit_sha,
            repository,
            connection_id,
            e
        );
    }

    Ok((
        StatusCode::CREATED,
        Json(CommitFilesResponse {
            connection_id,
            repository,
            branch,
            commit_sha,
            file_count,
        }),
    ))
}

/// Request body for opening a pull request.
#[derive(Debug, Deserialize, ToSchema)]
pub struct OpenPullRequestRequest {
    pub title: String,
    pub body: Option<String>,
    /// Branch holding the changes.
    pub head_branch: String,
    /// Branch to merge into. Defaults to the repository's default branch.
    pub base_branch: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PullRequestResponse {
    pub connection_id: i32,
    pub repository: String,
    pub number: i32,
    pub url: String,
    pub title: String,
    pub head_branch: String,
    pub base_branch: String,
}

/// Open a pull request through a git connection
///
/// Uses a connection you connected, or one shared with the team. The head
/// branch must already exist, for example after committing to it. Someone
/// else's personal connection answers 403 with `code: connection_not_shared`.
#[utoipa::path(
    post,
    path = "/git-connections/{connection_id}/repositories/{owner}/{repo}/pull-requests",
    params(
        ("connection_id" = i32, Path, description = "Connection ID"),
        ("owner" = String, Path, description = "Repository owner"),
        ("repo" = String, Path, description = "Repository name")
    ),
    request_body = OpenPullRequestRequest,
    responses(
        (status = 201, description = "Pull request opened", body = PullRequestResponse),
        (status = 400, description = "Invalid title, branch or body, or the connection is expired or its provider inactive"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the connection is someone else's and not shared"),
        (status = 404, description = "Connection not found"),
        (status = 409, description = "The connection is deactivated"),
        (status = 502, description = "The git provider rejected or failed the request")
    ),
    tag = "Git Provider Connections",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn open_repository_pull_request(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((connection_id, owner, repo)): Path<(i32, String, String)>,
    Json(request): Json<OpenPullRequestRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, GitRepositoriesWrite);

    let pull_request = state
        .git_provider_manager
        .open_pull_request_for_user(
            connection_id,
            &ConnectionCaller::from_auth(&auth),
            &owner,
            &repo,
            &request.title,
            request.body.as_deref().unwrap_or_default(),
            &request.head_branch,
            request.base_branch.as_deref(),
        )
        .await?;

    let repository = format!("{owner}/{repo}");
    let audit = GitPullRequestOpenedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        connection_id,
        repository_full_name: repository.clone(),
        head_branch: pull_request.head_branch.clone(),
        base_branch: pull_request.base_branch.clone(),
        pull_request_number: pull_request.number,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        tracing::error!(
            "Failed to create audit log for pull request #{} on {} through connection {}: {}",
            pull_request.number,
            repository,
            connection_id,
            e
        );
    }

    Ok((
        StatusCode::CREATED,
        Json(PullRequestResponse {
            connection_id,
            repository,
            number: pull_request.number,
            url: pull_request.url,
            title: pull_request.title,
            head_branch: pull_request.head_branch,
            base_branch: pull_request.base_branch,
        }),
    ))
}

/// List repositories for a specific connection
///
/// Fetches repositories from the connected git provider with support for pagination, search, and filtering.
/// This endpoint calls the provider's API directly to get the most up-to-date repository list.
#[utoipa::path(
    get,
    path = "/git-connections/{connection_id}/repositories",
    params(
        ("connection_id" = i32, Path, description = "Connection ID"),
        ("page" = Option<u64>, Query, description = "Page number for pagination"),
        ("per_page" = Option<u64>, Query, description = "Number of items per page (max 100)"),
        ("sort" = Option<String>, Query, description = "Sort field (name, created_at, updated_at, stars, etc.)"),
        ("direction" = Option<String>, Query, description = "Sort direction (asc, desc)"),
        ("search" = Option<String>, Query, description = "Search term to filter repositories"),
        ("owner" = Option<String>, Query, description = "Filter by repository owner"),
        ("language" = Option<String>, Query, description = "Filter by programming language"),
        ("private" = Option<bool>, Query, description = "Filter by private status (true/false)"),
        ("preset" = Option<String>, Query, description = "Cached default-branch preset slug; __undetected__ means not inspected"),
        ("updated_after" = Option<String>, Query, description = "Updated on or after this RFC3339 timestamp")
    ),
    responses(
        (status = 200, description = "List of repositories", body = RepositoryListResponse),
        (status = 404, description = "Connection not found"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn list_repositories_by_connection(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(connection_id): Path<i32>,
    Query(query): Query<RepositoryListQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitRepositoriesRead);

    // 404s if the connection doesn't exist. Connections are shared across all
    // authenticated users (single-tenant: "the team is the app" for now), so
    // no per-owner ownership check here.
    state
        .git_provider_manager
        .get_connection(connection_id)
        .await?;

    let page = temps_core::pagination::clamp_page(query.page);
    let per_page = query.per_page.unwrap_or(30).min(100);

    // Build service-layer filter from query parameters
    let sort = match (
        query.sort.as_deref().unwrap_or("updated_at"),
        query.direction.as_deref().unwrap_or("desc"),
    ) {
        ("name", "asc") => Some("name".to_string()),
        ("name", "desc") => Some("name_desc".to_string()),
        ("created_at", "asc") => Some("created".to_string()),
        ("created_at", "desc") => Some("created_desc".to_string()),
        ("updated_at", "asc") => Some("updated".to_string()),
        ("updated_at", "desc") => Some("updated_desc".to_string()),
        ("pushed_at", "asc") => Some("pushed".to_string()),
        ("pushed_at", "desc") => Some("pushed_desc".to_string()),
        ("stars", "asc") => Some("stars".to_string()),
        ("stars", "desc") => Some("stars_desc".to_string()),
        ("watchers", "asc") => Some("watchers".to_string()),
        ("watchers", "desc") => Some("watchers_desc".to_string()),
        ("size", "asc") => Some("size".to_string()),
        ("size", "desc") => Some("size_desc".to_string()),
        ("issues", "asc") => Some("issues".to_string()),
        ("issues", "desc") => Some("issues_desc".to_string()),
        _ => Some("updated_desc".to_string()), // Default
    };
    let filter = RepositoryFilter {
        git_provider_connection_id: Some(connection_id),
        provider_id: None,
        user_id: None,
        search: query.search.clone(),
        owner: query.owner.clone(),
        language: query.language.clone(),
        private: query.private,
        preset: query.preset.clone(),
        updated_after: query.updated_after,
        sort,
        limit: Some(per_page),
        offset: Some(temps_core::config::page_offset(page, per_page)),
    };

    // Use repository service for fast database query instead of API calls
    let repository_models = state.repository_service.list_repositories(filter).await?;

    // Total across all pages: counted in the database, never by loading rows
    let count_filter = RepositoryFilter {
        git_provider_connection_id: Some(connection_id),
        provider_id: None,
        user_id: None,
        search: query.search.clone(),
        owner: query.owner.clone(),
        language: query.language.clone(),
        private: query.private,
        preset: query.preset.clone(),
        updated_after: query.updated_after,
        sort: None,
        limit: None,
        offset: None,
    };
    let total_count = state
        .repository_service
        .count_repositories(count_filter)
        .await? as usize;

    // Convert service models to HTTP response format
    let repositories: Vec<RepositoryResponse> = repository_models
        .into_iter()
        .map(|r| RepositoryResponse {
            id: r.id,
            owner: r.owner,
            name: r.name,
            full_name: r.full_name,
            description: r.description,
            private: r.private,
            default_branch: r.default_branch.clone(),
            language: r.language,
            created_at: r.created_at,
            updated_at: r.updated_at,
            pushed_at: r.pushed_at,
            preset: convert_preset_json(r.preset.clone(), &r.default_branch),
            clone_url: r.clone_url,
            ssh_url: r.ssh_url,
            git_provider_connection_id: r.git_provider_connection_id,
        })
        .collect();

    Ok(Json(RepositoryListResponse {
        repositories,
        total_count,
    }))
}

/// List all repositories for a specific provider
///
/// Lists repositories synced to the database across every connection under
/// this provider, with the same pagination/filtering as `/repositories`.
#[utoipa::path(
    get,
    path = "/git-providers/{provider_id}/repositories",
    params(
        ("provider_id" = i32, Path, description = "Provider ID"),
        ("page" = Option<u64>, Query, description = "Page number for pagination"),
        ("per_page" = Option<u64>, Query, description = "Number of items per page (max 100)"),
        ("sort" = Option<String>, Query, description = "Sort field (name, created_at, updated_at, stars, watchers, size, issues)"),
        ("direction" = Option<String>, Query, description = "Sort direction (asc, desc)"),
        ("search" = Option<String>, Query, description = "Search term to filter repositories"),
        ("owner" = Option<String>, Query, description = "Filter by repository owner"),
        ("language" = Option<String>, Query, description = "Filter by programming language"),
        ("private" = Option<bool>, Query, description = "Filter by private status (true/false)"),
        ("preset" = Option<String>, Query, description = "Cached default-branch preset slug; __undetected__ means not inspected"),
        ("updated_after" = Option<String>, Query, description = "Updated on or after this RFC3339 timestamp")
    ),
    responses(
        (status = 200, description = "List of repositories", body = RepositoryListResponse),
        (status = 404, description = "Provider not found"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn list_repositories_by_provider(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(provider_id): Path<i32>,
    Query(query): Query<SyncedRepositoryListQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitRepositoriesRead);

    // First verify the provider exists
    state.git_provider_manager.get_provider(provider_id).await?;

    let page = temps_core::pagination::clamp_page(query.page);
    let per_page = query.per_page.unwrap_or(30).min(100);

    let sort = match (
        query.sort.as_deref().unwrap_or("updated_at"),
        query.direction.as_deref().unwrap_or("desc"),
    ) {
        ("name", "asc") => Some("name".to_string()),
        ("name", "desc") => Some("name_desc".to_string()),
        ("created_at", "asc") => Some("created".to_string()),
        ("created_at", "desc") => Some("created_desc".to_string()),
        ("updated_at", "asc") => Some("updated".to_string()),
        ("updated_at", "desc") => Some("updated_desc".to_string()),
        ("stars", "asc") => Some("stars".to_string()),
        ("stars", "desc") => Some("stars_desc".to_string()),
        ("watchers", "asc") => Some("watchers".to_string()),
        ("watchers", "desc") => Some("watchers_desc".to_string()),
        ("size", "asc") => Some("size".to_string()),
        ("size", "desc") => Some("size_desc".to_string()),
        ("issues", "asc") => Some("issues".to_string()),
        ("issues", "desc") => Some("issues_desc".to_string()),
        _ => Some("updated_desc".to_string()), // Default
    };

    // provider_id identifies a shared, platform-level OAuth app/PAT config --
    // many users can each have their own git_provider_connections row against
    // the same provider. Connections (and their repositories) are shared
    // across all authenticated users (single-tenant: "the team is the app"
    // for now), so this is intentionally not scoped to the caller's user_id.
    let filter = RepositoryFilter {
        provider_id: Some(provider_id),
        user_id: None,
        search: query.search.clone(),
        owner: query.owner.clone(),
        language: query.language.clone(),
        private: query.private,
        preset: query.preset.clone(),
        updated_after: query.updated_after,
        sort,
        limit: Some(per_page),
        offset: Some(temps_core::config::page_offset(page, per_page)),
        ..Default::default()
    };

    let repositories = state.repository_service.list_repositories(filter).await?;

    // For total count, make a separate call without pagination.
    let count_filter = RepositoryFilter {
        provider_id: Some(provider_id),
        user_id: None,
        search: query.search.clone(),
        owner: query.owner.clone(),
        language: query.language.clone(),
        private: query.private,
        preset: query.preset.clone(),
        updated_after: query.updated_after,
        ..Default::default()
    };
    let total_count = state
        .repository_service
        .list_repositories(count_filter)
        .await?
        .len();

    let response: Vec<RepositoryResponse> = repositories
        .into_iter()
        .map(|r| RepositoryResponse {
            id: r.id,
            owner: r.owner,
            name: r.name,
            full_name: r.full_name,
            description: r.description,
            private: r.private,
            default_branch: r.default_branch.clone(),
            language: r.language,
            created_at: r.created_at,
            updated_at: r.updated_at,
            pushed_at: r.pushed_at,
            preset: convert_preset_json(r.preset.clone(), &r.default_branch),
            clone_url: r.clone_url,
            ssh_url: r.ssh_url,
            git_provider_connection_id: r.git_provider_connection_id,
        })
        .collect();
    Ok(Json(RepositoryListResponse {
        repositories: response,
        total_count,
    }))
}

/// List synced repositories with advanced filtering
///
/// Lists repositories that have been synced to the database with filtering options.
/// This provides fast access to repository metadata with filtering by connection, search, and other criteria.
#[utoipa::path(
    get,
    path = "/repositories",
    params(
        ("page" = Option<u64>, Query, description = "Page number for pagination"),
        ("per_page" = Option<u64>, Query, description = "Number of items per page (max 100)"),
        ("sort" = Option<String>, Query, description = "Sort field (name, created_at, updated_at, stars, watchers, size, issues)"),
        ("direction" = Option<String>, Query, description = "Sort direction (asc, desc)"),
        ("search" = Option<String>, Query, description = "Search term to filter repositories"),
        ("owner" = Option<String>, Query, description = "Filter by repository owner"),
        ("language" = Option<String>, Query, description = "Filter by programming language"),
        ("private" = Option<bool>, Query, description = "Filter by private status (true/false)"),
        ("preset" = Option<String>, Query, description = "Cached default-branch preset slug; __undetected__ means not inspected"),
        ("updated_after" = Option<String>, Query, description = "Updated on or after this RFC3339 timestamp"),
        ("git_provider_connection_id" = Option<i32>, Query, description = "Filter by git provider connection ID")
    ),
    responses(
        (status = 200, description = "List of synced repositories", body = RepositoryListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn list_synced_repositories(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<SyncedRepositoryListQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitRepositoriesRead);

    let page = temps_core::pagination::clamp_page(query.page);
    let per_page = query.per_page.unwrap_or(30).min(100);

    // Build service-layer filter from query parameters
    let sort = match (
        query.sort.as_deref().unwrap_or("updated_at"),
        query.direction.as_deref().unwrap_or("desc"),
    ) {
        ("name", "asc") => Some("name".to_string()),
        ("name", "desc") => Some("name_desc".to_string()),
        ("created_at", "asc") => Some("created".to_string()),
        ("created_at", "desc") => Some("created_desc".to_string()),
        ("updated_at", "asc") => Some("updated".to_string()),
        ("updated_at", "desc") => Some("updated_desc".to_string()),
        ("stars", "asc") => Some("stars".to_string()),
        ("stars", "desc") => Some("stars_desc".to_string()),
        ("watchers", "asc") => Some("watchers".to_string()),
        ("watchers", "desc") => Some("watchers_desc".to_string()),
        ("size", "asc") => Some("size".to_string()),
        ("size", "desc") => Some("size_desc".to_string()),
        ("issues", "asc") => Some("issues".to_string()),
        ("issues", "desc") => Some("issues_desc".to_string()),
        _ => Some("updated_desc".to_string()), // Default
    };

    let filter = RepositoryFilter {
        git_provider_connection_id: query.git_provider_connection_id,
        provider_id: None,
        user_id: None,
        search: query.search.clone(),
        owner: query.owner.clone(),
        language: query.language.clone(),
        private: query.private,
        preset: query.preset.clone(),
        updated_after: query.updated_after,
        sort,
        limit: Some(per_page),
        offset: Some(temps_core::config::page_offset(page, per_page)),
    };

    // Use repository service instead of direct database access
    let repository_models = state.repository_service.list_repositories(filter).await?;

    // Total across all pages: counted in the database, never by loading rows
    let count_filter = RepositoryFilter {
        git_provider_connection_id: query.git_provider_connection_id,
        provider_id: None,
        user_id: None,
        search: query.search.clone(),
        owner: query.owner.clone(),
        language: query.language.clone(),
        private: query.private,
        preset: query.preset.clone(),
        updated_after: query.updated_after,
        sort: None,
        limit: None,
        offset: None,
    };
    let total_count = state
        .repository_service
        .count_repositories(count_filter)
        .await? as usize;

    // Convert service models to HTTP response format
    let repositories: Vec<RepositoryResponse> = repository_models
        .into_iter()
        .map(|r| RepositoryResponse {
            id: r.id,
            owner: r.owner,
            name: r.name,
            full_name: r.full_name,
            description: r.description,
            private: r.private,
            default_branch: r.default_branch.clone(),
            language: r.language,
            created_at: r.created_at,
            updated_at: r.updated_at,
            pushed_at: r.pushed_at,
            preset: convert_preset_json(r.preset.clone(), &r.default_branch),
            clone_url: r.clone_url,
            ssh_url: r.ssh_url,
            git_provider_connection_id: r.git_provider_connection_id,
        })
        .collect();

    Ok(Json(RepositoryListResponse {
        repositories,
        total_count,
    }))
}

/// Get repository preset by owner and name
#[utoipa::path(
    get,
    path = "/repositories/{owner}/{name}/preset",
    params(
        ("owner" = String, Path, description = "Repository owner"),
        ("name" = String, Path, description = "Repository name"),
        ("branch" = Option<String>, Query, description = "Git branch to check (defaults to repository's default branch)")
    ),
    responses(
        (status = 200, description = "Repository preset calculated successfully", body = RepositoryPresetResponse),
        (status = 404, description = "Repository not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_repository_preset_by_name(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<PresetLiveQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitRepositoriesRead);

    // First, find the repository from any available connection
    let repository = state
        .repository_service
        .find_by_owner_and_name(&owner, &name)
        .await
        .map_err(|e| {
            problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Failed to find repository")
                .with_detail(e.to_string())
        })?
        .ok_or_else(|| {
            problem_new(StatusCode::NOT_FOUND)
                .with_title("Repository not found")
                .with_detail(format!("Repository {}/{} not found", owner, name))
        })?;

    // Calculate preset for this repository
    let preset_result = state
        .git_provider_manager
        .calculate_repository_preset_live(repository.id, query.branch)
        .await?;

    Ok((
        StatusCode::OK,
        Json(RepositoryPresetResponse {
            repository_id: preset_result.repository_id,
            owner: preset_result.owner,
            name: preset_result.name,
            presets: preset_result
                .presets
                .into_iter()
                .map(|p| ProjectPresetResponse {
                    path: p.path,
                    preset: p.preset,
                    preset_label: p.preset_label,
                    exposed_port: p.exposed_port.map(|port| port as i32),
                    icon_url: p.icon_url,
                    project_type: p.project_type,
                    compose_files: p.compose_files,
                    dockerfile_path: p.dockerfile_path,
                })
                .collect(),
            calculated_at: preset_result.calculated_at,
        }),
    ))
}

/// Get repository by owner and name from any connection
#[utoipa::path(
    get,
    path = "/repositories/{owner}/{name}",
    params(
        ("owner" = String, Path, description = "Repository owner"),
        ("name" = String, Path, description = "Repository name"),
        ("connection_id" = Option<i32>, Query, description = "Optional specific connection ID to search")
    ),
    responses(
        (status = 200, description = "Repository found", body = RepositoryResponse),
        (status = 404, description = "Repository not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_repository_by_name(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitRepositoriesRead);

    let connection_id = query
        .get("connection_id")
        .and_then(|id| id.parse::<i32>().ok());

    // Find the repository, optionally from a specific connection
    let repository = if let Some(conn_id) = connection_id {
        state
            .repository_service
            .find_by_owner_and_name_in_connection(&owner, &name, conn_id)
            .await
            .map_err(|e| {
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Failed to find repository")
                    .with_detail(e.to_string())
            })?
    } else {
        state
            .repository_service
            .find_by_owner_and_name(&owner, &name)
            .await
            .map_err(|e| {
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Failed to find repository")
                    .with_detail(e.to_string())
            })?
    };

    let repository = repository.ok_or_else(|| {
        problem_new(StatusCode::NOT_FOUND)
            .with_title("Repository not found")
            .with_detail(format!("Repository {}/{} not found", owner, name))
    })?;

    Ok((
        StatusCode::OK,
        Json(RepositoryResponse {
            id: repository.id,
            owner: repository.owner,
            name: repository.name,
            full_name: repository.full_name,
            description: repository.description,
            private: repository.private,
            default_branch: repository.default_branch.clone(),
            language: repository.language,
            created_at: repository.created_at,
            updated_at: repository.updated_at,
            pushed_at: repository.pushed_at,
            preset: convert_preset_json(repository.preset, &repository.default_branch),
            clone_url: repository.clone_url,
            ssh_url: repository.ssh_url,
            git_provider_connection_id: repository.git_provider_connection_id,
        }),
    ))
}

/// Get repository by ID
#[utoipa::path(
    get,
    path = "/repository/{repository_id}",
    params(
        ("repository_id" = i32, Path, description = "Repository ID")
    ),
    responses(
        (status = 200, description = "Repository found", body = RepositoryResponse),
        (status = 404, description = "Repository not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_repository_by_id(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(repository_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitRepositoriesRead);

    let repository = state
        .git_provider_manager
        .get_repository_by_id(repository_id)
        .await
        .map_err(|e| match e {
            GitProviderManagerError::RepositoryNotFound(_) => problem_new(StatusCode::NOT_FOUND)
                .with_title("Repository not found")
                .with_detail(format!("Repository {} not found", repository_id)),
            _ => problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Failed to find repository")
                .with_detail(e.to_string()),
        })?;

    Ok((
        StatusCode::OK,
        Json(RepositoryResponse {
            id: repository.id,
            owner: repository.owner,
            name: repository.name,
            full_name: repository.full_name,
            description: repository.description,
            private: repository.private,
            default_branch: repository.default_branch.clone(),
            language: repository.language,
            created_at: repository.created_at,
            updated_at: repository.updated_at,
            pushed_at: repository.pushed_at,
            preset: convert_preset_json(repository.preset, &repository.default_branch),
            clone_url: repository.clone_url,
            ssh_url: repository.ssh_url,
            git_provider_connection_id: repository.git_provider_connection_id,
        }),
    ))
}

/// Get all repositories with same owner/name from all git providers
#[utoipa::path(
    get,
    path = "/repositories/{owner}/{name}/all",
    params(
        ("owner" = String, Path, description = "Repository owner"),
        ("name" = String, Path, description = "Repository name")
    ),
    responses(
        (status = 200, description = "Repositories found from all providers", body = Vec<RepositoryResponse>),
        (status = 404, description = "No repositories found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_all_repositories_by_name(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((owner, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitRepositoriesRead);

    // Find all repositories with this owner/name across all git provider connections
    let repositories = state
        .repository_service
        .find_all_by_owner_and_name(&owner, &name)
        .await
        .map_err(|e| {
            problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Failed to find repositories")
                .with_detail(e.to_string())
        })?;

    if repositories.is_empty() {
        return Err(problem_new(StatusCode::NOT_FOUND)
            .with_title("No repositories found")
            .with_detail(format!(
                "No repositories named {}/{} found in any git provider",
                owner, name
            )));
    }

    let response: Vec<RepositoryResponse> = repositories
        .into_iter()
        .map(|repository| RepositoryResponse {
            id: repository.id,
            owner: repository.owner,
            name: repository.name,
            full_name: repository.full_name,
            description: repository.description,
            private: repository.private,
            default_branch: repository.default_branch.clone(),
            language: repository.language,
            created_at: repository.created_at,
            updated_at: repository.updated_at,
            pushed_at: repository.pushed_at,
            preset: convert_preset_json(repository.preset, &repository.default_branch),
            clone_url: repository.clone_url,
            ssh_url: repository.ssh_url,
            git_provider_connection_id: repository.git_provider_connection_id,
        })
        .collect();

    Ok((StatusCode::OK, Json(response)))
}

/// Configure routes for git providers
pub fn configure_routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{delete, get, patch, post};

    axum::Router::new()
        // Provider configuration management
        .route(
            "/git-providers",
            post(create_git_provider).get(list_git_providers),
        )
        .route(
            "/git-providers/{provider_id}",
            get(get_git_provider).delete(delete_git_provider),
        )
        .route(
            "/git-providers/{provider_id}/deletion-check",
            get(check_provider_deletion_safety),
        )
        .route(
            "/git-providers/{provider_id}/safe-delete",
            delete(delete_provider_safely),
        )
        .route(
            "/git-providers/{provider_id}/deactivate",
            post(deactivate_provider),
        )
        .route(
            "/git-providers/{provider_id}/activate",
            post(activate_provider),
        )
        // Quick provider creation shortcuts
        .route(
            "/git-providers/github/pat",
            post(create_github_pat_provider),
        )
        .route(
            "/git-providers/gitlab/pat",
            post(create_gitlab_pat_provider),
        )
        .route(
            "/git-providers/gitlab/oauth",
            post(create_gitlab_oauth_provider),
        )
        .route("/git-providers/gitea/pat", post(create_gitea_pat_provider))
        .route("/git-providers/bitbucket", post(create_bitbucket_provider))
        .route("/git-providers/generic", post(create_generic_provider))
        .route(
            "/git-providers/{provider_id}/credentials",
            patch(update_git_provider_credentials),
        )
        // OAuth flow (provider-specific as it configures the provider)
        .route(
            "/git-providers/{provider_id}/oauth/authorize",
            get(start_git_provider_oauth),
        )
        .route(
            "/git-providers/{provider_id}/callback",
            get(handle_git_provider_oauth_callback),
        )
        // Connection management - available at both locations
        // Under /connections for direct access to user's connections
        .route("/git-connections", get(list_connections))
        .route(
            "/git-connections/{connection_id}",
            get(get_connection)
                .patch(update_connection)
                .delete(delete_connection),
        )
        .route(
            "/git-connections/{connection_id}/deactivate",
            post(deactivate_connection),
        )
        .route(
            "/git-connections/{connection_id}/activate",
            post(activate_connection),
        )
        .route(
            "/git-connections/{connection_id}/sync",
            post(sync_repositories),
        )
        .route(
            "/git-connections/{connection_id}/repositories",
            get(list_repositories_by_connection).post(create_repository),
        )
        .route(
            "/git-connections/{connection_id}/repositories/{owner}/{repo}/commits",
            // Files travel inside the JSON body, so allow a little more than
            // axum's 2 MiB default: the 5 MiB commit limit plus base64 overhead.
            post(commit_repository_files).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/git-connections/{connection_id}/repositories/{owner}/{repo}/pull-requests",
            post(open_repository_pull_request),
        )
        .route(
            "/git-connections/{connection_id}/update-token",
            post(update_connection_token),
        )
        .route(
            "/git-connections/{connection_id}/validate",
            get(validate_connection),
        )
        .route(
            "/git-connections/{connection_id}/health-check",
            post(run_connection_health_check),
        )
        // Repository listing with advanced filtering
        .route("/repositories", get(list_synced_repositories))
        // Repository preset calculation
        .route(
            "/repositories/{repository_id}/preset/live",
            get(get_repository_preset_live),
        )
        // Repository env-example detection
        .route(
            "/repositories/{repository_id}/env-example/live",
            get(get_repository_env_example_live),
        )
        // Repository compose-file service preview
        .route(
            "/repositories/{repository_id}/compose-file/live",
            get(get_repository_compose_services_live),
        )
        .route(
            "/repositories/{repository_id}/compose-file/preview",
            post(get_repository_compose_preview),
        )
        // Repository preset by owner/name
        .route(
            "/repositories/{owner}/{name}/preset",
            get(get_repository_preset_by_name),
        )
        // Get repository from any connection by owner/name
        .route("/repositories/{owner}/{name}", get(get_repository_by_name))
        // Get all repositories with same owner/name from all providers
        .route(
            "/repositories/{owner}/{name}/all",
            get(get_all_repositories_by_name),
        )
        // Also under /git-providers/connections for creating connections (shows hierarchy)
        .route(
            "/git-providers/{provider_id}/connections",
            get(get_provider_connections),
        )
        .route(
            "/git-providers/{provider_id}/repositories",
            get(list_repositories_by_provider),
        )
        .route(
            "/repositories/{owner}/{repo}/branches",
            get(get_repository_branches),
        )
        .route(
            "/repositories/{owner}/{repo}/branch",
            get(get_repository_branch),
        )
        .route(
            "/repositories/{owner}/{repo}/tags",
            get(get_repository_tags),
        )
        // New endpoints using repository ID (singular)
        .route("/repository/{repository_id}", get(get_repository_by_id))
        .route(
            "/repository/{repository_id}/branches",
            get(get_branches_by_repository_id),
        )
        .route(
            "/repository/{repository_id}/tags",
            get(get_tags_by_repository_id),
        )
        .route(
            "/repository/{repository_id}/commits/{commit_sha}",
            get(check_commit_exists),
        )
        .route(
            "/repository/{repository_id}/commits",
            get(list_commits_by_repository_id),
        )
}

// Helper function to parse auth method
/// Start OAuth flow for a git provider
#[utoipa::path(
    get,
    path = "/git-providers/{provider_id}/oauth/authorize",
    params(
        ("provider_id" = i32, Path, description = "Git provider ID")
    ),
    responses(
        (status = 302, description = "Redirect to OAuth provider"),
        (status = 404, description = "Provider not found"),
        (status = 422, description = "A plugin does not allow source code from git; nothing was created or changed", body = temps_core::problemdetails::ProblemDetails, content_type = "application/problem+json"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn start_git_provider_oauth(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(provider_id): Path<i32>,
    headers: axum::http::HeaderMap,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitConnectionsCreate);

    let user = auth.require_user().map_err(|msg| {
        problem_new(StatusCode::FORBIDDEN)
            .with_title("User Required")
            .with_detail(msg)
    })?;

    // Extract the host from request headers for dynamic callback URL
    let host = headers
        .get("host")
        .and_then(|h| h.to_str().ok())
        .map(|host| {
            let scheme = headers
                .get("x-forwarded-proto")
                .and_then(|p| p.to_str().ok())
                .unwrap_or("https");
            format!("{}://{}/api", scheme, host)
        });

    let (auth_url, _state) = state
        .git_provider_manager
        .start_oauth_flow(provider_id, user.id, host)
        .await?;
    Ok(axum::response::Redirect::to(&auth_url))
}

/// Handle OAuth callback for a git provider
#[utoipa::path(
    get,
    path = "/git-providers/{provider_id}/callback",
    params(
        ("provider_id" = i32, Path, description = "Git provider ID"),
        ("code" = String, Query, description = "OAuth authorization code"),
        ("state" = String, Query, description = "CSRF state token")
    ),
    responses(
        (status = 302, description = "Redirect to success page"),
        (status = 400, description = "Bad request"),
        (status = 404, description = "Provider not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers"
)]
pub async fn handle_git_provider_oauth_callback(
    State(state): State<Arc<AppState>>,
    metadata: Option<Extension<RequestMetadata>>,
    Path(provider_id): Path<i32>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Result<impl IntoResponse, Problem> {
    let code = params.get("code").cloned().unwrap_or_default();
    let oauth_state = params.get("state").cloned().unwrap_or_default();

    if let Some(url) = state
        .git_provider_manager
        .reauthorization_redirect(
            &oauth_state,
            Some(provider_id),
            params.get("code").map(String::as_str),
        )
        .await?
    {
        return Ok(axum::response::Redirect::to(&url));
    }

    if code.is_empty() {
        return Err(problem_new(StatusCode::BAD_REQUEST)
            .with_title("Missing Authorization Code")
            .with_detail("OAuth authorization code is required"));
    }

    if oauth_state.is_empty() {
        return Err(problem_new(StatusCode::BAD_REQUEST)
            .with_title("Missing OAuth State")
            .with_detail("OAuth state parameter is required"));
    }

    // OAuth callbacks arrive cross-site from the provider; the browser doesn't
    // carry our API bearer token. Identify the user via the server-issued state
    // we persisted during start_oauth_flow.
    let (state_user_id, state_provider_id) = state
        .git_provider_manager
        .consume_oauth_state(&oauth_state)
        .await?;

    if state_provider_id != provider_id {
        return Err(problem_new(StatusCode::BAD_REQUEST)
            .with_title("OAuth State Mismatch")
            .with_detail("OAuth state does not match the requested provider"));
    }

    // Extract the host from request headers for consistent callback URL
    let host = headers
        .get("host")
        .and_then(|h| h.to_str().ok())
        .map(|host| {
            let scheme = headers
                .get("x-forwarded-proto")
                .and_then(|p| p.to_str().ok())
                .unwrap_or("https");
            format!("{}://{}/api", scheme, host)
        });

    let context = callback_context(
        state_user_id,
        metadata.as_ref().map(|Extension(metadata)| metadata),
    );
    let operation = format!("connect git provider {provider_id}");
    let connection = run_to_completion(operation, async move {
        let result = state
            .git_provider_manager
            .handle_oauth_callback(provider_id, code, oauth_state, state_user_id, host)
            .await;
        if state.telemetry.is_enabled() {
            let provider_label = state
                .git_provider_manager
                .get_provider(provider_id)
                .await
                .ok()
                // Re-validate the stored column through the typed enum so only a
                // fixed label can be reported.
                .and_then(|provider| {
                    GitProviderType::try_from(provider.provider_type.as_str()).ok()
                })
                .map(|provider_type| provider_type.to_string());
            report_git_provider_result(&state, provider_label.as_deref(), "oauth", &result);
        }
        let connection = result?;
        record_connection_change(
            &state,
            context,
            "GIT_CONNECTION_CREATED",
            &connection,
            stored_tokens(&connection),
        )
        .await;
        Ok(connection)
    })
    .await?;

    // Redirect to success page or dashboard
    let redirect_url = format!(
        "/git-providers/{}/connections/{}",
        provider_id, connection.id
    );
    Ok(axum::response::Redirect::to(&redirect_url))
}

/// Fixed telemetry label for a failed git provider connection. Typed variants
/// map directly; anything else is classified from the message locally, and the
/// message itself (which can carry hostnames or token fragments) is never sent.
fn git_connect_failure_code(error: &GitProviderManagerError) -> OperationFailureCode {
    match error {
        GitProviderManagerError::ProviderError(GitProviderError::AuthenticationFailed(_))
        | GitProviderManagerError::OAuthStateInvalid(_) => OperationFailureCode::Authentication,
        GitProviderManagerError::ProviderError(GitProviderError::PermissionDenied { .. }) => {
            OperationFailureCode::PermissionDenied
        }
        GitProviderManagerError::InvalidConfiguration(_)
        | GitProviderManagerError::InvalidCredentials { .. }
        | GitProviderManagerError::ProviderError(GitProviderError::InvalidConfiguration(_)) => {
            OperationFailureCode::InvalidConfiguration
        }
        GitProviderManagerError::DatabaseError(_) => OperationFailureCode::Database,
        other => OperationFailureCode::classify(&other.to_string()),
    }
}

/// Telemetry `flow` label for a provider's credential, and whether the
/// connection only completes later (OAuth callback or app installation), in
/// which case creating the provider row is not yet a connection.
fn git_auth_flow(auth_method: &AuthMethod) -> (&'static str, bool) {
    match auth_method {
        AuthMethod::GitHubApp { .. } => ("app", true),
        AuthMethod::GitLabApp { .. } | AuthMethod::OAuth { .. } => ("oauth", true),
        AuthMethod::PersonalAccessToken { .. } => ("pat", false),
        AuthMethod::BasicAuth { .. } => ("basic", false),
        AuthMethod::SSHKey { .. } => ("ssh", false),
    }
}

/// Report the outcome of connecting a git provider: `git_provider_connected`
/// on success, `git_provider_connect_failed` with a fixed code otherwise.
/// `flow` is how the credential arrived (`pat`, `oauth`, `app`, ...).
fn report_git_provider_result<T>(
    state: &AppState,
    provider: Option<&str>,
    flow: &'static str,
    result: &Result<T, GitProviderManagerError>,
) {
    use temps_core::telemetry::{TelemetryEvent, TelemetryEventKind};
    let event = match result {
        Ok(_) => TelemetryEvent::new(TelemetryEventKind::GitProviderConnected),
        Err(error) => TelemetryEvent::new(TelemetryEventKind::GitProviderConnectFailed)
            .with_failure(git_connect_failure_code(error)),
    };
    state.telemetry.report(
        event
            .with("flow", flow)
            .with_opt("provider", provider.map(str::to_string)),
    );
}

fn parse_auth_method(method_type: &str, config: serde_json::Value) -> Result<AuthMethod, String> {
    match method_type {
        "github_app" => Ok(AuthMethod::GitHubApp {
            app_id: config["app_id"].as_i64().ok_or("app_id required")? as i32,
            client_id: config["client_id"]
                .as_str()
                .ok_or("client_id required")?
                .to_string(),
            client_secret: config["client_secret"]
                .as_str()
                .ok_or("client_secret required")?
                .to_string(),
            private_key: config["private_key"]
                .as_str()
                .ok_or("private_key required")?
                .to_string(),
            webhook_secret: config["webhook_secret"]
                .as_str()
                .ok_or("webhook_secret required")?
                .to_string(),
        }),
        "gitlab_app" => Ok(AuthMethod::GitLabApp {
            app_id: config["app_id"]
                .as_str()
                .ok_or("app_id required")?
                .to_string(),
            app_secret: config["app_secret"]
                .as_str()
                .ok_or("app_secret required")?
                .to_string(),
            redirect_uri: config["redirect_uri"]
                .as_str()
                .ok_or("redirect_uri required")?
                .to_string(),
        }),
        "oauth" => Ok(AuthMethod::OAuth {
            client_id: config["client_id"]
                .as_str()
                .ok_or("client_id required")?
                .to_string(),
            client_secret: config["client_secret"]
                .as_str()
                .ok_or("client_secret required")?
                .to_string(),
            redirect_uri: config["redirect_uri"]
                .as_str()
                .ok_or("redirect_uri required")?
                .to_string(),
        }),
        "pat" => Ok(AuthMethod::PersonalAccessToken {
            token: config["token"]
                .as_str()
                .ok_or("token required")?
                .to_string(),
        }),
        "basic" => Ok(AuthMethod::BasicAuth {
            username: config["username"]
                .as_str()
                .ok_or("username required")?
                .to_string(),
            password: config["password"]
                .as_str()
                .ok_or("password required")?
                .to_string(),
        }),
        "ssh" => Ok(AuthMethod::SSHKey {
            private_key: config["private_key"]
                .as_str()
                .ok_or("private_key required")?
                .to_string(),
            public_key: config["public_key"]
                .as_str()
                .ok_or("public_key required")?
                .to_string(),
        }),
        _ => Err(format!("Unknown auth method: {}", method_type)),
    }
}

#[derive(utoipa::OpenApi)]
#[openapi(
    nest (
        (path = "/", api = crate::handlers::repositories::RepositoriesApiDoc)
    ),
    paths(
        crate::handlers::github::start_github_manifest_flow,
        crate::handlers::reauthorize::reauthorize_connection,
        crate::handlers::reauthorize::complete_connection_reauthorization,
        create_git_provider,
        list_git_providers,
        get_git_provider,
        start_git_provider_oauth,
        handle_git_provider_oauth_callback,
        list_connections,
        get_provider_connections,
        sync_repositories,
        create_repository,
        commit_repository_files,
        open_repository_pull_request,
        list_repositories_by_connection,
        get_connection,
        update_connection,
        list_repositories_by_provider,
        list_synced_repositories,
        get_repository_preset_live,
        get_repository_env_example_live,
        get_repository_compose_services_live,
        get_repository_compose_preview,
        get_repository_preset_by_name,
        get_repository_by_name,
        get_repository_by_id,
        get_all_repositories_by_name,
        create_github_pat_provider,
        create_gitlab_pat_provider,
        create_gitlab_oauth_provider,
        create_gitea_pat_provider,
        create_bitbucket_provider,
        create_generic_provider,
        update_git_provider_credentials,
        delete_git_provider,
        check_provider_deletion_safety,
        delete_provider_safely,
        deactivate_provider,
        activate_provider,
        deactivate_connection,
        activate_connection,
        delete_connection,
        update_connection_token,
        validate_connection,
        run_connection_health_check,
    ),
    components(
        schemas(
            crate::handlers::github::GithubManifestStartResponse,
            crate::handlers::reauthorize::ReauthorizationResponse,
            crate::handlers::reauthorize::CompleteReauthorizationRequest,
            CreateProviderRequest,
            ProviderResponse,
            ConnectionResponse,
            ConnectionAccessResponse,
            UpdateConnectionRequest,
            GitConnectionScope,
            ConnectionListQuery,
            ConnectionListResponse,
            RepositoryResponse,
            RepositoryPresetResponse,
            ProjectPresetResponse,
            RepositoryEnvExampleResponse,
            EnvExampleVariableResponse,
            DatabaseOptionResponse,
            RepositoryComposeServicesResponse,
            ComposeServicePreviewResponse,
            ComposePortMapping,
            ComposePreviewRequest,
            ComposePreviewResponse,
            ComposePreviewProblemResponse,
            RepositoryListQuery,
            SyncedRepositoryListQuery,
            RepositoryListResponse,
            RepositorySyncStartedResponse,
            CreateRepositoryRequest,
            CreatedRepositoryResponse,
            CommitFileEncoding,
            CommitFileRequest,
            CommitFilesRequest,
            CommitFilesResponse,
            OpenPullRequestRequest,
            PullRequestResponse,
            CreateGitHubPATRequest,
            CreateGitLabPATRequest,
            CreateGitLabOAuthRequest,
            CreateGiteaPATRequest,
            BitbucketAuthInput,
            CreateBitbucketRequest,
            CreateGenericRequest,
            UpdateProviderCredentialsRequest,
            UpdateProviderCredentialsResponse,
            ProjectUsageInfoResponse,
            ProviderDeletionCheckResponse,
            UpdateTokenRequest,
            UpdateTokenResponse,
            ValidationResponse,
        )
    ),
    tags(
        (name = "Git Providers", description = "Git provider management endpoints"),
    )
)]
pub struct GitProvidersApiDoc;

/// Create a GitHub Personal Access Token provider
#[utoipa::path(
    post,
    path = "/git-providers/github/pat",
    request_body = CreateGitHubPATRequest,
    responses(
        (status = 201, description = "GitHub PAT provider created successfully", body = ProviderResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 422, description = "A plugin does not allow source code from git; nothing was created or changed", body = temps_core::problemdetails::ProblemDetails, content_type = "application/problem+json"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn create_github_pat_provider(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    Json(request): Json<CreateGitHubPATRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersCreate);

    let user_id = auth.user_id();

    let result = state
        .git_provider_manager
        .create_github_pat_provider(request.name.clone(), request.token.into_exposed(), user_id)
        .await;
    report_git_provider_result(&state, Some("github"), "pat", &result);
    let provider = result?;
    record_git_provider_credentials(
        &state,
        &auth,
        &metadata,
        ai_call.is_some(),
        "GIT_PROVIDER_CREATED",
        &provider,
        vec!["token"],
    )
    .await;

    Ok((
        StatusCode::CREATED,
        Json(ProviderResponse {
            id: provider.id,
            name: provider.name,
            provider_type: provider.provider_type,
            base_url: provider.base_url,
            auth_method: provider.auth_method,
            is_active: provider.is_active,
            is_default: provider.is_default,
            created_at: provider.created_at,
            updated_at: provider.updated_at,
        }),
    ))
}

/// Audit a git provider created with, or given, a credential. A failed write
/// to the audit log is logged and the request still succeeds.
async fn record_git_provider_credentials(
    state: &AppState,
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
    via_ai_assistant: bool,
    action: &'static str,
    provider: &temps_entities::git_providers::Model,
    credentials_set: Vec<&'static str>,
) {
    let audit = GitProviderCredentialAudit {
        action,
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        provider_id: provider.id,
        provider_name: provider.name.clone(),
        provider_type: provider.provider_type.clone(),
        auth_method: provider.auth_method.clone(),
        base_url: super::audit::audited_base_url(provider.base_url.as_deref()),
        credentials_set,
        via_ai_assistant,
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        tracing::error!(
            provider_id = provider.id,
            action,
            error = %error,
            "failed to write the git provider credential audit log"
        );
    }
}

/// Create a GitLab PAT provider
#[utoipa::path(
    post,
    path = "/git-providers/gitlab/pat",
    request_body = CreateGitLabPATRequest,
    responses(
        (status = 201, description = "GitLab PAT provider created successfully", body = ProviderResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 422, description = "A plugin does not allow source code from git; nothing was created or changed", body = temps_core::problemdetails::ProblemDetails, content_type = "application/problem+json"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn create_gitlab_pat_provider(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    Json(request): Json<CreateGitLabPATRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersCreate);

    // SSRF guard: this handler synchronously probes {base_url}/api/v4/user with
    // the supplied token, so a malicious base_url is a live SSRF vector.
    reject_ssrf_url("base_url", request.base_url.as_ref()).await?;

    let user_id = auth.user_id();

    let result = state
        .git_provider_manager
        .create_gitlab_pat_provider(
            request.name.clone(),
            request.token.into_exposed(),
            user_id,
            request.base_url,
        )
        .await;
    report_git_provider_result(&state, Some("gitlab"), "pat", &result);
    let provider = result?;
    record_git_provider_credentials(
        &state,
        &auth,
        &metadata,
        ai_call.is_some(),
        "GIT_PROVIDER_CREATED",
        &provider,
        vec!["token"],
    )
    .await;

    Ok((
        StatusCode::CREATED,
        Json(ProviderResponse {
            id: provider.id,
            name: provider.name,
            provider_type: provider.provider_type,
            base_url: provider.base_url,
            auth_method: provider.auth_method,
            is_active: provider.is_active,
            is_default: provider.is_default,
            created_at: provider.created_at,
            updated_at: provider.updated_at,
        }),
    ))
}

/// Create a GitLab OAuth provider
#[utoipa::path(
    post,
    path = "/git-providers/gitlab/oauth",
    request_body = CreateGitLabOAuthRequest,
    responses(
        (status = 201, description = "GitLab OAuth provider created successfully", body = ProviderResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 422, description = "A plugin does not allow source code from git; nothing was created or changed", body = temps_core::problemdetails::ProblemDetails, content_type = "application/problem+json"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn create_gitlab_oauth_provider(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    Json(request): Json<CreateGitLabOAuthRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersCreate);

    // SSRF guard: the OAuth token exchange later POSTs to {base_url}/oauth/token.
    reject_ssrf_url("base_url", request.base_url.as_ref()).await?;

    let provider = run_to_completion("create a GitLab OAuth provider", async move {
        let provider = state
            .git_provider_manager
            .create_gitlab_oauth_provider(
                request.name.clone(),
                request.client_id,
                request.client_secret.into_exposed(),
                request.redirect_uri,
                request.base_url,
            )
            .await?;
        record_git_provider_credentials(
            &state,
            &auth,
            &metadata,
            ai_call.is_some(),
            "GIT_PROVIDER_CREATED",
            &provider,
            vec!["client_secret"],
        )
        .await;
        Ok(provider)
    })
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(ProviderResponse {
            id: provider.id,
            name: provider.name,
            provider_type: provider.provider_type,
            base_url: provider.base_url,
            auth_method: provider.auth_method,
            is_active: provider.is_active,
            is_default: provider.is_default,
            created_at: provider.created_at,
            updated_at: provider.updated_at,
        }),
    ))
}

/// Create a Gitea Personal Access Token provider
#[utoipa::path(
    post,
    path = "/git-providers/gitea/pat",
    request_body = CreateGiteaPATRequest,
    responses(
        (status = 201, description = "Gitea PAT provider created successfully", body = ProviderResponse),
        (status = 400, description = "Bad request — invalid URL or missing fields"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 422, description = "A plugin does not allow source code from git; nothing was created or changed", body = temps_core::problemdetails::ProblemDetails, content_type = "application/problem+json"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn create_gitea_pat_provider(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    Json(request): Json<CreateGiteaPATRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersCreate);

    // HIGH security fix: validate base_url is HTTPS-only at the handler layer.
    // reject_ssrf_url (validate_external_url) permits http://; we need the
    // stricter validate_git_url which also enforces HTTPS.  We do NOT change
    // reject_ssrf_url globally because GitLab/GitHub use it for api_url too.
    if let Err(e) = temps_core::url_validation::validate_git_url(&request.base_url) {
        return Err(problem_new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Gitea URL")
            .with_detail(format!(
                "base_url '{}' must be an HTTPS URL: {}",
                temps_core::url_validation::redact_url_password(&request.base_url),
                e
            )));
    }
    // SSRF guard: also reject RFC1918 / loopback / metadata addresses.
    reject_ssrf_url("base_url", Some(&request.base_url)).await?;

    let user_id = auth.user_id();

    let result = state
        .git_provider_manager
        .create_gitea_pat_provider(
            request.name.clone(),
            request.token.into_exposed(),
            user_id,
            request.base_url,
        )
        .await;
    report_git_provider_result(&state, Some("gitea"), "pat", &result);
    let provider = result?;
    record_git_provider_credentials(
        &state,
        &auth,
        &metadata,
        ai_call.is_some(),
        "GIT_PROVIDER_CREATED",
        &provider,
        vec!["token"],
    )
    .await;

    info!(
        provider_id = provider.id,
        provider_name = %provider.name,
        user_id = user_id,
        "Gitea PAT provider created"
    );

    Ok((
        StatusCode::CREATED,
        Json(ProviderResponse {
            id: provider.id,
            name: provider.name,
            provider_type: provider.provider_type,
            base_url: provider.base_url,
            auth_method: provider.auth_method,
            is_active: provider.is_active,
            is_default: provider.is_default,
            created_at: provider.created_at,
            updated_at: provider.updated_at,
        }),
    ))
}

/// Create a Bitbucket Cloud provider with access token or app password authentication
#[utoipa::path(
    post,
    path = "/git-providers/bitbucket",
    request_body = CreateBitbucketRequest,
    responses(
        (status = 201, description = "Bitbucket provider created successfully", body = ProviderResponse),
        (status = 400, description = "Bad request — missing or invalid auth fields"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 422, description = "A plugin does not allow source code from git; nothing was created or changed", body = temps_core::problemdetails::ProblemDetails, content_type = "application/problem+json"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn create_bitbucket_provider(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    Json(request): Json<CreateBitbucketRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersCreate);

    let user_id = auth.user_id();

    let credentials_set = match &request.auth {
        BitbucketAuthInput::AccessToken { .. } => vec!["token"],
        BitbucketAuthInput::AppPassword { .. } => vec!["password"],
    };
    let auth_method = match request.auth {
        BitbucketAuthInput::AccessToken { token } => AuthMethod::PersonalAccessToken {
            token: token.into_exposed(),
        },
        BitbucketAuthInput::AppPassword { username, password } => AuthMethod::BasicAuth {
            username,
            password: password.into_exposed(),
        },
    };

    let result = state
        .git_provider_manager
        .create_bitbucket_provider(request.name.clone(), auth_method, user_id)
        .await;
    report_git_provider_result(&state, Some("bitbucket"), "pat", &result);
    let provider = result?;
    record_git_provider_credentials(
        &state,
        &auth,
        &metadata,
        ai_call.is_some(),
        "GIT_PROVIDER_CREATED",
        &provider,
        credentials_set,
    )
    .await;

    info!(
        provider_id = provider.id,
        provider_name = %provider.name,
        user_id = user_id,
        "Bitbucket provider created"
    );

    Ok((
        StatusCode::CREATED,
        Json(ProviderResponse {
            id: provider.id,
            name: provider.name,
            provider_type: provider.provider_type,
            base_url: provider.base_url,
            auth_method: provider.auth_method,
            is_active: provider.is_active,
            is_default: provider.is_default,
            created_at: provider.created_at,
            updated_at: provider.updated_at,
        }),
    ))
}

/// Create a Generic git provider for self-hosted or arbitrary HTTPS git hosts.
/// Supports public repositories (no token) and private repositories (token-based).
#[utoipa::path(
    post,
    path = "/git-providers/generic",
    request_body = CreateGenericRequest,
    responses(
        (status = 201, description = "Generic git provider created successfully", body = ProviderResponse),
        (status = 400, description = "Bad request — invalid clone URL or missing fields"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 422, description = "A plugin does not allow source code from git; nothing was created or changed", body = temps_core::problemdetails::ProblemDetails, content_type = "application/problem+json"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn create_generic_provider(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    Json(request): Json<CreateGenericRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersCreate);

    // HIGH security fix: validate clone_url is HTTPS-only at the handler
    // layer. The service also validates, but defense-in-depth ensures the
    // 400 is returned here with a clear message before any service call.
    if let Err(e) = temps_core::url_validation::validate_git_url(&request.clone_url) {
        return Err(problem_new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Clone URL")
            .with_detail(format!(
                "clone_url '{}' must be an HTTPS URL: {}",
                temps_core::url_validation::redact_url_password(&request.clone_url),
                e
            )));
    }
    // SSRF guard: also reject RFC1918 / loopback / metadata addresses for
    // the optional base_url.
    reject_ssrf_url("base_url", request.base_url.as_ref()).await?;

    let user_id = auth.user_id();

    // Default token_username to "x-access-token" when absent or empty.
    let token_username = match request.token_username.as_deref() {
        Some(u) if !u.is_empty() => u.to_string(),
        _ => "x-access-token".to_string(),
    };

    let credentials_set = if request.token.is_some() {
        vec!["token"]
    } else {
        Vec::new()
    };
    let result = state
        .git_provider_manager
        .create_generic_provider(
            request.name.clone(),
            request.clone_url,
            token_username,
            request.token.map(SecretString::into_exposed),
            request.base_url,
            user_id,
        )
        .await;
    report_git_provider_result(&state, Some("generic"), "manual", &result);
    let provider = result?;
    record_git_provider_credentials(
        &state,
        &auth,
        &metadata,
        ai_call.is_some(),
        "GIT_PROVIDER_CREATED",
        &provider,
        credentials_set,
    )
    .await;

    info!(
        provider_id = provider.id,
        provider_name = %provider.name,
        user_id = user_id,
        "Generic git provider created"
    );

    Ok((
        StatusCode::CREATED,
        Json(ProviderResponse {
            id: provider.id,
            name: provider.name,
            provider_type: provider.provider_type,
            base_url: provider.base_url,
            auth_method: provider.auth_method,
            is_active: provider.is_active,
            is_default: provider.is_default,
            created_at: provider.created_at,
            updated_at: provider.updated_at,
        }),
    ))
}

/// Partially update credentials for an existing git provider. Only the fields
/// you send are replaced; omitted fields keep their stored values. Basic-auth
/// providers rotate `username`/`password`, SSH-key providers `private_key` and
/// `public_key` together; both refuse fields of another auth method. For the
/// other auth methods, fields that don't apply are ignored. A new token or
/// password is also written to the provider's connections. The response names
/// the replaced fields, never their values.
#[utoipa::path(
    patch,
    path = "/git-providers/{provider_id}/credentials",
    params(
        ("provider_id" = i32, Path, description = "Git provider ID")
    ),
    request_body = UpdateProviderCredentialsRequest,
    responses(
        (status = 200, description = "Credentials updated", body = UpdateProviderCredentialsResponse),
        (status = 400, description = "Invalid credentials for the provider's auth method"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Provider not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn update_git_provider_credentials(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(provider_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    Json(request): Json<UpdateProviderCredentialsRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersWrite);

    let updated = state
        .git_provider_manager
        .update_provider_credentials(
            provider_id,
            ProviderCredentialsUpdate {
                client_id: request.client_id,
                client_secret: request.client_secret.map(SecretString::into_exposed),
                app_id: request.app_id,
                app_secret: request.app_secret.map(SecretString::into_exposed),
                private_key: request.private_key.map(SecretString::into_exposed),
                webhook_secret: request.webhook_secret.map(SecretString::into_exposed),
                redirect_uri: request.redirect_uri,
                token: request.token.map(SecretString::into_exposed),
                username: request.username,
                password: request.password.map(SecretString::into_exposed),
                public_key: request.public_key,
            },
        )
        .await?;
    let provider = updated.provider;
    record_git_provider_credentials(
        &state,
        &auth,
        &metadata,
        ai_call.is_some(),
        "GIT_PROVIDER_CREDENTIALS_UPDATED",
        &provider,
        updated.updated_fields.clone(),
    )
    .await;

    Ok((
        StatusCode::OK,
        Json(UpdateProviderCredentialsResponse {
            provider: ProviderResponse {
                id: provider.id,
                name: provider.name,
                provider_type: provider.provider_type,
                base_url: provider.base_url,
                auth_method: provider.auth_method,
                is_active: provider.is_active,
                is_default: provider.is_default,
                created_at: provider.created_at,
                updated_at: provider.updated_at,
            },
            updated_fields: updated
                .updated_fields
                .into_iter()
                .map(str::to_string)
                .collect(),
        }),
    ))
}

#[derive(Debug, serde::Deserialize)]
pub struct PresetLiveQuery {
    pub branch: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
pub struct EnvExampleLiveQuery {
    pub branch: Option<String>,
    /// Project root directory whose env-example file should be detected.
    /// Defaults to the repository root.
    pub root_directory: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvExampleVariableResponse {
    /// Variable name (e.g. "DATABASE_URL")
    pub key: String,
    /// Placeholder/default value as written in the file (may be empty)
    pub default_value: String,
    /// Description derived from a `# comment` immediately preceding the
    /// variable in the file, if any
    pub description: Option<String>,
    /// The key looks like it holds a secret (`*_SECRET`, `*_KEY`,
    /// `*_TOKEN`, ...); public client keys (`NEXT_PUBLIC_*`) never do.
    #[serde(default)]
    pub looks_secret: bool,
    /// Temps can generate a value for it server-side (a session secret, not
    /// a credential for another service).
    #[serde(default)]
    pub can_generate: bool,
}

/// A managed database the app could get, with what it would fill.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseOptionResponse {
    /// The service type to create: `postgres`, `mariadb`, `mongodb`, `redis`.
    pub service_type: String,
    pub label: String,
    /// The repository points at this database.
    pub suggested: bool,
    /// One line naming the evidence, when suggested.
    pub reason: Option<String>,
    pub evidence: Vec<String>,
    /// Env-example keys a linked database of this type fills.
    pub provides: Vec<String>,
    /// App name → injected name for the keys it fills under another name
    /// (`DATABASE_URL` → `POSTGRES_URL`); set on the link as `env_aliases`.
    pub env_aliases: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryEnvExampleResponse {
    pub repository_id: i32,
    /// Path of the detected env-example file (e.g. ".env.example"), `null`
    /// if the repository has none
    pub path: Option<String>,
    pub variables: Vec<EnvExampleVariableResponse>,
    /// Every database Temps can create, the suggested ones first (strongest
    /// evidence first), each with the keys it would fill.
    #[serde(default)]
    pub databases: Vec<DatabaseOptionResponse>,
}

impl RepositoryEnvExampleResponse {
    pub(crate) fn from_domain(
        result: crate::services::git_provider_manager::RepositoryEnvExampleDomain,
    ) -> Self {
        let keys: Vec<&str> = result.variables.iter().map(|v| v.key.as_str()).collect();
        let mut databases: Vec<DatabaseOptionResponse> = result
            .suggested_services
            .iter()
            .map(|s| (s.kind, Some(s)))
            .chain(
                temps_presets::DatabaseKind::ALL
                    .into_iter()
                    .filter(|k| !result.suggested_services.iter().any(|s| s.kind == *k))
                    .map(|k| (k, None)),
            )
            .map(|(kind, suggestion)| DatabaseOptionResponse {
                service_type: kind.service_type().to_string(),
                label: kind.label().to_string(),
                suggested: suggestion.is_some(),
                reason: suggestion.map(|s| s.reason.clone()),
                evidence: suggestion.map(|s| s.evidence.clone()).unwrap_or_default(),
                provides: keys
                    .iter()
                    .filter(|k| temps_presets::provided_by(k, kind).is_some())
                    .map(|k| k.to_string())
                    .collect(),
                env_aliases: temps_presets::env_aliases(keys.iter().copied(), kind),
            })
            .collect();
        databases.dedup_by(|a, b| a.service_type == b.service_type);
        Self {
            repository_id: result.repository_id,
            path: result.path,
            variables: result
                .variables
                .into_iter()
                .map(|v| EnvExampleVariableResponse {
                    looks_secret: temps_presets::looks_secret(&v.key),
                    can_generate: temps_presets::can_generate(&v.key),
                    key: v.key,
                    default_value: v.default_value,
                    description: v.description,
                })
                .collect(),
            databases,
        }
    }
}

#[cfg(test)]
mod env_example_response_tests {
    use super::*;
    use crate::services::git_provider_manager::{
        EnvExampleVariableDomain, RepositoryEnvExampleDomain,
    };

    fn var(key: &str) -> EnvExampleVariableDomain {
        EnvExampleVariableDomain {
            key: key.to_string(),
            default_value: String::new(),
            description: None,
        }
    }

    #[test]
    fn suggested_database_comes_first_with_what_it_fills() {
        let suggestions = temps_presets::suggest_services(
            &[("DATABASE_URL".to_string(), String::new())],
            &[temps_presets::RepoFile {
                path: "package.json".into(),
                content: r#"{"dependencies":{"pg":"8"}}"#.into(),
            }],
            &[],
        );
        let response = RepositoryEnvExampleResponse::from_domain(RepositoryEnvExampleDomain {
            repository_id: 4,
            path: Some(".env.example".into()),
            variables: vec![
                var("DATABASE_URL"),
                var("SESSION_SECRET"),
                var("STRIPE_API_KEY"),
                var("PORT"),
            ],
            suggested_services: suggestions,
        });

        assert_eq!(
            response.databases.len(),
            4,
            "every database is offered once"
        );
        let first = &response.databases[0];
        assert_eq!(first.service_type, "postgres");
        assert!(first.suggested);
        assert!(first.reason.as_deref().unwrap_or_default().contains("pg"));
        assert_eq!(first.provides, vec!["DATABASE_URL".to_string()]);
        assert_eq!(
            first.env_aliases.get("DATABASE_URL").map(String::as_str),
            Some("POSTGRES_URL")
        );
        assert!(response.databases[1..].iter().all(|d| !d.suggested));

        let secret = &response.variables[1];
        assert!(secret.looks_secret && secret.can_generate);
        let api_key = &response.variables[2];
        assert!(api_key.looks_secret && !api_key.can_generate);
        assert!(!response.variables[3].looks_secret);
    }
}

#[utoipa::path(
    get,
    path = "/repositories/{repository_id}/preset/live",
    params(
        ("repository_id" = i32, Path, description = "Repository ID"),
        ("branch" = Option<String>, Query, description = "Git branch to check (defaults to repository's default branch)"),
    ),
    responses(
        (status = 200, description = "Repository presets calculated successfully - includes root preset and projects in subdirectories", body = RepositoryPresetResponse),
        (status = 401, description = "The git provider rejected the stored credential - the connection must be re-authorized"),
        (status = 404, description = "Repository not found"),
        (status = 400, description = "Bad request"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_repository_preset_live(
    State(state): State<Arc<AppState>>,
    Path(repository_id): Path<i32>,
    Query(query): Query<PresetLiveQuery>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitRepositoriesRead);

    // Use only the service layer - no direct database access
    let preset_result = state
        .git_provider_manager
        .calculate_repository_preset_live(repository_id, query.branch)
        .await?;

    Ok((
        StatusCode::OK,
        Json(RepositoryPresetResponse {
            repository_id: preset_result.repository_id,
            owner: preset_result.owner,
            name: preset_result.name,
            presets: preset_result
                .presets
                .into_iter()
                .map(|p| ProjectPresetResponse {
                    path: p.path,
                    preset: p.preset,
                    preset_label: p.preset_label,
                    exposed_port: p.exposed_port.map(|port| port as i32),
                    icon_url: p.icon_url,
                    project_type: p.project_type,
                    compose_files: p.compose_files,
                    dockerfile_path: p.dockerfile_path,
                })
                .collect(),
            calculated_at: preset_result.calculated_at,
        }),
    ))
}

/// Detect and parse a `.env.example`-style file for a connected repository
#[utoipa::path(
    get,
    path = "/repositories/{repository_id}/env-example/live",
    params(
        ("repository_id" = i32, Path, description = "Repository ID"),
        ("branch" = Option<String>, Query, description = "Git branch to check (defaults to repository's default branch)"),
        ("root_directory" = Option<String>, Query, description = "Project root directory to search (defaults to repository root)"),
    ),
    responses(
        (status = 200, description = "Env-example variables detected (empty if the repository has no env-example file)", body = RepositoryEnvExampleResponse),
        (status = 401, description = "The git provider rejected the stored credential - the connection must be re-authorized"),
        (status = 404, description = "Repository not found"),
        (status = 400, description = "Bad request"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_repository_env_example_live(
    State(state): State<Arc<AppState>>,
    Path(repository_id): Path<i32>,
    Query(query): Query<EnvExampleLiveQuery>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitRepositoriesRead);

    let result = state
        .git_provider_manager
        .calculate_repository_env_example_live(
            repository_id,
            query.branch,
            query.root_directory.as_deref().unwrap_or("./"),
        )
        .await?;

    Ok((
        StatusCode::OK,
        Json(RepositoryEnvExampleResponse::from_domain(result)),
    ))
}

#[derive(Debug, serde::Deserialize)]
pub struct ComposeServicesLiveQuery {
    pub branch: Option<String>,
    /// Compose file path to fetch and parse (from the `compose_files` list
    /// `/preset/live` already returned, or a custom path the user typed).
    pub path: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ComposeServicePreviewResponse {
    pub name: String,
    pub image: Option<String>,
    pub depends_on: Vec<String>,
    /// Environment variable names declared by this service. Values are
    /// intentionally omitted.
    pub environment_variables: Vec<String>,
    /// True when the image looks like a well-known database engine
    /// (Postgres/MySQL/MariaDB/MongoDB/Redis and common forks) — a raw
    /// compose service never becomes a Temps-managed `external_services` row,
    /// so it never gets backup/restore. Informational only.
    pub looks_like_database: bool,
    /// Well-known managed-service family detected from the image, if any.
    pub detected_service_type: Option<temps_entities::preset::ComposeServiceFamily>,
    /// Ports declared by Compose. Route `target`, not `published`: the latter
    /// is only the optional host-side Docker port.
    pub ports: Vec<ComposePortMapping>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryComposeServicesResponse {
    pub repository_id: i32,
    pub path: String,
    pub services: Vec<ComposeServicePreviewResponse>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ComposePreviewRequest {
    pub branch: Option<String>,
    pub path: String,
    pub compose_override: Option<String>,
    #[serde(default)]
    pub excluded_services: Vec<String>,
    /// Advisory preview only. Deployment reloads the saved project policy.
    /// Ignored when `project_id` is set: the saved policy is used instead.
    #[serde(default)]
    pub preview_policy: temps_entities::compose_security::ComposeSecurityPolicy,
    /// The project this Compose file deploys. When set, the preview runs the
    /// deploy job's check with that project's saved security policy and the
    /// environment's variables (values are never returned), so it fails with
    /// the same error class a deployment would.
    pub project_id: Option<i32>,
    /// Environment whose variables resolve `${VAR}`; defaults to the
    /// project's production environment. Requires `project_id`.
    pub environment_id: Option<i32>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ComposePreviewResponse {
    pub repository_id: i32,
    pub path: String,
    /// Effective user-controlled Compose YAML with sensitive values redacted.
    pub effective_compose: String,
    pub enabled_services: Vec<String>,
    pub disabled_services: Vec<String>,
    pub redacted_values: usize,
    /// The deploy-time Compose check this preview ran (resolution, policy,
    /// referenced variable names). `None` when the check is unavailable.
    pub check: Option<temps_presets::compose_check::ComposeCheckReport>,
    /// Set when the override repeats the whole repository file.
    pub override_redundancy: Option<temps_presets::compose_check::ComposeOverrideRedundancy>,
    /// What to do about `override_redundancy`.
    pub override_warning: Option<String>,
}

/// Parse a compose file's services for a connected repository, live
#[utoipa::path(
    get,
    path = "/repositories/{repository_id}/compose-file/live",
    params(
        ("repository_id" = i32, Path, description = "Repository ID"),
        ("branch" = Option<String>, Query, description = "Git branch to check (defaults to repository's default branch)"),
        ("path" = String, Query, description = "Compose file path to fetch and parse"),
    ),
    responses(
        (status = 200, description = "Compose services parsed successfully", body = RepositoryComposeServicesResponse),
        (status = 401, description = "The git provider rejected the stored credential - the connection must be re-authorized"),
        (status = 404, description = "Repository not found"),
        (status = 400, description = "Bad request, or the compose file could not be parsed"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_repository_compose_services_live(
    State(state): State<Arc<AppState>>,
    Path(repository_id): Path<i32>,
    Query(query): Query<ComposeServicesLiveQuery>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitRepositoriesRead);

    let result = state
        .git_provider_manager
        .calculate_repository_compose_services_live(repository_id, query.branch, query.path)
        .await?;

    Ok((
        StatusCode::OK,
        Json(RepositoryComposeServicesResponse {
            repository_id: result.repository_id,
            path: result.path,
            services: result
                .services
                .into_iter()
                .map(|s| ComposeServicePreviewResponse {
                    name: s.name,
                    image: s.image,
                    depends_on: s.depends_on,
                    environment_variables: s.environment_variables,
                    looks_like_database: s.looks_like_database,
                    detected_service_type: s.detected_service_type,
                    ports: s.ports,
                })
                .collect(),
        }),
    ))
}

/// Render a redacted effective Compose preview for a connected repository.
#[utoipa::path(
    post,
    path = "/repositories/{repository_id}/compose-file/preview",
    params(("repository_id" = i32, Path, description = "Repository ID")),
    request_body = ComposePreviewRequest,
    responses(
        (status = 200, description = "Effective Compose preview rendered", body = ComposePreviewResponse),
        (status = 400, description = "Compose file or override is invalid", body = ComposePreviewProblemResponse, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required"),
        (status = 404, description = "Repository not found")
    ),
    tag = "Git Providers",
    security(("bearer_auth" = []))
)]
pub async fn get_repository_compose_preview(
    State(state): State<Arc<AppState>>,
    Path(repository_id): Path<i32>,
    OriginalUri(uri): OriginalUri,
    RequireAuth(auth): RequireAuth,
    Json(request): Json<ComposePreviewRequest>,
) -> Result<axum::response::Response, Problem> {
    permission_check!(auth, Permission::GitRepositoriesRead);
    if let Some(project_id) = request.project_id {
        // The check resolves the project's environment variables (values are
        // redacted from every message), so it is gated like the project.
        permission_check!(auth, Permission::ProjectsRead);
        project_scope_guard!(auth, project_id);
        project_access_guard!(auth, project_id, state.project_access_checker);
    } else if request.environment_id.is_some() {
        return Err(problem_new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Compose Preview Request")
            .with_detail("environmentId requires projectId: environment variables are only loaded for a project"));
    }

    let source = state
        .git_provider_manager
        .fetch_repository_compose_source(
            repository_id,
            request.branch.clone(),
            request.path.clone(),
        )
        .await?;

    let check_request = match &state.compose_checker {
        Some(checker) => {
            let scope = compose_preview_check_scope(
                checker.as_ref(),
                &source.path,
                request.project_id,
                request.environment_id,
                &request.preview_policy,
            )
            .await?;
            let repository_env = match state
                .git_provider_manager
                .read_repository_text_file(
                    source.connection_id,
                    &source.owner,
                    &source.name,
                    &scope.env_path,
                    &source.git_ref,
                )
                .await
            {
                Ok(content) => Some(content),
                Err(error) => {
                    tracing::debug!(
                        repository_id = source.repository_id,
                        "Repository .env '{}' not read for the Compose preview check: {error}",
                        scope.env_path
                    );
                    None
                }
            };
            Some(temps_presets::compose_check::ComposeCheckRequest {
                project_id: request.project_id,
                environment_id: scope.environment_id,
                project_name: scope.project_name,
                compose_file: scope.compose_file,
                content: source.content.clone(),
                compose_override: request.compose_override.clone(),
                excluded_services: request.excluded_services.clone(),
                policy: scope.policy,
                environment: scope.environment,
                repository_env,
                // The checker fetches the files `include`/`extends` reference
                // at this same revision, so they resolve as in a checkout.
                repository: Some(temps_presets::compose_check::ComposeRepositorySource {
                    connection_id: source.connection_id,
                    owner: source.owner.clone(),
                    name: source.name.clone(),
                    git_ref: source.git_ref.clone(),
                    directory: scope.directory,
                }),
                reference_files: Default::default(),
            })
        }
        None => None,
    };

    compose_preview_response(
        state.compose_checker.as_deref(),
        &source,
        check_request,
        &request,
        &uri,
    )
    .await
}

/// Run the deploy-time check (when available) and render the preview. A
/// failed check is returned exactly as the deployment would report it; the
/// preview is rendered with the same policy the check used.
async fn compose_preview_response(
    checker: Option<&dyn temps_presets::compose_check::ComposeConfigurationChecker>,
    source: &crate::services::git_provider_manager::RepositoryComposeSourceDomain,
    check_request: Option<temps_presets::compose_check::ComposeCheckRequest>,
    request: &ComposePreviewRequest,
    uri: &axum::http::Uri,
) -> Result<axum::response::Response, Problem> {
    let mut policy = request.preview_policy.clone();
    let mut check = None;
    if let (Some(checker), Some(check_request)) = (checker, check_request) {
        policy = check_request.policy.clone();
        let report = checker.check(check_request).await;
        if !report.passed {
            return Ok(
                ComposePreviewProblemResponse::from_check(&source.path, uri, report)
                    .into_response(),
            );
        }
        check = Some(report);
    }

    let result = match GitProviderManager::render_repository_compose_preview(
        source,
        request.compose_override.as_deref(),
        &request.excluded_services,
        &policy,
    ) {
        Ok(result) => result,
        Err(GitProviderManagerError::ComposePreview { path, source }) => {
            return Ok(ComposePreviewProblemResponse::new(
                "Compose Preview Failed",
                &path,
                uri,
                &source,
            )
            .into_response());
        }
        Err(error) => return Err(error.into()),
    };

    let override_redundancy = request.compose_override.as_deref().and_then(|value| {
        temps_presets::compose_check::override_redundancy(&source.content, value)
    });
    Ok((
        StatusCode::OK,
        Json(ComposePreviewResponse {
            repository_id: result.repository_id,
            path: result.path,
            effective_compose: result.preview.yaml,
            enabled_services: result.preview.enabled_services,
            disabled_services: result.preview.disabled_services,
            redacted_values: result.preview.redacted_values,
            check,
            override_warning: override_redundancy.map(|value| value.warning().to_string()),
            override_redundancy,
        }),
    )
        .into_response())
}

/// What a preview check runs against.
#[derive(Debug)]
struct ComposePreviewCheckScope {
    /// The environment a deployment would go to, of the project if one is set.
    environment_id: Option<i32>,
    project_name: String,
    /// Compose file relative to the Compose project directory.
    compose_file: String,
    /// Repository path of the `.env` Compose would read.
    env_path: String,
    /// Compose project directory inside the repository; `.` for the root.
    directory: String,
    policy: temps_entities::compose_security::ComposeSecurityPolicy,
    environment: HashMap<String, String>,
}

/// The project's saved policy, environment variables and Compose project
/// name when `project_id` is set; otherwise the request's advisory policy,
/// no variables, and the Compose file's own directory.
async fn compose_preview_check_scope(
    checker: &dyn temps_presets::compose_check::ComposeConfigurationChecker,
    path: &str,
    project_id: Option<i32>,
    environment_id: Option<i32>,
    preview_policy: &temps_entities::compose_security::ComposeSecurityPolicy,
) -> Result<ComposePreviewCheckScope, Problem> {
    let (environment_id, project_name, directory, policy, environment) = match project_id {
        Some(project_id) => {
            let context = checker
                .load_project_context(project_id, environment_id)
                .await
                .map_err(compose_context_problem)?;
            (
                context.environment_id,
                context.project_name,
                context.directory,
                context.policy,
                context.environment,
            )
        }
        None => (
            None,
            "temps-preview".to_string(),
            compose_directory(path),
            preview_policy.clone(),
            HashMap::new(),
        ),
    };
    let env_path = if directory == "." {
        ".env".to_string()
    } else {
        format!("{directory}/.env")
    };
    Ok(ComposePreviewCheckScope {
        environment_id,
        project_name,
        compose_file: compose_file_in_directory(path, &directory),
        env_path,
        directory,
        policy,
        environment,
    })
}

fn compose_context_problem(error: temps_presets::compose_check::ComposeContextError) -> Problem {
    use temps_presets::compose_check::ComposeContextError;
    match error {
        ComposeContextError::ProjectNotFound { .. } => problem_new(StatusCode::NOT_FOUND)
            .with_title("Project Not Found")
            .with_detail(error.to_string()),
        ComposeContextError::EnvironmentNotFound { .. } => problem_new(StatusCode::NOT_FOUND)
            .with_title("Environment Not Found")
            .with_detail(error.to_string()),
        ComposeContextError::NotComposeProject { .. } => problem_new(StatusCode::BAD_REQUEST)
            .with_title("Not a Docker Compose Project")
            .with_detail(error.to_string()),
        ComposeContextError::Load { .. } => problem_new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Compose Check Context Unavailable")
            .with_detail(error.to_string()),
    }
}

/// The repository directory holding `path`; `.` for the repository root.
fn compose_directory(path: &str) -> String {
    let path = path.trim_start_matches("./");
    match path.rsplit_once('/') {
        Some((directory, _)) if !directory.is_empty() => directory.to_string(),
        _ => ".".to_string(),
    }
}

/// `path` relative to the Compose project `directory`, as the deploy job
/// passes it to `docker compose -f`.
fn compose_file_in_directory(path: &str, directory: &str) -> String {
    let path = path.trim_start_matches("./");
    if directory == "." {
        return path.to_string();
    }
    match path
        .strip_prefix(directory)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        Some(relative) => relative.to_string(),
        None => path.rsplit('/').next().unwrap_or(path).to_string(),
    }
}

/// Get connections for a specific git provider
#[utoipa::path(
    get,
    path = "/git-providers/{provider_id}/connections",
    params(
        ("provider_id" = i32, Path, description = "Provider ID to get connections for")
    ),
    responses(
        (status = 200, description = "List of connections for the provider", body = Vec<ConnectionResponse>),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Provider not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_provider_connections(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(provider_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitConnectionsRead);

    // Every connection under this provider, not just the caller's active ones:
    // this list is what tells the user why a provider cannot be deleted, so a
    // connection it hides is a dead end.
    let connections = state
        .git_provider_manager
        .get_all_provider_connections(provider_id)
        .await?;

    let response = connection_responses(&state.git_provider_manager, &auth, connections).await?;

    Ok((StatusCode::OK, Json(response)))
}

/// Deactivate a git provider
#[utoipa::path(
    post,
    path = "/git-providers/{provider_id}/deactivate",
    params(
        ("provider_id" = i32, Path, description = "Provider ID")
    ),
    responses(
        (status = 200, description = "Provider deactivated successfully"),
        (status = 404, description = "Provider not found"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn deactivate_provider(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(provider_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersWrite);

    let context = audit_context(auth.user_id(), &metadata);
    run_to_completion(
        format!("deactivate git provider {provider_id}"),
        async move {
            let changed = state
                .git_provider_manager
                .deactivate_provider(provider_id)
                .await?;
            if let Some(provider) = changed {
                record_provider_change(&state, context, "GIT_PROVIDER_DEACTIVATED", &provider, &[])
                    .await;
            }
            Ok(())
        },
    )
    .await?;
    Ok(StatusCode::OK)
}

/// Activate a git provider
#[utoipa::path(
    post,
    path = "/git-providers/{provider_id}/activate",
    params(
        ("provider_id" = i32, Path, description = "Provider ID")
    ),
    responses(
        (status = 200, description = "Provider activated successfully"),
        (status = 404, description = "Provider not found"),
        (status = 401, description = "Unauthorized"),
        (status = 422, description = "A plugin does not allow source code from git; nothing was created or changed", body = temps_core::problemdetails::ProblemDetails, content_type = "application/problem+json"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn activate_provider(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(provider_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersWrite);

    let context = audit_context(auth.user_id(), &metadata);
    run_to_completion(format!("activate git provider {provider_id}"), async move {
        let changed = state
            .git_provider_manager
            .activate_provider(provider_id)
            .await?;
        if let Some(provider) = changed {
            record_provider_change(&state, context, "GIT_PROVIDER_ACTIVATED", &provider, &[]).await;
        }
        Ok(())
    })
    .await?;
    Ok(StatusCode::OK)
}

/// Permanently delete a git provider
#[utoipa::path(
    delete,
    path = "/git-providers/{provider_id}",
    params(
        ("provider_id" = i32, Path, description = "Provider ID")
    ),
    responses(
        (status = 204, description = "Provider deleted successfully"),
        (status = 400, description = "Provider has connections and cannot be deleted"),
        (status = 404, description = "Provider not found"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn delete_git_provider(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(provider_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersDelete);
    require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::DeleteGitProvider { provider_id },
    )
    .await?;

    let context = audit_context(auth.user_id(), &metadata);
    run_to_completion(format!("delete git provider {provider_id}"), async move {
        let deleted = state
            .git_provider_manager
            .delete_provider(provider_id)
            .await?;
        record_provider_change(
            &state,
            context,
            "GIT_PROVIDER_DELETED",
            &deleted.provider,
            &deleted.connections,
        )
        .await;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Check if a git provider can be safely deleted
#[utoipa::path(
    get,
    path = "/git-providers/{provider_id}/deletion-check",
    params(
        ("provider_id" = i32, Path, description = "Git provider ID")
    ),
    responses(
        (status = 200, description = "Deletion check result", body = ProviderDeletionCheckResponse),
        (status = 404, description = "Provider not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn check_provider_deletion_safety(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(provider_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersDelete);
    let check_result = state
        .git_provider_manager
        .check_provider_deletion_safety(provider_id)
        .await?;
    Ok(Json(ProviderDeletionCheckResponse::from(check_result)))
}

/// Safely delete a git provider (only if no projects are using it)
#[utoipa::path(
    delete,
    path = "/git-providers/{provider_id}/safe-delete",
    params(
        ("provider_id" = i32, Path, description = "Git provider ID")
    ),
    responses(
        (status = 204, description = "Provider successfully deleted"),
        (status = 400, description = "Cannot delete provider because it's in use"),
        (status = 404, description = "Provider not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn delete_provider_safely(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Path(provider_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitProvidersDelete);

    let context = audit_context(auth.user_id(), &metadata);
    run_to_completion(format!("delete git provider {provider_id}"), async move {
        let deleted = state
            .git_provider_manager
            .delete_provider_safely(provider_id)
            .await?;
        record_provider_change(
            &state,
            context,
            "GIT_PROVIDER_DELETED",
            &deleted.provider,
            &deleted.connections,
        )
        .await;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Deactivate a git provider connection
#[utoipa::path(
    post,
    path = "/git-connections/{connection_id}/deactivate",
    params(
        ("connection_id" = i32, Path, description = "Connection ID")
    ),
    responses(
        (status = 200, description = "Connection deactivated successfully"),
        (status = 400, description = "Connection is in use by projects and cannot be deactivated"),
        (status = 404, description = "Connection not found"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn deactivate_connection(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(connection_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitConnectionsWrite);

    let context = audit_context(auth.user_id(), &metadata);
    run_to_completion(
        format!("deactivate git connection {connection_id}"),
        async move {
            let changed = state
                .git_provider_manager
                .deactivate_connection(connection_id)
                .await?;
            if let Some(connection) = changed {
                record_connection_change(
                    &state,
                    context,
                    "GIT_CONNECTION_DEACTIVATED",
                    &connection,
                    Vec::new(),
                )
                .await;
            }
            Ok(())
        },
    )
    .await?;
    Ok(StatusCode::OK)
}

/// Activate a git provider connection
#[utoipa::path(
    post,
    path = "/git-connections/{connection_id}/activate",
    params(
        ("connection_id" = i32, Path, description = "Connection ID")
    ),
    responses(
        (status = 200, description = "Connection activated successfully"),
        (status = 400, description = "Provider is deactivated and connection cannot be activated"),
        (status = 404, description = "Connection not found"),
        (status = 401, description = "Unauthorized"),
        (status = 422, description = "A plugin does not allow source code from git; nothing was created or changed", body = temps_core::problemdetails::ProblemDetails, content_type = "application/problem+json"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn activate_connection(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(connection_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitConnectionsWrite);

    let context = audit_context(auth.user_id(), &metadata);
    run_to_completion(
        format!("activate git connection {connection_id}"),
        async move {
            let changed = state
                .git_provider_manager
                .activate_connection(connection_id)
                .await?;
            if let Some(connection) = changed {
                record_connection_change(
                    &state,
                    context,
                    "GIT_CONNECTION_ACTIVATED",
                    &connection,
                    Vec::new(),
                )
                .await;
            }
            Ok(())
        },
    )
    .await?;
    Ok(StatusCode::OK)
}

/// Permanently delete a git provider connection
#[utoipa::path(
    delete,
    path = "/git-connections/{connection_id}",
    params(
        ("connection_id" = i32, Path, description = "Connection ID")
    ),
    responses(
        (status = 204, description = "Connection deleted successfully"),
        (status = 400, description = "Connection is in use by projects and cannot be deleted"),
        (status = 404, description = "Connection not found"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Providers",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn delete_connection(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(connection_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitConnectionsDelete);
    require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::DeleteGitConnection { connection_id },
    )
    .await?;

    let context = audit_context(auth.user_id(), &metadata);
    run_to_completion(
        format!("delete git connection {connection_id}"),
        async move {
            let connection = state
                .git_provider_manager
                .delete_connection(connection_id)
                .await?;
            record_connection_change(
                &state,
                context,
                "GIT_CONNECTION_DELETED",
                &connection,
                Vec::new(),
            )
            .await;
            Ok(())
        },
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

// From implementation is already in base.rs

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateTokenRequest {
    pub access_token: SecretString,
    pub refresh_token: Option<SecretString>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateTokenResponse {
    pub connection_id: i32,
    pub message: String,
    pub is_active: bool,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ValidationResponse {
    pub connection_id: i32,
    pub is_valid: bool,
    pub message: String,
}

/// Update access token for a connection (when tokens expire or are rotated)
#[utoipa::path(
    post,
    path = "/git-connections/{connection_id}/update-token",
    params(
        ("connection_id" = i32, Path, description = "Connection ID")
    ),
    request_body = UpdateTokenRequest,
    responses(
        (status = 200, description = "Token updated successfully", body = UpdateTokenResponse),
        (status = 400, description = "Invalid token configuration"),
        (status = 403, description = "Git provider permission required"),
        (status = 429, description = "Git provider rate limit exceeded"),
        (status = 404, description = "Connection not found"),
        (status = 401, description = "Unauthorized"),
        (status = 422, description = "A plugin does not allow source code from git, so a connection that is off cannot be turned on", body = temps_core::problemdetails::ProblemDetails, content_type = "application/problem+json"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Provider Connections",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn update_connection_token(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<GitAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(connection_id): Path<i32>,
    Json(request): Json<UpdateTokenRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitConnectionsWrite);

    let mut credentials_set = vec!["access_token"];
    if request.refresh_token.is_some() {
        credentials_set.push("refresh_token");
    }
    // Checked here, not on the task below: asking the provider is slow, and a
    // request that was given up on meanwhile must not store its token over one
    // entered since.
    let checked = state
        .git_provider_manager
        .check_replacement_token(
            auth.user_id(),
            connection_id,
            request.access_token.into_exposed(),
            request.refresh_token.map(SecretString::into_exposed),
        )
        .await?;

    let operation = format!("replace the token of git connection {connection_id}");
    run_to_completion(operation, async move {
        let replacement = state
            .git_provider_manager
            .store_replacement_token(checked)
            .await?;
        let connection = &replacement.connection;
        record_connection_change(
            &state,
            audit_context(auth.user_id(), &metadata),
            "GIT_CONNECTION_TOKEN_UPDATED",
            connection,
            credentials_set,
        )
        .await;
        audit_scope_change(
            &state,
            &auth,
            &metadata,
            connection_id,
            &connection.account_name,
            replacement.previous_scope,
            connection.scope,
        )
        .await;
        Ok(())
    })
    .await?;
    Ok(Json(UpdateTokenResponse {
        connection_id,
        message: "Token updated successfully".to_string(),
        is_active: true,
    }))
}

/// Validate a connection by testing the access token
#[utoipa::path(
    get,
    path = "/git-connections/{connection_id}/validate",
    params(
        ("connection_id" = i32, Path, description = "Connection ID")
    ),
    responses(
        (status = 200, description = "Connection validation result", body = ValidationResponse),
        (status = 403, description = "Git provider permission required"),
        (status = 429, description = "Git provider rate limit exceeded"),
        (status = 404, description = "Connection not found"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Provider Connections",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn validate_connection(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<GitAppState>>,
    Path(connection_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitConnectionsRead);

    let is_valid = state
        .git_provider_manager
        .validate_connection(connection_id)
        .await?;
    Ok(Json(ValidationResponse {
        connection_id,
        is_valid,
        message: if is_valid {
            "Connection is valid".to_string()
        } else {
            "Connection is invalid or token expired".to_string()
        },
    }))
}

/// Run an on-demand health check for a git connection.
///
/// Probes the upstream (GitHub App, PAT, or OAuth token), persists the result,
/// and fires admin notifications on status transitions. Returns the updated
/// connection.
#[utoipa::path(
    post,
    path = "/git-connections/{connection_id}/health-check",
    params(
        ("connection_id" = i32, Path, description = "Connection ID")
    ),
    responses(
        (status = 200, description = "Health check completed", body = ConnectionResponse),
        (status = 404, description = "Connection not found"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Git Provider Connections",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn run_connection_health_check(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<GitAppState>>,
    Path(connection_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_check!(auth, Permission::GitConnectionsWrite);

    state
        .connection_health_service
        .check_connection_health(connection_id)
        .await?;

    // Return the fresh connection row so the caller sees the new status
    // without a second round-trip.
    let connection = state
        .git_provider_manager
        .get_connection(connection_id)
        .await?;

    Ok(Json(
        connection_response(&state.git_provider_manager, &auth, connection).await?,
    ))
}

#[cfg(test)]
mod credential_tests {
    use super::has_authenticated_credentials;

    #[test]
    fn authenticated_credentials_require_a_non_empty_token_or_installation() {
        assert!(has_authenticated_credentials(Some("encrypted-token"), None));
        assert!(has_authenticated_credentials(None, Some("installation-42")));
        assert!(!has_authenticated_credentials(None, None));
        assert!(!has_authenticated_credentials(Some("  "), Some("")));
    }
}

#[cfg(test)]
mod repository_creation_cause_tests {
    use super::*;

    #[test]
    fn every_other_cause_is_a_bad_gateway_that_hides_the_cause() {
        let marker = "synthetic provider detail";
        for source in [
            GitProviderError::DatabaseError(sea_orm::DbErr::Custom(marker.to_string())),
            GitProviderError::ProviderNotFound(marker.to_string()),
            GitProviderError::ConnectionNotFound(marker.to_string()),
            GitProviderError::AuthenticationFailed(marker.to_string()),
            GitProviderError::PermissionDenied {
                operation: "create repository".to_string(),
                required_permission: "administration".to_string(),
                provider_message: marker.to_string(),
            },
            GitProviderError::ApiError(marker.to_string()),
            GitProviderError::CommitNotFound {
                repository: "owner/my-app".to_string(),
                commit_sha: marker.to_string(),
            },
            GitProviderError::FileNotFound {
                repository: "owner/my-app".to_string(),
                path: marker.to_string(),
                git_ref: "main".to_string(),
            },
            GitProviderError::NotImplemented,
            GitProviderError::InvalidConfiguration(marker.to_string()),
            GitProviderError::RateLimitExceeded,
            GitProviderError::HttpClientBuild {
                provider: "github".to_string(),
                purpose: "api".to_string(),
                reason: marker.to_string(),
            },
            GitProviderError::Other(marker.to_string()),
        ] {
            let problem = Problem::from(GitProviderManagerError::RepositoryCreation {
                connection_id: 7,
                repository_name: "my-app".to_string(),
                source,
            });
            assert_eq!(problem.status_code, StatusCode::BAD_GATEWAY);
            assert_eq!(
                problem.body["title"].as_str(),
                Some("Repository Creation Failed")
            );
            let detail = problem.body["detail"].as_str().unwrap_or_default();
            assert!(detail.contains("'my-app'") && detail.contains("connection 7"));
            assert!(!detail.contains(marker), "cause leaked into: {detail}");
        }
    }
}

#[cfg(test)]
mod permission_error_tests {
    use super::*;

    #[test]
    fn permission_denied_becomes_human_readable_forbidden_problem() {
        let problem = Problem::from(GitProviderError::PermissionDenied {
            operation: "list branches for owner/repo".to_string(),
            required_permission: "Contents: read".to_string(),
            provider_message: "Resource not accessible by integration".to_string(),
        });

        assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
        assert_eq!(
            problem.body.get("title").and_then(|value| value.as_str()),
            Some("Git Provider Permission Required")
        );
        assert!(problem
            .body
            .get("detail")
            .and_then(|value| value.as_str())
            .is_some_and(|detail| detail.contains("Contents: read")));
        assert!(problem
            .body
            .get("detail")
            .and_then(|value| value.as_str())
            .is_some_and(|detail| detail.contains("Resource not accessible by integration")));
    }

    #[test]
    fn missing_files_become_not_found_problems_naming_the_file() {
        let problem = Problem::from(GitProviderError::FileNotFound {
            repository: "owner/repo".to_string(),
            path: "stack/shared.yaml".to_string(),
            git_ref: "main".to_string(),
        });
        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
        let detail = problem
            .body
            .get("detail")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        assert!(detail.contains("stack/shared.yaml"), "{detail}");
        assert!(
            detail.contains("owner/repo") && detail.contains("main"),
            "{detail}"
        );
    }
}

#[cfg(test)]
mod repository_creation_problem_tests {
    use super::*;

    fn detail(problem: &Problem) -> String {
        problem
            .body
            .get("detail")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn a_taken_name_is_a_conflict_that_names_the_repository_and_connection() {
        let problem = Problem::from(GitProviderManagerError::RepositoryCreation {
            connection_id: 12,
            repository_name: "my-app".to_string(),
            source: GitProviderError::RepositoryAlreadyExists {
                name: "my-app".to_string(),
            },
        });

        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert!(detail(&problem).contains("'my-app'"));
        assert!(detail(&problem).contains("connection 12"));
    }

    #[test]
    fn commit_outcomes_the_caller_can_act_on_are_not_bad_gateways() {
        let path = Problem::from(GitProviderManagerError::CommitPathRejected {
            connection_id: 12,
            repository: "acme/app".to_string(),
            branch: "main".to_string(),
            path: "x/file".to_string(),
            reason: "goes through 'x', which is a symbolic link on the branch".to_string(),
        });
        assert_eq!(path.status_code, StatusCode::BAD_REQUEST);
        assert!(detail(&path).contains("'x/file'") && detail(&path).contains("connection 12"));

        let unchanged = Problem::from(GitProviderManagerError::NothingToCommit {
            connection_id: 12,
            repository: "acme/app".to_string(),
            branch: "main".to_string(),
            file_count: 1,
            parent_sha: "abc123".to_string(),
        });
        assert_eq!(unchanged.status_code, StatusCode::CONFLICT);

        let rejected = Problem::from(GitProviderManagerError::PushRejected {
            connection_id: 12,
            repository: "acme/app".to_string(),
            branch: "main".to_string(),
            refname: "refs/heads/main".to_string(),
            status: "protected branch hook declined".to_string(),
        });
        assert_eq!(rejected.status_code, StatusCode::CONFLICT);
        let rejected_detail = detail(&rejected);
        assert!(rejected_detail.contains("refs/heads/main"));
        assert!(rejected_detail.contains("protected branch hook declined"));

        let timed_out = Problem::from(GitProviderManagerError::CommitTimedOut {
            connection_id: 12,
            repository: "acme/app".to_string(),
            branch: "main".to_string(),
            timeout_secs: 120,
            push_may_have_completed: true,
        });
        assert_eq!(timed_out.status_code, StatusCode::GATEWAY_TIMEOUT);
        assert!(detail(&timed_out).contains("may still have completed"));
        assert_eq!(
            timed_out.body.get("push_may_have_completed"),
            Some(&serde_json::Value::Bool(true))
        );
    }

    #[test]
    fn a_failed_commit_is_a_bad_gateway_that_names_the_repository_and_connection() {
        let problem = Problem::from(GitProviderManagerError::RepositoryOperation {
            connection_id: 12,
            repository: "acme/app".to_string(),
            operation: "commit files",
            reason: "Failed to push to remote: permission denied".to_string(),
        });

        assert_eq!(problem.status_code, StatusCode::BAD_GATEWAY);
        let detail = detail(&problem);
        assert!(detail.contains("'acme/app'"));
        assert!(detail.contains("connection 12"));
        assert!(detail.contains("permission denied"));
    }

    #[test]
    fn a_provider_failure_stays_a_bad_gateway() {
        let problem = Problem::from(GitProviderManagerError::RepositoryCreation {
            connection_id: 12,
            repository_name: "my-app".to_string(),
            source: GitProviderError::AuthenticationFailed("bad token".to_string()),
        });

        assert_eq!(problem.status_code, StatusCode::BAD_GATEWAY);
        // The provider's own message is not echoed to the caller.
        assert!(!detail(&problem).contains("bad token"));
    }

    #[test]
    fn an_unshared_connection_is_forbidden_and_names_its_owner() {
        let problem = Problem::from(GitProviderManagerError::ConnectionAccess(
            ConnectionAccessError::NotShared {
                connection_id: 12,
                account_name: "example-account".to_string(),
                owner: Some("Ana".to_string()),
            },
        ));

        assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
        let body = serde_json::to_value(&problem.body).expect("problem serializes");
        assert_eq!(body["code"], "connection_not_shared");
        assert_eq!(body["connection_id"], 12);
        assert_eq!(body["owner"], "Ana");
        assert!(body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("Ask Ana to share it")));
    }

    #[test]
    fn a_missing_connection_is_not_found() {
        let problem = Problem::from(GitProviderManagerError::ConnectionAccess(
            ConnectionAccessError::NotFound { connection_id: 12 },
        ));

        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
    }

    #[test]
    fn a_bad_name_is_a_bad_request() {
        let problem = Problem::from(GitProviderManagerError::InvalidConfiguration(
            "Repository name '..' (connection 12) must be 1-100 characters".to_string(),
        ));

        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn the_request_defaults_to_a_private_repository() {
        let request: CreateRepositoryRequest =
            serde_json::from_str(r#"{"name":"my-app"}"#).expect("minimal body parses");

        assert!(request.private);
        assert!(request.owner.is_none());
        assert!(request.description.is_none());
    }
}

#[cfg(test)]
mod convert_preset_json_tests {
    use super::*;
    use temps_entities::repositories::{BranchPresetData, PresetInfo, RepositoryPresetCache};

    /// `convert_preset_json` is the last hop between the cached
    /// `repositories.preset` JSON and the authenticated "connect a repo,
    /// list its detected presets" HTTP response (`RepositoryResponse.preset`
    /// / `RepositoryPresetResponse.presets`). Dropping `dockerfile_path`
    /// here would silently defeat the fix for a `docker/Dockerfile`-shaped
    /// repository for every user going through the connected-provider flow,
    /// even though the cache itself carries the field correctly.
    #[test]
    fn dockerfile_path_survives_the_cache_to_response_conversion() {
        let mut branches = std::collections::HashMap::new();
        branches.insert(
            "main".to_string(),
            BranchPresetData {
                presets: vec![PresetInfo {
                    path: "./".to_string(),
                    preset: "dockerfile".to_string(),
                    preset_label: "Dockerfile".to_string(),
                    exposed_port: None,
                    icon_url: None,
                    project_type: "backend".to_string(),
                    compose_files: None,
                    dockerfile_path: Some("docker/Dockerfile".to_string()),
                }],
                calculated_at: chrono::Utc::now(),
            },
        );
        let cache = RepositoryPresetCache { branches };
        let json = serde_json::to_value(&cache).unwrap();

        let converted = convert_preset_json(Some(json), "main").expect("cache should convert");
        assert_eq!(converted.len(), 1);
        assert_eq!(
            converted[0].dockerfile_path.as_deref(),
            Some("docker/Dockerfile")
        );
    }

    #[test]
    fn missing_dockerfile_path_stays_none() {
        let mut branches = std::collections::HashMap::new();
        branches.insert(
            "main".to_string(),
            BranchPresetData {
                presets: vec![PresetInfo {
                    path: "apps/api".to_string(),
                    preset: "dockerfile".to_string(),
                    preset_label: "Dockerfile".to_string(),
                    exposed_port: None,
                    icon_url: None,
                    project_type: "backend".to_string(),
                    compose_files: None,
                    dockerfile_path: None,
                }],
                calculated_at: chrono::Utc::now(),
            },
        );
        let cache = RepositoryPresetCache { branches };
        let json = serde_json::to_value(&cache).unwrap();

        let converted = convert_preset_json(Some(json), "main").expect("cache should convert");
        assert_eq!(converted[0].dockerfile_path, None);
    }
    #[test]
    fn repository_presets_only_use_default_branch() {
        let entry = |slug: &str| {
            serde_json::json!({
                "presets": [{"path": "./", "preset": slug, "presetLabel": slug,
                    "projectType": "backend"}],
                "calculatedAt": "2026-01-01T00:00:00Z"
            })
        };
        let cache = serde_json::json!({"main": entry("nextjs"), "feature": entry("django")});
        let result = convert_preset_json(Some(cache.clone()), "main").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].preset, "nextjs");
        assert!(convert_preset_json(Some(cache), "missing").is_none());
        let empty =
            serde_json::json!({"main": {"presets": [], "calculatedAt": "2026-01-01T00:00:00Z"}});
        assert!(convert_preset_json(Some(empty), "main").unwrap().is_empty());
        assert!(convert_preset_json(None, "main").is_none());
    }

    #[test]
    fn repository_updated_after_rejects_invalid_timestamp() {
        assert!(serde_json::from_value::<RepositoryListQuery>(
            serde_json::json!({"updated_after": "yesterday"})
        )
        .is_err());
        let query: RepositoryListQuery = serde_json::from_value(
            serde_json::json!({"updated_after": "2026-01-01T01:00:00+01:00", "preset": "nextjs"}),
        )
        .unwrap();
        assert_eq!(
            query.updated_after.unwrap().to_rfc3339(),
            "2026-01-01T00:00:00+00:00"
        );
    }
}

#[cfg(test)]
mod compose_preview_tests {
    use super::*;
    use crate::services::git_provider_manager::RepositoryComposeSourceDomain;
    use async_trait::async_trait;
    use axum::body::to_bytes;
    use std::sync::Mutex;
    use temps_entities::compose_security::{ComposeSecurityCheck, ComposeSecurityPolicy};
    use temps_presets::compose_check::{
        ComposeCheckErrorClass, ComposeCheckReport, ComposeCheckRequest,
        ComposeConfigurationChecker, ComposeContextError, ComposeProjectContext,
    };

    /// Stands in for the deployments plugin's checker: records what it was
    /// asked and answers with a canned report and project context.
    struct FakeChecker {
        report: ComposeCheckReport,
        context: Result<ComposeProjectContext, ComposeContextError>,
        seen: Mutex<Vec<ComposeCheckRequest>>,
    }

    impl FakeChecker {
        fn new(report: ComposeCheckReport) -> Self {
            Self {
                report,
                context: Err(ComposeContextError::ProjectNotFound { project_id: 0 }),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ComposeConfigurationChecker for FakeChecker {
        async fn check(&self, request: ComposeCheckRequest) -> ComposeCheckReport {
            if let Ok(mut seen) = self.seen.lock() {
                seen.push(request);
            }
            self.report.clone()
        }

        async fn load_project_context(
            &self,
            _project_id: i32,
            _environment_id: Option<i32>,
        ) -> Result<ComposeProjectContext, ComposeContextError> {
            self.context.clone()
        }
    }

    fn passed() -> ComposeCheckReport {
        ComposeCheckReport {
            passed: true,
            error_class: None,
            error: None,
            resolution_reasons: Vec::new(),
            resolution_ran: false,
            command: None,
            unset_variables: Vec::new(),
            referenced_variables: vec!["IMG".to_string()],
            notes: Vec::new(),
        }
    }

    fn source(content: &str) -> RepositoryComposeSourceDomain {
        RepositoryComposeSourceDomain {
            repository_id: 42,
            connection_id: 11,
            owner: "example-owner".to_string(),
            name: "example-repository".to_string(),
            git_ref: "main".to_string(),
            path: "compose.yaml".to_string(),
            content: content.to_string(),
        }
    }

    fn preview_request(compose_override: Option<&str>) -> ComposePreviewRequest {
        ComposePreviewRequest {
            branch: None,
            path: "compose.yaml".to_string(),
            compose_override: compose_override.map(str::to_string),
            excluded_services: Vec::new(),
            preview_policy: ComposeSecurityPolicy::default(),
            project_id: None,
            environment_id: None,
        }
    }

    fn check_request(policy: ComposeSecurityPolicy) -> ComposeCheckRequest {
        ComposeCheckRequest {
            project_name: "temps-preview".to_string(),
            compose_file: "compose.yaml".to_string(),
            content: String::new(),
            policy,
            ..Default::default()
        }
    }

    async fn body(response: axum::response::Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("preview body should be readable");
        (
            status,
            serde_json::from_slice(&bytes).expect("preview body should be JSON"),
        )
    }

    const IDIOMATIC: &str =
        "services:\n  web:\n    image: ${IMG:-ghcr.io/example/app:1}\n    env_file: .env\n";

    #[tokio::test]
    async fn failed_check_returns_the_deploy_error_and_class() {
        let checker = FakeChecker::new(ComposeCheckReport::failure(
            ComposeCheckErrorClass::PolicyViolation,
            "Compose security policy rejected privileged for service 'web': privileged containers are not allowed",
        ));
        let response = compose_preview_response(
            Some(&checker),
            &source("services:\n  web:\n    image: nginx:1\n    privileged: true\n"),
            Some(check_request(ComposeSecurityPolicy::default())),
            &preview_request(None),
            &axum::http::Uri::from_static("/repositories/42/compose-file/preview"),
        )
        .await
        .expect("a failed check is a problem response, not a handler error");
        let (status, problem) = body(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(problem["error_class"], "policy_violation");
        assert_eq!(problem["compose_check"]["passed"], false);
        assert!(problem["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("privileged")));
    }

    #[tokio::test]
    async fn passing_check_is_returned_with_the_rendered_preview() {
        let checker = FakeChecker::new(passed());
        let response = compose_preview_response(
            Some(&checker),
            &source(IDIOMATIC),
            Some(check_request(ComposeSecurityPolicy::default())),
            &preview_request(None),
            &axum::http::Uri::from_static("/repositories/42/compose-file/preview"),
        )
        .await
        .expect("preview should render");
        let (status, preview) = body(response).await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["check"]["passed"], true);
        assert_eq!(
            preview["check"]["referencedVariables"],
            serde_json::Value::Null
        );
        assert_eq!(
            preview["check"]["referenced_variables"],
            serde_json::json!(["IMG"])
        );
        assert_eq!(preview["enabledServices"], serde_json::json!(["web"]));
        assert!(preview["overrideRedundancy"].is_null());
        let seen = checker.seen.lock().expect("fake checker lock");
        assert_eq!(seen.len(), 1);
    }

    #[tokio::test]
    async fn preview_renders_with_the_policy_the_check_used() {
        // The saved project policy (carried by the check request) disables
        // the Include check; the request's advisory policy does not. The
        // preview must agree with the check, not with the advisory policy.
        let mut saved = ComposeSecurityPolicy::default();
        saved.disabled_checks.insert(ComposeSecurityCheck::Include);
        let checker = FakeChecker::new(passed());
        let response = compose_preview_response(
            Some(&checker),
            &source("include:\n  - other.yaml\nservices:\n  web:\n    image: nginx:1\n"),
            Some(check_request(saved)),
            &preview_request(None),
            &axum::http::Uri::from_static("/repositories/42/compose-file/preview"),
        )
        .await
        .expect("preview should render");
        let (status, preview) = body(response).await;
        assert_eq!(status, StatusCode::OK, "{preview}");

        let response = compose_preview_response(
            None,
            &source("include:\n  - other.yaml\nservices:\n  web:\n    image: nginx:1\n"),
            None,
            &preview_request(None),
            &axum::http::Uri::from_static("/repositories/42/compose-file/preview"),
        )
        .await
        .expect("preview should answer");
        let (status, problem) = body(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(problem["error_class"], "policy_violation");
        assert_eq!(problem["policy_check"], "include");
    }

    #[tokio::test]
    async fn override_copying_the_repository_file_is_reported() {
        const REPOSITORY: &str = "services:\n  web:\n    image: ghcr.io/example/app:1\n";
        let checker = FakeChecker::new(passed());
        let response = compose_preview_response(
            Some(&checker),
            &source(REPOSITORY),
            Some(check_request(ComposeSecurityPolicy::default())),
            &preview_request(Some(REPOSITORY)),
            &axum::http::Uri::from_static("/repositories/42/compose-file/preview"),
        )
        .await
        .expect("preview should render");
        let (status, preview) = body(response).await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["overrideRedundancy"], "identical");
        assert!(preview["overrideWarning"]
            .as_str()
            .is_some_and(|warning| warning.contains("copy of the repository Compose file")));
    }

    #[tokio::test]
    async fn project_scope_uses_the_saved_policy_environment_and_directory() {
        let mut saved = ComposeSecurityPolicy::default();
        saved.disabled_checks.insert(ComposeSecurityCheck::Include);
        let mut checker = FakeChecker::new(passed());
        checker.context = Ok(ComposeProjectContext {
            project_id: 7,
            environment_id: Some(3),
            project_name: "temps-7-3".to_string(),
            directory: "apps/web".to_string(),
            policy: saved.clone(),
            environment: HashMap::from([("APP_PORT".to_string(), "8080".to_string())]),
            ..Default::default()
        });
        let scope = compose_preview_check_scope(
            &checker,
            "apps/web/deploy/compose.yaml",
            Some(7),
            Some(3),
            &ComposeSecurityPolicy::default(),
        )
        .await
        .expect("project scope should load");
        assert_eq!(scope.project_name, "temps-7-3");
        assert_eq!(scope.environment_id, Some(3));
        assert_eq!(scope.compose_file, "deploy/compose.yaml");
        assert_eq!(scope.env_path, "apps/web/.env");
        assert_eq!(scope.policy, saved);
        assert_eq!(
            scope.environment.get("APP_PORT").map(String::as_str),
            Some("8080")
        );
    }

    #[tokio::test]
    async fn repository_scope_uses_the_advisory_policy_and_the_file_directory() {
        let checker = FakeChecker::new(passed());
        let scope = compose_preview_check_scope(
            &checker,
            "deploy/compose.yaml",
            None,
            None,
            &ComposeSecurityPolicy::default(),
        )
        .await
        .expect("repository scope needs no project");
        assert_eq!(scope.project_name, "temps-preview");
        assert_eq!(scope.compose_file, "compose.yaml");
        assert_eq!(scope.env_path, "deploy/.env");
        assert!(scope.environment.is_empty());

        let scope = compose_preview_check_scope(
            &checker,
            "compose.yaml",
            None,
            None,
            &ComposeSecurityPolicy::default(),
        )
        .await
        .expect("repository scope needs no project");
        assert_eq!(scope.compose_file, "compose.yaml");
        assert_eq!(scope.env_path, ".env");
    }

    #[tokio::test]
    async fn project_context_errors_map_to_specific_statuses() {
        let cases = [
            (
                ComposeContextError::ProjectNotFound { project_id: 7 },
                StatusCode::NOT_FOUND,
            ),
            (
                ComposeContextError::EnvironmentNotFound {
                    project_id: 7,
                    environment_id: 3,
                },
                StatusCode::NOT_FOUND,
            ),
            (
                ComposeContextError::NotComposeProject { project_id: 7 },
                StatusCode::BAD_REQUEST,
            ),
            (
                ComposeContextError::Load {
                    project_id: 7,
                    reason: "database unavailable".to_string(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];
        for (error, status) in cases {
            let mut checker = FakeChecker::new(passed());
            checker.context = Err(error);
            let problem = compose_preview_check_scope(
                &checker,
                "compose.yaml",
                Some(7),
                None,
                &ComposeSecurityPolicy::default(),
            )
            .await
            .expect_err("context errors must fail the preview");
            assert_eq!(problem.status_code, status);
            assert!(problem
                .body
                .get("detail")
                .and_then(|value| value.as_str())
                .is_some_and(|detail| detail.contains("7")));
        }
    }

    #[test]
    fn compose_file_outside_the_project_directory_falls_back_to_its_name() {
        assert_eq!(
            compose_file_in_directory("./compose.yaml", "."),
            "compose.yaml"
        );
        assert_eq!(
            compose_file_in_directory("apps/web/compose.yaml", "apps/web"),
            "compose.yaml"
        );
        assert_eq!(
            compose_file_in_directory("apps/webapp/compose.yaml", "apps/web"),
            "compose.yaml"
        );
        assert_eq!(compose_directory("compose.yaml"), ".");
        assert_eq!(compose_directory("./ops/compose.yaml"), "ops");
    }
}

#[cfg(test)]
mod unsafe_clone_url_tests {
    use super::*;

    #[test]
    fn unsafe_clone_url_is_bad_gateway_without_url_credentials() {
        let problem = Problem::from(GitProviderManagerError::UnsafeCloneUrl {
            connection_id: 17,
            repository: "owner/repository".to_string(),
            url: "https://user:synthetic-password@example.com/repository.git".to_string(),
            source: crate::services::git_provider_manager_trait::CloneUrlValidationError::EmbeddedCredentials,
        });
        assert_eq!(problem.status_code, StatusCode::BAD_GATEWAY);
        assert_eq!(problem.body["connection_id"], 17);
        assert_eq!(problem.body["repository"], "owner/repository");
        assert_eq!(problem.body["title"], "Unsafe Clone URL");
        let detail = problem.body["detail"].as_str().unwrap();
        assert!(detail.contains("17") && detail.contains("owner/repository"));
        assert!(!detail.contains("synthetic-password"));
    }
}
