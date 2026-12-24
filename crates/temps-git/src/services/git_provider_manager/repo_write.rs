// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Writes to a user's repositories: create a repository, commit files, open a
//! pull request, and seed a new repository from a template.

use super::*;

impl GitProviderManager {
    /// Create a repository through a connection `caller` may write through.
    ///
    /// Repository creation is a credentialed mutation. This method checks the
    /// caller's access and the connection's state before resolving the
    /// provider and refreshing its token. It deliberately does not download or push template content.
    pub async fn create_repository_for_user(
        &self,
        connection_id: i32,
        caller: &super::ConnectionCaller,
        repo_name: &str,
        repo_owner: Option<&str>,
        description: Option<&str>,
        private: bool,
    ) -> Result<crate::services::git_provider::Repository, GitProviderManagerError> {
        // Validate before any lookup or token refresh: a bad name is the
        // caller's mistake and must not cost a credentialed round trip.
        validate_new_repository(connection_id, repo_name, repo_owner, description)?;
        let (_, provider_service, access_token) =
            self.usable_connection(caller, connection_id).await?;
        provider_service
            .create_repository(&access_token, repo_name, repo_owner, description, private)
            .await
            .map_err(|source| GitProviderManagerError::RepositoryCreation {
                connection_id,
                repository_name: repo_name.to_string(),
                source,
            })
    }

    /// Resolve a connection the caller may write through
    /// ([`Self::authorize`] with [`super::ConnectionAccess::Write`]) into
    /// everything a credentialed repository operation needs: the connection
    /// row, its provider service and a fresh access token.
    ///
    /// A connection the caller may not use is refused with its reason, and an
    /// expired connection or an inactive provider before any token refresh.
    async fn usable_connection(
        &self,
        caller: &super::ConnectionCaller,
        connection_id: i32,
    ) -> Result<
        (
            git_provider_connections::Model,
            Arc<dyn GitProviderService>,
            String,
        ),
        GitProviderManagerError,
    > {
        let connection = self
            .authorize(caller, connection_id, super::ConnectionAccess::Write)
            .await?
            .connection;
        if connection.is_expired {
            return Err(GitProviderManagerError::InvalidConfiguration(format!(
                "Git connection {connection_id} is expired; reauthorize it or update its token"
            )));
        }
        let provider = self.get_provider(connection.provider_id).await?;
        if !provider.is_active {
            return Err(GitProviderManagerError::InvalidConfiguration(format!(
                "Git provider {} for connection {connection_id} is inactive",
                provider.id
            )));
        }
        let provider_service = self.get_provider_service(provider.id).await?;
        let access_token = self
            .validate_and_refresh_connection_token(connection_id)
            .await?;
        // The token is read by connection id, after the check above: an App
        // replaced by someone's own token in between would hand this caller
        // that person's token.
        let connection = self.still_usable(caller, &connection).await?;
        Ok((connection, provider_service, access_token))
    }

    /// `connection` as it is now, if `caller` may still write through it with
    /// the credential they were first allowed to use. That credential may have
    /// been replaced twice, and the last one shared, while the token in hand
    /// is the one between, so being allowed is not enough.
    ///
    /// Checked again right before the provider is asked to change anything:
    /// looking up the repository takes round trips, during which the owner may
    /// take the connection back.
    async fn still_usable(
        &self,
        caller: &super::ConnectionCaller,
        connection: &git_provider_connections::Model,
    ) -> Result<git_provider_connections::Model, GitProviderManagerError> {
        let current = self
            .authorize(caller, connection.id, super::ConnectionAccess::Write)
            .await?
            .connection;
        if current.credential_generation != connection.credential_generation {
            return Err(GitProviderManagerError::ConnectionGrantReplaced {
                connection_id: connection.id,
            });
        }
        Ok(current)
    }

    /// Look up `owner/repo` through a provider. A repository that does not
    /// exist, or that the token cannot see, comes back as the provider's own
    /// message in [`GitProviderManagerError::RepositoryOperation`].
    async fn existing_repository(
        provider_service: &Arc<dyn GitProviderService>,
        access_token: &str,
        connection_id: i32,
        owner: &str,
        repo: &str,
    ) -> Result<crate::services::git_provider::Repository, GitProviderManagerError> {
        provider_service
            .get_repository(access_token, owner, repo)
            .await
            .map_err(|source| GitProviderManagerError::RepositoryOperation {
                connection_id,
                repository: format!("{owner}/{repo}"),
                operation: "look up the repository",
                reason: redact_secret(&source.to_string(), access_token),
            })
    }

