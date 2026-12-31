// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deployment Token Service
//!
//! Manages deployment tokens that provide API access credentials
//! for deployed applications via TEMPS_API_URL and TEMPS_API_TOKEN
//! environment variables.

use axum::http::StatusCode;
use chrono::Utc;
use rand::RngExt;
use sea_orm::sea_query::{LockType, NullOrdering};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, Order, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, Set, TransactionTrait,
};
use std::sync::Arc;
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_core::EncryptionService;
use temps_core::UtcDateTime;
use temps_core::{
    CredentialLimits, CredentialLimitsError, CredentialLimitsProvider, CredentialLimitsSlot,
};
use temps_database::DbConnection;
use temps_entities::deployment_tokens::{
    ActiveModel as DeploymentTokenActiveModel, DeploymentTokenPermission,
    Entity as DeploymentTokenEntity, Model as DeploymentTokenModel,
};
use temps_entities::project_deployment_api_access::DeploymentApiAccess;
use thiserror::Error;
use tracing::warn;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

mod api_access;

pub use api_access::{
    DeploymentApiAccessChange, DeploymentApiAccessResponse, DeploymentApiFeatureInfo,
};

// Response DTOs

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct DeploymentTokenResponse {
    pub id: i32,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub name: String,
    pub token_prefix: String,
    pub permissions: Option<Vec<String>>,
    pub is_active: bool,
    #[schema(value_type = Option<String>, format = "date-time", example = "2030-12-31T23:59:59Z")]
    pub expires_at: Option<UtcDateTime>,
    #[schema(value_type = Option<String>, format = "date-time", example = "2024-01-01T00:00:00Z")]
    pub last_used_at: Option<UtcDateTime>,
    #[schema(value_type = String, format = "date-time", example = "2024-01-01T00:00:00Z")]
    pub created_at: UtcDateTime,
    pub created_by: Option<i32>,
    /// Whether this is the token Temps minted and injects into this
    /// project's deployments as `TEMPS_API_TOKEN`. Its state is respected on
    /// every deploy:
    /// narrowed permissions are kept, and while it is deactivated or expired
    /// Temps injects no token in its place (a `TEMPS_API_TOKEN` the project set
    /// itself is left as it is). An environment's own injected token is used
    /// before a project-wide one, so withholding or deleting the project-wide
    /// one does not affect an environment that has its own. When a deploy finds
    /// neither (the environment's was deleted and there is no project-wide
    /// one, or the project-wide one was deleted and the environment has none
    /// of its own), it mints a new token for the environment, with what the
    /// project's deployments may do. At most one token per project and
    /// environment (or project-wide) carries it.
    pub auto_injected: bool,
    /// `telemetry` for the token Temps minted for the environment's OTLP
    /// exporter: it can only send telemetry. Deactivated or expired, the
    /// exporter gets no token; deleted, the next deploy mints a new one.
    /// `telemetry_replaced` for one Temps could not read any more: it still
    /// works for the deployments that have it, and can only send telemetry too.
    /// `api_replaced` for an injected token that was replaced for that reason:
    /// it follows the project's access to the Temps API like the new one.
    /// `null` for every other token.
    pub managed_purpose: Option<String>,
    /// Temps should inject this active, unexpired token into deployments, but
    /// cannot read its stored value: it was stored with another encryption key
    /// than this server's. The token itself still works for whoever has it. A
    /// deploy that would inject it replaces it with a new one once Temps knows
    /// that no other key reads it. Until then such a deploy gets no
    /// `TEMPS_API_TOKEN` from Temps; one of an environment that has its own
    /// injected token gets that one as before. Always false for a token that is
    /// inactive or has expired: no deploy injects or replaces it. Set in the
    /// list of tokens only.
    #[serde(default)]
    pub unreadable: bool,
    /// Somebody made this token, it works, and it was not used for the
    /// `unused_warning_days` of `GET /api-keys/limits`. One never used
    /// counts from when its secret was made: its last rotation, else its
    /// creation. Set in the list of tokens only.
    #[serde(default)]
    pub unused: bool,
}

impl DeploymentTokenResponse {
    /// The response of a listed token, with what `limits` point out about it
    /// at `now`. `None` when the limits could not be read: nothing is
    /// pointed out then.
    fn listed(
        model: DeploymentTokenModel,
        limits: Option<&CredentialLimits>,
        now: UtcDateTime,
        encryption: &EncryptionService,
    ) -> Self {
        let works = model.is_active && model.expires_at.is_none_or(|at| at > now);
        // Only the injected one is ever read again, and only while it works.
        let unreadable = works
            && model.auto_injected
            && model
                .encrypted_token
                .as_deref()
                .is_some_and(|stored| encryption.decrypt_string(stored).is_err());
        let unused = limits.is_some_and(|limits| {
            let since = model
                .last_used_at
                .or(model.rotated_at)
                .unwrap_or(model.created_at);
            works && limits_cover(&model) && limits.is_unused_at(since, now)
        });
        Self {
            unused,
            unreadable,
            ..Self::from(model)
        }
    }
}

impl From<DeploymentTokenModel> for DeploymentTokenResponse {
    fn from(model: DeploymentTokenModel) -> Self {
        Self {
            id: model.id,
            project_id: model.project_id,
            environment_id: model.environment_id,
            deployment_id: model.deployment_id,
            name: model.name,
            token_prefix: model.token_prefix,
            permissions: model
                .permissions
                .and_then(|p| serde_json::from_value(p).ok()),
            is_active: model.is_active,
            expires_at: model.expires_at,
            last_used_at: model.last_used_at,
            created_at: model.created_at,
            created_by: model.created_by,
            auto_injected: model.auto_injected,
            unreadable: false,
            unused: false,
            managed_purpose: model.managed_purpose,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateDeploymentTokenResponse {
    pub id: i32,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub name: String,
    pub token_prefix: String,
    pub permissions: Option<Vec<String>>,
    /// The full token value - only returned on creation
    pub token: String,
    #[schema(value_type = Option<String>, format = "date-time", example = "2030-12-31T23:59:59Z")]
    pub expires_at: Option<UtcDateTime>,
    #[schema(value_type = String, format = "date-time", example = "2024-01-01T00:00:00Z")]
    pub created_at: UtcDateTime,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct DeploymentTokenListResponse {
    pub tokens: Vec<DeploymentTokenResponse>,
    pub total: u64,
}

/// A token before and after an update, so the caller can tell what changed.
#[derive(Debug)]
pub struct DeploymentTokenUpdate {
    pub previous: DeploymentTokenResponse,
    pub current: DeploymentTokenResponse,
}

// Request DTOs

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateDeploymentTokenRequest {
    /// Up to 255 characters, unique within the project. Surrounding
    /// whitespace is trimmed; a blank name is refused.
    pub name: String,
    /// Optional environment of this project - if not set, token applies to
    /// all environments. An environment of another project is refused.
    pub environment_id: Option<i32>,
    /// Optional deployment of this project (and of `environment_id`, when
    /// set) - if set, token is scoped to a specific deployment.
    pub deployment_id: Option<i32>,
    /// List of permissions (e.g., ["visitors:enrich", "emails:send"]).
    /// If not provided, defaults to full access (`["*"]`). An empty list is
    /// refused: the token could do nothing.
    #[schema(example = json!(["visitors:enrich", "emails:send"]))]
    pub permissions: Option<Vec<String>>,
    /// When the token stops working. Must be in the future; leave it out for
    /// a token that does not expire.
    #[schema(value_type = Option<String>, format = "date-time", example = "2030-12-31T23:59:59Z")]
    pub expires_at: Option<UtcDateTime>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct UpdateDeploymentTokenRequest {
    /// New name. Leave it out to keep the current one.
    pub name: Option<String>,
    pub is_active: Option<bool>,
    /// Replaces the token's permissions. Leave it out to keep them; an empty
    /// list is refused.
    #[schema(example = json!(["visitors:enrich", "emails:send"]))]
    pub permissions: Option<Vec<String>>,
    /// A future time sets a new expiry, `null` removes it (the token no
    /// longer expires), and leaving the field out, or sending the current
    /// expiry back unchanged (even one that has passed), keeps it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "explicit_null"
    )]
    #[schema(value_type = Option<String>, format = "date-time", example = "2030-12-31T23:59:59Z")]
    pub expires_at: Option<Option<UtcDateTime>>,
}

impl UpdateDeploymentTokenRequest {
    /// Whether the change lets `token` do more, or work for longer, than it
    /// does as stored. Sending back what is stored does not, and neither does
    /// taking permissions away, an earlier expiry, a new name or turning it
    /// off.
    fn widens(&self, token: &DeploymentTokenModel) -> bool {
        let turned_on = self.is_active == Some(true) && !token.is_active;
        turned_on
            || self
                .expires_at
                .is_some_and(|expires_at| extends_life(token.expires_at, expires_at))
            || self
                .permissions
                .as_deref()
                .is_some_and(|requested| adds_permission(token, requested))
    }
}

/// Whether a token that ends at `stored` would work for longer with
/// `requested`. `None` never ends.
fn extends_life(stored: Option<UtcDateTime>, requested: Option<UtcDateTime>) -> bool {
    match (stored, requested) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(stored), Some(requested)) => requested > stored,
    }
}

/// Whether `requested` has a permission `token` does not. Stored permissions
/// are read as a request made with the token reads them: none stored, or
/// none that can be read, allow nothing.
fn adds_permission(token: &DeploymentTokenModel, requested: &[String]) -> bool {
    let stored: Vec<DeploymentTokenPermission> = token
        .permissions
        .clone()
        .and_then(|stored| serde_json::from_value::<Vec<String>>(stored).ok())
        .unwrap_or_default()
        .iter()
        .filter_map(|name| DeploymentTokenPermission::from_str(name))
        .collect();
    !stored.contains(&DeploymentTokenPermission::FullAccess)
        && requested
            .iter()
            .filter_map(|name| DeploymentTokenPermission::from_str(name))
            .any(|permission| !stored.contains(&permission))
}

/// `Some(None)` for an explicit `null`, `None` when the field is absent.
fn explicit_null<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Longest accepted token name, in characters.
pub const TOKEN_NAME_MAX_CHARS: usize = 255;

#[derive(Error, Debug)]
pub enum DeploymentTokenServiceError {
    #[error("Database error: {0}")]
    DatabaseError(#[from] sea_orm::DbErr),

    #[error("Not found: {0}")]
    NotFound(String),

    #[error("Validation error: {0}")]
    ValidationError(String),

    #[error("Unauthorized: {0}")]
    Unauthorized(String),

    #[error("Conflict: {0}")]
    Conflict(String),

    #[error("Internal server error: {0}")]
    InternalServerError(String),

    #[error("the deployment token of project {project_id} was not stored: {source}")]
    NotStored {
        project_id: i32,
        source: temps_core::EncryptionError,
    },

    #[error("Project {project_id} not found")]
    ProjectNotFound { project_id: i32 },

    #[error(
        "deployment token {token_id} of project {project_id} was not changed: the change lets \
         it do more or work for longer, which has to be approved first"
    )]
    WideningNotApproved { project_id: i32, token_id: i32 },

