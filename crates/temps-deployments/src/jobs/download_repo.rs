// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Download Repository Job
//!
//! Downloads repository source code using git provider manager

use crate::services::deployment_commit::{is_unresolved_commit, record_checked_out_commit};
use crate::workflow::JobResult;
use crate::workflow::WorkflowContext;
use crate::workflow::WorkflowError;
use crate::workflow::WorkflowTask;
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Arc;
use temps_core::url_validation::{redact_url_password, validate_git_url};
use temps_database::DbConnection;
use temps_deployment_logs::{LogLevel, LogService};
use temps_git::GitProviderManagerTrait;

/// Process-wide debug toggle: when set, deployment temp directories under
/// `/tmp/temps-deployments` are left on disk instead of being removed, so an
/// operator can inspect a failed or successful download. This is an
/// operational debug knob (restart-to-change, not per-tenant config), not
/// business configuration -- see `TEMPS_DEPLOYMENT_KEEP_TEMP_FILES` in the
/// environment variable reference.
///
/// It disables cleanup on every path, including successful deployments, so
/// leaving it set reintroduces the disk-space leak this file exists to fix.
/// The first check emits a one-time warning so an operator who set it for a
/// debug session and forgot to unset it sees it in the server logs, not only
/// in a single deployment's log.
fn keep_deployment_temp_files() -> bool {
    static WARNED: std::sync::Once = std::sync::Once::new();
    #[allow(
        clippy::disallowed_methods,
        reason = "documented host-level operator policy: TEMPS_DEPLOYMENT_KEEP_TEMP_FILES debug toggle (docs/reference/environment-variables.md)"
    )]
    let keep = std::env::var("TEMPS_DEPLOYMENT_KEEP_TEMP_FILES").is_ok();
    if keep {
        WARNED.call_once(|| {
            tracing::warn!(
                "TEMPS_DEPLOYMENT_KEEP_TEMP_FILES is set -- deployment temp directories under \
                 /tmp/temps-deployments will NOT be cleaned up, including for successful \
                 deployments. This must not remain set in production."
            );
        });
    }
    keep
}

/// The only directory tree `create_temp_dir()` ever hands to a
/// `TempDirGuard`. Kept as a named constant so the guard's own safety check
/// (below) and the path construction can't silently drift apart.
const DEPLOYMENT_TEMP_ROOT: &str = "/tmp/temps-deployments";

/// Returns the directory roots a `TempDirGuard` is allowed to
/// `remove_dir_all()`. Anything outside these is refused, regardless of how
/// the guard was constructed -- this is deliberately checked in `Drop`
/// itself rather than trusted at each call site, so a future caller that
/// builds a `TempDirGuard` around the wrong path (a bad join, a variable
/// mix-up, a copy-pasted call elsewhere in the codebase) can't turn into a
/// silent `rm -rf` of something that isn't a scratch temp directory.
///
/// Production only allows `DEPLOYMENT_TEMP_ROOT` itself -- `std::env::temp_dir()`
/// (`/tmp` on Linux) is NOT included there, since `/tmp/temps-deployments` is
/// already a subdirectory of it: adding it would make the check accept any
/// path under `/tmp`, silently defeating the whole point of scoping removal
/// to the deployments tree. The broader OS-temp-dir root is added only under
/// `#[cfg(test)]`, because tests intentionally build guards under
/// `std::env::temp_dir()` (which is `/tmp` on Linux CI but `$TMPDIR`, e.g.
/// `/var/folders/...`, on macOS) rather than writing into the real
/// `/tmp/temps-deployments`.
#[cfg(not(test))]
fn safe_temp_roots() -> Vec<PathBuf> {
    vec![PathBuf::from(DEPLOYMENT_TEMP_ROOT)]
}

#[cfg(test)]
fn safe_temp_roots() -> Vec<PathBuf> {
    vec![PathBuf::from(DEPLOYMENT_TEMP_ROOT), std::env::temp_dir()]
}

/// True if `path` resolves inside one of `safe_temp_roots()`. Canonicalizes
/// both sides when possible so a symlinked tmp dir (e.g. macOS's
/// `/tmp` -> `/private/tmp`) doesn't produce a false negative; falls back to
/// a plain prefix comparison if canonicalization fails (path already
/// removed, or a root that doesn't exist on this platform).
fn is_within_safe_temp_root(path: &std::path::Path) -> bool {
    let candidate = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    safe_temp_roots().iter().any(|root| {
        let root = root.canonicalize().unwrap_or_else(|_| root.clone());
        candidate.starts_with(&root)
    })
}

/// Removes a deployment's temp directory on drop unless `disarm()` was
/// called first. Guarantees the directory created in `create_temp_dir()` is
/// cleaned up on every error path inside `download_repository()` -- without
/// this, a failure between directory creation and the final `Ok(repo_dir)`
/// (network error, invalid archive, git clone failure, etc.) leaked the
/// directory forever, since `context.work_dir` -- the only thing the
/// existing `cleanup()` trait method looks at -- is never set until the job
/// fully succeeds.
struct TempDirGuard {
    path: PathBuf,
    keep: bool,
    armed: bool,
}

impl TempDirGuard {
    fn new(path: PathBuf, keep: bool) -> Self {
        Self {
            path,
            keep,
            armed: true,
        }
    }

    /// Call on the success path: the directory is still needed by later
    /// deployment jobs (build/deploy), so it must not be removed here.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if !self.armed || self.keep {
            return;
        }
        if !is_within_safe_temp_root(&self.path) {
            tracing::error!(
                path = %self.path.display(),
                "Refusing to remove deployment temp directory: path is outside the \
                 expected temp roots. This should never happen -- treat it as a bug in \
                 whatever constructed this TempDirGuard, not as a directory to delete."
            );
            return;
        }
        match std::fs::remove_dir_all(&self.path) {
            Ok(()) => {
                tracing::warn!(
                    path = %self.path.display(),
                    "🧹 Cleaned up deployment temp directory after download error"
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::error!(
                    path = %self.path.display(),
                    error = %e,
                    "Failed to clean up deployment temp directory after download error"
                );
            }
        }
    }
}

/// Job for downloading repository source code
pub struct DownloadRepoJob {
    job_id: String,
    repo_owner: String,
    repo_name: String,
    /// Git provider connection ID (optional - not needed for public repos)
    git_provider_connection_id: Option<i32>,
    /// Direct git URL for public repos or custom git servers
    git_url: Option<String>,
    /// Whether this is a public repository (no authentication needed)
    is_public_repo: bool,
    branch_ref: Option<String>,
    tag_ref: Option<String>,
    commit_sha: Option<String>,
    project_directory: Option<String>,
    /// When true and `project_directory` is a subdirectory, clone only that path.
    pull_only_root_directory: bool,
    git_provider_manager: Arc<dyn GitProviderManagerTrait>,
    log_id: Option<String>,
    log_service: Option<Arc<LogService>>,
    /// Records the checked-out commit on a deployment queued without one.
    db: Option<Arc<DbConnection>>,
}

// Manual Debug implementation since trait objects don't auto-derive Debug
impl std::fmt::Debug for DownloadRepoJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloadRepoJob")
            .field("job_id", &self.job_id)
            .field("repo_owner", &self.repo_owner)
            .field("repo_name", &self.repo_name)
            .field(
                "git_provider_connection_id",
                &self.git_provider_connection_id,
            )
            .field("git_url", &self.git_url)
            .field("is_public_repo", &self.is_public_repo)
            .field("branch_ref", &self.branch_ref)
            .field("tag_ref", &self.tag_ref)
            .field("commit_sha", &self.commit_sha)
            .field("project_directory", &self.project_directory)
            .field("pull_only_root_directory", &self.pull_only_root_directory)
            .finish()
    }
}

impl DownloadRepoJob {
    /// Create a new download job for a private repository (with git provider connection)
    pub fn new(
        job_id: String,
        repo_owner: String,
        repo_name: String,
        git_provider_connection_id: i32,
        git_provider_manager: Arc<dyn GitProviderManagerTrait>,
    ) -> Self {
        Self {
            job_id,
            repo_owner,
            repo_name,
            git_provider_connection_id: Some(git_provider_connection_id),
            git_url: None,
            is_public_repo: false,
            branch_ref: None,
            tag_ref: None,
            commit_sha: None,
            project_directory: None,
            pull_only_root_directory: false,
            git_provider_manager,
            log_id: None,
            log_service: None,
            db: None,
        }
    }

    /// Create a new download job for a public repository (no authentication needed)
    pub fn new_public(
        job_id: String,
        repo_owner: String,
        repo_name: String,
        git_url: String,
        git_provider_manager: Arc<dyn GitProviderManagerTrait>,
    ) -> Self {
        Self {
            job_id,
            repo_owner,
            repo_name,
            git_provider_connection_id: None,
            git_url: Some(git_url),
            is_public_repo: true,
            branch_ref: None,
            tag_ref: None,
            commit_sha: None,
            project_directory: None,
            pull_only_root_directory: false,
            git_provider_manager,
            log_id: None,
            log_service: None,
            db: None,
        }
    }

    /// Builder methods for optional fields
    pub fn with_branch_ref(mut self, branch_ref: String) -> Self {
        self.branch_ref = Some(branch_ref);
        self
    }

    pub fn with_tag_ref(mut self, tag_ref: String) -> Self {
        self.tag_ref = Some(tag_ref);
        self
    }

    pub fn with_commit_sha(mut self, commit_sha: String) -> Self {
        self.commit_sha = Some(commit_sha);
        self
    }

    pub fn with_project_directory(mut self, project_directory: String) -> Self {
        self.project_directory = Some(project_directory);
        self
    }

    pub fn with_pull_only_root_directory(mut self, pull_only_root_directory: bool) -> Self {
        self.pull_only_root_directory = pull_only_root_directory;
        self
    }

    /// Subdirectory to sparse-checkout, when the flag is on and the path is not root.
    fn sparse_subdirectory(&self) -> Option<String> {
        if !self.pull_only_root_directory {
            return None;
        }
        temps_git::services::git_ops::validate_sparse_subdirectory(
            self.project_directory.as_deref()?,
        )
        .ok()
    }

    pub fn with_log_id(mut self, log_id: String) -> Self {
        self.log_id = Some(log_id);
        self
    }

    pub fn with_log_service(mut self, log_service: Arc<LogService>) -> Self {
        self.log_service = Some(log_service);
        self
    }

    pub fn with_db(mut self, db: Arc<DbConnection>) -> Self {
        self.db = Some(db);
        self
    }

