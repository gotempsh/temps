// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use temps_core::{AuditLogger, ProjectAccessChecker};
use utoipa::ToSchema;

use crate::services::{ImagePolicyService, StoredImagePolicy};

pub struct ImagePolicyAppState {
    pub policy_service: Arc<ImagePolicyService>,
    pub audit_service: Arc<dyn AuditLogger>,
    /// Present only when a plugin restricts who sees which project.
    pub project_access_checker: Option<Arc<dyn ProjectAccessChecker>>,
}

/// Which images the whole server accepts.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ServerImagePolicyResponse {
    /// Refuse to deploy an image that is not pinned by `sha256` digest, in
    /// every environment. Off until an administrator turns it on.
    pub require_digest: bool,
    /// Send it back as `expected_revision` to change the policy. `0` while
    /// nobody has set one.
    pub revision: i32,
    /// When the policy was last changed (ISO 8601); absent while nobody has.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "2026-01-15T12:30:00Z")]
    pub updated_at: Option<String>,
}

impl From<StoredImagePolicy> for ServerImagePolicyResponse {
    fn from(policy: StoredImagePolicy) -> Self {
        Self {
            require_digest: policy.require_digest,
            revision: policy.revision,
            updated_at: policy.updated_at.map(timestamp),
        }
    }
}

/// Which images one environment accepts.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EnvironmentImagePolicyResponse {
    /// This environment's own setting.
    pub require_digest: bool,
    /// The server's setting. While it is `true`, this environment cannot
    /// lift the rule.
    pub server_require_digest: bool,
    /// What applies to a deployment: either of the two.
    pub effective_require_digest: bool,
    /// Send it back as `expected_revision` to change the policy. `0` while
    /// nobody has set one for this environment.
    pub revision: i32,
    /// When this environment's policy was last changed (ISO 8601); absent
    /// while nobody has.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "2026-01-15T12:30:00Z")]
    pub updated_at: Option<String>,
}

impl EnvironmentImagePolicyResponse {
    pub(super) fn new(environment: StoredImagePolicy, server: &StoredImagePolicy) -> Self {
        Self {
            require_digest: environment.require_digest,
            server_require_digest: server.require_digest,
            effective_require_digest: environment.require_digest || server.require_digest,
            revision: environment.revision,
            updated_at: environment.updated_at.map(timestamp),
        }
    }
}

/// A new image policy for the server or for one environment.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct UpdateImagePolicyRequest {
    /// Refuse to deploy an image that is not pinned by `sha256` digest.
    pub require_digest: bool,
    /// The `revision` last read. A change based on an older one is refused
    /// with 409.
    pub expected_revision: i32,
}

fn timestamp(at: temps_core::DBDateTime) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
