// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deployment Tokens Entity
//!
//! Deployment tokens provide API access credentials that are automatically
//! injected into deployments as TEMPS_API_TOKEN environment variable.
//! This allows deployed applications to access Temps APIs for:
//! - Enriching visitor data
//! - Sending emails
//! - Other platform features

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "deployment_tokens")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub project_id: i32,
    /// Optional environment ID - if set, token is specific to that environment
    /// If null, token applies to all environments in the project
    pub environment_id: Option<i32>,
    /// Optional deployment ID - if set, token was created for a specific deployment
    /// Used by OTel and other services to associate data with a deployment
    pub deployment_id: Option<i32>,
    pub name: String,
    #[serde(skip_serializing)]
    pub token_hash: String,
    /// First 8 characters for identification in UI
    pub token_prefix: String,
    /// Encrypted token value for retrieval during deployments
    /// Encrypted with platform's encryption key, can be decrypted to get the original token
    #[serde(skip_serializing)]
    pub encrypted_token: Option<String>,
    /// JSON array of permission strings (e.g., ["visitors:enrich", "emails:send"])
    pub permissions: Option<Json>,
    pub is_active: bool,
    pub expires_at: Option<DBDateTime>,
    pub last_used_at: Option<DBDateTime>,
    /// When the secret was last rotated. `NULL` for a token never rotated:
    /// its secret is as old as the token. Rotation clears `last_used_at`, so
    /// this is what a token not used since counts from.
    pub rotated_at: Option<DBDateTime>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
    /// User who created this token
    pub created_by: Option<i32>,
    /// The sandbox this token was minted for (a project-attached workspace's
    /// `TEMPS_API_TOKEN`). Such a token is never reused for a deployment, and
    /// is revoked when the sandbox is destroyed. `NULL` for every other token.
    pub sandbox_id: Option<i32>,
    /// Whether this is the token the deploy pipeline minted and injects into
    /// deployments as `TEMPS_API_TOKEN`. The pipeline reuses only such a
    /// token and respects its state: once revoked or expired it injects
    /// nothing rather than minting a replacement. Defaults to `false`.
    pub auto_injected: bool,
    /// Set on a token Temps mints for one purpose and manages itself:
    /// [`MANAGED_TELEMETRY`], the credential of a deployment's OTLP exporter,
    /// [`MANAGED_TELEMETRY_REPLACED`] or [`MANAGED_API_REPLACED`]. `NULL` for
    /// every other token.
    pub managed_purpose: Option<String>,
}

/// `managed_purpose` of the token a deployment's OTLP exporter authenticates
/// with. It can only send telemetry, and is never injected as
/// `TEMPS_API_TOKEN`.
pub const MANAGED_TELEMETRY: &str = "telemetry";

/// `managed_purpose` of a telemetry token whose stored value no key reads any
/// more, so that another took its place. Running deployments still send with
/// it. It can only do that, like the one it was.
pub const MANAGED_TELEMETRY_REPLACED: &str = "telemetry_replaced";

/// `managed_purpose` of an injected token whose stored value no key reads any
/// more, so that another took its place. It is still the `TEMPS_API_TOKEN` of
/// running deployments, so it follows the project's choice of API access.
pub const MANAGED_API_REPLACED: &str = "api_replaced";

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "crate::projects::Entity",
        from = "Column::ProjectId",
        to = "crate::projects::Column::Id"
    )]
    Project,
    #[sea_orm(
        belongs_to = "crate::environments::Entity",
        from = "Column::EnvironmentId",
        to = "crate::environments::Column::Id"
    )]
    Environment,
    #[sea_orm(
        belongs_to = "crate::deployments::Entity",
        from = "Column::DeploymentId",
        to = "crate::deployments::Column::Id"
    )]
    Deployment,
    #[sea_orm(
        belongs_to = "crate::users::Entity",
        from = "Column::CreatedBy",
        to = "crate::users::Column::Id"
    )]
    CreatedByUser,
    #[sea_orm(
        belongs_to = "crate::sandboxes::Entity",
        from = "Column::SandboxId",
        to = "crate::sandboxes::Column::Id"
    )]
    Sandbox,
}

impl Related<crate::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl Related<crate::environments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Environment.def()
    }
}

impl Related<crate::deployments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Deployment.def()
    }
}

impl Related<crate::users::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::CreatedByUser.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();

        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }

        Ok(self)
    }
}

