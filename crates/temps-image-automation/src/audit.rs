// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit events for image sources.
//!
//! A source decides what an environment deploys, with no push and no person
//! at the moment it happens. The configuration writes record who pointed the
//! environment at which image; the deployment event records what the
//! reconciler resolved. Its actor is the system user, like other actions
//! Temps takes on its own, and it names who configured the source.

use serde::Serialize;
pub use temps_core::AuditContext;
use temps_core::{AuditOperation, SYSTEM_USER_ID};

/// User agent recorded for deployments the reconciler queued.
pub const AUTOMATION_USER_AGENT: &str = "temps-image-automation";

macro_rules! impl_audit_operation {
    ($ty:ty, $op:literal) => {
        impl AuditOperation for $ty {
            fn operation_type(&self) -> String {
                $op.to_string()
            }

            fn user_id(&self) -> Option<i32> {
                Some(self.context.user_id)
            }

            fn ip_address(&self) -> Option<String> {
                self.context.ip_address.clone()
            }

            fn user_agent(&self) -> &str {
                &self.context.user_agent
            }

            fn serialize(&self) -> temps_core::AuditResult<String> {
                temps_core::serialize_audit_operation(self)
            }
        }
    };
}

/// What a source follows, as recorded in an audit entry.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ImageSourceSnapshot {
    pub image: String,
    pub policy: String,
    pub tag: Option<String>,
    pub semver_range: Option<String>,
    pub tag_pattern: Option<String>,
    pub interval_seconds: i32,
    pub paused: bool,
    /// `manual` or `rollback` while it is paused.
    pub pause_reason: Option<String>,
}

impl From<&temps_entities::environment_image_sources::Model> for ImageSourceSnapshot {
    fn from(source: &temps_entities::environment_image_sources::Model) -> Self {
        Self {
            image: format!("{}/{}", source.registry_host, source.repository),
            policy: source.policy.clone(),
            tag: source.tag.clone(),
            semver_range: source.semver_range.clone(),
            tag_pattern: source.tag_pattern.clone(),
            interval_seconds: source.interval_seconds,
            paused: source.paused,
            pause_reason: source.pause_reason.clone(),
        }
    }
}

/// An environment started following an image, or what it follows changed.
#[derive(Debug, Clone, Serialize)]
pub struct ImageSourceSavedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub source_id: i32,
    /// `None` when the source was created by this write.
    pub before: Option<ImageSourceSnapshot>,
    pub after: ImageSourceSnapshot,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageSourceDeletedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub source_id: i32,
    pub removed: ImageSourceSnapshot,
}

/// A person asked for a scan now, optionally forgetting the attempted digest.
#[derive(Debug, Clone, Serialize)]
pub struct ImageSourceSyncRequestedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub source_id: i32,
    pub redeploy: bool,
}

impl_audit_operation!(ImageSourceSavedAudit, "IMAGE_SOURCE_SAVED");
impl_audit_operation!(ImageSourceDeletedAudit, "IMAGE_SOURCE_DELETED");
impl_audit_operation!(ImageSourceSyncRequestedAudit, "IMAGE_SOURCE_SYNC_REQUESTED");

/// The reconciler queued a deployment, as the system user: `configured_by` is
/// who pointed the environment at this image, not who deployed it.
#[derive(Debug, Clone, Serialize)]
pub struct ImageAutomationDeploymentRequestedAudit {
    pub project_id: i32,
    pub environment_id: i32,
    pub source_id: i32,
    pub image: String,
    pub tag: String,
    pub digest: String,
    pub previous_digest: Option<String>,
    pub configured_by: Option<i32>,
}

impl AuditOperation for ImageAutomationDeploymentRequestedAudit {
    fn operation_type(&self) -> String {
        "IMAGE_AUTOMATION_DEPLOYMENT_REQUESTED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(SYSTEM_USER_ID)
    }

    fn ip_address(&self) -> Option<String> {
        None
    }

    fn user_agent(&self) -> &str {
        AUTOMATION_USER_AGENT
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_automated_deployment_is_the_system_users() {
        let audit = ImageAutomationDeploymentRequestedAudit {
            project_id: 1,
            environment_id: 2,
            source_id: 3,
            image: "ghcr.io/org/app".to_string(),
            tag: "v1.2.3".to_string(),
            digest: "sha256:new".to_string(),
            previous_digest: Some("sha256:old".to_string()),
            configured_by: Some(7),
        };

        assert_eq!(audit.user_id(), Some(0));
        assert_eq!(audit.ip_address(), None);
        assert_eq!(audit.user_agent(), "temps-image-automation");
        assert_eq!(
            audit.operation_type(),
            "IMAGE_AUTOMATION_DEPLOYMENT_REQUESTED"
        );
        let body = AuditOperation::serialize(&audit).expect("serializes");
        assert!(
            body.contains("sha256:old") && body.contains("sha256:new"),
            "{body}"
        );
        assert!(body.contains(r#""configured_by":7"#), "{body}");
    }
}