    #[error(
        "Environment {environment_id} was not found in project {project_id}; a deployment \
         token can only be scoped to an environment of its own project"
    )]
    EnvironmentNotInProject {
        project_id: i32,
        environment_id: i32,
    },

    #[error(
        "Deployment {deployment_id} was not found in project {project_id}; a deployment \
         token can only be scoped to a deployment of its own project"
    )]
    DeploymentNotInProject { project_id: i32, deployment_id: i32 },

    #[error(
        "Deployment {deployment_id} belongs to environment {deployment_environment_id}, not \
         to the requested environment {environment_id}"
    )]
    DeploymentNotInEnvironment {
        deployment_id: i32,
        environment_id: i32,
        deployment_environment_id: i32,
    },

    #[error("Deployment token name for project {project_id} is invalid: {reason}")]
    InvalidName { project_id: i32, reason: String },

    #[error(
        "expires_at {expires_at} is in the past; use a future time, or leave expires_at out \
         for a token that does not expire"
    )]
    ExpiryInPast { expires_at: UtcDateTime },

    #[error(
        "deployment token '{name}' of project {project_id} needs an expires_at: this server \
         requires every token to expire"
    )]
    ExpiryRequired { project_id: i32, name: String },

    #[error(
        "deployment token '{name}' of project {project_id} must expire within {max_days} days \
         of its creation ({} at the latest), the longest this server allows",
        latest.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    )]
    LifetimeTooLong {
        project_id: i32,
        name: String,
        max_days: u32,
        latest: UtcDateTime,
    },

    #[error(transparent)]
    Limits(#[from] CredentialLimitsError),

    #[error(
        "permissions for a deployment token of project {project_id} is empty, so the token \
         could do nothing; list at least one permission, or leave permissions out for full access"
    )]
    EmptyPermissions { project_id: i32 },

    /// A workspace's token is minted only while its sandbox exists and is
    /// not destroyed: a destroyed sandbox's tokens are revoked, and one
    /// minted afterwards would outlive it.
    #[error(
        "sandbox {sandbox_public_id} (id {sandbox_id}) is {}, so it gets no Temps API token",
        status.as_deref().unwrap_or("gone")
    )]
    SandboxNotIssuable {
        sandbox_id: i32,
        sandbox_public_id: String,
        status: Option<String>,
    },

    #[error(
        "No feature was chosen for project {project_id}; list the features its applications \
         use, or choose 'none' to give them no API token"
    )]
    NoApiFeatureChosen { project_id: i32 },

    #[error(
        "Features were listed for project {project_id} with API access '{mode}'; they apply only \
         to 'features'"
    )]
    ApiFeaturesWithoutFeatureAccess { project_id: i32, mode: &'static str },

    #[error(
        "Token {token_id} of project {project_id} carries its telemetry and can only send that; \
         create another token for other permissions"
    )]
    ManagedTokenPermissions { project_id: i32, token_id: i32 },

    #[error(
        "Token {token_id} is the TEMPS_API_TOKEN of project {project_id}'s deployments, and the \
         project does not allow its apps '{permission}'; allow it under {setting}, or create \
         another token"
    )]
    BeyondApiAccess {
        project_id: i32,
        token_id: i32,
        permission: &'static str,
        setting: &'static str,
    },
}

/// Whether nothing was encrypted because the encryption key does not fit.
fn refused_by_key(error: &temps_core::EncryptionError) -> bool {
    matches!(
        error,
        temps_core::EncryptionError::KeyDoesNotFit
            | temps_core::EncryptionError::AnotherKeyIsOnRecord
    )
}

impl DeploymentTokenServiceError {
    /// Whether no token was made because this server's encryption key does not
    /// fit the installation.
    pub fn is_refused_by_key(&self) -> bool {
        matches!(self, Self::NotStored { source, .. } if refused_by_key(source))
    }

    pub fn to_problem(&self) -> Problem {
        match self {
            DeploymentTokenServiceError::DatabaseError(e) => {
                ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .type_("https://temps.sh/probs/database-error")
                    .title("Database Error")
                    .detail(format!("A database error occurred: {}", e))
                    .value("error_code", "DATABASE_ERROR")
                    .build()
            }
            DeploymentTokenServiceError::NotFound(msg) => ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/deployment-token-not-found")
                .title("Deployment Token Not Found")
                .detail(msg.clone())
                .value("error_code", "DEPLOYMENT_TOKEN_NOT_FOUND")
                .build(),
            DeploymentTokenServiceError::ValidationError(msg) => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .type_("https://temps.sh/probs/validation-error")
                    .title("Validation Error")
                    .detail(msg.clone())
                    .value("error_code", "VALIDATION_ERROR")
                    .build()
            }
            DeploymentTokenServiceError::Unauthorized(msg) => {
                ErrorBuilder::new(StatusCode::UNAUTHORIZED)
                    .type_("https://temps.sh/probs/unauthorized")
                    .title("Unauthorized")
                    .detail(msg.clone())
                    .value("error_code", "UNAUTHORIZED")
                    .build()
            }
            DeploymentTokenServiceError::Conflict(msg) => ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/conflict")
                .title("Conflict")
                .detail(msg.clone())
                .value("error_code", "CONFLICT")
                .build(),
            DeploymentTokenServiceError::InternalServerError(msg) => {
                ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .type_("https://temps.sh/probs/internal-server-error")
                    .title("Internal Server Error")
                    .detail(msg.clone())
                    .value("error_code", "INTERNAL_SERVER_ERROR")
                    .build()
            }
            DeploymentTokenServiceError::NotStored { source, .. } => {
                let (status, title) = if refused_by_key(source) {
                    (StatusCode::CONFLICT, "Encryption Key Does Not Fit")
                } else {
                    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
                };
                ErrorBuilder::new(status)
                    .type_("https://temps.sh/probs/deployment-token-not-stored")
                    .title(title)
                    .detail(self.to_string())
                    .value("error_code", "DEPLOYMENT_TOKEN_NOT_STORED")
                    .build()
            }
            DeploymentTokenServiceError::ProjectNotFound { .. } => {
                ErrorBuilder::new(StatusCode::NOT_FOUND)
                    .type_("https://temps.sh/probs/project-not-found")
                    .title("Project Not Found")
                    .detail(self.to_string())
                    .value("error_code", "PROJECT_NOT_FOUND")
                    .build()
            }
            DeploymentTokenServiceError::WideningNotApproved { .. } => {
                ErrorBuilder::new(StatusCode::PRECONDITION_REQUIRED)
                    .type_("https://temps.sh/probs/deployment-token-widening-not-approved")
                    .title("Change Not Approved")
                    .detail(self.to_string())
                    .value("error_code", "DEPLOYMENT_TOKEN_WIDENING_NOT_APPROVED")
                    .build()
            }
            DeploymentTokenServiceError::EnvironmentNotInProject { .. } => {
                ErrorBuilder::new(StatusCode::NOT_FOUND)
                    .type_("https://temps.sh/probs/environment-not-found")
                    .title("Environment Not Found")
                    .detail(self.to_string())
                    .value("error_code", "ENVIRONMENT_NOT_FOUND")
                    .build()
            }
            DeploymentTokenServiceError::DeploymentNotInProject { .. } => {
                ErrorBuilder::new(StatusCode::NOT_FOUND)
                    .type_("https://temps.sh/probs/deployment-not-found")
                    .title("Deployment Not Found")
                    .detail(self.to_string())
                    .value("error_code", "DEPLOYMENT_NOT_FOUND")
                    .build()
            }
            DeploymentTokenServiceError::SandboxNotIssuable { .. } => {
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .type_("https://temps.sh/probs/conflict")
                    .title("Sandbox Not Issuable")
                    .detail(self.to_string())
                    .value("error_code", "SANDBOX_NOT_ISSUABLE")
                    .build()
            }
            DeploymentTokenServiceError::ExpiryRequired { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .type_("https://temps.sh/probs/credential-expiry-required")
                    .title("Expiry Required")
                    .detail(self.to_string())
                    .value("error_code", "CREDENTIAL_EXPIRY_REQUIRED")
                    .build()
            }
            DeploymentTokenServiceError::LifetimeTooLong {
                max_days, latest, ..
            } => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .type_("https://temps.sh/probs/credential-lifetime-too-long")
                .title("Lifetime Too Long")
                .detail(self.to_string())
                .value("error_code", "CREDENTIAL_LIFETIME_TOO_LONG")
                .value("max_lifetime_days", *max_days)
                .value(
                    "latest_expires_at",
                    latest.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                )
                .build(),
            DeploymentTokenServiceError::Limits(error) => {
                temps_auth::credential_limits_problem(error)
            }
            DeploymentTokenServiceError::DeploymentNotInEnvironment { .. }
            | DeploymentTokenServiceError::InvalidName { .. }
            | DeploymentTokenServiceError::ExpiryInPast { .. }
            | DeploymentTokenServiceError::EmptyPermissions { .. }
            | DeploymentTokenServiceError::NoApiFeatureChosen { .. }
            | DeploymentTokenServiceError::ApiFeaturesWithoutFeatureAccess { .. }
            | DeploymentTokenServiceError::ManagedTokenPermissions { .. }
            | DeploymentTokenServiceError::BeyondApiAccess { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .type_("https://temps.sh/probs/validation-error")
                    .title("Validation Error")
                    .detail(self.to_string())
                    .value("error_code", "VALIDATION_ERROR")
                    .build()
            }
        }
    }
}

