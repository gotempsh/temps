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
use sea_orm::{
    ActiveValue::Set, ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement,
};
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
    /// nothing rather than minting a replacement.
    ///
    /// `NULL` when a release that does not know this column wrote the row:
    /// nobody has decided yet. [`settle_injected_tokens`] decides, before
    /// anything reads the mark. This release always writes it: a token
    /// inserted without a value gets `false`.
    pub auto_injected: Option<bool>,
}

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
            // `NULL` says an older release wrote the row; see the field.
            if self.auto_injected.is_not_set() {
                self.auto_injected = Set(Some(false));
            }
        } else {
            self.updated_at = Set(now);
        }

        Ok(self)
    }
}

/// Rows of `deployment_tokens` that the deploy pipeline of an older release
/// minted and nobody has settled yet.
///
/// Such a token has no creator and no sandbox and starts with `dt_`. One bound
/// to an environment is the pipeline's whatever its name, expiry, permissions
/// or state: every other creator-less kind is project-wide (an agent workflow
/// run's `workflow-run-*` and, in older releases, a workspace session's
/// `workspace-session-*`) or is not a `dt_` token (a CI build's carries the
/// `tbr_` prefix), and a token created through the API records who created it.
/// An environment and a creator cannot be edited, so renaming the token,
/// giving it an expiry or narrowing it does not hide it.
///
/// A project-wide token carries no such marker, so one is recognised by the
/// name the pipeline gave it, whatever its state, or, renamed, by still being
/// permanent and not having one of the names above.
const UNSETTLED_PIPELINE_TOKEN: &str = "\
    auto_injected IS NULL AND created_by IS NULL AND sandbox_id IS NULL \
    AND left(token_prefix, 3) = 'dt_' \
    AND (environment_id IS NOT NULL \
         OR name LIKE 'Auto-generated project token%' \
         OR name LIKE 'Auto-generated for environment %' \
         OR (expires_at IS NULL \
             AND name NOT LIKE 'workflow-run-%' \
             AND name NOT LIKE 'workspace-session-%' \
             AND name NOT LIKE 'ci-build-%'))";

/// Serialize every decision about which token a project's deployments get,
/// until `txn` ends: settling older rows, and minting a new injected token.
/// Two deployments that both find none then mint one between them, also while
/// the unique index allowing one per scope is still being built.
async fn lock_injected_tokens(txn: &DatabaseTransaction, project_id: i32) -> Result<(), DbErr> {
    txn.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT pg_advisory_xact_lock(hashtext('temps:injected_deployment_token'), $1)",
        [project_id.into()],
    ))
    .await?;
    Ok(())
}

/// Whether [`settle_injected_tokens`] has anything to decide for the project.
/// One read through the `project_id` index, so callers can ask every time.
pub async fn has_unsettled_injected_tokens<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
) -> Result<bool, DbErr> {
    Ok(db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "SELECT 1 AS unsettled FROM deployment_tokens \
                 WHERE project_id = $1 AND {UNSETTLED_PIPELINE_TOKEN} LIMIT 1"
            ),
            [project_id.into()],
        ))
        .await?
        .is_some())
}

/// The next `limit` projects after `after`, by id, that
/// [`settle_injected_tokens`] has something to decide for.
pub async fn projects_with_unsettled_injected_tokens<C: ConnectionTrait>(
    db: &C,
    after: i32,
    limit: i64,
) -> Result<Vec<i32>, DbErr> {
    db.query_all(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        format!(
            "SELECT DISTINCT project_id FROM deployment_tokens \
             WHERE project_id > $1 AND {UNSETTLED_PIPELINE_TOKEN} \
             ORDER BY project_id LIMIT $2"
        ),
        [after.into(), limit.into()],
    ))
    .await?
    .iter()
    .map(|row| row.try_get("", "project_id"))
    .collect()
}

/// Decide, for the tokens an older release's deploy pipeline minted in this
/// project, which one each scope (an environment, or the whole project) gets
/// injected: the newest, unless the scope already has its injected token. The
/// rest become ordinary tokens. Returns how many rows were decided.
///
/// Older releases minted a replacement only when the previous token had become
/// unusable, so the newest is the one deployments were using. Marking only
/// that one lets deleting it mint a new token instead of picking up an older
/// row, and one minted by an older release next to a token its owner has
/// revoked here does not take the revoked one's place.
///
/// Holds the project's lock until `txn` ends, so a caller that then finds no
/// injected token can mint one: nobody else is doing the same. Rows already
/// decided are never changed, so it is safe to repeat.
pub async fn settle_injected_tokens(
    txn: &DatabaseTransaction,
    project_id: i32,
) -> Result<u64, DbErr> {
    lock_injected_tokens(txn, project_id).await?;
    // `DISTINCT ON` treats NULL environment ids as one group, so the
    // project-wide scope gets its one newest token like each environment.
    let settled = txn
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "WITH unsettled AS ( \
                   SELECT id, environment_id, created_at FROM deployment_tokens \
                   WHERE project_id = $1 AND {UNSETTLED_PIPELINE_TOKEN} \
                 ), newest AS ( \
                   SELECT DISTINCT ON (environment_id) id, environment_id FROM unsettled \
                   ORDER BY environment_id, created_at DESC, id DESC \
                 ) \
                 UPDATE deployment_tokens AS token \
                 SET auto_injected = EXISTS ( \
                       SELECT 1 FROM newest WHERE newest.id = token.id \
                     ) AND NOT EXISTS ( \
                       SELECT 1 FROM deployment_tokens AS current \
                       WHERE current.project_id = $1 AND current.auto_injected \
                         AND current.environment_id IS NOT DISTINCT FROM token.environment_id \
                     ) \
                 FROM unsettled \
                 WHERE token.id = unsettled.id AND token.auto_injected IS NULL"
            ),
            [project_id.into()],
        ))
        .await?;
    Ok(settled.rows_affected())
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
            DeploymentTokenPermission::FullAccess,
        ]
    }

    /// Check if this permission grants access to another permission
    pub fn grants(&self, other: &DeploymentTokenPermission) -> bool {
        match self {
            DeploymentTokenPermission::FullAccess => true,
            _ => self == other,
        }
    }
}
