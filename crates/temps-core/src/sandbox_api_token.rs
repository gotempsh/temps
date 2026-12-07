// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Temps API token a project-attached workspace sandbox gets as
//! `TEMPS_API_TOKEN`, so an app reaches the AI gateway and the project's
//! other token-scoped APIs while it is built, as it does once deployed.
//!
//! A seam in `temps-core` so the sandbox crate mints the token without
//! depending on the crate that owns deployment tokens. The token is a
//! deployment token of the workspace's own: it is labelled with the
//! sandbox, never reused for a deployment, and revoked when the sandbox is
//! destroyed.

use async_trait::async_trait;
use thiserror::Error;

/// Whose token to mint: one sandbox, attached to a project (and, when the
/// project has one, the environment its runtime variables come from).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxApiTokenScope {
    /// `sandboxes.id`, the row the token is revoked with.
    pub sandbox_id: i32,
    /// `sandboxes.public_id`, which labels the token in the project's list.
    pub sandbox_public_id: String,
    pub project_id: i32,
    /// `None` when the project has no environment yet: the token then
    /// covers the project, as a project-wide deployment token does.
    pub environment_id: Option<i32>,
    /// The user creating the sandbox, recorded as the token's creator.
    pub created_by: Option<i32>,
    /// The deployment-token permissions to grant, as stored (`"*"`,
    /// `"ai_gateway:execute"`, ...): a deployed container's full access
    /// when the creator could grant it, else the part the creator could.
    /// Never more than the creator holds.
    pub permissions: Vec<String>,
}

/// A minted token. `token` is a secret: never log, persist or return it
/// anywhere but the sandbox's own environment.
pub struct IssuedSandboxApiToken {
    /// `deployment_tokens.id`, safe to record.
    pub token_id: i32,
    pub token: String,
}

impl std::fmt::Debug for IssuedSandboxApiToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedSandboxApiToken")
            .field("token_id", &self.token_id)
            .field("token", &"***")
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum SandboxApiTokenError {
    /// The project, or the environment within it, does not accept a token:
    /// deleted, or the environment belongs to another project.
    #[error(
        "cannot mint a Temps API token for sandbox {sandbox_public_id} on project {project_id} \
         (environment {environment_id:?}): {reason}"
    )]
    InvalidScope {
        sandbox_public_id: String,
        project_id: i32,
        environment_id: Option<i32>,
        reason: String,
    },
    /// The token could not be stored or encrypted.
    #[error("failed to mint a Temps API token for sandbox {sandbox_public_id}: {reason}")]
    Failed {
        sandbox_public_id: String,
        reason: String,
    },
}

/// Mints the Temps API token of a project-attached workspace sandbox.
#[async_trait]
pub trait SandboxApiTokenIssuer: Send + Sync {
    /// A new token for the sandbox in `scope`, with `scope.permissions`. It
    /// never expires on its own; it is revoked when the sandbox's row is
    /// marked destroyed, and none is minted for a sandbox already destroyed.
    async fn issue_for_sandbox(
        &self,
        scope: &SandboxApiTokenScope,
    ) -> Result<IssuedSandboxApiToken, SandboxApiTokenError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_issued_token_never_prints_its_value() {
        let issued = IssuedSandboxApiToken {
            token_id: 7,
            token: "dt_secretvalue".to_string(),
        };
        let printed = format!("{issued:?}");
        assert!(printed.contains("token_id: 7"), "{printed}");
        assert!(!printed.contains("dt_secretvalue"), "{printed}");
    }
}