/// Trims a requested token name and checks it is usable.
fn normalize_token_name(
    project_id: i32,
    name: &str,
) -> Result<String, DeploymentTokenServiceError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(DeploymentTokenServiceError::InvalidName {
            project_id,
            reason: "the name is blank".to_string(),
        });
    }
    if name.chars().count() > TOKEN_NAME_MAX_CHARS {
        return Err(DeploymentTokenServiceError::InvalidName {
            project_id,
            reason: "the name is longer than 255 characters".to_string(),
        });
    }
    // Named by position and code point, never echoed raw.
    temps_core::names::check_printable("name", name).map_err(|error| {
        DeploymentTokenServiceError::InvalidName {
            project_id,
            reason: error.to_string(),
        }
    })?;
    Ok(name.to_string())
}

/// Check the expiry a token made by hand is about to get against the limits
/// in force. The tokens Temps gives an app or a sandbox itself do not come
/// here: they end with what they were made for.
fn require_allowed_expiry(
    limits: &CredentialLimits,
    project_id: i32,
    name: &str,
    created_at: UtcDateTime,
    expires_at: Option<UtcDateTime>,
) -> Result<(), DeploymentTokenServiceError> {
    let Some(expires_at) = expires_at else {
        return if limits.expiry_required() {
            Err(DeploymentTokenServiceError::ExpiryRequired {
                project_id,
                name: name.to_string(),
            })
        } else {
            Ok(())
        };
    };
    match limits.exceeded_by(created_at, expires_at) {
        Some(latest) => Err(DeploymentTokenServiceError::LifetimeTooLong {
            project_id,
            name: name.to_string(),
            max_days: limits.max_lifetime_days.unwrap_or_default(),
            latest,
        }),
        None => Ok(()),
    }
}

/// Whether the server's credential limits cover a token: only one someone
/// made by hand. The token of an app has no creator, and the token of a
/// workspace sandbox names the user who started the sandbox but lives and
/// ends with it; neither is given an expiry or held to one.
fn limits_cover(token: &temps_entities::deployment_tokens::Model) -> bool {
    token.created_by.is_some() && token.sandbox_id.is_none()
}

/// Refuses an expiry that has already passed: the token could never work.
fn require_future_expiry(expires_at: UtcDateTime) -> Result<(), DeploymentTokenServiceError> {
    if expires_at <= Utc::now() {
        return Err(DeploymentTokenServiceError::ExpiryInPast { expires_at });
    }
    Ok(())
}

/// Refuses an explicit empty permission list: the token could do nothing.
fn require_permissions(
    project_id: i32,
    permissions: &[String],
) -> Result<(), DeploymentTokenServiceError> {
    if permissions.is_empty() {
        return Err(DeploymentTokenServiceError::EmptyPermissions { project_id });
    }
    Ok(())
}

/// Attempts at reusing or creating a deployment token when concurrent
/// deployments race on the unique token name.
const MAX_TOKEN_CREATE_ATTEMPTS: u32 = 3;

/// Whether a stored permission list lets the deployment's exporters write
/// telemetry (`events:write`, directly or through `*`).
fn token_grants_events_write(permissions: Option<&serde_json::Value>) -> bool {
    permissions
        .and_then(|value| serde_json::from_value::<Vec<String>>(value.clone()).ok())
        .is_some_and(|grants| {
            grants
                .iter()
                .filter_map(|name| DeploymentTokenPermission::from_str(name))
                .any(|grant| grant.grants(&DeploymentTokenPermission::EventsWrite))
        })
}

/// Whether a stored permission list lets a build upload source maps.
fn token_grants_source_maps(permissions: Option<&serde_json::Value>) -> bool {
    DeploymentTokenPermission::SourceMapsWrite.is_granted_by(permissions)
}

/// `base`, or `base (2)`, `base (3)`, ... : the first not in `taken`.
fn first_free_token_name(base: &str, taken: &std::collections::HashSet<String>) -> String {
    if !taken.contains(base) {
        return base.to_string();
    }
    // `taken` holds at most `taken.len()` names, so one of the first
    // `taken.len() + 1` suffixes is free.
    (2..=taken.len() + 2)
        .map(|n| format!("{base} ({n})"))
        .find(|name| !taken.contains(name))
        .unwrap_or_else(|| format!("{base} ({})", taken.len() + 2))
}

/// What the deploy pipeline gets for a project and environment from
/// [`DeploymentTokenService::get_or_create_deployment_token`].
#[derive(Debug)]
pub enum DeploymentTokenForDeploy {
    /// Inject this token.
    Issued(IssuedDeploymentToken),
    /// The project's injected token was deactivated or has expired. Its
    /// owner chose that, so nothing is injected and no replacement is
    /// minted; reactivating it or deleting it restores injection.
    Withheld {
        token_id: i32,
        reason: WithheldDeploymentTokenReason,
    },
    /// The project gives its deployments no API token.
    TurnedOff,
}

impl DeploymentTokenForDeploy {
    /// The plaintext token when one is issued.
    pub fn into_token(self) -> Option<String> {
        match self {
            DeploymentTokenForDeploy::Issued(issued) => Some(issued.token),
            DeploymentTokenForDeploy::Withheld { .. } | DeploymentTokenForDeploy::TurnedOff => None,
        }
    }
}

/// The token handed to a deployment.
pub struct IssuedDeploymentToken {
    /// The plaintext token. Never log it.
    pub token: String,
    pub token_id: i32,
    /// Whether it grants `events:write`, which OTLP ingest requires. A token
    /// its owner narrowed below that is still issued, but must not be handed
    /// to the OTLP exporter, whose every export would be refused.
    pub can_write_telemetry: bool,
    /// Whether it grants `source_maps:write`, which source-map uploads require.
    /// Only then may it default `SENTRY_AUTH_TOKEN` for the build.
    pub can_upload_source_maps: bool,
}

impl std::fmt::Debug for IssuedDeploymentToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedDeploymentToken")
            .field("token", &"***")
            .field("token_id", &self.token_id)
            .field("can_write_telemetry", &self.can_write_telemetry)
            .field("can_upload_source_maps", &self.can_upload_source_maps)
            .finish()
    }
}

/// Why the injected token was withheld from a deployment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WithheldDeploymentTokenReason {
    /// `is_active` was set to false.
    Deactivated,
    /// Revoked, or its expiry passed.
    Expired { expires_at: UtcDateTime },
    /// Its stored value does not open with this server's encryption key, and
    /// another key may open it.
    Unreadable,
}