    /// Read the commit the checkout landed on, publish it as the
    /// `commit_sha` output, and record it on the deployment when the
    /// deployment was queued without a concrete commit.
    ///
    /// Archive downloads carry no `.git`, so there is nothing to read; that
    /// and every other failure here is reported but never fails the
    /// deployment, which already has its source.
    async fn resolve_checked_out_commit(
        &self,
        context: &mut WorkflowContext,
        repo_dir: &std::path::Path,
    ) -> Result<(), WorkflowError> {
        let dir = repo_dir.to_path_buf();
        let head = tokio::task::spawn_blocking(move || {
            temps_git::services::git_ops::read_head_commit(&dir)
        })
        .await
        .map_err(|e| {
            WorkflowError::JobExecutionFailed(format!(
                "Task reading the checked-out commit in {} panicked: {}",
                repo_dir.display(),
                e
            ))
        })?;

        let commit = match head {
            Ok(Some(commit)) => commit,
            Ok(None) => return Ok(()),
            Err(e) => {
                tracing::warn!(
                    deployment_id = context.deployment_id,
                    "Could not read the checked-out commit: {}",
                    e
                );
                self.log(
                    context,
                    format!("⚠️ Could not determine the checked-out commit: {}", e),
                )
                .await?;
                return Ok(());
            }
        };

        self.log(context, format!("Checked out commit {}", commit.sha))
            .await?;
        context.set_output(&self.job_id, "commit_sha", &commit.sha)?;

        let Some(db) = self.db.as_ref() else {
            return Ok(());
        };
        match record_checked_out_commit(db, context.deployment_id, &commit).await {
            Ok(true) => {
                tracing::info!(
                    deployment_id = context.deployment_id,
                    commit_sha = %commit.sha,
                    "Recorded checked-out commit on deployment queued without one"
                );
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    deployment_id = context.deployment_id,
                    commit_sha = %commit.sha,
                    "Failed to record checked-out commit on deployment: {}",
                    e
                );
            }
        }
        Ok(())
    }

    /// Write log message to both job-specific log file and context log writer
    async fn log(&self, context: &WorkflowContext, message: String) -> Result<(), WorkflowError> {
        // Detect log level from message content/emojis
        let level = Self::detect_log_level(&message);

        // Write structured log to job-specific log file
        if let (Some(ref log_id), Some(ref log_service)) = (&self.log_id, &self.log_service) {
            log_service
                .append_structured_log(log_id, level, message.clone())
                .await
                .map_err(|e| WorkflowError::Other(format!("Failed to write log: {}", e)))?;
        }
        // Also write to context log writer (for real-time streaming and test capture)
        context.log(&message).await?;
        Ok(())
    }

    /// Detect log level from message content
    fn detect_log_level(message: &str) -> LogLevel {
        if message.contains("✅") || message.contains("Complete") || message.contains("success") {
            LogLevel::Success
        } else if message.contains("❌")
            || message.contains("Failed")
            || message.contains("Error")
            || message.contains("error")
        {
            LogLevel::Error
        } else if message.contains("⏳")
            || message.contains("Waiting")
            || message.contains("warning")
        {
            LogLevel::Warning
        } else {
            LogLevel::Info
        }
    }

    /// Get the branch/ref to checkout based on priority
    fn get_checkout_ref(&self, context: &WorkflowContext) -> String {
        // A tag may move after it is resolved. When both the human-readable
        // tag and its verified commit are present, checkout must use the
        // immutable commit while retaining the tag as deployment metadata.
        if let Some(ref commit) = self.commit_sha {
            return commit.clone();
        }

        if let Some(ref tag) = self.tag_ref {
            return if tag.starts_with("refs/tags/") {
                tag.clone()
            } else {
                format!("refs/tags/{tag}")
            };
        }

        if let Some(ref branch) = self.branch_ref {
            return branch.clone();
        }

        // Try to get from context
        if let Ok(Some(branch)) = context.get_var::<String>("branch_ref") {
            return branch;
        }

        "master".to_string()
    }

    /// Create temporary directory for repository
    /// Uses deployment ID + timestamp + a random suffix. ID + timestamp alone
    /// is not unique: two processes that share `/tmp` -- a reinstall reusing
    /// deployment IDs, or parallel test processes that all deploy ID 1 --
    /// can start a download in the same second and then clone into, and
    /// remove, each other's directory.
    fn create_temp_dir(&self, context: &WorkflowContext) -> Result<PathBuf, WorkflowError> {
        use std::time::SystemTime;

        let unix_epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|e| WorkflowError::Other(format!("Failed to get unix timestamp: {}", e)))?
            .as_secs();
        let nonce = uuid::Uuid::new_v4().simple().to_string();

        let temp_dir = std::path::PathBuf::from(DEPLOYMENT_TEMP_ROOT).join(format!(
            "deployment-{}-{}-{}",
            context.deployment_id,
            unix_epoch,
            &nonce[..12]
        ));
        std::fs::create_dir_all(&temp_dir).map_err(WorkflowError::IoError)?;
        Ok(temp_dir)
    }

    /// Clone a public repository using direct git clone (no authentication)
    async fn clone_public_repository(
        &self,
        context: &WorkflowContext,
        git_url: &str,
        repo_dir: &std::path::Path,
    ) -> Result<(), WorkflowError> {
        self.log(
            context,
            format!("Cloning public repository from: {}", git_url),
        )
        .await?;

        if let Some(subdirectory) = self.sparse_subdirectory() {
            let checkout_ref = self.get_checkout_ref(context);
            self.log(
                context,
                format!(
                    "Sparse-checking out directory '{}' at {}",
                    subdirectory, checkout_ref
                ),
            )
            .await?;

            const CLONE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
            tokio::time::timeout(
                CLONE_TIMEOUT,
                temps_git::services::git_ops::sparse_clone_repo(
                    git_url,
                    repo_dir,
                    &subdirectory,
                    Some(&checkout_ref),
                    None,
                ),
            )
            .await
            .map_err(|_| {
                WorkflowError::JobExecutionFailed(format!(
                    "Git sparse clone of {}/{} timed out after {}s",
                    self.repo_owner,
                    self.repo_name,
                    CLONE_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|e| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to sparse-clone public repository {}/{}: {}",
                    self.repo_owner, self.repo_name, e
                ))
            })?;

            self.log(
                context,
                format!("Successfully sparse-cloned at ref: {}", checkout_ref),
            )
            .await?;
            return Ok(());
        }

        // A verified commit always requires a full clone + immutable checkout,
        // even when a tag is also retained for display and audit metadata.
        if let Some(commit_sha) = self.commit_sha.as_ref() {
            self.log(context, format!("Cloning for commit SHA: {}", commit_sha))
                .await?;

            // Clone full history (no branch filter) so we can checkout any commit
            let git_url_owned = git_url.to_string();
            let repo_dir_owned = repo_dir.to_path_buf();
            let repo = tokio::task::spawn_blocking(move || {
                temps_git::services::git_ops::clone_repo(&git_url_owned, &repo_dir_owned, None)
            })
            .await
            .map_err(|e| {
                WorkflowError::JobExecutionFailed(format!("Git clone task failed: {}", e))
            })?
            .map_err(|e| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to clone public repository: {}",
                    e
                ))
            })?;

            // Checkout the specific commit
            let commit_sha_owned = commit_sha.clone();
            tokio::task::spawn_blocking(move || {
                temps_git::services::git_ops::checkout_ref(&repo, &commit_sha_owned)
            })
            .await
            .map_err(|e| {
                WorkflowError::JobExecutionFailed(format!("Git checkout task failed: {}", e))
            })?
            .map_err(|e| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to checkout commit {}: {}",
                    commit_sha, e
                ))
            })?;

            self.log(
                context,
                format!("Successfully cloned and checked out commit: {}", commit_sha),
            )
            .await?;
        } else {
            // No commit was supplied: the ref is a branch, a tag or a commit
            // id (a template or group repository may pin any of the three, and
            // the field that carries it is called `branch`). `get_checkout_ref`
            // returns the explicit tag first, then the branch.
            let reference = self.get_checkout_ref(context);

            self.log(context, format!("Cloning ref: {}", reference))
                .await?;

            // The whole fetch is bounded: a stalled remote must fail the job
            // with a clear error rather than hang the deployment.
            const CLONE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
            let cloned = tokio::time::timeout(
                CLONE_TIMEOUT,
                temps_git::services::git_ops::clone_ref(git_url, repo_dir, None, &reference),
            )
            .await
            .map_err(|_| {
                WorkflowError::JobExecutionFailed(format!(
                    "Git clone of {}/{} at '{}' timed out after {}s",
                    self.repo_owner,
                    self.repo_name,
                    reference,
                    CLONE_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|e| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to clone public repository {}/{} at '{}': {}",
                    self.repo_owner, self.repo_name, reference, e
                ))
            })?;

            self.log(
                context,
                format!(
                    "Successfully cloned {} '{}' at commit {}",
                    cloned.kind.as_str(),
                    reference,
                    cloned.commit_sha
                ),
            )
            .await?;
        }

        Ok(())
    }

    /// Download repository source code with real-time logging
    async fn download_repository(
        &self,
        context: &WorkflowContext,
    ) -> Result<PathBuf, WorkflowError> {
        self.log(
            context,
            format!(
                "🔽 Starting repository download for {}/{}",
                self.repo_owner, self.repo_name
            ),
        )
        .await?;

        let checkout_ref = self.get_checkout_ref(context);
        self.log(context, format!("Checking out ref: {}", checkout_ref))
            .await?;

        // Create temp directory
        let temp_dir = self.create_temp_dir(context)?;
        let keep_temp_files = keep_deployment_temp_files();
        let mut temp_dir_guard = TempDirGuard::new(temp_dir.clone(), keep_temp_files);
        if keep_temp_files {
            self.log(
                context,
                format!(
                    "🐛 TEMPS_DEPLOYMENT_KEEP_TEMP_FILES is set — {} will not be cleaned up",
                    temp_dir.display()
                ),
            )
            .await?;
        }
        let repo_dir = temp_dir.join("repository");
        std::fs::create_dir_all(&repo_dir).map_err(WorkflowError::IoError)?;

        self.log(
            context,
            format!("Created repository directory at: {}", repo_dir.display()),
        )
        .await?;

        // Handle public repos differently - use direct git clone
        if self.is_public_repo {
            if let Some(ref git_url) = self.git_url {
                // Defense-in-depth SSRF guard (Fix #12).
                if let Err(e) = validate_git_url(git_url) {
                    let safe_url = redact_url_password(git_url);
                    tracing::error!(
                        git_url = %safe_url,
                        error = %e,
                        "Refusing to clone: git_url failed SSRF validation"
                    );
                    return Err(WorkflowError::JobExecutionFailed(format!(
                        "git_url '{}' is not permitted: {}",
                        safe_url, e
                    )));
                }
                self.clone_public_repository(context, git_url, &repo_dir)
                    .await?;
                temp_dir_guard.disarm();
                return Ok(repo_dir);
            } else {
                return Err(WorkflowError::JobExecutionFailed(
                    "Public repository requires git_url to be set".to_string(),
                ));
            }
        }

        // For private repos, verify we have a connection ID
        let connection_id = self.git_provider_connection_id.ok_or_else(|| {
            WorkflowError::JobExecutionFailed(
                "Private repository requires git_provider_connection_id".to_string(),
            )
        })?;

        // Archive download always fetches the whole tree. Skip it when the
        // project asked to clone only the configured subdirectory.
        if let Some(subdirectory) = self.sparse_subdirectory() {
            self.log(
                context,
                format!(
                    "Sparse-checking out directory '{}' at {}",
                    subdirectory, checkout_ref
                ),
            )
            .await?;

            std::fs::remove_dir_all(&repo_dir).map_err(|e| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to remove directory for sparse clone: {}",
                    e
                ))
            })?;

            self.git_provider_manager
                .clone_sparse_subdirectory(
                    connection_id,
                    &self.repo_owner,
                    &self.repo_name,
                    &repo_dir,
                    &subdirectory,
                    Some(&checkout_ref),
                )
                .await
                .map_err(|e| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Failed to sparse-clone repository: {}",
                        e
                    ))
                })?;

            self.log(
                context,
                format!("Successfully sparse-cloned directory '{}'", subdirectory),
            )
            .await?;

            if !repo_dir.exists() || std::fs::read_dir(&repo_dir)?.next().is_none() {
                return Err(WorkflowError::JobExecutionFailed(format!(
                    "Repository directory '{}' is empty after sparse-checking out '{}' for {}/{}",
                    repo_dir.display(),
                    subdirectory,
                    self.repo_owner,
                    self.repo_name
                )));
            }

            self.log(context, "Repository validation passed".to_string())
                .await?;
            temp_dir_guard.disarm();
            return Ok(repo_dir);
        }

        // A provider archive has no .git metadata. When a deployment was
        // queued without a concrete commit, clone the requested ref instead so
        // we can record the exact revision that supplied the build sources.
        if is_unresolved_commit(self.commit_sha.as_deref()) {
            self.log(
                context,
                "Cloning to resolve the deployment commit".to_string(),
            )
            .await?;
            std::fs::remove_dir_all(&repo_dir).map_err(WorkflowError::IoError)?;
            self.git_provider_manager
                .clone_repository(
                    connection_id,
                    &self.repo_owner,
                    &self.repo_name,
                    &repo_dir,
                    Some(&checkout_ref),
                )
                .await
                .map_err(|e| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Failed to clone repository at {}: {}",
                        checkout_ref, e
                    ))
                })?;
            if !repo_dir.exists() || std::fs::read_dir(&repo_dir)?.next().is_none() {
                return Err(WorkflowError::JobExecutionFailed(
                    "Repository directory is empty after resolving its commit".to_string(),
                ));
            }
            temp_dir_guard.disarm();
            return Ok(repo_dir);
        }

        // Try download archive first (faster). Wire a progress channel so the
        // download — which can take minutes on a slow link for a large repo —
        // shows steady movement in the deployment log instead of appearing stuck.
        let archive_path = temp_dir.join("source.tar.gz");
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel::<temps_git::ArchiveProgress>(
            temps_git::ARCHIVE_PROGRESS_CHANNEL_CAPACITY,
        );
        let progress_logger = {
            let log_writer = context.log_writer.clone();
            let log_id = self.log_id.clone();
            let log_service = self.log_service.clone();
            tokio::spawn(async move {
                while let Some(p) = progress_rx.recv().await {
                    let mb = p.downloaded_bytes as f64 / (1024.0 * 1024.0);
                    let msg = match p.total_bytes {
                        Some(total) if total > 0 => {
                            let total_mb = total as f64 / (1024.0 * 1024.0);
                            let pct = (p.downloaded_bytes as f64 / total as f64) * 100.0;
                            format!(
                                "⬇️ Downloading archive: {mb:.1} MB / {total_mb:.1} MB ({pct:.0}%)"
                            )
                        }
                        _ => format!("⬇️ Downloading archive: {mb:.1} MB"),
                    };
                    if let (Some(ref log_id), Some(ref log_service)) = (&log_id, &log_service) {
                        let _ = log_service
                            .append_structured_log(log_id, LogLevel::Info, msg.clone())
                            .await;
                    }
                    let _ = log_writer.write_log(msg).await;
                }
            })
        };

        let download_result = self
            .git_provider_manager
            .download_archive(
                connection_id,
                &self.repo_owner,
                &self.repo_name,
                &checkout_ref,
                &archive_path,
                Some(&progress_tx),
            )
            .await;
        // Drop the sender so the drain task's recv() loop ends, then await it so
        // any final progress line is flushed before we log the outcome.
        drop(progress_tx);
        let _ = progress_logger.await;

        match download_result {
            Ok(()) => {
                self.log(
                    context,
                    "📦 Successfully downloaded repository archive".to_string(),
                )
                .await?;

                // Extract the archive
                let output = tokio::process::Command::new("tar")
                    .arg("--strip-components=1")
                    .arg("-xzf")
                    .arg(&archive_path)
                    .arg("-C")
                    .arg(&repo_dir)
                    .output()
                    .await
                    .map_err(|e| {
                        WorkflowError::JobExecutionFailed(format!(
                            "Failed to run tar command: {}",
                            e
                        ))
                    })?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(WorkflowError::JobExecutionFailed(format!(
                        "Failed to extract archive: {}",
                        stderr
                    )));
                }

                self.log(
                    context,
                    "📂 Successfully extracted repository archive".to_string(),
                )
                .await?;

                // Clean up archive
                if let Err(e) = std::fs::remove_file(&archive_path) {
                    self.log(
                        context,
                        format!("Warning: Failed to clean up archive file: {}", e),
                    )
                    .await?;
                }
            }
            Err(e) => {
                self.log(
                    context,
                    format!(
                        "📦 Archive download failed, falling back to git clone: {}",
                        e
                    ),
                )
                .await?;

                // Fall back to git clone - directory must be empty for trait method
                // Remove directory (and any contents) before cloning
                std::fs::remove_dir_all(&repo_dir).map_err(|e| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Failed to remove directory for clone: {}",
                        e
                    ))
                })?;

                self.git_provider_manager
                    .clone_repository(
                        connection_id,
                        &self.repo_owner,
                        &self.repo_name,
                        &repo_dir,
                        Some(&checkout_ref),
                    )
                    .await
                    .map_err(|e| {
                        WorkflowError::JobExecutionFailed(format!(
                            "Failed to clone repository: {}",
                            e
                        ))
                    })?;

                self.log(context, "Successfully cloned repository".to_string())
                    .await?;
            }
        }

        // Validate repository was downloaded
        if !repo_dir.exists() || std::fs::read_dir(&repo_dir)?.next().is_none() {
            return Err(WorkflowError::JobExecutionFailed(
                "Repository directory is empty".to_string(),
            ));
        }

        self.log(context, "Repository validation passed".to_string())
            .await?;

        temp_dir_guard.disarm();
        Ok(repo_dir)
    }
}

