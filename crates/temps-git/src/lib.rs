// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Git provider integrations and repository management

// Module removed for initial build
// Module removed for initial build
// Module removed for initial build

// Re-export removed
// Re-export removed
pub mod handlers;
pub mod plugin;
pub mod services;
pub mod sources;

// Re-export the plugin for easy access
pub use plugin::GitPlugin;

// Re-export commonly used types for external crates
pub use services::git_provider::{
    ArchiveProgress, ArchiveProgressSender, ARCHIVE_PROGRESS_CHANNEL_CAPACITY,
};
pub use services::git_provider_manager::{
    recheck_connection_access, sources_of_git, sources_of_git_deployment, ConnectionAccess,
    ConnectionAccessError, ConnectionCaller, GitProviderManager,
};
pub use services::git_provider_manager_trait::{
    GitProviderManagerError, GitProviderManagerTrait, PullRequest, RepositoryInfo,
    ScopedTokenGrant, ScopedTokenOp,
};
pub use services::pr_commenter::{
    CommentPhase, GitPrCommenter, PrCommenter, PrCommenterError, PreviewCommentContext,
};
pub use services::repository_directory::{MissingRepositoryDirectory, RepositoryDirectoryCheck};
pub use services::source_control::GitSourceControl;