    /// Commit `files` to `owner/repo` through a connection `caller` may write
    /// through.
    ///
    /// The commit is a normal fast-forward on top of `branch` (default: the
    /// repository's default branch), so existing history is never rewritten.
    /// A branch that does not exist yet is started from `base_branch`'s tip
    /// (default: the default branch's); a `base_branch` the remote lacks is
    /// refused rather than replaced by the default branch.
    ///
    /// `unchanged_since` is the revision the files' new content was written
    /// against. The files are compared between it and the tree the commit is
    /// built on, in the same fresh clone, and the commit is refused with
    /// [`GitProviderManagerError::FilesChangedSince`] when any differs, since
    /// replacing them whole would undo those changes. The push is a
    /// fast-forward from that tree, so the tree checked is the one the commit
    /// lands on. Returns the new commit's SHA and the branch it landed on.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_files_for_user(
        &self,
        connection_id: i32,
        caller: &super::ConnectionCaller,
        owner: &str,
        repo: &str,
        branch: Option<&str>,
        base_branch: Option<&str>,
        unchanged_since: Option<&str>,
        files: Vec<(String, Vec<u8>)>,
        commit_message: &str,
    ) -> Result<(String, String), GitProviderManagerError> {
        validate_commit_request(connection_id, owner, repo, branch, &files, commit_message)?;
        if let Some(base) = base_branch {
            validate_branch_name(connection_id, &format!("{owner}/{repo}"), base)?;
        }
        if let Some(revision) = unchanged_since {
            if !is_commit_id(revision) {
                return Err(GitProviderManagerError::InvalidConfiguration(format!(
                    "Commit to '{owner}/{repo}' (connection {connection_id}) must be checked against a full commit id (40 or 64 hex characters), got '{}'",
                    revision.escape_debug()
                )));
            }
        }
        let (connection, provider_service, access_token) =
            self.usable_connection(caller, connection_id).await?;
        let repository =
            Self::existing_repository(&provider_service, &access_token, connection_id, owner, repo)
                .await?;
        let branch = branch
            .map(str::to_string)
            .unwrap_or_else(|| repository.default_branch.clone());
        validate_branch_name(connection_id, &repository.full_name, &branch)?;

        let author_name = if connection.account_name.is_empty() {
            "Temps Bot".to_string()
        } else {
            connection.account_name.clone()
        };
        // The provider chose this URL, and the clone below carries the
        // connection's token in it: refuse anything but the provider's own
        // HTTPS address space before the token goes anywhere.
        let provider = self.get_provider(connection.provider_id).await?;
        super::clone_url_guard::validate_provider_push_url(
            connection_id,
            &repository.full_name,
            &repository.clone_url,
            provider.base_url.as_deref(),
        )
        .await?;

        self.still_usable(caller, &connection).await?;

        let clone_url = repository.clone_url.clone();
        let clone_username =
            Self::clone_username_for_provider_type(&provider_service.provider_type().to_string());
        let full_name = repository.full_name.clone();
        let token = access_token.clone();
        let target_branch = branch.clone();
        let base_branch = base_branch.map(str::to_string);
        let unchanged_since = unchanged_since.map(str::to_string);
        let message = commit_message.to_string();
        let file_count = files.len();
        let cancellation = Arc::new(CommitCancellation::default());
        let worker_cancellation = Arc::clone(&cancellation);

        // git2 is blocking: run it off the async workers, and bound how long
        // the caller waits for a stuck remote. On timeout the cancellation
        // aborts the clone and stops the push from starting, so a retry
        // cannot double-commit unless the push was already under way.
        let task = tokio::task::spawn_blocking(move || {
            let request = GitPushRequest {
                connection_id,
                repository: &full_name,
                clone_url: &clone_url,
                clone_username,
                access_token: &token,
                branch: &target_branch,
                base_branch: base_branch.as_deref(),
                unchanged_since: unchanged_since.as_deref(),
                commit_message: &message,
                author_name: &author_name,
                author_email: "bot@temps.sh",
            };
            Self::push_files_with_git(&request, files, &worker_cancellation)
        });
        let failure = |reason: String| GitProviderManagerError::RepositoryOperation {
            connection_id,
            repository: repository.full_name.clone(),
            operation: "commit files",
            reason: redact_secret(&reason, &access_token),
        };
        let commit_sha = match tokio::time::timeout(COMMIT_FILES_TIMEOUT, task).await {
            Ok(Ok(Ok(sha))) => sha,
            // Already typed and contextual; their status codes matter.
            Ok(Ok(Err(
                e @ (GitProviderManagerError::CommitPathRejected { .. }
                | GitProviderManagerError::BaseBranchNotFound { .. }
                | GitProviderManagerError::FilesChangedSince { .. }
                | GitProviderManagerError::RevisionNotFound { .. }
                | GitProviderManagerError::NothingToCommit { .. }
                | GitProviderManagerError::PushRejected { .. }
                | GitProviderManagerError::CommitTimedOut { .. }),
            ))) => return Err(e),
            Ok(Ok(Err(e))) => return Err(failure(e.to_string())),
            Ok(Err(join_error)) => return Err(failure(format!("push task failed: {join_error}"))),
            Err(_) => {
                let push_may_have_completed = cancellation.cancel();
                warn!(
                    connection_id,
                    user_id = caller.user_id(),
                    repository = %repository.full_name,
                    branch = %branch,
                    push_may_have_completed,
                    "Commit timed out after {}s",
                    COMMIT_FILES_TIMEOUT.as_secs()
                );
                return Err(GitProviderManagerError::CommitTimedOut {
                    connection_id,
                    repository: repository.full_name.clone(),
                    branch: branch.clone(),
                    timeout_secs: COMMIT_FILES_TIMEOUT.as_secs(),
                    push_may_have_completed,
                });
            }
        };
        info!(
            connection_id,
            user_id = caller.user_id(),
            repository = %repository.full_name,
            branch = %branch,
            file_count,
            commit_sha = %commit_sha,
            "Committed files to repository"
        );
        Ok((commit_sha, branch))
    }

    /// Open a pull request on `owner/repo` through a connection `caller` may
    /// write through. `base_branch` defaults to the repository's default branch.
    #[allow(clippy::too_many_arguments)]
    pub async fn open_pull_request_for_user(
        &self,
        connection_id: i32,
        caller: &super::ConnectionCaller,
        owner: &str,
        repo: &str,
        title: &str,
        body: &str,
        head_branch: &str,
        base_branch: Option<&str>,
    ) -> Result<crate::services::git_provider::PullRequest, GitProviderManagerError> {
        validate_repository_ref(connection_id, owner, repo)?;
        let repository_ref = format!("{owner}/{repo}");
        validate_branch_name(connection_id, &repository_ref, head_branch)?;
        if let Some(base) = base_branch {
            validate_branch_name(connection_id, &repository_ref, base)?;
        }
        if title.trim().is_empty()
            || title.len() > MAX_PULL_REQUEST_TITLE_LEN
            || title.chars().any(char::is_control)
            || body.len() > MAX_PULL_REQUEST_BODY_LEN
            || body.contains('\0')
        {
            return Err(GitProviderManagerError::InvalidConfiguration(format!(
                "Pull request for '{repository_ref}' (connection {connection_id}) needs a title of 1-{MAX_PULL_REQUEST_TITLE_LEN} characters with no control characters and a body of at most {MAX_PULL_REQUEST_BODY_LEN} bytes"
            )));
        }
        let (connection, provider_service, access_token) =
            self.usable_connection(caller, connection_id).await?;
        let repository =
            Self::existing_repository(&provider_service, &access_token, connection_id, owner, repo)
                .await?;
        let base = base_branch
            .map(str::to_string)
            .unwrap_or_else(|| repository.default_branch.clone());
        if base == head_branch {
            return Err(GitProviderManagerError::InvalidConfiguration(format!(
                "Pull request for '{repository_ref}' (connection {connection_id}) must come from a branch other than its base '{base}'"
            )));
        }
        self.still_usable(caller, &connection).await?;
        provider_service
            .create_pull_request(&access_token, owner, repo, title, body, head_branch, &base)
            .await
            .map_err(|source| GitProviderManagerError::RepositoryOperation {
                connection_id,
                repository: repository_ref,
                operation: "open a pull request",
                reason: redact_secret(&source.to_string(), &access_token),
            })
    }

    /// Create a repository on the git provider and push template files
    ///
    /// This method:
    /// 1. Creates a new repository on the git provider
    /// 2. Downloads the template repository archive
    /// 3. Extracts the files (optionally from a subfolder)
    /// 4. Pushes the template files to the new repository using native git operations
    ///
    /// # Arguments
    /// * `connection_id` - The git provider connection ID
    /// * `repo_name` - Name for the new repository
    /// * `repo_owner` - Optional owner/organization (defaults to authenticated user)
    /// * `description` - Optional description for the repository
    /// * `private` - Whether the repository should be private
    /// * `template_url` - URL of the template repository
    /// * `template_ref` - Branch/tag/commit reference in the template repository
    /// * `template_subfolder` - Optional subfolder within the template repository
    ///
    /// # Returns
    /// * `Ok(Repository)` - The created repository with the pushed template code
    /// * `Err(GitProviderManagerError)` - If any step fails
    #[allow(clippy::too_many_arguments)]
    pub async fn create_repository_and_push_template(
        &self,
        connection_id: i32,
        caller: &super::ConnectionCaller,
        repo_name: &str,
        repo_owner: Option<&str>,
        description: Option<&str>,
        private: bool,
        template_url: &str,
        template_ref: &str,
        template_subfolder: Option<&str>,
    ) -> Result<crate::services::git_provider::Repository, GitProviderManagerError> {
        info!(
            "Creating repository {} from template {} (ref: {}, subfolder: {:?})",
            repo_name, template_url, template_ref, template_subfolder
        );

        // Repository creation is a credentialed mutation: the caller must be
        // allowed to write through the connection, never use someone else's
        // unshared one as a confused deputy.
        let (connection, provider_service, access_token) =
            self.usable_connection(caller, connection_id).await?;

        // Step 1: Create the new repository
        info!("Step 1: Creating repository {} on git provider", repo_name);
        let new_repo = provider_service
            .create_repository(&access_token, repo_name, repo_owner, description, private)
            .await?;

        info!(
            "Created repository: {} (clone_url: {})",
            new_repo.full_name, new_repo.clone_url
        );

        // Step 4 clones this provider-chosen URL with the connection's token
        // in it. Refuse it now, before any template work, if it points
        // anywhere but a public (or operator-trusted) HTTPS address.
        let provider = self.get_provider(connection.provider_id).await?;
        super::clone_url_guard::validate_provider_push_url(
            connection_id,
            &new_repo.full_name,
            &new_repo.clone_url,
            provider.base_url.as_deref(),
        )
        .await?;

        // Step 2: Download the template archive
        let temp_dir = tempfile::tempdir().map_err(|e| {
            GitProviderManagerError::InvalidConfiguration(format!(
                "Failed to create temp dir: {}",
                e
            ))
        })?;
        let archive_path = temp_dir.path().join("template.tar.gz");

        // Parse template URL to get owner/repo
        let (template_owner, template_repo) = parse_git_url(template_url).ok_or_else(|| {
            GitProviderManagerError::InvalidConfiguration(format!(
                "Invalid template URL: {}",
                template_url
            ))
        })?;

        info!(
            "Step 2: Downloading template archive from {}/{} (ref: {})",
            template_owner, template_repo, template_ref
        );

        // Use the provider service to download the archive (no progress sink:
        // template downloads are not surfaced in a deployment log stream).
        provider_service
            .download_archive(
                &access_token,
                &template_owner,
                &template_repo,
                template_ref,
                &archive_path,
                None,
            )
            .await?;

        // Step 3: Extract the archive and read files
        info!("Step 3: Extracting template archive");
        let files = extract_template_files(&archive_path, template_subfolder).map_err(|e| {
            GitProviderManagerError::InvalidConfiguration(format!(
                "Failed to extract template: {}",
                e
            ))
        })?;

        if files.is_empty() {
            error!("No files found in template archive");
            return Err(GitProviderManagerError::InvalidConfiguration(
                "Template archive contains no files".to_string(),
            ));
        }

        info!("Extracted {} files from template", files.len());

        // Downloading the template takes a while.
        self.still_usable(caller, &connection).await?;

        // Step 4: Push template files to the new repository using native git
        info!("Step 4: Pushing template files to new repository using native git");
        let commit_message = format!("Initial commit from template: {}", template_url);

        // Get author info from connection or use defaults
        let author_name = if connection.account_name.is_empty() {
            "Temps Bot"
        } else {
            &connection.account_name
        };
        let author_email = "bot@temps.sh";

        // Use native git operations instead of API-based blob uploads
        // This is much faster: single clone + commit + push vs N individual API calls
        let clone_username =
            Self::clone_username_for_provider_type(&provider_service.provider_type().to_string());
        let push_request = GitPushRequest {
            connection_id,
            repository: &new_repo.full_name,
            clone_url: &new_repo.clone_url,
            clone_username,
            access_token: &access_token,
            branch: &new_repo.default_branch,
            base_branch: None,
            unchanged_since: None,
            commit_message: &commit_message,
            author_name,
            author_email,
        };
        // Template pushes have no deadline, so nothing ever cancels them.
        match Self::push_files_with_git(&push_request, files, &CommitCancellation::default()) {
            Ok(commit_sha) => {
                info!(
                    "Successfully pushed template files with commit: {}",
                    commit_sha
                );
            }
            Err(e) => {
                error!("Failed to push template files: {}", e);
                // Note: Repository was already created, so we return partial success
                // The user can still push files manually
                return Err(e);
            }
        }

        info!(
            "Successfully created repository {} from template",
            new_repo.full_name
        );

        // Record the new repository in the `repositories` table so that
        // `set_repository` / `validate_connected` can find it by name without
        // waiting for the next full sync. An existing row (e.g. from a
        // partially completed retry) is left as-is. This is a hard error: if
        // recording fails the caller cannot locate the repository on resume,
        // so the fork step must not succeed silently. The instantiation engine
        // stores the outcome before advancing; the user can safely retry and
        // the engine will detect the already-created repository on resume.
        self.record_repository(connection_id, &new_repo)
            .await
            .map_err(|e| {
                tracing::error!(
                    connection_id,
                    repo = %new_repo.full_name,
                    error = %e,
                    "Created repository but failed to record it; the fork step will fail so \
                     the instantiation can be retried safely"
                );
                e
            })?;

        Ok(new_repo)
    }

    /// Inserts `repo` into the `repositories` table for `connection_id`, so
    /// `find_repository` / `validate_connected` can locate it immediately
    /// without waiting for the next full sync. If a row for this connection
    /// and `full_name` already exists (e.g. from a prior partially-completed
    /// attempt), the existing row is left unchanged.
    pub async fn record_repository(
        &self,
        connection_id: i32,
        repo: &crate::services::git_provider::Repository,
    ) -> Result<(), GitProviderManagerError> {
        use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter, Set};
        // Skip the insert when a row is already there (resume-after-crash).
        let already_exists = repositories::Entity::find()
            .filter(repositories::Column::GitProviderConnectionId.eq(connection_id))
            .filter(repositories::Column::FullName.eq(&repo.full_name))
            .one(self.db.as_ref())
            .await
            .map_err(GitProviderManagerError::DatabaseError)?
            .is_some();
        if already_exists {
            return Ok(());
        }
        let now = chrono::Utc::now();
        let new_row = repositories::ActiveModel {
            git_provider_connection_id: Set(connection_id),
            owner: Set(repo.owner.clone()),
            name: Set(repo.name.clone()),
            full_name: Set(repo.full_name.clone()),
            description: Set(repo.description.clone()),
            private: Set(repo.private),
            fork: Set(false),
            size: Set(0),
            stargazers_count: Set(0),
            watchers_count: Set(0),
            language: Set(None),
            default_branch: Set(repo.default_branch.clone()),
            open_issues_count: Set(0),
            topics: Set(String::new()),
            repo_object: Set(String::new()),
            created_at: Set(repo.created_at),
            updated_at: Set(repo.updated_at),
            pushed_at: Set(repo.pushed_at.unwrap_or(now)),
            clone_url: Set(Some(repo.clone_url.clone())),
            ssh_url: Set(Some(repo.ssh_url.clone())),
            installation_id: Set(None),
            preset: Set(None),
            ..Default::default()
        };
        new_row
            .insert(self.db.as_ref())
            .await
            .map(|_| ())
            .map_err(GitProviderManagerError::DatabaseError)
    }
}