#[async_trait]
impl WorkflowTask for DownloadRepoJob {
    fn job_id(&self) -> &str {
        &self.job_id
    }

    fn name(&self) -> &str {
        "Download Repository"
    }

    fn description(&self) -> &str {
        "Downloads repository source code from the configured git provider"
    }

    async fn execute(&self, mut context: WorkflowContext) -> Result<JobResult, WorkflowError> {
        // Download repository (logs written in real-time).
        //
        // The error is written into the deploy log before it propagates.
        // Without this the job is marked failed but the log simply stops after
        // "Cloning ...", so a private repo, bad credentials, a missing branch
        // or an unreachable host are all indistinguishable to the operator —
        // and self-hosted users have no other place to look. Every failure
        // reason below already carries context; it just never reached them.
        let repo_dir = match self.download_repository(&context).await {
            Ok(dir) => dir,
            Err(e) => {
                self.log(&context, format!("ERROR: {}", e)).await?;
                return Err(e);
            }
        };

        // A configured root directory the checkout does not contain would
        // otherwise surface only in the build, as a bare "No such file or
        // directory". Say here what is missing and what the checkout holds.
        if let Some(directory) = self.project_directory.as_deref() {
            if let Err(reason) = verify_project_directory(&repo_dir, directory) {
                // No later job receives this checkout; remove it now.
                let _checkout = repo_dir.parent().map(|temp_dir| {
                    TempDirGuard::new(temp_dir.to_path_buf(), keep_deployment_temp_files())
                });
                let message = format!(
                    "Invalid configuration: the project's root directory {reason}. Checked {}/{} \
                     at {}. Change the root directory in the project's Git settings, or deploy a \
                     ref that contains it.",
                    self.repo_owner,
                    self.repo_name,
                    self.get_checkout_ref(&context)
                );
                self.log(&context, format!("ERROR: {message}")).await?;
                return Err(WorkflowError::JobValidationFailed(message));
            }
        }

        // Set job outputs
        context.set_output(
            &self.job_id,
            "repo_dir",
            repo_dir.to_string_lossy().to_string(),
        )?;
        context.set_output(
            &self.job_id,
            "checkout_ref",
            self.get_checkout_ref(&context),
        )?;
        context.set_output(&self.job_id, "repo_owner", &self.repo_owner)?;
        context.set_output(&self.job_id, "repo_name", &self.repo_name)?;
        self.resolve_checked_out_commit(&mut context, &repo_dir)
            .await?;

        // Set artifacts
        context.set_artifact(&self.job_id, "source_code", repo_dir.clone());

        // Update working directory in context
        let work_dir = repo_dir.parent().ok_or_else(|| {
            WorkflowError::JobExecutionFailed(format!(
                "Repository path '{}' has no parent directory",
                repo_dir.display()
            ))
        })?;
        context.work_dir = Some(work_dir.to_path_buf());

        Ok(JobResult::success(context))
    }

