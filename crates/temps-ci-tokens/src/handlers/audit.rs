// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::Serialize;
use temps_core::{AuditContext, AuditOperation, UtcDateTime};

use crate::services::deployment_token_service::DeploymentTokenUpdate;

#[derive(Debug, Clone, Serialize)]
pub struct DeploymentTokenRotatedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub token_id: i32,
    pub token_name: String,
}

/// A deployment token was created. Its secret is never recorded.
#[derive(Debug, Clone, Serialize)]
pub struct DeploymentTokenCreatedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub token_id: i32,
    pub token_name: String,
    /// `None`: the token applies to every environment of the project.
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub permissions: Option<Vec<String>>,
    /// `None`: the token does not expire.
    pub expires_at: Option<UtcDateTime>,
}

/// A value before and after an update.
#[derive(Debug, Clone, Serialize)]
pub struct Changed<T> {
    pub from: T,
    pub to: T,
}

impl<T: PartialEq> Changed<T> {
    fn between(from: T, to: T) -> Option<Self> {
        (from != to).then_some(Self { from, to })
    }
}

/// A deployment token was updated. Fields that kept their value are left out.
#[derive(Debug, Clone, Serialize)]
pub struct DeploymentTokenUpdatedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub token_id: i32,
    /// The token's name after the update.
    pub token_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<Changed<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_active: Option<Changed<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Changed<Option<Vec<String>>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Changed<Option<UtcDateTime>>>,
}

impl DeploymentTokenUpdatedAudit {
    /// `None` when the update left every field as it was.
    pub fn new(context: AuditContext, update: &DeploymentTokenUpdate) -> Option<Self> {
        let DeploymentTokenUpdate { previous, current } = update;
        let audit = Self {
            context,
            project_id: current.project_id,
            token_id: current.id,
            token_name: current.name.clone(),
            name: Changed::between(previous.name.clone(), current.name.clone()),
            is_active: Changed::between(previous.is_active, current.is_active),
            permissions: Changed::between(
                previous.permissions.clone(),
                current.permissions.clone(),
            ),
            expires_at: Changed::between(previous.expires_at, current.expires_at),
        };
        let changed = audit.name.is_some()
            || audit.is_active.is_some()
            || audit.permissions.is_some()
            || audit.expires_at.is_some();
        changed.then_some(audit)
    }
}

/// A deployment token was deleted, with what it gave access to.
#[derive(Debug, Clone, Serialize)]
pub struct DeploymentTokenDeletedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub token_id: i32,
    pub token_name: String,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub permissions: Option<Vec<String>>,
    pub was_active: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeploymentApiAccessChangedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub previous_mode: &'static str,
    pub mode: &'static str,
    pub features: Vec<&'static str>,
    /// Tokens running deployments hold that got the new permissions.
    pub updated_tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CiBuildAudit {
    pub context: AuditContext,
    pub action: String,
    pub build_id: Option<uuid::Uuid>,
}

macro_rules! impl_audit_operation {
    ($type:ty, $op:expr) => {
        impl AuditOperation for $type {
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

impl_audit_operation!(DeploymentTokenRotatedAudit, "DEPLOYMENT_TOKEN_ROTATED");
impl_audit_operation!(DeploymentTokenCreatedAudit, "DEPLOYMENT_TOKEN_CREATED");
impl_audit_operation!(DeploymentTokenUpdatedAudit, "DEPLOYMENT_TOKEN_UPDATED");
impl_audit_operation!(DeploymentTokenDeletedAudit, "DEPLOYMENT_TOKEN_DELETED");
impl_audit_operation!(
    DeploymentApiAccessChangedAudit,
    "DEPLOYMENT_API_ACCESS_CHANGED"
);

impl AuditOperation for CiBuildAudit {
    fn operation_type(&self) -> String {
        "CI_BUILD_DISPATCH".into()
    }
    fn user_id(&self) -> Option<i32> {
        (self.context.user_id > 0).then_some(self.context.user_id)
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