/// Parse a git URL to extract owner and repository name
fn parse_git_url(url: &str) -> Option<(String, String)> {
    // Handle HTTPS URLs: https://github.com/owner/repo.git
    // Handle SSH URLs: git@github.com:owner/repo.git
    let url = url.trim_end_matches(".git");

    if url.contains("://") {
        // HTTPS URL
        let parts: Vec<&str> = url.split('/').collect();
        if parts.len() >= 2 {
            let repo = parts.last()?;
            let owner = parts.get(parts.len() - 2)?;
            return Some((owner.to_string(), repo.to_string()));
        }
    } else if url.contains('@') && url.contains(':') {
        // SSH URL: git@github.com:owner/repo
        let after_colon = url.split(':').nth(1)?;
        let parts: Vec<&str> = after_colon.split('/').collect();
        if parts.len() >= 2 {
            let owner = parts[0];
            let repo = parts[1];
            return Some((owner.to_string(), repo.to_string()));
        }
    }

    None
}

/// Extract files from a template archive
fn extract_template_files(
    archive_path: &std::path::Path,
    subfolder: Option<&str>,
) -> Result<Vec<(String, Vec<u8>)>, std::io::Error> {
    use flate2::read::GzDecoder;
    use std::io::Read;
    use tar::Archive;

    let file = std::fs::File::open(archive_path)?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);

    let mut files = Vec::new();
    let entries = archive.entries()?;

    // Determine the prefix to strip (archive usually has a root folder like "repo-main/")
    let mut prefix_to_strip: Option<String> = None;

    for entry in entries {
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();
        let path_str = path.to_string_lossy().to_string();

        // Skip pax_global_header files (tar archive artifacts)
        if path_str == "pax_global_header" || path_str.ends_with("/pax_global_header") {
            continue;
        }

        // Skip directories but detect the root prefix
        if entry.header().entry_type().is_dir() {
            // Detect the root folder prefix from the first directory entry
            if prefix_to_strip.is_none() {
                let root = path_str
                    .trim_end_matches('/')
                    .split('/')
                    .next()
                    .unwrap_or("");
                if !root.is_empty() {
                    prefix_to_strip = Some(format!("{}/", root));
                }
            }
            continue;
        }

        // For files, also try to detect the prefix if not already detected
        if prefix_to_strip.is_none() && path_str.contains('/') {
            let root = path_str.split('/').next().unwrap_or("");
            if !root.is_empty() {
                prefix_to_strip = Some(format!("{}/", root));
            }
        }

        // Get the relative path after stripping the archive root folder
        let relative_path = if let Some(ref prefix) = prefix_to_strip {
            if path_str.starts_with(prefix) {
                path_str[prefix.len()..].to_string()
            } else {
                path_str.clone()
            }
        } else {
            path_str.clone()
        };

        // Skip any remaining pax files after path processing
        if relative_path == "pax_global_header" || relative_path.contains("pax_global_header") {
            continue;
        }

        // If a subfolder is specified, only include files from that subfolder
        if let Some(subfolder) = subfolder {
            let subfolder_prefix = if subfolder.ends_with('/') {
                subfolder.to_string()
            } else {
                format!("{}/", subfolder)
            };

            if !relative_path.starts_with(&subfolder_prefix) {
                continue;
            }

            // Strip the subfolder prefix to get the final path
            let final_path = relative_path[subfolder_prefix.len()..].to_string();
            if !final_path.is_empty() {
                let mut content = Vec::new();
                entry.read_to_end(&mut content)?;
                files.push((final_path, content));
            }
        } else if !relative_path.is_empty() {
            let mut content = Vec::new();
            entry.read_to_end(&mut content)?;
            files.push((relative_path, content));
        }
    }

    Ok(files)
}

#[cfg(test)]
mod tests;