    async fn validate_prerequisites(
        &self,
        _context: &WorkflowContext,
    ) -> Result<(), WorkflowError> {
        // Basic validation
        if self.repo_owner.is_empty() {
            return Err(WorkflowError::JobValidationFailed(
                "repo_owner cannot be empty".to_string(),
            ));
        }
        if self.repo_name.is_empty() {
            return Err(WorkflowError::JobValidationFailed(
                "repo_name cannot be empty".to_string(),
            ));
        }

        // For private repos, git_provider_connection_id is required
        // For public repos, git_url is required
        if !self.is_public_repo && self.git_provider_connection_id.is_none() {
            return Err(WorkflowError::JobValidationFailed(
                "git_provider_connection_id must be provided for private repositories".to_string(),
            ));
        }

        if self.is_public_repo && self.git_url.is_none() {
            return Err(WorkflowError::JobValidationFailed(
                "git_url must be provided for public repositories".to_string(),
            ));
        }

        Ok(())
    }

    async fn cleanup(&self, context: &WorkflowContext) -> Result<(), WorkflowError> {
        if keep_deployment_temp_files() {
            return Ok(());
        }
        // Clean up temporary directory if it exists. Same safety check as
        // `TempDirGuard::drop()`: `work_dir` is only ever set to a path this
        // job created under `DEPLOYMENT_TEMP_ROOT`, but this stays defensive
        // rather than trusting that invariant holds forever.
        if let Some(ref work_dir) = context.work_dir {
            if work_dir.exists() {
                if is_within_safe_temp_root(work_dir) {
                    std::fs::remove_dir_all(work_dir).map_err(WorkflowError::IoError)?;
                } else {
                    tracing::error!(
                        path = %work_dir.display(),
                        "Refusing to clean up deployment work dir: path is outside the \
                         expected temp roots."
                    );
                }
            }
        }
        Ok(())
    }

    fn cleanup_after_workflow(&self) -> bool {
        true
    }
}

/// Upper bound on the directory names listed when a configured root
/// directory is not in the checkout, and on the `.gitmodules` read for it.
const MAX_LISTED_DIRECTORIES: usize = 20;
const MAX_GITMODULES_BYTES: u64 = 1024 * 1024;

/// Confirm the project's configured root directory is a directory inside the
/// checkout. `Err` completes the sentence "the project's root directory ..."
/// with what is wrong and, for a missing path, what the checkout contains.
fn verify_project_directory(repo_dir: &std::path::Path, directory: &str) -> Result<(), String> {
    let normalized = directory
        .trim()
        .replace('\\', "/")
        .trim_matches('/')
        .trim_start_matches("./")
        .to_string();
    if normalized.is_empty() || normalized == "." {
        return Ok(());
    }
    let relative = std::path::Path::new(&normalized);
    if relative
        .components()
        .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(format!(
            "'{directory}' is not a relative path inside the repository"
        ));
    }
    let path = repo_dir.join(relative);

    // A submodule is a separate repository: a clone leaves its directory
    // empty and a provider archive leaves none at all.
    if let Some(submodule) = enclosing_submodule(repo_dir, &normalized) {
        let empty = std::fs::read_dir(&path)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true);
        if empty {
            return Err(format!(
                "'{normalized}' is inside Git submodule '{submodule}', a separate repository \
                 whose files are not fetched with this one. Deploy the submodule's own \
                 repository instead, or commit its files into this one"
            ));
        }
    }

    match std::fs::metadata(&path) {
        Ok(metadata) if metadata.is_dir() => {
            let escapes = match (repo_dir.canonicalize(), path.canonicalize()) {
                (Ok(root), Ok(target)) => !target.starts_with(root),
                _ => true,
            };
            if escapes {
                Err(format!(
                    "'{normalized}' is a symbolic link that leads outside the repository"
                ))
            } else {
                Ok(())
            }
        }
        Ok(_) => Err(format!("'{normalized}' is a file, not a directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(missing_directory_reason(repo_dir, &normalized))
        }
        Err(error) => Err(format!("'{normalized}' cannot be read: {error}")),
    }
}

/// The deepest existing part of `normalized`, the component missing below
/// it, a case-insensitive near miss, and the directories that do exist there.
fn missing_directory_reason(repo_dir: &std::path::Path, normalized: &str) -> String {
    let mut current = repo_dir.to_path_buf();
    let mut found: Vec<&str> = Vec::new();
    // Directory names are listed into the deployment log, so never follow a
    // link out of the checkout: a repository could otherwise point one at
    // the host's filesystem and read its layout back.
    let root = repo_dir.canonicalize().ok();
    for component in normalized.split('/').filter(|part| !part.is_empty()) {
        let candidate = current.join(component);
        let leaves_checkout = std::fs::symlink_metadata(&candidate)
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
            && match (&root, candidate.canonicalize()) {
                (Some(root), Ok(target)) => !target.starts_with(root),
                // A dangling link is reported below without being followed.
                (_, Err(_)) => false,
                (None, Ok(_)) => true,
            };
        if leaves_checkout {
            found.push(component);
            return format!(
                "'{normalized}' is not in the checked-out source: '{}' is a symbolic link that \
                 leads outside the repository",
                found.join("/")
            );
        }
        let is_directory = std::fs::metadata(&candidate)
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false);
        if is_directory {
            found.push(component);
            current = candidate;
            continue;
        }
        if std::fs::symlink_metadata(&candidate)
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            found.push(component);
            return format!(
                "'{normalized}' is not a directory in the checked-out source: '{}' is a \
                 symbolic link to a missing target",
                found.join("/")
            );
        }
        let listing = list_directories(&current, component);
        let parent = if found.is_empty() {
            "the repository root".to_string()
        } else {
            format!("'{}'", found.join("/"))
        };
        let mut reason = format!(
            "'{normalized}' is not in the checked-out source: {parent} has no '{component}'"
        );
        if let Some(near) = &listing.near_miss {
            let mut suggestion = found.clone();
            suggestion.push(near.as_str());
            reason.push_str(&format!(" (did you mean '{}'?)", suggestion.join("/")));
        }
        if listing.first.is_empty() {
            reason.push_str(" and contains no directories");
        } else {
            let names: Vec<&str> = listing.first.iter().map(String::as_str).collect();
            reason.push_str(&format!("; it contains {}", names.join(", ")));
            if listing.truncated {
                reason.push_str(&format!(
                    " and {}{} more",
                    if listing.scan_stopped {
                        "at least "
                    } else {
                        ""
                    },
                    listing.total - listing.first.len()
                ));
            }
        }
        return reason;
    }
    // Every component exists, so the final one is not a directory (for
    // example a dangling symbolic link).
    format!("'{normalized}' is not a directory in the checked-out source")
}

/// Entries examined at most when listing one directory of a checkout.
const MAX_SCANNED_ENTRIES: usize = 10_000;

/// The directories in one checkout directory, for an explanation.
struct DirectoryListing {
    /// The alphabetically first [`MAX_LISTED_DIRECTORIES`] names.
    first: std::collections::BTreeSet<String>,
    /// Directories seen in total (a lower bound when `scan_stopped`).
    total: usize,
    truncated: bool,
    /// More than [`MAX_SCANNED_ENTRIES`] entries: the rest were not read.
    scan_stopped: bool,
    /// A directory whose name differs from `wanted` only in case.
    near_miss: Option<String>,
}

/// List `directory` in constant memory and bounded time: a checkout may hold
/// any number of entries, and only a few names are ever shown.
fn list_directories(directory: &std::path::Path, wanted: &str) -> DirectoryListing {
    let mut listing = DirectoryListing {
        first: std::collections::BTreeSet::new(),
        total: 0,
        truncated: false,
        scan_stopped: false,
        near_miss: None,
    };
    let Ok(entries) = std::fs::read_dir(directory) else {
        return listing;
    };
    for (scanned, entry) in entries.filter_map(Result::ok).enumerate() {
        if scanned >= MAX_SCANNED_ENTRIES {
            listing.scan_stopped = true;
            listing.truncated = true;
            break;
        }
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name == ".git" {
            continue;
        }
        listing.total += 1;
        if listing.near_miss.is_none() && name.eq_ignore_ascii_case(wanted) {
            listing.near_miss = Some(name.clone());
        }
        listing.first.insert(name);
        if listing.first.len() > MAX_LISTED_DIRECTORIES {
            listing.first.pop_last();
            listing.truncated = true;
        }
    }
    listing
}

/// The `.gitmodules` path containing (or equal to) `normalized`, if any.
fn enclosing_submodule(repo_dir: &std::path::Path, normalized: &str) -> Option<String> {
    use std::io::Read;
    let path = repo_dir.join(".gitmodules");
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_GITMODULES_BYTES {
        return None;
    }
    let mut contents = String::new();
    std::fs::File::open(&path)
        .ok()?
        .take(MAX_GITMODULES_BYTES)
        .read_to_string(&mut contents)
        .ok()?;
    contents.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        if key.trim() != "path" {
            return None;
        }
        let submodule = value.trim().trim_matches('"').trim_matches('/');
        let inside = normalized == submodule
            || normalized
                .strip_prefix(submodule)
                .is_some_and(|rest| rest.starts_with('/'));
        (!submodule.is_empty() && inside).then(|| submodule.to_string())
    })
}

/// Builder for DownloadRepoJob
pub struct DownloadRepoBuilder {
    job_id: Option<String>,
    repo_owner: Option<String>,
    repo_name: Option<String>,
    git_provider_connection_id: Option<i32>,
    git_url: Option<String>,
    is_public_repo: bool,
    branch_ref: Option<String>,
    tag_ref: Option<String>,
    commit_sha: Option<String>,
    project_directory: Option<String>,
    pull_only_root_directory: bool,
    log_id: Option<String>,
    log_service: Option<Arc<LogService>>,
    db: Option<Arc<DbConnection>>,
}

impl DownloadRepoBuilder {
    pub fn new() -> Self {
        Self {
            job_id: None,
            repo_owner: None,
            repo_name: None,
            git_provider_connection_id: None,
            git_url: None,
            is_public_repo: false,
            branch_ref: None,
            tag_ref: None,
            commit_sha: None,
            project_directory: None,
            pull_only_root_directory: false,
            log_id: None,
            log_service: None,
            db: None,
        }
    }

    pub fn job_id(mut self, job_id: String) -> Self {
        self.job_id = Some(job_id);
        self
    }

    pub fn repo_owner(mut self, repo_owner: String) -> Self {
        self.repo_owner = Some(repo_owner);
        self
    }

    pub fn repo_name(mut self, repo_name: String) -> Self {
        self.repo_name = Some(repo_name);
        self
    }

    pub fn git_provider_connection_id(mut self, connection_id: i32) -> Self {
        self.git_provider_connection_id = Some(connection_id);
        self
    }

    pub fn git_url(mut self, git_url: String) -> Self {
        self.git_url = Some(git_url);
        self
    }

    pub fn is_public_repo(mut self, is_public: bool) -> Self {
        self.is_public_repo = is_public;
        self
    }

    pub fn branch_ref(mut self, branch_ref: String) -> Self {
        self.branch_ref = Some(branch_ref);
        self
    }