/// Deployment token permissions that can be granted to deployed applications
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentTokenPermission {
    /// Enrich visitor data with additional context
    VisitorsEnrich,
    /// Send emails through the Temps email service
    EmailsSend,
    /// Read analytics data
    AnalyticsRead,
    /// Log custom events
    EventsWrite,
    /// Read error tracking data
    ErrorsRead,
    /// Execute AI gateway requests (chat completions, embeddings)
    AiGatewayExecute,
    /// Read feature-flag snapshots for the token's environment
    FlagsRead,
    /// Read Blob storage data
    BlobRead,
    /// Write Blob storage data
    BlobWrite,
    /// Delete Blob storage data
    BlobDelete,
    /// Read KV store data
    KvRead,
    /// Write KV store data
    KvWrite,
    /// Delete KV store data
    KvDelete,
    /// Upload source maps and other release files
    SourceMapsWrite,
    /// Full access (all permissions)
    FullAccess,
}

impl DeploymentTokenPermission {
    /// Convert permission to string representation
    pub fn as_str(&self) -> &'static str {
        match self {
            DeploymentTokenPermission::VisitorsEnrich => "visitors:enrich",
            DeploymentTokenPermission::EmailsSend => "emails:send",
            DeploymentTokenPermission::AnalyticsRead => "analytics:read",
            DeploymentTokenPermission::EventsWrite => "events:write",
            DeploymentTokenPermission::ErrorsRead => "errors:read",
            DeploymentTokenPermission::AiGatewayExecute => "ai_gateway:execute",
            DeploymentTokenPermission::FlagsRead => "flags:read",
            DeploymentTokenPermission::BlobRead => "blob:read",
            DeploymentTokenPermission::BlobWrite => "blob:write",
            DeploymentTokenPermission::BlobDelete => "blob:delete",
            DeploymentTokenPermission::KvRead => "kv:read",
            DeploymentTokenPermission::KvWrite => "kv:write",
            DeploymentTokenPermission::KvDelete => "kv:delete",
            DeploymentTokenPermission::SourceMapsWrite => "source_maps:write",
            DeploymentTokenPermission::FullAccess => "*",
        }
    }

    /// Parse permission from string
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "visitors:enrich" => Some(DeploymentTokenPermission::VisitorsEnrich),
            "emails:send" => Some(DeploymentTokenPermission::EmailsSend),
            "analytics:read" => Some(DeploymentTokenPermission::AnalyticsRead),
            "events:write" => Some(DeploymentTokenPermission::EventsWrite),
            "errors:read" => Some(DeploymentTokenPermission::ErrorsRead),
            "ai_gateway:execute" => Some(DeploymentTokenPermission::AiGatewayExecute),
            "flags:read" => Some(DeploymentTokenPermission::FlagsRead),
            "blob:read" => Some(DeploymentTokenPermission::BlobRead),
            "blob:write" => Some(DeploymentTokenPermission::BlobWrite),
            "blob:delete" => Some(DeploymentTokenPermission::BlobDelete),
            "kv:read" => Some(DeploymentTokenPermission::KvRead),
            "kv:write" => Some(DeploymentTokenPermission::KvWrite),
            "kv:delete" => Some(DeploymentTokenPermission::KvDelete),
            "source_maps:write" => Some(DeploymentTokenPermission::SourceMapsWrite),
            "*" | "full_access" => Some(DeploymentTokenPermission::FullAccess),
            _ => None,
        }
    }

    /// Get all available permissions
    pub fn all() -> Vec<Self> {
        vec![
            DeploymentTokenPermission::VisitorsEnrich,
            DeploymentTokenPermission::EmailsSend,
            DeploymentTokenPermission::AnalyticsRead,
            DeploymentTokenPermission::EventsWrite,
            DeploymentTokenPermission::ErrorsRead,
            DeploymentTokenPermission::AiGatewayExecute,
            DeploymentTokenPermission::FlagsRead,
            DeploymentTokenPermission::BlobRead,
            DeploymentTokenPermission::BlobWrite,
            DeploymentTokenPermission::BlobDelete,
            DeploymentTokenPermission::KvRead,
            DeploymentTokenPermission::KvWrite,
            DeploymentTokenPermission::KvDelete,
            DeploymentTokenPermission::SourceMapsWrite,
            DeploymentTokenPermission::FullAccess,
        ]
    }

    /// Whether a token's stored permission list gives it this permission. A
    /// token without a list has none.
    pub fn is_granted_by(&self, stored: Option<&serde_json::Value>) -> bool {
        stored.and_then(|list| list.as_array()).is_some_and(|list| {
            list.iter()
                .filter_map(|name| name.as_str().and_then(Self::from_str))
                .any(|granted| granted.grants(self))
        })
    }

    /// Check if this permission grants access to another permission
    pub fn grants(&self, other: &DeploymentTokenPermission) -> bool {
        match self {
            DeploymentTokenPermission::FullAccess => true,
            _ => self == other,
        }
    }
}