impl std::fmt::Display for WithheldDeploymentTokenReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WithheldDeploymentTokenReason::Deactivated => f.write_str("it was deactivated"),
            WithheldDeploymentTokenReason::Expired { expires_at } => {
                write!(f, "it was revoked or expired at {expires_at}")
            }
            WithheldDeploymentTokenReason::Unreadable => f.write_str(
                "its stored value cannot be read with this server's encryption key, and it is \
                 not clear yet whether another key reads it",
            ),
        }
    }
}

/// The injected token `token` withheld from deployments, or `None` when it
/// is active and unexpired.
fn withheld(token: &DeploymentTokenModel) -> Option<DeploymentTokenForDeploy> {
    if !token.is_active {
        return Some(DeploymentTokenForDeploy::Withheld {
            token_id: token.id,
            reason: WithheldDeploymentTokenReason::Deactivated,
        });
    }
    match token.expires_at {
        Some(expires_at) if expires_at <= Utc::now() => Some(DeploymentTokenForDeploy::Withheld {
            token_id: token.id,
            reason: WithheldDeploymentTokenReason::Expired { expires_at },
        }),
        _ => None,
    }
}

/// `token` withheld because its stored value does not open.
fn unreadable(
    token: &DeploymentTokenModel,
    error: &temps_core::EncryptionError,
) -> DeploymentTokenForDeploy {
    warn!(
        project_id = token.project_id,
        environment_id = token.environment_id,
        token_id = token.id,
        %error,
        "The stored value of the injected deployment token cannot be read"
    );
    DeploymentTokenForDeploy::Withheld {
        token_id: token.id,
        reason: WithheldDeploymentTokenReason::Unreadable,
    }
}

/// The name an injected token gets when another one takes its place: the first
/// that is not in `taken`, within the longest length a name may have.
fn replaced_token_name(
    name: &str,
    token_id: i32,
    taken: &std::collections::HashSet<String>,
) -> String {
    let named = |suffix: String| {
        let kept = TOKEN_NAME_MAX_CHARS.saturating_sub(suffix.chars().count());
        name.chars().take(kept).collect::<String>() + &suffix
    };
    // `taken` holds at most `taken.len()` of these names, so one of the first
    // `taken.len() + 1` is free.
    let mut candidate = named(format!(" (replaced, {token_id})"));
    for n in 2..=taken.len() + 1 {
        if !taken.contains(&candidate) {
            break;
        }
        candidate = named(format!(" (replaced, {token_id}, {n})"));
    }
    candidate
}

pub struct DeploymentTokenService {
    db: Arc<DbConnection>,
    encryption_service: Arc<EncryptionService>,
    /// Says how long a token somebody makes may live and when one counts as
    /// unused. Asked in every operation that makes, extends, rotates or
    /// lists such tokens.
    credential_limits: Arc<dyn CredentialLimitsProvider>,
}

impl DeploymentTokenService {
    /// A service under the default limits: no longest lifetime, and a token
    /// nobody used for 90 days is pointed out. The instance behind the token
    /// routes gets the registered provider through
    /// [`Self::with_credential_limits`].
    pub fn new(db: Arc<DbConnection>, encryption_service: Arc<EncryptionService>) -> Self {
        Self {
            db,
            encryption_service,
            credential_limits: Arc::new(CredentialLimitsSlot::new()),
        }
    }

    /// Hold every token somebody makes, extends or rotates through this
    /// service to what `provider` returns.
    pub fn with_credential_limits(mut self, provider: Arc<dyn CredentialLimitsProvider>) -> Self {
        self.credential_limits = provider;
        self
    }

    /// Checks that the project exists and that the requested environment and
    /// deployment belong to it, so a token never spans two projects' scopes.
    async fn validate_scope(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
    ) -> Result<(), DeploymentTokenServiceError> {
        let project = temps_entities::projects::Entity::find_by_id(project_id)
            .filter(temps_entities::projects::Column::IsDeleted.eq(false))
            .filter(temps_entities::projects::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await?;
        if project.is_none() {
            return Err(DeploymentTokenServiceError::ProjectNotFound { project_id });
        }
        if let Some(environment_id) = environment_id {
            let environment = temps_entities::environments::Entity::find_by_id(environment_id)
                .filter(temps_entities::environments::Column::ProjectId.eq(project_id))
                .filter(temps_entities::environments::Column::DeletedAt.is_null())
                .one(self.db.as_ref())
                .await?;
            if environment.is_none() {
                return Err(DeploymentTokenServiceError::EnvironmentNotInProject {
                    project_id,
                    environment_id,
                });
            }
        }
        if let Some(deployment_id) = deployment_id {
            let deployment = temps_entities::deployments::Entity::find_by_id(deployment_id)
                .filter(temps_entities::deployments::Column::ProjectId.eq(project_id))
                .one(self.db.as_ref())
                .await?
                .ok_or(DeploymentTokenServiceError::DeploymentNotInProject {
                    project_id,
                    deployment_id,
                })?;
            if let Some(environment_id) = environment_id {
                if deployment.environment_id != environment_id {
                    return Err(DeploymentTokenServiceError::DeploymentNotInEnvironment {
                        deployment_id,
                        environment_id,
                        deployment_environment_id: deployment.environment_id,
                    });
                }
            }
        }
        Ok(())
    }

    /// Create a new deployment token for a project
    pub async fn create_token(
        &self,
        project_id: i32,
        user_id: Option<i32>,
        request: CreateDeploymentTokenRequest,
    ) -> Result<CreateDeploymentTokenResponse, DeploymentTokenServiceError> {
        let name = normalize_token_name(project_id, &request.name)?;
        if let Some(expires_at) = request.expires_at {
            require_future_expiry(expires_at)?;
        }
        // Validate permissions if provided
        let permissions_json = if let Some(ref perms) = request.permissions {
            require_permissions(project_id, perms)?;
            for perm_str in perms {
                if DeploymentTokenPermission::from_str(perm_str).is_none() {
                    return Err(DeploymentTokenServiceError::ValidationError(format!(
                        "Invalid permission: {perm_str}. Valid permissions are: {} (* is full access)",
                        DeploymentTokenPermission::all()
                            .iter()
                            .map(DeploymentTokenPermission::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
            }
            Some(serde_json::to_value(perms).map_err(|e| {
                DeploymentTokenServiceError::InternalServerError(format!(
                    "Failed to serialize permissions: {}",
                    e
                ))
            })?)
        } else {
            // Default to full access
            Some(serde_json::json!(["*"]))
        };

        self.validate_scope(project_id, request.environment_id, request.deployment_id)
            .await?;

        // Check if name is unique for this project
        let existing = DeploymentTokenEntity::find()
            .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project_id))
            .filter(temps_entities::deployment_tokens::Column::Name.eq(&name))
            .one(self.db.as_ref())
            .await?;

        if existing.is_some() {
            return Err(DeploymentTokenServiceError::Conflict(
                "Deployment token with this name already exists for this project".to_string(),
            ));
        }

        // Generate token
        let token = self.generate_token();
        let token_hash = self.hash_token(&token);
        let token_prefix = token.chars().take(8).collect::<String>();

        let encrypted_token = if user_id.is_some() {
            self.seal(project_id, &token)?
        } else {
            // The token of a run Temps starts: used right away, never read again
            // and revoked with the run.
            self.encryption_service
                .made_by_temps()
                .encrypt_string(&token)
                .map_err(|source| DeploymentTokenServiceError::NotStored { project_id, source })?
        };

        let now = Utc::now();
        // Without an expiry the token never expires, where that is allowed.
        let expires_at = request.expires_at;
        // A token Temps makes for a run of its own has no creator and is
        // revoked with the run.
        if user_id.is_some() {
            let limits = self.credential_limits.limits().await?;
            require_allowed_expiry(&limits, project_id, &name, now, expires_at)?;
        }

        let new_token = DeploymentTokenActiveModel {
            project_id: Set(project_id),
            environment_id: Set(request.environment_id),
            deployment_id: Set(request.deployment_id),
            name: Set(name),
            token_hash: Set(token_hash),
            token_prefix: Set(token_prefix.clone()),
            encrypted_token: Set(Some(encrypted_token)),
            permissions: Set(permissions_json.clone()),
            is_active: Set(true),
            expires_at: Set(expires_at),
            last_used_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            created_by: Set(user_id),
            ..Default::default()
        };

        let token_model = new_token.insert(self.db.as_ref()).await?;

        Ok(CreateDeploymentTokenResponse {
            id: token_model.id,
            project_id: token_model.project_id,
            environment_id: token_model.environment_id,
            deployment_id: token_model.deployment_id,
            name: token_model.name,
            token_prefix,
            permissions: permissions_json.and_then(|p| serde_json::from_value(p).ok()),
            token, // Only returned on creation
            expires_at: token_model.expires_at,
            created_at: token_model.created_at,
        })
    }

    /// List all deployment tokens for a project
    pub async fn list_tokens(
        &self,
        project_id: i32,
        page: u64,
        page_size: u64,
    ) -> Result<DeploymentTokenListResponse, DeploymentTokenServiceError> {
        // A missing project is a 404, like a create under it, not an empty
        // list a client cannot tell apart from "no tokens yet".
        if !temps_entities::projects::live_project_exists(self.db.as_ref(), project_id).await? {
            return Err(DeploymentTokenServiceError::ProjectNotFound { project_id });
        }
        let paginator = DeploymentTokenEntity::find()
            .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project_id))
            .order_by_desc(temps_entities::deployment_tokens::Column::CreatedAt)
            .paginate(self.db.as_ref(), page_size);

        let total = paginator.num_items().await?;
        let tokens_models = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        // The note is advice and stops nothing, so limits that cannot be
        // read must not hide the list a person needs to find and revoke a
        // token: it is then returned without notes.
        let limits = match self.credential_limits.limits().await {
            Ok(limits) => Some(limits),
            Err(error) => {
                warn!(project_id, %error, "Listing deployment tokens without the unused note");
                None
            }
        };
        let now = Utc::now();
        let tokens = tokens_models
            .into_iter()
            .map(|model| {
                DeploymentTokenResponse::listed(
                    model,
                    limits.as_ref(),
                    now,
                    &self.encryption_service,
                )
            })
            .collect();

        Ok(DeploymentTokenListResponse { tokens, total })
    }

    /// Get a specific deployment token
    pub async fn get_token(
        &self,
        project_id: i32,
        token_id: i32,
    ) -> Result<DeploymentTokenResponse, DeploymentTokenServiceError> {
        let token = DeploymentTokenEntity::find_by_id(token_id)
            .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                DeploymentTokenServiceError::NotFound("Deployment token not found".to_string())
            })?;

        Ok(DeploymentTokenResponse::from(token))
    }