    pub fn tag_ref(mut self, tag_ref: String) -> Self {
        self.tag_ref = Some(tag_ref);
        self
    }

    pub fn commit_sha(mut self, commit_sha: String) -> Self {
        self.commit_sha = Some(commit_sha);
        self
    }

    pub fn project_directory(mut self, project_directory: String) -> Self {
        self.project_directory = Some(project_directory);
        self
    }

    pub fn pull_only_root_directory(mut self, pull_only_root_directory: bool) -> Self {
        self.pull_only_root_directory = pull_only_root_directory;
        self
    }

    pub fn log_id(mut self, log_id: String) -> Self {
        self.log_id = Some(log_id);
        self
    }

    pub fn log_service(mut self, log_service: Arc<LogService>) -> Self {
        self.log_service = Some(log_service);
        self
    }

    pub fn db(mut self, db: Arc<DbConnection>) -> Self {
        self.db = Some(db);
        self
    }

    pub fn build(
        self,
        git_provider_manager: Arc<dyn GitProviderManagerTrait>,
    ) -> Result<DownloadRepoJob, WorkflowError> {
        let job_id = self.job_id.unwrap_or_else(|| "download_repo".to_string());
        let repo_owner = self.repo_owner.ok_or_else(|| {
            WorkflowError::JobValidationFailed("repo_owner is required".to_string())
        })?;
        let repo_name = self.repo_name.ok_or_else(|| {
            WorkflowError::JobValidationFailed("repo_name is required".to_string())
        })?;

        // Create job based on whether it's a public or private repo
        let mut job = if self.is_public_repo {
            // Public repo: requires git_url
            let git_url = self.git_url.ok_or_else(|| {
                WorkflowError::JobValidationFailed(
                    "git_url is required for public repositories".to_string(),
                )
            })?;
            DownloadRepoJob::new_public(
                job_id,
                repo_owner,
                repo_name,
                git_url,
                git_provider_manager,
            )
        } else {
            // Private repo: requires git_provider_connection_id
            let git_provider_connection_id = self.git_provider_connection_id.ok_or_else(|| {
                WorkflowError::JobValidationFailed(
                    "git_provider_connection_id is required for private repositories".to_string(),
                )
            })?;
            DownloadRepoJob::new(
                job_id,
                repo_owner,
                repo_name,
                git_provider_connection_id,
                git_provider_manager,
            )
        };

        if let Some(branch_ref) = self.branch_ref {
            job = job.with_branch_ref(branch_ref);
        }
        if let Some(tag_ref) = self.tag_ref {
            job = job.with_tag_ref(tag_ref);
        }
        if let Some(commit_sha) = self.commit_sha {
            job = job.with_commit_sha(commit_sha);
        }
        if let Some(project_directory) = self.project_directory {
            job = job.with_project_directory(project_directory);
        }
        if self.pull_only_root_directory {
            job = job.with_pull_only_root_directory(true);
        }
        if let Some(log_id) = self.log_id {
            job = job.with_log_id(log_id);
        }
        if let Some(log_service) = self.log_service {
            job = job.with_log_service(log_service);
        }
        if let Some(db) = self.db {
            job = job.with_db(db);
        }

        Ok(job)
    }
}

impl Default for DownloadRepoBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use temps_git::GitProviderManagerError;

    /// Mock implementation of GitProviderManagerTrait for testing
    struct MockGitProviderManager;

    #[async_trait]
    impl GitProviderManagerTrait for MockGitProviderManager {
        async fn get_connection_access_token(
            &self,
            _connection_id: i32,
        ) -> Result<(String, String), GitProviderManagerError> {
            Ok(("mock-token".to_string(), "github".to_string()))
        }

        async fn clone_repository(
            &self,
            _connection_id: i32,
            _repo_owner: &str,
            _repo_name: &str,
            _target_dir: &Path,
            _branch_or_ref: Option<&str>,
        ) -> Result<(), GitProviderManagerError> {
            // Mock implementation - just returns Ok
            Ok(())
        }

        async fn get_repository_info(
            &self,
            _connection_id: i32,
            _repo_owner: &str,
            _repo_name: &str,
        ) -> Result<temps_git::RepositoryInfo, GitProviderManagerError> {
            Ok(temps_git::RepositoryInfo {
                clone_url: "https://github.com/test/repo.git".to_string(),
                default_branch: "main".to_string(),
                owner: "test".to_string(),
                name: "repo".to_string(),
            })
        }

        async fn download_archive(
            &self,
            _connection_id: i32,
            _repo_owner: &str,
            _repo_name: &str,
            _branch_or_ref: &str,
            _archive_path: &Path,
            _progress: Option<&temps_git::ArchiveProgressSender>,
        ) -> Result<(), GitProviderManagerError> {
            // Mock returns error to test fallback to clone
            Err(GitProviderManagerError::Other(
                "Mock: archive not implemented".to_string(),
            ))
        }

        async fn push_files_and_create_pr(
            &self,
            _connection_id: i32,
            _owner: &str,
            _repo: &str,
            _branch: &str,
            _base_branch: &str,
            _files: Vec<(String, Vec<u8>)>,
            _commit_message: &str,
            _pr_title: &str,
            _pr_body: &str,
        ) -> Result<temps_git::PullRequest, temps_git::GitProviderManagerError> {
            Err(temps_git::GitProviderManagerError::Other(
                "not implemented in test".into(),
            ))
        }
        async fn mint_scoped_repo_token(
            &self,
            _: i32,
            _: &str,
            _: &str,
            _: temps_git::ScopedTokenOp,
        ) -> Result<temps_git::ScopedTokenGrant, temps_git::GitProviderManagerError> {
            Err(temps_git::GitProviderManagerError::Other(
                "not implemented in test".into(),
            ))
        }
    }

    #[test]
    fn test_download_repo_builder() {
        let git_manager: Arc<dyn GitProviderManagerTrait> = Arc::new(MockGitProviderManager);

        let job = DownloadRepoBuilder::new()
            .job_id("test_download".to_string())
            .repo_owner("test_owner".to_string())
            .repo_name("test_repo".to_string())
            .git_provider_connection_id(1)
            .branch_ref("main".to_string())
            .build(git_manager)
            .unwrap();

        assert_eq!(job.job_id(), "test_download");
        assert_eq!(job.repo_owner, "test_owner");
        assert_eq!(job.repo_name, "test_repo");
        assert_eq!(job.branch_ref, Some("main".to_string()));
    }

    #[test]
    fn test_get_checkout_ref_priority() {
        let git_manager: Arc<dyn GitProviderManagerTrait> = Arc::new(MockGitProviderManager);

        let job = DownloadRepoJob::new(
            "test".to_string(),
            "owner".to_string(),
            "repo".to_string(),
            1,
            git_manager.clone(),
        )
        .with_branch_ref("branch".to_string())
        .with_tag_ref("v1.0.0".to_string())
        .with_commit_sha("abc123".to_string());

        let context = crate::test_utils::create_test_context("test".to_string(), 1, 1, 1);

        // The verified commit must win over the mutable tag.
        assert_eq!(job.get_checkout_ref(&context), "abc123");

        // Test without tag
        let job_no_tag = DownloadRepoJob::new(
            "test".to_string(),
            "owner".to_string(),
            "repo".to_string(),
            1,
            git_manager.clone(),
        )
        .with_branch_ref("branch".to_string())
        .with_commit_sha("abc123".to_string());

        // Commit should also win over a branch when no tag is present.
        assert_eq!(job_no_tag.get_checkout_ref(&context), "abc123");
    }

    #[test]
    fn test_get_checkout_ref_branch_only() {
        let git_manager: Arc<dyn GitProviderManagerTrait> = Arc::new(MockGitProviderManager);

        // Test with only branch_ref set
        let job_branch_only = DownloadRepoJob::new(
            "test".to_string(),
            "owner".to_string(),
            "repo".to_string(),
            1,
            git_manager.clone(),
        )
        .with_branch_ref("feature-branch".to_string());

        let context = crate::test_utils::create_test_context("test".to_string(), 1, 1, 1);

        // Branch should be used when no tag or commit is set
        assert_eq!(job_branch_only.get_checkout_ref(&context), "feature-branch");

        // Test with no refs set (should fall back to "master")
        let job_no_refs = DownloadRepoJob::new(
            "test".to_string(),
            "owner".to_string(),
            "repo".to_string(),
            1,
            git_manager,
        );

        // Should fall back to "master" when nothing is set
        assert_eq!(job_no_refs.get_checkout_ref(&context), "master");
    }

    #[test]
    fn test_builder_with_tag_and_commit() {
        let git_manager: Arc<dyn GitProviderManagerTrait> = Arc::new(MockGitProviderManager);

        let job = DownloadRepoBuilder::new()
            .job_id("test_download".to_string())
            .repo_owner("test_owner".to_string())
            .repo_name("test_repo".to_string())
            .git_provider_connection_id(1)
            .branch_ref("main".to_string())
            .tag_ref("v2.0.0".to_string())
            .commit_sha("def456".to_string())
            .build(git_manager)
            .unwrap();

        assert_eq!(job.job_id(), "test_download");
        assert_eq!(job.branch_ref, Some("main".to_string()));
        assert_eq!(job.tag_ref, Some("v2.0.0".to_string()));
        assert_eq!(job.commit_sha, Some("def456".to_string()));

        // Preserve tag metadata while checking out the immutable commit.
        let context = crate::test_utils::create_test_context("test".to_string(), 1, 1, 1);
        assert_eq!(job.get_checkout_ref(&context), "def456");
    }

    #[test]
    fn test_create_temp_dir_unique_per_deployment() {
        let git_manager: Arc<dyn GitProviderManagerTrait> = Arc::new(MockGitProviderManager);

        let job = DownloadRepoJob::new(
            "test".to_string(),
            "owner".to_string(),
            "repo".to_string(),
            1,
            git_manager,
        );

        // Two contexts with different deployment IDs
        let ctx_a = crate::test_utils::create_test_context("wf-a".to_string(), 100, 1, 1);
        let ctx_b = crate::test_utils::create_test_context("wf-b".to_string(), 200, 1, 1);

        let dir_a = job.create_temp_dir(&ctx_a).unwrap();
        let dir_b = job.create_temp_dir(&ctx_b).unwrap();

        // Directories must be different even when created in the same second
        assert_ne!(
            dir_a, dir_b,
            "Different deployment IDs must produce different paths"
        );

        // Both should contain their deployment ID
        let dir_a_str = dir_a.to_string_lossy();
        let dir_b_str = dir_b.to_string_lossy();
        assert!(
            dir_a_str.contains("deployment-100-"),
            "Path should contain deployment ID: {}",
            dir_a_str
        );
        assert!(
            dir_b_str.contains("deployment-200-"),
            "Path should contain deployment ID: {}",
            dir_b_str
        );

        // Cleanup
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn test_temp_dir_guard_removes_directory_on_drop_by_default() {
        let dir = std::env::temp_dir().join("temps-guard-test-drop");
        std::fs::create_dir_all(&dir).unwrap();

        {
            let _guard = TempDirGuard::new(dir.clone(), false);
            // Guard stays armed and keep=false: dropping without calling
            // `disarm()` must remove the directory, exactly what should
            // happen when download_repository() bails out via `?` partway
            // through.
        }

        assert!(
            !dir.exists(),
            "TempDirGuard must remove the directory on drop when not disarmed"
        );
    }

    #[test]
    fn test_temp_dir_guard_refuses_to_remove_path_outside_safe_temp_roots() {
        // A directory that is neither under `/tmp/temps-deployments` nor
        // under `std::env::temp_dir()` -- e.g. a call site that built the
        // guard around the wrong path. This must never be deleted, no
        // matter how the guard was constructed.
        let dir = std::env::current_dir()
            .unwrap()
            .join("temps-guard-unsafe-test-dir");
        std::fs::create_dir_all(&dir).unwrap();

        {
            let _guard = TempDirGuard::new(dir.clone(), false);
        }

        assert!(
            dir.exists(),
            "TempDirGuard must refuse to remove a directory outside the safe temp roots"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_temp_dir_guard_disarm_keeps_directory() {
        let dir = std::env::temp_dir().join("temps-guard-test-disarm");
        std::fs::create_dir_all(&dir).unwrap();

        {
            let mut guard = TempDirGuard::new(dir.clone(), false);
            guard.disarm();
        }

        assert!(
            dir.exists(),
            "A disarmed guard must not remove the directory"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_temp_dir_guard_keep_true_preserves_directory_even_on_error() {
        let dir = std::env::temp_dir().join("temps-guard-test-keep");
        std::fs::create_dir_all(&dir).unwrap();

        {
            let _guard = TempDirGuard::new(dir.clone(), true);
            // keep=true simulates TEMPS_DEPLOYMENT_KEEP_TEMP_FILES: even an
            // armed guard on an error path must leave the directory in place.
        }

        assert!(
            dir.exists(),
            "keep=true must preserve the directory even without disarm()"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test for the disk-space leak: a deployment temp directory
    /// created before an error occurs during download (here, an SSRF/scheme
    /// validation failure on the git URL) must not survive the failed job.
    /// Before the `TempDirGuard`, `context.work_dir` was only ever set on
    /// the success path, so `cleanup()`/`cleanup_terminal_resources` had
    /// nothing to remove and `/tmp/temps-deployments/deployment-*` leaked
    /// forever on every failed download.
    // Serialized against `test_download_repository_keeps_temp_dir_on_early_failure_when_debug_flag_set`:
    // both tests read/write the process-wide `TEMPS_DEPLOYMENT_KEEP_TEMP_FILES`
    // env var, and cargo's default parallel test execution can interleave them
    // -- this test's `create_temp_dir()` call can observe the other test's `set_var("1")`
    // mid-flight, making its guard think cleanup should be skipped and leaking
    // a directory that then fails the assertion below.
    #[tokio::test]
    #[serial_test::serial(deployment_temp_dir_env_var)]
    async fn test_download_repository_cleans_up_temp_dir_on_early_failure() {
        let git_manager: Arc<dyn GitProviderManagerTrait> = Arc::new(MockGitProviderManager);

        // A distinctive deployment ID keeps this test's glob isolated from
        // any other directories that might exist under /tmp/temps-deployments.
        let deployment_id = 918_273_645;

        // Pre-test cleanup: remove any dirs left by a previous run of this
        // test that was killed before its `TempDirGuard::drop` could run
        // (e.g. `cargo test` interrupted mid-suite) — a stale dir would
        // otherwise fail the assertion below spuriously. This test DOES
        // create a temp dir itself (`create_temp_dir()` runs before the
        // `validate_git_url` check that fails it); the `#[serial]` attribute
        // above is what actually prevents cross-test contamination via the
        // shared `TEMPS_DEPLOYMENT_KEEP_TEMP_FILES` env var.
        if let Ok(entries) = std::fs::read_dir("/tmp/temps-deployments") {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("deployment-{deployment_id}-"))
                {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }

        let job = DownloadRepoJob::new_public(
            "test".to_string(),
            "owner".to_string(),
            "repo".to_string(),
            // http (not https) fails validate_git_url before any temp files
            // are written into the repo dir, isolating the guard's behavior.
            "http://example.com/owner/repo.git".to_string(),
            git_manager,
        );

        let context =
            crate::test_utils::create_test_context("wf-leak-test".to_string(), deployment_id, 1, 1);

        let result = job.download_repository(&context).await;
        assert!(result.is_err(), "invalid scheme must fail validation");

        let leaked: Vec<_> = std::fs::read_dir("/tmp/temps-deployments")
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("deployment-{}-", deployment_id))
            })
            .collect();

        assert!(
            leaked.is_empty(),
            "temp dir for deployment {} must be cleaned up after a download failure, found: {:?}",
            deployment_id,
            leaked
        );
    }

    // See the matching `#[serial]` note on
    // `test_download_repository_cleans_up_temp_dir_on_early_failure` above --
    // both tests mutate the process-wide `TEMPS_DEPLOYMENT_KEEP_TEMP_FILES`
    // env var and must not run concurrently with each other.
    #[tokio::test]
    #[serial_test::serial(deployment_temp_dir_env_var)]
    async fn test_download_repository_keeps_temp_dir_on_early_failure_when_debug_flag_set() {
        let git_manager: Arc<dyn GitProviderManagerTrait> = Arc::new(MockGitProviderManager);

        let deployment_id = 918_273_646;
        let job = DownloadRepoJob::new_public(
            "test".to_string(),
            "owner".to_string(),
            "repo".to_string(),
            "http://example.com/owner/repo.git".to_string(),
            git_manager,
        );

        let context = crate::test_utils::create_test_context(
            "wf-leak-test-2".to_string(),
            deployment_id,
            1,
            1,
        );

        // SAFETY: test-only; no other test in this process reads or asserts
        // on the absence of this var, and it is always set to the same value.
        unsafe {
            std::env::set_var("TEMPS_DEPLOYMENT_KEEP_TEMP_FILES", "1");
        }
        let result = job.download_repository(&context).await;
        // SAFETY: see above.
        unsafe {
            std::env::remove_var("TEMPS_DEPLOYMENT_KEEP_TEMP_FILES");
        }
        assert!(result.is_err(), "invalid scheme must fail validation");

        let kept: Vec<_> = std::fs::read_dir("/tmp/temps-deployments")
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("deployment-{}-", deployment_id))
            })
            .collect();

        assert!(
            !kept.is_empty(),
            "temp dir for deployment {} must be preserved when TEMPS_DEPLOYMENT_KEEP_TEMP_FILES is set",
            deployment_id
        );
        for entry in kept {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }

    use temps_entities::deployments;
    use temps_git::services::git_ops::HeadCommit;

    fn deployment_model(
        id: i32,
        commit_sha: Option<&str>,
        commit_message: Option<&str>,
    ) -> deployments::Model {
        let now = chrono::Utc::now();
        deployments::Model {
            id,
            project_id: 1,
            environment_id: 1,
            slug: format!("app-{id}"),
            state: "running".to_string(),
            metadata: None,
            deploying_at: None,
            ready_at: None,
            started_at: None,
            finished_at: None,
            context_vars: None,
            branch_ref: Some("main".to_string()),
            tag_ref: None,
            commit_sha: commit_sha.map(str::to_string),
            commit_message: commit_message.map(str::to_string),
            commit_author: None,
            commit_json: None,
            cancelled_reason: None,
            static_dir_location: None,
            screenshot_location: None,
            image_name: None,
            deployment_config: None,
            promoted_from_deployment_id: None,
            upload_request_id: None,
            docker_socket_mounted: false,
            runs_as_root: false,
            image_user: None,
            created_at: now,
            updated_at: now,
        }
    }

    const CHECKED_OUT_SHA: &str = "7f05d217867b2af52b0a28c6d1c91df97e1b5b39";

    fn checked_out_commit() -> HeadCommit {
        HeadCommit {
            sha: CHECKED_OUT_SHA.to_string(),
            message: Some("Add health endpoint".to_string()),
            author: Some("Example Author".to_string()),
        }
    }

    fn statements(db: sea_orm::DatabaseConnection) -> Vec<String> {
        db.into_transaction_log()
            .into_iter()
            .map(|transaction| format!("{transaction:?}"))
            .collect()
    }

    #[test]
    fn only_missing_or_symbolic_commits_are_unresolved() {
        assert!(is_unresolved_commit(None));
        assert!(is_unresolved_commit(Some("")));
        assert!(is_unresolved_commit(Some("HEAD")));
        assert!(is_unresolved_commit(Some(" head ")));
        assert!(!is_unresolved_commit(Some(CHECKED_OUT_SHA)));
        assert!(!is_unresolved_commit(Some("7f05d21")));
    }

    #[tokio::test]
    async fn records_the_checked_out_commit_on_a_deployment_without_one() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let mut updated = deployment_model(42, Some(CHECKED_OUT_SHA), Some("Add health endpoint"));
        updated.commit_author = Some("Example Author".to_string());
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![deployment_model(42, None, None)]])
            .append_query_results([vec![updated]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();

        let recorded = record_checked_out_commit(&db, 42, &checked_out_commit())
            .await
            .expect("record commit");

        assert!(recorded);
        let log = statements(db).join("\n");
        assert!(log.contains("UPDATE"), "{log:?}");
        assert!(log.contains("DEPLOYMENT_COMMIT_RESOLVED"), "{log:?}");
        let audit_insert = log
            .lines()
            .find(|line| line.contains("INSERT") && line.contains("audit_logs"))
            .unwrap();
        assert!(audit_insert.contains("created_at"), "{audit_insert}");
        assert!(log.contains("temps-deployment-workflow"), "{log:?}");
        assert!(log.contains(CHECKED_OUT_SHA), "{log:?}");
        assert!(log.contains("Add health endpoint"), "{log:?}");
        assert!(log.contains("Example Author"), "{log:?}");
    }

    #[tokio::test]
    async fn replaces_a_symbolic_head_but_keeps_provider_details() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![deployment_model(
                7,
                Some("HEAD"),
                Some("Message from the provider API"),
            )]])
            .append_query_results([vec![deployment_model(
                7,
                Some(CHECKED_OUT_SHA),
                Some("Message from the provider API"),
            )]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();

        let recorded = record_checked_out_commit(&db, 7, &checked_out_commit())
            .await
            .expect("record commit");

        assert!(recorded);
        let log = statements(db).join("\n");
        assert!(log.contains(CHECKED_OUT_SHA), "{log:?}");
        assert!(!log.contains("Add health endpoint"), "{log:?}");
    }

    #[tokio::test]
    async fn leaves_a_concrete_commit_untouched() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![deployment_model(
                9,
                Some("0123456789abcdef0123456789abcdef01234567"),
                None,
            )]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();

        let recorded = record_checked_out_commit(&db, 9, &checked_out_commit())
            .await
            .expect("lookup succeeds");

        assert!(!recorded);
        let log = statements(db).join("\n");
        assert!(
            !log.contains("sql: \"UPDATE "),
            "no UPDATE for a concrete commit: {log}"
        );
        assert!(!log.contains("DEPLOYMENT_COMMIT_RESOLVED"));
    }

    #[tokio::test]
    async fn missing_deployment_is_not_an_error() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<deployments::Model>::new()])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();

        let recorded = record_checked_out_commit(&db, 404, &checked_out_commit())
            .await
            .expect("lookup succeeds");

        assert!(!recorded);
    }

    /// "Clones" by copying a local repository, so the download job's clone
    /// path runs end to end without a network or provider.
    struct LocalCloneGitProviderManager {
        source: PathBuf,
    }

    #[async_trait]
    impl GitProviderManagerTrait for LocalCloneGitProviderManager {
        async fn get_connection_access_token(
            &self,
            _connection_id: i32,
        ) -> Result<(String, String), GitProviderManagerError> {
            Ok(("unused".to_string(), "generic".to_string()))
        }

        async fn clone_repository(
            &self,
            _connection_id: i32,
            _repo_owner: &str,
            _repo_name: &str,
            target_dir: &Path,
            _branch_or_ref: Option<&str>,
        ) -> Result<(), GitProviderManagerError> {
            let source = self.source.to_string_lossy().to_string();
            temps_git::services::git_ops::clone_repo(&source, target_dir, None)
                .map(|_| ())
                .map_err(|e| GitProviderManagerError::Other(e.to_string()))
        }

        async fn get_repository_info(
            &self,
            _connection_id: i32,
            _repo_owner: &str,
            _repo_name: &str,
        ) -> Result<temps_git::RepositoryInfo, GitProviderManagerError> {
            Err(GitProviderManagerError::Other("unused".into()))
        }

        async fn download_archive(
            &self,
            _connection_id: i32,
            _repo_owner: &str,
            _repo_name: &str,
            _branch_or_ref: &str,
            _archive_path: &Path,
            _progress: Option<&temps_git::ArchiveProgressSender>,
        ) -> Result<(), GitProviderManagerError> {
            panic!("unknown commit must use git clone, never an archive")
        }

        async fn push_files_and_create_pr(
            &self,
            _connection_id: i32,
            _owner: &str,
            _repo: &str,
            _branch: &str,
            _base_branch: &str,
            _files: Vec<(String, Vec<u8>)>,
            _commit_message: &str,
            _pr_title: &str,
            _pr_body: &str,
        ) -> Result<temps_git::PullRequest, temps_git::GitProviderManagerError> {
            Err(GitProviderManagerError::Other("unused".into()))
        }

        async fn mint_scoped_repo_token(
            &self,
            _: i32,
            _: &str,
            _: &str,
            _: temps_git::ScopedTokenOp,
        ) -> Result<temps_git::ScopedTokenGrant, temps_git::GitProviderManagerError> {
            Err(GitProviderManagerError::Other("unused".into()))
        }
    }

    /// A one-commit repository built with the git CLI, returning its SHA.
    fn local_repository_with_commit(dir: &Path) -> Option<String> {
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Example Author",
                    "-c",
                    "user.email=author@example.com",
                ])
                .args([
                    "-c",
                    "init.defaultBranch=main",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(dir)
                .output()
                .ok()
                .filter(|output| output.status.success())
        };
        git(&["init", "-q"])?;
        std::fs::write(dir.join("main.go"), "package main\n").ok()?;
        git(&["add", "main.go"])?;
        git(&["commit", "-q", "-m", "Add health endpoint"])?;
        let head = git(&["rev-parse", "HEAD"])?;
        Some(String::from_utf8_lossy(&head.stdout).trim().to_string())
    }

    #[tokio::test]
    async fn clone_keeps_git_metadata_and_records_the_checked_out_commit() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let source = tempfile::tempdir().unwrap();
        let Some(sha) = local_repository_with_commit(source.path()) else {
            println!("git CLI unavailable; skipping");
            return;
        };

        let deployment_id = 900_000 + (std::process::id() as i32 % 50_000);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![deployment_model(deployment_id, None, None)]])
                .append_query_results([vec![deployment_model(
                    deployment_id,
                    Some(&sha),
                    Some("Add health endpoint"),
                )]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let job = DownloadRepoBuilder::new()
            .repo_owner("example".to_string())
            .repo_name("service".to_string())
            .git_provider_connection_id(1)
            .branch_ref("main".to_string())
            .db(db.clone())
            .build(Arc::new(LocalCloneGitProviderManager {
                source: source.path().to_path_buf(),
            }))
            .unwrap();
        let context = crate::test_utils::create_test_context(
            "wf-commit-resolution".to_string(),
            deployment_id,
            1,
            1,
        );

        let result = job.execute(context).await.expect("download succeeds");
        let context = result.context;
        let repo_dir: String = context
            .get_output("download_repo", "repo_dir")
            .unwrap()
            .unwrap();
        let commit: Option<String> = context.get_output("download_repo", "commit_sha").unwrap();
        let has_git = Path::new(&repo_dir).join(".git").is_dir();
        job.cleanup(&context).await.unwrap();
        if let Some(work_dir) = &context.work_dir {
            let _ = std::fs::remove_dir_all(work_dir);
        }

        // The checkout keeps `.git`, so builds that read VCS metadata work.
        assert!(has_git, "cloned checkout must keep .git");
        assert_eq!(commit.as_deref(), Some(sha.as_str()));
        drop(job);
        let db = Arc::try_unwrap(db).expect("job released the connection");
        let log = statements(db).join("\n");
        assert!(log.contains(&sha), "{log:?}");
    }

    // Exercise the real Git HTTP transport, including shallow fetches, without
    // enabling file transport in the production temps-git dependency.
    async fn public_git_http_fixture(
        axum::extract::State(root): axum::extract::State<std::path::PathBuf>,
        request: axum::extract::Request,
    ) -> axum::response::Response {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
        let mut child = tokio::process::Command::new("git")
            .arg("http-backend")
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REQUEST_METHOD", parts.method.as_str())
            .env("PATH_INFO", parts.uri.path())
            .env("QUERY_STRING", parts.uri.query().unwrap_or(""))
            .env("CONTENT_LENGTH", body.len().to_string())
            .env(
                "CONTENT_TYPE",
                parts
                    .headers
                    .get("content-type")
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or(""),
            )
            .env(
                "HTTP_GIT_PROTOCOL",
                parts
                    .headers
                    .get("git-protocol")
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or(""),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start fixture Git HTTP backend");
        let output = tokio::time::timeout(std::time::Duration::from_secs(20), async move {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(&body).await.unwrap();
            drop(stdin);
            child.wait_with_output().await.unwrap()
        })
        .await
        .expect("fixture Git HTTP backend must finish");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let split = output
            .stdout
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("CGI response header terminator");
        let headers = std::str::from_utf8(&output.stdout[..split]).unwrap();
        let mut response = axum::response::Response::builder();
        for line in headers.lines() {
            let (name, value) = line.split_once(':').expect("CGI response header");
            if name.eq_ignore_ascii_case("status") {
                response = response.status(
                    value
                        .split_whitespace()
                        .next()
                        .unwrap()
                        .parse::<u16>()
                        .unwrap(),
                );
            } else {
                response = response.header(name, value.trim());
            }
        }
        response
            .body(axum::body::Body::from(output.stdout[split + 4..].to_vec()))
            .unwrap()
    }

    /// A bare origin built with the git CLI and served over smart HTTP:
    /// `main` (three commits), a branch `stable` at the first commit, an
    /// annotated tag `v1.0.0` and a lightweight tag `v0.9`. Each commit holds
    /// a different `version.txt`, so the checked-out content proves the ref.
    struct PublicOrigin {
        server: tokio::task::JoinHandle<()>,
        _dir: tempfile::TempDir,
        url: String,
        first: String,
        second: String,
        main_tip: String,
    }

    impl Drop for PublicOrigin {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    fn public_origin() -> Option<PublicOrigin> {
        let dir = tempfile::tempdir().ok()?;
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).ok()?;
        let git = |args: &[&str]| -> Option<String> {
            let output = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Example Author",
                    "-c",
                    "user.email=author@example.com",
                    "-c",
                    "init.defaultBranch=main",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "tag.gpgsign=false",
                ])
                .args(args)
                .current_dir(&work)
                .output()
                .ok()
                .filter(|output| output.status.success())?;
            Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
        };
        let commit = |content: &str| -> Option<String> {
            std::fs::write(work.join("version.txt"), content).ok()?;
            git(&["add", "version.txt"])?;
            git(&["commit", "-q", "-m", content])?;
            git(&["rev-parse", "HEAD"])
        };
        git(&["init", "-q"])?;
        let first = commit("first")?;
        git(&["tag", "v0.9"])?;
        let second = commit("second")?;
        git(&["tag", "-a", "-m", "release 1.0.0", "v1.0.0"])?;
        git(&["branch", "stable", &first])?;
        let main_tip = commit("third")?;

        let bare = dir.path().join("origin.git");
        git(&[
            "clone",
            "-q",
            "--bare",
            &work.display().to_string(),
            &bare.display().to_string(),
        ])?;
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind fixture HTTP listener");
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let app = axum::Router::new()
            .route("/{*path}", axum::routing::any(public_git_http_fixture))
            .with_state(dir.path().to_path_buf());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Some(PublicOrigin {
            server,
            url: format!("http://{address}/origin.git"),
            _dir: dir,
            first,
            second,
            main_tip,
        })
    }

    /// Run the public clone for `job` and return the checked-out `HEAD` and
    /// `version.txt`, or the job's error.
    async fn clone_public(
        origin: &PublicOrigin,
        job: DownloadRepoJob,
    ) -> Result<(String, String), String> {
        let context =
            crate::test_utils::create_test_context("wf-public-ref".to_string(), 910_001, 1, 1);
        let target = tempfile::tempdir().map_err(|e| e.to_string())?;
        let repo_dir = target.path().join("repository");
        std::fs::create_dir_all(&repo_dir).map_err(|e| e.to_string())?;
        job.clone_public_repository(&context, &origin.url, &repo_dir)
            .await
            .map_err(|e| e.to_string())?;
        let head = temps_git::services::git_ops::read_head_commit(&repo_dir)
            .map_err(|e| e.to_string())?
            .ok_or("no .git in the checkout")?
            .sha;
        let version =
            std::fs::read_to_string(repo_dir.join("version.txt")).map_err(|e| e.to_string())?;
        Ok((head, version))
    }

    fn public_job() -> DownloadRepoJob {
        DownloadRepoJob::new_public(
            "download_repo".to_string(),
            "example".to_string(),
            "service".to_string(),
            "https://example.com/placeholder.git".to_string(),
            Arc::new(MockGitProviderManager),
        )
    }

    #[tokio::test]
    async fn public_clone_checks_out_a_branch_without_a_commit() {
        let Some(origin) = public_origin() else {
            println!("git CLI unavailable; skipping");
            return;
        };
        for (branch, sha, version) in [
            ("main", &origin.main_tip, "third"),
            ("stable", &origin.first, "first"),
        ] {
            let (head, content) =
                clone_public(&origin, public_job().with_branch_ref(branch.to_string()))
                    .await
                    .unwrap_or_else(|e| panic!("branch {branch}: {e}"));
            assert_eq!(&head, sha, "branch {branch}");
            assert_eq!(content, version, "branch {branch}");
        }
    }

    #[tokio::test]
    async fn public_clone_checks_out_a_tag_given_as_the_branch() {
        let Some(origin) = public_origin() else {
            println!("git CLI unavailable; skipping");
            return;
        };
        // Group repositories and templates pin a tag in the branch field; a
        // branch-only fetch failed these with "reference 'refs/remotes/origin/
        // <ref>' not found".
        for (tag, sha, version) in [
            ("v1.0.0", &origin.second, "second"), // annotated
            ("v0.9", &origin.first, "first"),     // lightweight
        ] {
            let (head, content) =
                clone_public(&origin, public_job().with_branch_ref(tag.to_string()))
                    .await
                    .unwrap_or_else(|e| panic!("tag {tag}: {e}"));
            assert_eq!(&head, sha, "tag {tag}");
            assert_eq!(content, version, "tag {tag}");
        }
    }

    #[tokio::test]
    async fn public_clone_checks_out_the_tag_parameter_not_the_branch_tip() {
        let Some(origin) = public_origin() else {
            println!("git CLI unavailable; skipping");
            return;
        };
        let job = public_job()
            .with_branch_ref("main".to_string())
            .with_tag_ref("v1.0.0".to_string());
        let (head, content) = clone_public(&origin, job).await.expect("tag checkout");
        assert_eq!(head, origin.second);
        assert_eq!(content, "second");
    }

    #[tokio::test]
    async fn public_clone_checks_out_a_commit_given_as_the_branch() {
        let Some(origin) = public_origin() else {
            println!("git CLI unavailable; skipping");
            return;
        };
        for reference in [
            origin.first.clone(),
            origin.first[..7].to_string(),
            origin.second[..12].to_string(),
        ] {
            let (head, content) =
                clone_public(&origin, public_job().with_branch_ref(reference.clone()))
                    .await
                    .unwrap_or_else(|e| panic!("commit {reference}: {e}"));
            assert!(
                head.starts_with(&reference),
                "commit {reference} checked out {head}"
            );
            assert_eq!(
                content,
                if head == origin.first {
                    "first"
                } else {
                    "second"
                }
            );
        }
    }

    #[tokio::test]
    async fn public_clone_still_checks_out_an_explicit_commit() {
        let Some(origin) = public_origin() else {
            println!("git CLI unavailable; skipping");
            return;
        };
        let job = public_job()
            .with_branch_ref("main".to_string())
            .with_tag_ref("v0.9".to_string())
            .with_commit_sha(origin.second.clone());
        let (head, content) = clone_public(&origin, job).await.expect("commit checkout");
        assert_eq!(head, origin.second);
        assert_eq!(content, "second");
    }

    #[tokio::test]
    async fn public_clone_of_a_missing_ref_names_the_repository_and_the_ref() {
        let Some(origin) = public_origin() else {
            println!("git CLI unavailable; skipping");
            return;
        };
        let error = clone_public(&origin, public_job().with_branch_ref("v9.9.9".to_string()))
            .await
            .expect_err("a ref that does not exist must fail");
        assert!(error.contains("example/service"), "{error}");
        assert!(error.contains("v9.9.9"), "{error}");
        assert!(
            error.contains("not a branch, tag or commit"),
            "the error must say what was looked for: {error}"
        );
    }

    fn nested_checkout() -> tempfile::TempDir {
        let checkout = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(checkout.path().join("examples/starters/go/gin")).unwrap();
        std::fs::create_dir_all(checkout.path().join("examples/starters/node")).unwrap();
        std::fs::create_dir_all(checkout.path().join(".git")).unwrap();
        std::fs::write(
            checkout.path().join("examples/starters/go/gin/go.mod"),
            "module app\n",
        )
        .unwrap();
        checkout
    }

    #[test]
    fn verify_project_directory_accepts_the_root_and_nested_directories() {
        let checkout = nested_checkout();
        for directory in [
            "",
            ".",
            "./",
            "examples/starters/go/gin",
            "/examples/starters/go/gin/",
            "./examples/starters/go/gin",
        ] {
            assert_eq!(
                verify_project_directory(checkout.path(), directory),
                Ok(()),
                "{directory:?}"
            );
        }
    }

    #[test]
    fn verify_project_directory_explains_a_missing_directory() {
        let checkout = nested_checkout();
        let reason = verify_project_directory(checkout.path(), "examples/starters/python/flask")
            .unwrap_err();
        assert!(
            reason.contains("'examples/starters' has no 'python'"),
            "{reason}"
        );
        assert!(reason.contains("it contains go, node"), "{reason}");

        // A case near miss only fails on a case-sensitive filesystem.
        if !checkout.path().join("EXAMPLES").exists() {
            let reason =
                verify_project_directory(checkout.path(), "Examples/starters").unwrap_err();
            assert!(
                reason.contains("the repository root has no 'Examples'"),
                "{reason}"
            );
            assert!(reason.contains("did you mean 'examples'?"), "{reason}");
            assert!(!reason.contains(".git"), "{reason}");
        }

        let reason = verify_project_directory(checkout.path(), "examples/starters/go/gin/go.mod")
            .unwrap_err();
        assert!(reason.contains("is a file, not a directory"), "{reason}");

        let reason = verify_project_directory(checkout.path(), "../outside").unwrap_err();
        assert!(reason.contains("not a relative path"), "{reason}");
    }

    /// A directory with many entries lists only the alphabetically first
    /// names and counts the rest, without holding them all.
    #[test]
    fn a_large_directory_lists_the_first_names_and_counts_the_rest() {
        let checkout = tempfile::tempdir().unwrap();
        for index in 0..45 {
            std::fs::create_dir(checkout.path().join(format!("svc-{index:02}"))).unwrap();
        }
        std::fs::write(checkout.path().join("README.md"), "files are not listed").unwrap();

        let reason = verify_project_directory(checkout.path(), "svc-99").unwrap_err();

        assert!(reason.contains("it contains svc-00, svc-01"), "{reason}");
        assert!(reason.contains("svc-19 and 25 more"), "{reason}");
        assert!(!reason.contains("svc-20"), "{reason}");
        assert!(!reason.contains("README"), "{reason}");
    }

    #[test]
    fn verify_project_directory_names_an_unfetched_submodule() {
        let checkout = nested_checkout();
        std::fs::write(
            checkout.path().join(".gitmodules"),
            "[submodule \"services\"]\n\tpath = services/api\n\turl = https://example.test/api.git\n",
        )
        .unwrap();
        // Provider archives leave no directory; clones leave an empty one.
        for create in [false, true] {
            if create {
                std::fs::create_dir_all(checkout.path().join("services/api")).unwrap();
            }
            let reason = verify_project_directory(checkout.path(), "services/api").unwrap_err();
            assert!(
                reason.contains("inside Git submodule 'services/api'"),
                "{reason}"
            );
        }
        // A sibling whose name merely starts with the submodule path is not in it.
        assert!(enclosing_submodule(checkout.path(), "services/api-v2").is_none());
        assert_eq!(
            enclosing_submodule(checkout.path(), "services/api/cmd").as_deref(),
            Some("services/api")
        );
    }

    #[cfg(unix)]
    #[test]
    fn verify_project_directory_refuses_a_link_out_of_the_checkout() {
        let checkout = nested_checkout();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), checkout.path().join("linked")).unwrap();
        let reason = verify_project_directory(checkout.path(), "linked").unwrap_err();
        assert!(reason.contains("leads outside the repository"), "{reason}");

        std::os::unix::fs::symlink(
            checkout.path().join("missing-target"),
            checkout.path().join("dangling"),
        )
        .unwrap();
        let reason = verify_project_directory(checkout.path(), "dangling").unwrap_err();
        assert!(reason.contains("is not a directory"), "{reason}");
    }

    /// The missing-directory explanation lists directory names into the
    /// deployment log; a link out of the checkout must not let a repository
    /// read the host's layout through it.
    #[cfg(unix)]
    #[test]
    fn a_missing_directory_behind_a_link_out_never_lists_the_link_target() {
        let checkout = nested_checkout();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("host-private-directory")).unwrap();
        std::os::unix::fs::symlink(outside.path(), checkout.path().join("apps")).unwrap();

        let reason = verify_project_directory(checkout.path(), "apps/api").unwrap_err();

        assert!(reason.contains("'apps' is a symbolic link"), "{reason}");
        assert!(reason.contains("leads outside the repository"), "{reason}");
        assert!(!reason.contains("host-private-directory"), "{reason}");
    }

    /// A link that stays inside the checkout is still followed, so the
    /// explanation keeps naming what the linked directory holds.
    #[cfg(unix)]
    #[test]
    fn a_missing_directory_behind_a_link_inside_is_still_explained() {
        let checkout = nested_checkout();
        std::os::unix::fs::symlink(
            checkout.path().join("examples/starters"),
            checkout.path().join("starters"),
        )
        .unwrap();

        let reason = verify_project_directory(checkout.path(), "starters/python").unwrap_err();

        assert!(reason.contains("'starters' has no 'python'"), "{reason}");
        assert!(reason.contains("go, node"), "{reason}");
    }
}