    /// Update a deployment token
    ///
    /// Returns the token as it was and as it is now. Both are read under one
    /// row lock, so the difference is what this request changed.
    pub async fn update_token(
        &self,
        project_id: i32,
        token_id: i32,
        request: UpdateDeploymentTokenRequest,
    ) -> Result<DeploymentTokenUpdate, DeploymentTokenServiceError> {
        self.apply_update(project_id, token_id, request, true).await
    }

    /// [`Self::update_token`], except that a change which lets the token do
    /// more or work for longer than it does as stored is refused with
    /// [`DeploymentTokenServiceError::WideningNotApproved`] and changes
    /// nothing. Decided on the locked row, so a token another request narrows
    /// at the same moment is not widened back.
    pub async fn update_token_without_widening(
        &self,
        project_id: i32,
        token_id: i32,
        request: UpdateDeploymentTokenRequest,
    ) -> Result<DeploymentTokenUpdate, DeploymentTokenServiceError> {
        self.apply_update(project_id, token_id, request, false)
            .await
    }

    async fn apply_update(
        &self,
        project_id: i32,
        token_id: i32,
        request: UpdateDeploymentTokenRequest,
        may_widen: bool,
    ) -> Result<DeploymentTokenUpdate, DeploymentTokenServiceError> {
        // Asked before the row is locked, so the lock is not held while a
        // provider reads its store. Only a longer life needs the answer: a
        // provider that cannot give one must not stop a rename or a
        // shortening, so its error is raised where the limits are applied.
        let limits = match request.expires_at {
            Some(_) => Some(self.credential_limits.limits().await),
            None => None,
        };
        // Locked, with rotation: both work an expiry out from the row, and
        // neither may write over what the other stored in between.
        let txn = self.db.begin().await?;
        let token = DeploymentTokenEntity::find_by_id(token_id)
            .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project_id))
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| {
                DeploymentTokenServiceError::NotFound("Deployment token not found".to_string())
            })?;

        let name = request
            .name
            .as_deref()
            .map(|name| {
                // A name saved before the character check is kept when the
                // whole token is sent back; only a new name is checked.
                if name.trim() == token.name {
                    Ok(token.name.clone())
                } else {
                    normalize_token_name(project_id, name)
                }
            })
            .transpose()?;
        // A client that sends the whole token back resends its stored expiry,
        // even one that has passed; only a new expiry must be in the future.
        if let Some(Some(expires_at)) = request.expires_at {
            if token.expires_at != Some(expires_at) {
                require_future_expiry(expires_at)?;
            }
        }
        // Only a longer life is checked, counted from the token's creation:
        // one already over the limit may be renamed, narrowed or shortened.
        // And only for a token someone made: an app's or a sandbox's token
        // may have its expiry removed again.
        if let Some(expires_at) = request.expires_at {
            if extends_life(token.expires_at, expires_at) && limits_cover(&token) {
                let limits = limits.transpose()?.unwrap_or_default();
                require_allowed_expiry(
                    &limits,
                    project_id,
                    name.as_deref().unwrap_or(&token.name),
                    token.created_at,
                    expires_at,
                )?;
            }
        }
        if let Some(ref perms) = request.permissions {
            require_permissions(project_id, perms)?;
            api_access::require_managed_permissions(&token, perms)?;
            api_access::require_within_choice(&txn, &token, perms).await?;
        }

        // Check if new name conflicts
        if let Some(ref new_name) = name {
            if new_name != &token.name {
                let existing = DeploymentTokenEntity::find()
                    .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project_id))
                    .filter(temps_entities::deployment_tokens::Column::Name.eq(new_name))
                    .filter(temps_entities::deployment_tokens::Column::Id.ne(token_id))
                    .one(&txn)
                    .await?;

                if existing.is_some() {
                    return Err(DeploymentTokenServiceError::Conflict(
                        "Deployment token with this name already exists".to_string(),
                    ));
                }
            }
        }

        let permissions = match &request.permissions {
            Some(permissions) => {
                if let Some(unknown) = permissions
                    .iter()
                    .find(|permission| DeploymentTokenPermission::from_str(permission).is_none())
                {
                    return Err(DeploymentTokenServiceError::ValidationError(format!(
                        "Invalid permission: {unknown}"
                    )));
                }
                Some(serde_json::to_value(permissions).map_err(|e| {
                    DeploymentTokenServiceError::InternalServerError(format!(
                        "Failed to serialize permissions: {e}"
                    ))
                })?)
            }
            None => None,
        };

        let previous = DeploymentTokenResponse::from(token.clone());
        // Everything sent is what is stored: nothing is written, not even
        // `updated_at`.
        if name.as_ref().is_none_or(|name| *name == token.name)
            && request
                .is_active
                .is_none_or(|active| active == token.is_active)
            && request
                .expires_at
                .is_none_or(|expiry| expiry == token.expires_at)
            && (permissions.is_none() || permissions == token.permissions)
        {
            return Ok(DeploymentTokenUpdate {
                current: DeploymentTokenResponse::from(token),
                previous,
            });
        }
        let refused = !may_widen && request.widens(&token);
        let stored_expiry = token.expires_at;
        let mut token_active: DeploymentTokenActiveModel = token.into();

        if let Some(name) = name {
            token_active.name = Set(name);
        }
        if let Some(is_active) = request.is_active {
            token_active.is_active = Set(is_active);
        }
        // `Some(None)` is an explicit `null`: the token no longer expires.
        // Only a change is written: resending the stored expiry must not
        // overwrite one another request changed in the meantime.
        if let Some(expires_at) = request.expires_at {
            if expires_at != stored_expiry {
                token_active.expires_at = Set(expires_at);
            }
        }
        if permissions.is_some() {
            token_active.permissions = Set(permissions);
        }
        // After every other check, so an invalid change is answered as one.
        if refused {
            return Err(DeploymentTokenServiceError::WideningNotApproved {
                project_id,
                token_id,
            });
        }
        token_active.updated_at = Set(Utc::now());

        let updated_token = token_active.update(&txn).await?;
        txn.commit().await?;

        Ok(DeploymentTokenUpdate {
            previous,
            current: DeploymentTokenResponse::from(updated_token),
        })
    }

    /// Delete a deployment token and return what it was.
    pub async fn delete_token(
        &self,
        project_id: i32,
        token_id: i32,
    ) -> Result<DeploymentTokenResponse, DeploymentTokenServiceError> {
        // Returned by the delete itself, so it is the token as it was removed.
        // Of two requests for the same token, one finds nothing.
        DeploymentTokenEntity::delete_by_id(token_id)
            .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project_id))
            .exec_with_returning(self.db.as_ref())
            .await?
            .into_iter()
            .next()
            .map(DeploymentTokenResponse::from)
            .ok_or_else(|| {
                DeploymentTokenServiceError::NotFound(format!(
                    "Deployment token {token_id} not found in project {project_id}"
                ))
            })
    }

    /// Rotate a deployment token's secret in place.
    ///
    /// Generates a brand new plaintext token for the same row (same id,
    /// name, project/environment/deployment scope, and permissions),
    /// overwrites the stored hash and encrypted value so the old secret
    /// stops validating immediately, and returns the new plaintext token
    /// exactly once -- mirroring `create_token`'s "only shown once" contract.
    pub async fn rotate_token(
        &self,
        project_id: i32,
        token_id: i32,
    ) -> Result<CreateDeploymentTokenResponse, DeploymentTokenServiceError> {
        // Asked before the row is locked, so the lock is not held while a
        // provider reads its store. Its error is raised only for a token the
        // limits cover.
        let limits = self.credential_limits.limits().await;
        // Locked, with `update_token`: the expiry written below is worked
        // out from the row, so one another request shortens meanwhile must
        // not be overwritten with the one read before it.
        let txn = self.db.begin().await?;
        let token = DeploymentTokenEntity::find_by_id(token_id)
            .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project_id))
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| {
                DeploymentTokenServiceError::NotFound(format!(
                    "Deployment token {} not found in project {}",
                    token_id, project_id
                ))
            })?;

        let new_token = self.generate_token();
        let new_hash = self.hash_token(&new_token);
        let new_prefix = new_token.chars().take(8).collect::<String>();

        let encrypted_token = self.seal(project_id, &new_token)?;

        // The new secret of a token someone made gets no longer life than a
        // new token could have, and an expiry where one is required. The old
        // one stops working either way. An app's own token and a sandbox's
        // keep their life: the running app is not given another token when
        // its one ends, and a sandbox's ends with the sandbox.
        let now = Utc::now();
        let expires_at = if limits_cover(&token) {
            limits?.rotated_expiry(now, token.expires_at)
        } else {
            token.expires_at
        };
        let shortened = expires_at != token.expires_at;

        let mut token_active: DeploymentTokenActiveModel = token.into();
        if shortened {
            token_active.expires_at = Set(expires_at);
        }
        token_active.token_hash = Set(new_hash);
        token_active.token_prefix = Set(new_prefix.clone());
        token_active.encrypted_token = Set(Some(encrypted_token));
        // The old secret is gone, so any "last used" timestamp recorded
        // against it no longer means anything for the new secret.
        // Until the new one is used, the token counts as unused from this
        // rotation.
        token_active.last_used_at = Set(None);
        token_active.rotated_at = Set(Some(now));
        token_active.updated_at = Set(now);

        let updated = token_active.update(&txn).await?;
        txn.commit().await?;

        Ok(CreateDeploymentTokenResponse {
            id: updated.id,
            project_id: updated.project_id,
            environment_id: updated.environment_id,
            deployment_id: updated.deployment_id,
            name: updated.name,
            token_prefix: new_prefix,
            permissions: updated
                .permissions
                .and_then(|p| serde_json::from_value(p).ok()),
            token: new_token, // Only returned on rotation
            expires_at: updated.expires_at,
            created_at: updated.created_at,
        })
    }

    /// Revoke a token immediately by setting its expiry to the current time.
    ///
    /// Used by the agent executor to invalidate run-scoped tokens the moment a
    /// run completes, fails, or is cancelled, so that the remaining time in the
    /// original expiry window cannot be exploited.
    ///
    /// Silently succeeds if the token does not exist — the caller (executor
    /// cleanup) should not fail a completed run because revocation missed.
    pub async fn revoke_token_by_id(
        &self,
        token_id: i32,
    ) -> Result<(), DeploymentTokenServiceError> {
        let token = DeploymentTokenEntity::find_by_id(token_id)
            .one(self.db.as_ref())
            .await?;

        let Some(token) = token else {
            // Already deleted or never existed — treat as success.
            return Ok(());
        };

        let mut active: DeploymentTokenActiveModel = token.into();
        // Set expires_at to now() so every subsequent validate_token call
        // hits the "token has expired" branch and returns Unauthorized.
        active.expires_at = Set(Some(Utc::now()));
        active.is_active = Set(false);
        active.updated_at = Set(Utc::now());
        active.update(self.db.as_ref()).await?;

        Ok(())
    }

    /// Validate a deployment token and return project info and permissions
    /// Returns (project_id, environment_id, permissions)
    pub async fn validate_token(
        &self,
        token: &str,
    ) -> Result<(i32, Option<i32>, Vec<DeploymentTokenPermission>), DeploymentTokenServiceError>
    {
        let token_hash = self.hash_token(token);
        let token_prefix = token.chars().take(8).collect::<String>();

        let token_model = DeploymentTokenEntity::find()
            .filter(temps_entities::deployment_tokens::Column::TokenHash.eq(&token_hash))
            .filter(temps_entities::deployment_tokens::Column::TokenPrefix.eq(&token_prefix))
            .filter(temps_entities::deployment_tokens::Column::IsActive.eq(true))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                DeploymentTokenServiceError::Unauthorized("Invalid deployment token".to_string())
            })?;

        // Check if expired
        if let Some(expires_at) = token_model.expires_at {
            if expires_at <= Utc::now() {
                return Err(DeploymentTokenServiceError::Unauthorized(
                    "Deployment token has expired".to_string(),
                ));
            }
        }

        // Parse permissions
        // SECURITY: NULL permissions defaults to empty (no access) instead of FullAccess.
        // Tokens must explicitly include "*" (FullAccess) in their permissions array.
        let permissions = if let Some(ref perms_json) = token_model.permissions {
            let perm_strings: Vec<String> =
                serde_json::from_value(perms_json.clone()).map_err(|_| {
                    DeploymentTokenServiceError::InternalServerError(
                        "Invalid permissions in database".to_string(),
                    )
                })?;

            perm_strings
                .iter()
                .filter_map(|s| DeploymentTokenPermission::from_str(s))
                .collect()
        } else {
            tracing::warn!(
                "Deployment token {} has NULL permissions, defaulting to no access",
                token_model.id
            );
            vec![]
        };

        // Update last_used_at
        let mut token_active: DeploymentTokenActiveModel = token_model.clone().into();
        token_active.last_used_at = Set(Some(Utc::now()));
        let _ = token_active.update(self.db.as_ref()).await; // Don't fail if this fails

        Ok((
            token_model.project_id,
            token_model.environment_id,
            permissions,
        ))
    }

    /// The token the deploy pipeline injects as `TEMPS_API_TOKEN` for a
    /// project and environment.
    ///
    /// Only the project's injected token (`auto_injected`) is considered,
    /// never one a user or a sandbox holds, and its owner's changes stick:
    /// narrowed permissions are kept, and a deactivated or expired token is
    /// [withheld](DeploymentTokenForDeploy::Withheld) instead of replaced.
    /// Only when the scope has no injected token at all (none yet, or it was
    /// deleted) is a new one minted, with the permissions the project gives
    /// its deployments. One that gives them no token, and
    /// has none that was stopped, gets
    /// [`TurnedOff`](DeploymentTokenForDeploy::TurnedOff).
    pub async fn get_or_create_deployment_token(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
    ) -> Result<DeploymentTokenForDeploy, DeploymentTokenServiceError> {
        // Looking for the injected token and inserting one are not atomic, so
        // concurrent deployments of one scope can both mint. The second insert
        // collides on the unique index allowing one injected token per scope
        // (or on the `(project_id, name)` one); start over on that conflict and
        // the winner's token is reused.
        let mut attempt = 1;
        loop {
            match self
                .reuse_or_create_deployment_token(project_id, environment_id, deployment_id)
                .await
            {
                Err(DeploymentTokenServiceError::DatabaseError(error))
                    if attempt < MAX_TOKEN_CREATE_ATTEMPTS
                        && matches!(
                            error.sql_err(),
                            Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
                        ) =>
                {
                    tracing::warn!(
                        project_id,
                        environment_id,
                        attempt,
                        "Deployment token creation raced another deployment; retrying"
                    );
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    /// The injected token of a scope as it stands, for a caller that must
    /// never mint one or change it: the cron scheduler, for a deployment
    /// made before the variables its containers got were recorded.
    ///
    /// `None` when the scope has no injected token, or it has no stored
    /// value (a legacy row, which only a deploy regenerates). A deactivated
    /// or expired one is [withheld](DeploymentTokenForDeploy::Withheld).
    pub async fn find_deployment_token(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> Result<Option<DeploymentTokenForDeploy>, DeploymentTokenServiceError> {
        let Some(token_model) = self.injected_token(project_id, environment_id).await? else {
            return Ok(None);
        };
        if let Some(withheld) = withheld(&token_model) {
            return Ok(Some(withheld));
        }
        let Some(encrypted_token) = token_model.encrypted_token.as_deref() else {
            return Ok(None);
        };
        let token = match self.encryption_service.decrypt_string(encrypted_token) {
            Ok(token) => token,
            Err(error) => return Ok(Some(unreadable(&token_model, &error))),
        };
        Ok(Some(DeploymentTokenForDeploy::Issued(
            IssuedDeploymentToken {
                token,
                token_id: token_model.id,
                can_write_telemetry: token_grants_events_write(token_model.permissions.as_ref()),
                can_upload_source_maps: token_grants_source_maps(token_model.permissions.as_ref()),
            },
        )))
    }

    /// The injected token for `environment_id`, else the project-wide one.
    async fn injected_token(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> Result<Option<DeploymentTokenModel>, DeploymentTokenServiceError> {
        use temps_entities::deployment_tokens::Column;

        let mut query = DeploymentTokenEntity::find()
            .filter(Column::ProjectId.eq(project_id))
            .filter(Column::AutoInjected.eq(true))
            // Never a sandbox's own token: it is revoked when its workspace
            // is destroyed, which would take the deployment's access with it.
            .filter(Column::SandboxId.is_null());
        query = match environment_id {
            Some(env_id) => query.filter(
                Column::EnvironmentId
                    .eq(env_id)
                    .or(Column::EnvironmentId.is_null()),
            ),
            None => query.filter(Column::EnvironmentId.is_null()),
        };
        // PostgreSQL sorts NULLs first in descending order, which would put a
        // project-wide token ahead of the environment's own: say NULLS LAST.
        // Among several (older releases minted a replacement whenever the
        // previous one was unusable), the newest is the one in use.
        Ok(query
            .order_by_with_nulls(Column::EnvironmentId, Order::Desc, NullOrdering::Last)
            .order_by_desc(Column::CreatedAt)
            .order_by_desc(Column::Id)
            .one(self.db.as_ref())
            .await?)
    }

    async fn reuse_or_create_deployment_token(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
    ) -> Result<DeploymentTokenForDeploy, DeploymentTokenServiceError> {
        let choice = api_access::api_access_choice(self.db.as_ref(), project_id).await?;
        let existing_token = self.injected_token(project_id, environment_id).await?;

        // A token its owner stopped is said to be stopped whatever the project
        // chose: a deploy then leaves the project's own exporter headers alone.
        if let Some(withheld) = existing_token.as_ref().and_then(withheld) {
            return Ok(withheld);
        }
        let existing_token = match existing_token {
            Some(token) => Some(self.hold_to_choice(token, &choice).await?),
            None => None,
        };
        if choice.mode == DeploymentApiAccess::NoToken {
            return Ok(DeploymentTokenForDeploy::TurnedOff);
        }

        if let Some(token_model) = existing_token {
            let token_id = token_model.id;
            let can_write_telemetry = token_grants_events_write(token_model.permissions.as_ref());
            let can_upload_source_maps = token_grants_source_maps(token_model.permissions.as_ref());
            // Decrypt and return the stored token value
            if let Some(ref encrypted_token) = token_model.encrypted_token {
                let decrypted_token = match self.encryption_service.decrypt_string(encrypted_token)
                {
                    Ok(token) => token,
                    Err(error) if !self.may_replace(encrypted_token).await? => {
                        return Ok(unreadable(&token_model, &error));
                    }
                    Err(_) => return self.replace_unreadable(token_model).await,
                };
                return Ok(DeploymentTokenForDeploy::Issued(IssuedDeploymentToken {
                    token: decrypted_token,
                    token_id,
                    can_write_telemetry,
                    can_upload_source_maps,
                }));
            } else {
                // Token exists but encrypted_token is not stored (legacy token)
                // We need to regenerate and update the token
                tracing::warn!(
                    "Token ID {} exists but has no encrypted value stored. Regenerating token.",
                    token_model.id
                );
                let token = self.regenerate_legacy_token(project_id, token_id).await?;
                return Ok(DeploymentTokenForDeploy::Issued(IssuedDeploymentToken {
                    token,
                    token_id,
                    can_write_telemetry,
                    can_upload_source_maps,
                }));
            }
        }

        // No token exists, create a default one
        let token = self.generate_token();
        let token_hash = self.hash_token(&token);
        let token_prefix = token.chars().take(8).collect::<String>();

        let encrypted_token = self.seal(project_id, &token)?;

        let base_name = if let Some(env_id) = environment_id {
            format!("Auto-generated for environment {}", env_id)
        } else {
            "Auto-generated project token".to_string()
        };
        let default_name = self.free_token_name(project_id, &base_name).await?;

        // The project's choice is read again under a lock a change of it
        // takes, so the token is not minted with permissions just withdrawn.
        let txn = self.db.begin().await?;
        api_access::lock_project(&txn, project_id, LockType::Share).await?;
        let choice = api_access::api_access_choice(&txn, project_id).await?;
        if choice.mode == DeploymentApiAccess::NoToken {
            return Ok(DeploymentTokenForDeploy::TurnedOff);
        }
        let permissions = serde_json::Value::from(choice.permissions());
        let can_upload_source_maps = token_grants_source_maps(Some(&permissions));

        let new_token = DeploymentTokenActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            deployment_id: Set(deployment_id),
            name: Set(default_name),
            token_hash: Set(token_hash),
            token_prefix: Set(token_prefix),
            encrypted_token: Set(Some(encrypted_token)),
            permissions: Set(Some(permissions)),
            is_active: Set(true),
            expires_at: Set(None), // Never expires
            last_used_at: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            created_by: Set(None), // System-generated
            auto_injected: Set(true),
            ..Default::default()
        };

        let inserted = new_token.insert(&txn).await?;
        txn.commit().await?;

        Ok(DeploymentTokenForDeploy::Issued(IssuedDeploymentToken {
            token,
            token_id: inserted.id,
            can_write_telemetry: true,
            can_upload_source_maps,
        }))
    }

    /// `base`, or the first free `base (n)`. A user's token may already hold
    /// the name, and names are unique per project: that token is left alone
    /// and the deployment still gets one.
    async fn free_token_name(
        &self,
        project_id: i32,
        base: &str,
    ) -> Result<String, DeploymentTokenServiceError> {
        let taken: std::collections::HashSet<String> = DeploymentTokenEntity::find()
            .select_only()
            .column(temps_entities::deployment_tokens::Column::Name)
            .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project_id))
            .filter(temps_entities::deployment_tokens::Column::Name.starts_with(base))
            .into_tuple::<String>()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .collect();
        Ok(first_free_token_name(base, &taken))
    }

    /// `token` as it is stored, for a token that is read again or that somebody
    /// asked for. Refused while this server's encryption key opens none of the
    /// secrets people entered: the token could not be read once the right key is
    /// back.
    fn seal(&self, project_id: i32, token: &str) -> Result<String, DeploymentTokenServiceError> {
        self.encryption_service
            .encrypt_string(token)
            .map_err(|source| DeploymentTokenServiceError::NotStored { project_id, source })
    }

    /// Whether no other encryption key opens `stored` either.
    async fn may_replace(&self, stored: &str) -> Result<bool, DeploymentTokenServiceError> {
        let replaceable = temps_config::replaceable_values(
            self.db.as_ref(),
            &self.encryption_service,
            "deployment_tokens",
            "encrypted_token",
        )
        .await?;
        Ok(replaceable.allows(stored))
    }

    /// Mint the injected token that takes the place of `old`, whose stored value
    /// nothing opens any more. It gets the name, scope, permissions and expiry of
    /// `old`.
    ///
    /// Running deployments still have `old`, so it keeps working under another
    /// name, and goes on following the project's choice of API access. Its
    /// project can delete it.
    ///
    /// Of deployments that do this at once, one replaces it, and the others read
    /// the new one.
    async fn replace_unreadable(
        &self,
        old: DeploymentTokenModel,
    ) -> Result<DeploymentTokenForDeploy, DeploymentTokenServiceError> {
        use temps_entities::deployment_tokens::Column;

        let (project_id, old_id) = (old.project_id, old.id);
        let token = self.generate_token();
        let encrypted_token = self.seal(project_id, &token)?;
        let now = Utc::now();
        let txn = self.db.begin().await?;
        // Locked and read again: what its owner changed meanwhile stays.
        let current = DeploymentTokenEntity::find_by_id(old_id)
            .filter(Column::AutoInjected.eq(true))
            .filter(Column::EncryptedToken.eq(old.encrypted_token))
            .lock_exclusive()
            .one(&txn)
            .await?;
        let Some(old) = current else {
            txn.rollback().await?;
            return match self
                .find_deployment_token(project_id, old.environment_id)
                .await?
            {
                Some(outcome) => Ok(outcome),
                None => Err(DeploymentTokenServiceError::NotFound(format!(
                    "Deployment token {old_id} of project {project_id} was deleted while it was \
                     being replaced"
                ))),
            };
        };
        if let Some(withheld) = withheld(&old) {
            return Ok(withheld);
        }
        // Somebody's own token may hold that name. One that takes it after this
        // look fails the unique index, and the caller starts over.
        let taken_names = DeploymentTokenEntity::find()
            .select_only()
            .column(Column::Name)
            .filter(Column::ProjectId.eq(project_id))
            .filter(Column::Name.contains(format!(" (replaced, {old_id}")))
            .into_tuple::<String>()
            .all(&txn)
            .await?
            .into_iter()
            .collect();
        let earlier_name = replaced_token_name(&old.name, old_id, &taken_names);
        let new = DeploymentTokenActiveModel {
            project_id: Set(project_id),
            environment_id: Set(old.environment_id),
            deployment_id: Set(old.deployment_id),
            name: Set(old.name.clone()),
            token_hash: Set(self.hash_token(&token)),
            token_prefix: Set(token.chars().take(8).collect()),
            encrypted_token: Set(Some(encrypted_token)),
            permissions: Set(old.permissions.clone()),
            is_active: Set(true),
            expires_at: Set(old.expires_at),
            last_used_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            created_by: Set(old.created_by),
            auto_injected: Set(true),
            ..Default::default()
        };
        let mut earlier: DeploymentTokenActiveModel = old.into();
        earlier.name = Set(earlier_name);
        earlier.auto_injected = Set(false);
        earlier.managed_purpose = Set(Some(
            temps_entities::deployment_tokens::MANAGED_API_REPLACED.to_string(),
        ));
        earlier.updated_at = Set(now);
        earlier.update(&txn).await?;
        let new = new.insert(&txn).await?;
        txn.commit().await?;
        warn!(
            project_id,
            environment_id = new.environment_id,
            replaced_token_id = old_id,
            token_id = new.id,
            "The injected deployment token could not be read with this installation's encryption \
             key, so a new one takes its place. The old one still works for running deployments"
        );
        Ok(DeploymentTokenForDeploy::Issued(IssuedDeploymentToken {
            token,
            token_id: new.id,
            can_write_telemetry: token_grants_events_write(new.permissions.as_ref()),
            can_upload_source_maps: token_grants_source_maps(new.permissions.as_ref()),
        }))
    }

    /// Give injected token `token_id`, stored by an older release without its
    /// encrypted value, a new value, and return it. Only its hash, prefix
    /// and value change; its permissions and expiry are kept.
    ///
    /// Concurrent deployments can both find the row without a value. The
    /// value is stored only while there still is none, so one of them wins
    /// and the others read and return the winner's: every deployment gets
    /// the value that authenticates.
    async fn regenerate_legacy_token(
        &self,
        project_id: i32,
        token_id: i32,
    ) -> Result<String, DeploymentTokenServiceError> {
        use sea_orm::sea_query::Expr;
        use temps_entities::deployment_tokens::Column;

        let token = self.generate_token();
        let encrypted_token = self.seal(project_id, &token)?;
        let stored = DeploymentTokenEntity::update_many()
            .col_expr(Column::TokenHash, Expr::value(self.hash_token(&token)))
            .col_expr(
                Column::TokenPrefix,
                Expr::value(token.chars().take(8).collect::<String>()),
            )
            .col_expr(Column::EncryptedToken, Expr::value(Some(encrypted_token)))
            .col_expr(Column::UpdatedAt, Expr::value(Utc::now()))
            .filter(Column::Id.eq(token_id))
            .filter(Column::EncryptedToken.is_null())
            .exec(self.db.as_ref())
            .await?;
        if stored.rows_affected == 1 {
            return Ok(token);
        }
        // Another deployment stored a value first: use that one.
        let winner = DeploymentTokenEntity::find_by_id(token_id)
            .one(self.db.as_ref())
            .await?
            .and_then(|row| row.encrypted_token)
            .ok_or(DeploymentTokenServiceError::NotFound(format!(
                "Deployment token {token_id} of project {project_id} was deleted while its \
                 value was being regenerated"
            )))?;
        self.encryption_service
            .decrypt_string(&winner)
            .map_err(|e| {
                DeploymentTokenServiceError::InternalServerError(format!(
                    "Failed to decrypt deployment token {token_id} of project {project_id}: {e}"
                ))
            })
    }

    /// Mint the `TEMPS_API_TOKEN` of the workspace sandbox in `scope`.
    ///
    /// A token of the sandbox's own, never one shared with a deployment, so
    /// it can be revoked with the sandbox (a trigger does that when the
    /// sandbox's row is marked destroyed) and its use, AI-gateway usage
    /// included, is told apart by its id. It is labelled with the sandbox
    /// in the project's token list and carries `scope.permissions`: those of
    /// a deployed container's auto-generated token, full access, when the
    /// sandbox's creator could grant them, else the part of them the creator
    /// could. It does not expire on its own: a workspace lives for as long
    /// as its owner keeps it.
    ///
    /// The sandbox's row is locked while the token is stored, and a
    /// destroyed or missing sandbox gets none: a destroy either comes first
    /// and refuses the token, or comes after it commits and its trigger
    /// revokes it.
    pub async fn create_sandbox_token(
        &self,
        scope: &temps_core::SandboxApiTokenScope,
    ) -> Result<(i32, String), DeploymentTokenServiceError> {
        self.validate_scope(scope.project_id, scope.environment_id, None)
            .await?;
        let permissions = scope
            .permissions
            .iter()
            .map(|permission| {
                DeploymentTokenPermission::from_str(permission)
                    .map(|known| known.as_str())
                    .ok_or_else(|| {
                        DeploymentTokenServiceError::ValidationError(format!(
                            "unknown deployment token permission '{permission}' requested for \
                             the API token of sandbox {}",
                            scope.sandbox_public_id
                        ))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if permissions.is_empty() {
            return Err(DeploymentTokenServiceError::EmptyPermissions {
                project_id: scope.project_id,
            });
        }

        let token = self.generate_token();
        let token_hash = self.hash_token(&token);
        let token_prefix = token.chars().take(8).collect::<String>();
        let encrypted_token = self
            .encryption_service
            .made_by_temps()
            .encrypt_string(&token)
            .map_err(|e| {
                DeploymentTokenServiceError::InternalServerError(format!(
                    "Failed to encrypt the API token of sandbox {}: {}",
                    scope.sandbox_public_id, e
                ))
            })?;

        let now = Utc::now();
        let model = DeploymentTokenActiveModel {
            project_id: Set(scope.project_id),
            environment_id: Set(scope.environment_id),
            deployment_id: Set(None),
            name: Set(sandbox_token_name(&scope.sandbox_public_id)),
            token_hash: Set(token_hash),
            token_prefix: Set(token_prefix),
            encrypted_token: Set(Some(encrypted_token)),
            permissions: Set(Some(serde_json::json!(permissions))),
            is_active: Set(true),
            expires_at: Set(None),
            last_used_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            created_by: Set(scope.created_by),
            sandbox_id: Set(Some(scope.sandbox_id)),
            ..Default::default()
        };

        let txn = self.db.begin().await?;
        let sandbox = temps_entities::sandboxes::Entity::find_by_id(scope.sandbox_id)
            .lock_exclusive()
            .one(&txn)
            .await?;
        match sandbox {
            Some(sandbox) if sandbox.status != "destroyed" => {}
            other => {
                return Err(DeploymentTokenServiceError::SandboxNotIssuable {
                    sandbox_id: scope.sandbox_id,
                    sandbox_public_id: scope.sandbox_public_id.clone(),
                    status: other.map(|sandbox| sandbox.status),
                });
            }
        }
        let model = model.insert(&txn).await?;
        txn.commit().await?;
        Ok((model.id, token))
    }

    /// Generate a deployment token with prefix "dt_" (deployment token)
    fn generate_token(&self) -> String {
        const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let mut rng = rand::rng();

        let prefix = "dt_";
        let random_part: String = (0..40)
            .map(|_| {
                let idx = rng.random_range(0..CHARSET.len());
                CHARSET[idx] as char
            })
            .collect();

        format!("{}{}", prefix, random_part)
    }

    /// Hash a token using SHA256
    pub(crate) fn hash_token(&self, token: &str) -> String {
        temps_core::crypto::sha256_hex(token)
    }
}

/// The name a workspace sandbox's token is listed under in its project.
pub fn sandbox_token_name(sandbox_public_id: &str) -> String {
    format!("Workspace {sandbox_public_id}")
}

#[async_trait::async_trait]
impl temps_core::SandboxApiTokenIssuer for DeploymentTokenService {
    async fn issue_for_sandbox(
        &self,
        scope: &temps_core::SandboxApiTokenScope,
    ) -> Result<temps_core::IssuedSandboxApiToken, temps_core::SandboxApiTokenError> {
        match self.create_sandbox_token(scope).await {
            Ok((token_id, token)) => Ok(temps_core::IssuedSandboxApiToken { token_id, token }),
            Err(
                error @ (DeploymentTokenServiceError::ProjectNotFound { .. }
                | DeploymentTokenServiceError::EnvironmentNotInProject { .. }
                | DeploymentTokenServiceError::EmptyPermissions { .. }
                | DeploymentTokenServiceError::SandboxNotIssuable { .. }),
            ) => Err(temps_core::SandboxApiTokenError::InvalidScope {
                sandbox_public_id: scope.sandbox_public_id.clone(),
                project_id: scope.project_id,
                environment_id: scope.environment_id,
                reason: error.to_string(),
            }),
            Err(error) => Err(temps_core::SandboxApiTokenError::Failed {
                sandbox_public_id: scope.sandbox_public_id.clone(),
                reason: error.to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod api_access_tests;
#[cfg(test)]
pub(crate) mod tests;
