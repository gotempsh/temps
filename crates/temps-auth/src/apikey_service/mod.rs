// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::permissions::{Permission, Role};
use chrono::Utc;
use rand::RngExt;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseTransaction, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_core::UtcDateTime;
use temps_database::DbConnection;
use temps_entities::api_keys::{ActiveModel as ApiKeyActiveModel, Entity as ApiKeyEntity};
use temps_entities::users;
use thiserror::Error;
use tracing::warn;

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use temps_core::{
    CredentialLimits, CredentialLimitsError, CredentialLimitsProvider, CredentialLimitsSlot,
};
use utoipa::ToSchema;

mod caller;
pub mod source;

use caller::{lock_target_and_caller, CallerBounds};
pub use caller::{CallerCredential, KeyCaller};

pub use source::MAX_ALLOWED_CIDRS;

/// How many days before its expiry an active key counts as expiring soon.
pub const API_KEY_EXPIRING_SOON_DAYS: i64 = 30;

/// How long a key lives when its creator names no `expires_at` (ADR-137).
/// It was a year; a forgotten key now stops working after a quarter. A
/// creator who wants longer says so with an explicit `expires_at`, and keys
/// created before the change keep the expiry they were given.
pub const DEFAULT_API_KEY_LIFETIME_DAYS: i64 = 90;

/// Prefix of an agent key: an API key scoped to one vault bundle (ADR-132).
pub const AGENT_KEY_PREFIX: &str = "tkv_";

/// The longest an agent key may live, counted from its creation.
pub const AGENT_KEY_MAX_DAYS: i64 = 90;

/// What [`AgentKeyChangeListener::agent_key_changed`] returns.
pub type AgentKeyCutFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AgentKeyCutError>> + Send + 'a>>;

/// Told when an agent key changed through the API keys endpoints (rotated,
/// deactivated, deleted, its expiry moved). The database already ended or cut
/// the key's sessions in the same transaction; this asks whoever serves them
/// (the agent proxy) to stop serving the ended ones now rather than at its
/// next pass, and resolves once it has, or fails if it could not confirm
/// that within its own bounded deadline.
pub trait AgentKeyChangeListener: Send + Sync {
    fn agent_key_changed(&self, api_key_id: i32) -> AgentKeyCutFuture<'_>;
}

/// The agent proxy did not confirm that an agent key's ended sessions are
/// cut. The key change itself is committed.
#[derive(Debug, thiserror::Error)]
#[error("The agent proxy has not confirmed that agent key {api_key_id}'s ended sessions are cut: {source}")]
pub struct AgentKeyCutError {
    pub api_key_id: i32,
    #[source]
    pub source: Box<dyn std::error::Error + Send + Sync>,
}

/// A key's enabled and expiry state at the time of the response, computed by
/// the service so every client classifies a key the same way. `active` does
/// not by itself mean a request with the key is accepted: validation also
/// checks the key's owner and scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApiKeyStatus {
    /// Enabled by its owner and not expired.
    Active,
    /// Its expiry has passed. Takes precedence over `inactive`: activating
    /// an expired key does not clear it.
    Expired,
    /// Deactivated by its owner and not yet expired.
    Inactive,
}

impl ApiKeyStatus {
    /// The status a key has at `now`. A key expires at the instant of its
    /// `expires_at`, matching the `expires_at > now` check in validation.
    pub fn at(is_active: bool, expires_at: Option<UtcDateTime>, now: UtcDateTime) -> Self {
        if expires_at.is_some_and(|expires_at| expires_at <= now) {
            Self::Expired
        } else if is_active {
            Self::Active
        } else {
            Self::Inactive
        }
    }
}

/// An active key whose expiry falls within the next
/// [`API_KEY_EXPIRING_SOON_DAYS`] days.
pub fn api_key_expiring_soon(
    status: ApiKeyStatus,
    expires_at: Option<UtcDateTime>,
    now: UtcDateTime,
) -> bool {
    status == ApiKeyStatus::Active
        && expires_at.is_some_and(|expires_at| {
            expires_at <= now + chrono::Duration::days(API_KEY_EXPIRING_SOON_DAYS)
        })
}

// Response DTOs
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ApiKeyResponse {
    pub id: i32,
    /// ID of the instance admin who issued this key for its owner, when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by_user_id: Option<i32>,
    pub name: String,
    pub key_prefix: String,
    pub role_type: String,
    pub permissions: Option<Vec<String>>,
    /// Whether the owner has enabled the key. `status` combines this with
    /// the expiry: an enabled key past its expiry is `expired`.
    pub is_active: bool,
    pub status: ApiKeyStatus,
    /// Active and expiring within `ApiKeySummary.expiring_soon_days` days.
    pub expiring_soon: bool,
    #[schema(value_type = Option<String>, format = "date-time", example = "2030-12-31T23:59:59Z")]
    pub expires_at: Option<UtcDateTime>,
    #[schema(value_type = Option<String>, format = "date-time", example = "2024-01-01T00:00:00Z")]
    pub last_used_at: Option<UtcDateTime>,
    #[schema(value_type = String, format = "date-time", example = "2024-01-01T00:00:00Z")]
    pub created_at: UtcDateTime,
    /// Immutable optional deployment resource scope.
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    /// The source networks a request presenting this key must come from, as
    /// canonical CIDRs. `null`: the key works from any address.
    #[schema(example = json!(["203.0.113.0/24", "2001:db8::/32"]))]
    pub allowed_cidrs: Option<Vec<String>>,
    /// It never expires although new keys have to, or has longer to live than
    /// one made now could. It keeps working. Set in the list of keys only.
    #[serde(default)]
    pub outside_limits: bool,
    /// Active and not used for the `unused_warning_days` of
    /// `GET /api-keys/limits`. Set in the list of keys only.
    #[serde(default)]
    pub unused: bool,
}

impl ApiKeyResponse {
    /// Marks what `limits` point out about an active key. `rotated_at` is
    /// when its secret was last rotated: a key not used since counts from
    /// then, and one never rotated from its creation. Not from its last
    /// edit, or renaming a key nobody uses would hide it again.
    fn judged_by(
        mut self,
        limits: &CredentialLimits,
        rotated_at: Option<UtcDateTime>,
        now: UtcDateTime,
    ) -> Self {
        if self.status == ApiKeyStatus::Active {
            self.outside_limits = limits.is_exceeded_at(self.expires_at, now);
            let since = self.last_used_at.or(rotated_at).unwrap_or(self.created_at);
            self.unused = limits.is_unused_at(since, now);
        }
        self
    }

    /// Builds the response with the key's status as of `now`.
    pub fn from_model_at(model: temps_entities::api_keys::Model, now: UtcDateTime) -> Self {
        let status = ApiKeyStatus::at(model.is_active, model.expires_at, now);
        Self {
            id: model.id,
            created_by_user_id: model.created_by_user_id,
            project_id: model.project_id,
            environment_id: model.environment_id,
            name: model.name,
            key_prefix: model.key_prefix,
            role_type: model.role_type,
            permissions: model
                .permissions
                .and_then(|p| serde_json::from_str(&p).ok()),
            is_active: model.is_active,
            status,
            expiring_soon: api_key_expiring_soon(status, model.expires_at, now),
            expires_at: model.expires_at,
            last_used_at: model.last_used_at,
            created_at: model.created_at,
            allowed_cidrs: model.allowed_cidrs,
            outside_limits: false,
            unused: false,
        }
    }
}

impl From<temps_entities::api_keys::Model> for ApiKeyResponse {
    fn from(model: temps_entities::api_keys::Model) -> Self {
        Self::from_model_at(model, Utc::now())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateApiKeyResponse {
    pub id: i32,
    /// ID of the instance admin who issued this key for its owner, when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by_user_id: Option<i32>,
    pub name: String,
    pub key_prefix: String,
    pub role_type: String,
    pub permissions: Option<Vec<String>>,
    pub api_key: String, // Only returned on creation
    #[schema(value_type = Option<String>, format = "date-time", example = "2030-12-31T23:59:59Z")]
    pub expires_at: Option<UtcDateTime>,
    #[schema(value_type = String, format = "date-time", example = "2024-01-01T00:00:00Z")]
    pub created_at: UtcDateTime,
    /// Immutable optional deployment resource scope.
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    /// The source networks a request presenting this key must come from, as
    /// canonical CIDRs. `null`: the key works from any address.
    #[schema(example = json!(["203.0.113.0/24"]))]
    pub allowed_cidrs: Option<Vec<String>>,
    /// Set only when rotating: the key took on the stricter networks or
    /// expiry of the API key that rotated it, or the agent proxy has not
    /// confirmed that an agent key's ended sessions are cut. The rotation
    /// stands (this response carries its new secret).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Counts over all of the caller's keys, not just the returned page. Every key
/// is exactly one of `active`, `expired` or `inactive`, so they add up to the
/// list's `total`; `expiring_soon` is the part of `active` that expires within
/// `expiring_soon_days` days.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ApiKeySummary {
    pub active: u64,
    pub expired: u64,
    pub inactive: u64,
    pub expiring_soon: u64,
    pub expiring_soon_days: i64,
}

impl ApiKeySummary {
    /// Every key counted, the sum of the three statuses.
    pub fn total(&self) -> u64 {
        self.active
            .saturating_add(self.expired)
            .saturating_add(self.inactive)
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ApiKeyListResponse {
    pub api_keys: Vec<ApiKeyResponse>,
    /// Every key the caller owns, across all pages.
    pub total: u64,
    pub summary: ApiKeySummary,
}

#[derive(Debug, sea_orm::FromQueryResult)]
struct ApiKeySummaryRow {
    active: i64,
    expired: i64,
    inactive: i64,
    expiring_soon: i64,
}

// Request DTOs
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateApiKeyRequest {
    pub name: String,
    #[schema(example = "admin")]
    pub role_type: String,
    #[schema(example = json!(["projects:read", "deployments:read"]))]
    pub permissions: Option<Vec<String>>,
    /// When the key stops working. Left out, the key expires
    /// `DEFAULT_API_KEY_LIFETIME_DAYS` (90) days after it is created.
    #[schema(value_type = Option<String>, format = "date-time", example = "2030-12-31T23:59:59Z")]
    pub expires_at: Option<UtcDateTime>,
    /// Immutable optional deployment resource scope.
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    /// Source networks the key may be used from (IP addresses or IPv4/IPv6
    /// CIDRs, at most 32). Left out or empty, the key works from any
    /// address. When an API key that has a list itself issues the key, a
    /// list left out is that key's own, and one given must lie within it.
    #[serde(default)]
    #[schema(example = json!(["203.0.113.0/24", "2001:db8::/32"]))]
    pub allowed_cidrs: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct UpdateApiKeyRequest {
    pub name: Option<String>,
    pub is_active: Option<bool>,
    /// Must equal the key's current permissions: they are fixed at creation.
    #[schema(example = json!(["projects:read", "deployments:read"]))]
    pub permissions: Option<Vec<String>>,
    /// `Some(Some(t))` sets a new future expiry, `Some(None)` is an explicit
    /// `null` (refused for a key that has an expiry), `None` keeps it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "explicit_null"
    )]
    #[schema(value_type = Option<String>, format = "date-time", example = "2030-12-31T23:59:59Z")]
    pub expires_at: Option<Option<UtcDateTime>>,
    /// Replaces the source networks the key may be used from. An empty list
    /// removes the restriction; leaving the field out keeps the stored one.
    /// An API key can only narrow the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = json!(["203.0.113.0/24"]))]
    pub allowed_cidrs: Option<Vec<String>>,
}

/// Validates a requested source list for key `name`, in canonical form.
fn normalize_sources(
    name: &str,
    requested: &[String],
) -> Result<Option<Vec<String>>, ApiKeyServiceError> {
    source::normalize_allowed_cidrs(requested).map_err(|error| match error {
        source::AllowedCidrsError::TooMany { count } => ApiKeyServiceError::TooManyAllowedCidrs {
            name: name.to_string(),
            count,
        },
        source::AllowedCidrsError::Invalid { entry, reason } => {
            ApiKeyServiceError::InvalidAllowedCidr {
                name: name.to_string(),
                entry,
                reason,
            }
        }
    })
}

/// `Some(None)` for an explicit `null`, `None` when the field is absent.
pub(crate) fn explicit_null<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Longest accepted API key name, in characters.
pub const API_KEY_NAME_MAX_CHARS: usize = 255;

/// Trims a requested key name and checks it is usable.
fn normalize_key_name(name: &str) -> Result<String, ApiKeyServiceError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ApiKeyServiceError::InvalidName {
            reason: "the name is blank",
        });
    }
    if name.chars().count() > API_KEY_NAME_MAX_CHARS {
        return Err(ApiKeyServiceError::InvalidName {
            reason: "the name is longer than 255 characters",
        });
    }
    Ok(name.to_string())
}

/// Refuses an expiry that has already passed: the key could never work.
fn require_future_expiry(name: &str, expires_at: UtcDateTime) -> Result<(), ApiKeyServiceError> {
    if expires_at <= Utc::now() {
        return Err(ApiKeyServiceError::ExpiryInPast {
            name: name.to_string(),
            expires_at,
        });
    }
    Ok(())
}

/// A permission list in a form two lists can be compared in.
fn permission_set(permissions: &[String]) -> std::collections::BTreeSet<&str> {
    permissions.iter().map(|p| p.trim()).collect()
}

#[derive(Error, Debug)]
pub enum ApiKeyServiceError {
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

    #[error("API key name is invalid: {reason}")]
    InvalidName { reason: &'static str },

    #[error(
        "expires_at {} is in the past; use a future time for API key '{name}'",
        expires_at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
    )]
    ExpiryInPast {
        name: String,
        expires_at: UtcDateTime,
    },

    #[error(
        "permissions are only used with role_type custom; role '{role_type}' carries its own \
         permissions, so leave permissions out or use role_type custom"
    )]
    PermissionsNeedCustomRole { role_type: String },

    #[error(
        "permissions of API key {api_key_id} cannot change after it is created; create a new \
         key with the permissions it needs, then delete this one"
    )]
    PermissionsImmutable { api_key_id: i32 },

    #[error(
        "the expiry of API key {api_key_id} cannot be removed: API keys always expire; send a \
         future expires_at to extend it"
    )]
    ExpiryRequired { api_key_id: i32 },

    #[error("allowed_cidrs entry '{entry}' of API key '{name}' is invalid: {reason}")]
    InvalidAllowedCidr {
        name: String,
        entry: String,
        reason: &'static str,
    },

    #[error(
        "API key '{name}' lists {count} allowed source networks; the maximum is {MAX_ALLOWED_CIDRS}"
    )]
    TooManyAllowedCidrs { name: String, count: usize },

    /// The key is valid but was presented from an address outside its
    /// `allowed_cidrs`. Says which key, never the address list.
    #[error("API key {api_key_id} is not accepted from this source address")]
    SourceNotAllowed { api_key_id: i32 },

    #[error("API key owner user {owner_user_id} does not exist")]
    OwnerNotFound { owner_user_id: i32 },

    #[error("API key owner user {owner_user_id} is inactive")]
    OwnerInactive { owner_user_id: i32 },

    #[error("A key for user {owner_user_id} must use role_type custom with explicit permissions")]
    OwnerRequiresCustomRole { owner_user_id: i32 },

    #[error(
        "API key {api_key_id} records that user {key_creator_id} issued it, and API key \
         {calling_key_id}, used to rotate it, was issued by user {caller_creator_id}; the key \
         records one of them, so rotate it from your session or with a key you made yourself"
    )]
    RotationDropsKeyCreator {
        api_key_id: i32,
        key_creator_id: i32,
        calling_key_id: i32,
        caller_creator_id: i32,
    },

    #[error(
        "API key {calling_key_id} was issued by user {key_creator_id}, so a key made with it for \
         user {owner_user_id} would have two people behind it besides its owner, and a key \
         records one; use your session or a key you made yourself"
    )]
    CallingKeyIssuedByAnother {
        calling_key_id: i32,
        key_creator_id: i32,
        owner_user_id: i32,
    },

    #[error("Cannot grant permission '{permission}': API key owner user {owner_user_id} does not hold it")]
    OwnerPermissionExceeded {
        owner_user_id: i32,
        permission: Permission,
    },

    #[error(
        "API key '{name}' cannot use role {role_type}: agent keys are issued from a vault \
         (POST /api/vaults/{{vault_id}}/agent-keys), never through the API keys endpoint"
    )]
    AgentKeyIssuedFromVault { name: String, role_type: String },

    #[error(
        "agent key {api_key_id} must expire within {AGENT_KEY_MAX_DAYS} days of its creation \
         ({latest}); issue a new key instead of extending this one"
    )]
    AgentKeyExpiryTooLate {
        api_key_id: i32,
        latest: chrono::DateTime<Utc>,
    },

    #[error(
        "agent key '{name}' must expire within {AGENT_KEY_MAX_DAYS} days ({latest} at the latest)"
    )]
    AgentKeyLifetimeTooLong {
        name: String,
        latest: chrono::DateTime<Utc>,
    },

    #[error(
        "API key '{name}' must expire within {max_days} days of its creation ({} at the \
         latest), the longest this server allows",
        latest.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    )]
    LifetimeTooLong {
        name: String,
        max_days: u32,
        latest: UtcDateTime,
    },

    #[error(transparent)]
    Limits(#[from] CredentialLimitsError),

    #[error(
        "agent key {api_key_id} was revoked, which ended its vault link and sessions; \
         issue a new key instead of reactivating it"
    )]
    AgentKeyRevoked { api_key_id: i32 },

    #[error(
        "only an instance administrator can {action} agent key {api_key_id}; agent keys \
         are issued and managed by administrators"
    )]
    AgentKeyAdminOnly {
        api_key_id: i32,
        action: &'static str,
    },

    #[error(
        "an API key can only narrow the networks API key {api_key_id} may be used from; \
         widening or clearing them needs a person signed in to the console"
    )]
    NetworksWidenedByMachine { api_key_id: i32 },

    #[error(
        "widening or clearing the networks API key {api_key_id} may be used from needs a \
         recent verification of the person making the change"
    )]
    NetworksWideningUnconfirmed { api_key_id: i32 },

    #[error(
        "API key {caller_key_id} may only be used from {allowed}, so a key it issues or \
         rotates must be limited to those networks or a part of them"
    )]
    NetworksExceedCaller { caller_key_id: i32, allowed: String },

    #[error(
        "API key {caller_key_id} expires at {latest}, so it can neither extend a key past \
         that nor issue one that lives longer"
    )]
    ExpiryExceedsCaller {
        caller_key_id: i32,
        latest: chrono::DateTime<Utc>,
    },
}

impl ApiKeyServiceError {
    pub fn to_problem(&self) -> Problem {
        match self {
            ApiKeyServiceError::DatabaseError(e) => {
                ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .type_("https://temps.sh/probs/database-error")
                    .title("Database Error")
                    .detail(format!("A database error occurred: {}", e))
                    .value("error_code", "DATABASE_ERROR")
                    .build()
            }
            ApiKeyServiceError::NotFound(msg) => ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/api-key-not-found")
                .title("API Key Not Found")
                .detail(msg.clone())
                .value("error_code", "API_KEY_NOT_FOUND")
                .build(),
            ApiKeyServiceError::ValidationError(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .type_("https://temps.sh/probs/validation-error")
                .title("Validation Error")
                .detail(msg.clone())
                .value("error_code", "VALIDATION_ERROR")
                .build(),
            ApiKeyServiceError::Unauthorized(msg) => ErrorBuilder::new(StatusCode::UNAUTHORIZED)
                .type_("https://temps.sh/probs/unauthorized")
                .title("Unauthorized")
                .detail(msg.clone())
                .value("error_code", "UNAUTHORIZED")
                .build(),
            ApiKeyServiceError::Conflict(msg) => ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/conflict")
                .title("Conflict")
                .detail(msg.clone())
                .value("error_code", "CONFLICT")
                .build(),
            ApiKeyServiceError::InternalServerError(msg) => {
                ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .type_("https://temps.sh/probs/internal-server-error")
                    .title("Internal Server Error")
                    .detail(msg.clone())
                    .value("error_code", "INTERNAL_SERVER_ERROR")
                    .build()
            }
            // The same answer an unknown key gets: a caller outside the
            // allowed networks learns nothing about the key it presented.
            ApiKeyServiceError::SourceNotAllowed { .. } => {
                ErrorBuilder::new(StatusCode::UNAUTHORIZED)
                    .type_("https://temps.sh/probs/unauthorized")
                    .title("Unauthorized")
                    .detail("Invalid API key")
                    .value("error_code", "UNAUTHORIZED")
                    .build()
            }
            ApiKeyServiceError::InvalidName { .. }
            | ApiKeyServiceError::ExpiryInPast { .. }
            | ApiKeyServiceError::InvalidAllowedCidr { .. }
            | ApiKeyServiceError::TooManyAllowedCidrs { .. }
            | ApiKeyServiceError::PermissionsNeedCustomRole { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .type_("https://temps.sh/probs/validation-error")
                    .title("Validation Error")
                    .detail(self.to_string())
                    .value("error_code", "VALIDATION_ERROR")
                    .build()
            }
            ApiKeyServiceError::OwnerNotFound { .. } => ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/api-key-owner-not-found")
                .title("API Key Owner Not Found")
                .detail(self.to_string())
                .build(),
            ApiKeyServiceError::OwnerInactive { .. } => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .type_("https://temps.sh/probs/api-key-owner-inactive")
                .title("API Key Owner Inactive")
                .detail(self.to_string())
                .build(),
            ApiKeyServiceError::OwnerRequiresCustomRole { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .type_("https://temps.sh/probs/api-key-owner-requires-custom-role")
                    .title("Custom Role Required")
                    .detail(self.to_string())
                    .build()
            }
            ApiKeyServiceError::CallingKeyIssuedByAnother { .. }
            | ApiKeyServiceError::RotationDropsKeyCreator { .. } => {
                ErrorBuilder::new(StatusCode::FORBIDDEN)
                    .type_("https://temps.sh/probs/api-key-issued-by-another-user")
                    .title("Use A Key You Made Yourself")
                    .detail(self.to_string())
                    .build()
            }
            ApiKeyServiceError::AgentKeyIssuedFromVault { .. }
            | ApiKeyServiceError::AgentKeyExpiryTooLate { .. }
            | ApiKeyServiceError::AgentKeyLifetimeTooLong { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .type_("https://temps.sh/probs/agent-key-invalid")
                    .title("Invalid Agent Key Change")
                    .detail(self.to_string())
                    .build()
            }
            ApiKeyServiceError::AgentKeyRevoked { .. } => ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/agent-key-revoked")
                .title("Agent Key Revoked")
                .detail(self.to_string())
                .build(),
            ApiKeyServiceError::AgentKeyAdminOnly { .. } => {
                ErrorBuilder::new(StatusCode::FORBIDDEN)
                    .type_("https://temps.sh/probs/agent-key-admin-only")
                    .title("Agent Keys Are Managed By Administrators")
                    .detail(self.to_string())
                    .build()
            }
            ApiKeyServiceError::NetworksWidenedByMachine { .. }
            | ApiKeyServiceError::NetworksExceedCaller { .. } => {
                ErrorBuilder::new(StatusCode::FORBIDDEN)
                    .type_("https://temps.sh/probs/api-key-exceeds-caller")
                    .title("API Key Exceeds Its Caller")
                    .detail(self.to_string())
                    .value("error_code", "API_KEY_EXCEEDS_CALLER")
                    .build()
            }
            ApiKeyServiceError::ExpiryExceedsCaller { latest, .. } => {
                ErrorBuilder::new(StatusCode::FORBIDDEN)
                    .type_("https://temps.sh/probs/api-key-exceeds-caller")
                    .title("API Key Exceeds Its Caller")
                    .detail(self.to_string())
                    .value("error_code", "API_KEY_EXCEEDS_CALLER")
                    // What tells a client this refusal is about the expiry.
                    .value(
                        "latest_expires_at",
                        latest.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    )
                    .build()
            }
            ApiKeyServiceError::NetworksWideningUnconfirmed { .. } => {
                ErrorBuilder::new(StatusCode::PRECONDITION_REQUIRED)
                    .type_("https://temps.sh/probs/step-up-required")
                    .title("Verification Required")
                    .detail(self.to_string())
                    .value("error_code", "STEP_UP_REQUIRED")
                    .build()
            }
            ApiKeyServiceError::OwnerPermissionExceeded { .. } => {
                ErrorBuilder::new(StatusCode::FORBIDDEN)
                    .type_("https://temps.sh/probs/permission-ceiling-exceeded")
                    .title("Forbidden")
                    .detail(self.to_string())
                    .value("error_code", "PERMISSION_CEILING_EXCEEDED")
                    .build()
            }
            ApiKeyServiceError::PermissionsImmutable { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .type_("https://temps.sh/probs/api-key-permissions-immutable")
                    .title("API Key Permissions Cannot Change")
                    .detail(self.to_string())
                    .value("error_code", "API_KEY_PERMISSIONS_IMMUTABLE")
                    .build()
            }
            ApiKeyServiceError::LifetimeTooLong {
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
            ApiKeyServiceError::Limits(error) => credential_limits_problem(error),
            ApiKeyServiceError::ExpiryRequired { .. } => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .type_("https://temps.sh/probs/api-key-expiry-required")
                .title("API Key Expiry Required")
                .detail(self.to_string())
                .value("error_code", "API_KEY_EXPIRY_REQUIRED")
                .build(),
        }
    }
}

/// The Problem for limits that could not be read: nothing was issued.
pub fn credential_limits_problem(error: &CredentialLimitsError) -> Problem {
    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
        .type_("https://temps.sh/probs/credential-limits-unavailable")
        .title("Credential Limits Unavailable")
        .detail(error.to_string())
        .build()
}

/// Check the expiry a key is about to get against the server's limit, counted
/// from `created_at`, and the expiry of the key that asks for it, at once.
/// Past both, the refusal is about the one that ends first: a client that
/// asks again for the date it names gets the key.
fn require_allowed_expiry(
    limits: &CredentialLimits,
    caller: Option<&CallerBounds>,
    name: &str,
    created_at: UtcDateTime,
    expires_at: UtcDateTime,
) -> Result<(), ApiKeyServiceError> {
    match limits.exceeded_by(created_at, expires_at) {
        Some(latest) if caller.is_none_or(|caller| caller.outlives(latest)) => {
            Err(ApiKeyServiceError::LifetimeTooLong {
                name: name.to_string(),
                max_days: limits.max_lifetime_days.unwrap_or_default(),
                latest,
            })
        }
        Some(_) | None => caller.map_or(Ok(()), |caller| caller.check_expiry(expires_at)),
    }
}

/// A validated key retains its immutable scope through authentication adapters.
pub struct ValidatedApiKey {
    pub user: users::Model,
    pub role: Option<Role>,
    pub permissions: Option<Vec<Permission>>,
    pub name: String,
    pub id: i32,
    pub scope: Option<temps_authz::ApiKeyScope>,
    /// The vault bundle of an agent key (`tkv_`).
    pub bundle_id: Option<String>,
    /// Which secret of an agent key authenticated, for its session starts.
    pub credential: Option<temps_authz::AgentKeyCredential>,
    /// The address the key was presented from.
    pub source_ip: Option<std::net::IpAddr>,
}

impl ValidatedApiKey {
    pub fn into_auth_context(self) -> crate::context::AuthContext {
        crate::context::AuthContext::new_api_key(
            self.user,
            self.role,
            self.permissions,
            self.name,
            self.id,
        )
        .with_api_key_scope(self.scope)
        .with_api_key_bundle(self.bundle_id)
        .with_agent_key_credential(self.credential)
        .with_api_key_source(self.source_ip)
    }
}

/// A request for a new key that passed the checks which need no database.
struct ValidatedKey {
    /// With its name normalized.
    request: CreateApiKeyRequest,
    /// The permissions of a custom key, as stored.
    permissions_json: Option<String>,
    /// The networks asked for, normalized. The outer `None` is a request
    /// that names none.
    requested_cidrs: Option<Option<Vec<String>>>,
}

pub struct ApiKeyService {
    db: Arc<DbConnection>,
    /// Throttles `last_used_at` writes so repeated validations of the same
    /// key within the window skip the DB write entirely. See
    /// [`crate::last_used_throttle`].
    last_used_throttle: crate::last_used_throttle::LastUsedThrottle,
    /// Says how long a key may live and when one counts as unused. Asked in
    /// every operation that makes, extends, rotates or lists keys.
    credential_limits: Arc<dyn CredentialLimitsProvider>,
}

impl ApiKeyService {
    /// A service under the default limits: no longest lifetime, and a key
    /// nobody used for 90 days is pointed out. The server's own instances
    /// get the registered provider through [`Self::with_credential_limits`].
    pub fn new(db: Arc<DbConnection>) -> Self {
        Self {
            db,
            last_used_throttle: crate::last_used_throttle::LastUsedThrottle::new(
                crate::last_used_throttle::LAST_USED_UPDATE_INTERVAL,
            ),
            credential_limits: Arc::new(CredentialLimitsSlot::new()),
        }
    }

    /// Hold every key this service makes, extends or rotates to what
    /// `provider` returns.
    pub fn with_credential_limits(mut self, provider: Arc<dyn CredentialLimitsProvider>) -> Self {
        self.credential_limits = provider;
        self
    }

    /// The limits in force now, as the provider reports them.
    pub async fn credential_limits(&self) -> Result<CredentialLimits, ApiKeyServiceError> {
        Ok(self.credential_limits.limits().await?)
    }

    async fn validate_scope<C: sea_orm::ConnectionTrait>(
        connection: &C,
        key_name: &str,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        lock: bool,
    ) -> Result<(), ApiKeyServiceError> {
        let Some(project_id) = project_id else {
            if let Some(environment_id) = environment_id {
                return Err(ApiKeyServiceError::ValidationError(format!(
                    "API key '{key_name}' needs a project scope for environment {environment_id}"
                )));
            }
            return Ok(());
        };
        if project_id <= 0 || environment_id.is_some_and(|id| id <= 0) {
            return Err(ApiKeyServiceError::ValidationError(format!(
                "API key '{key_name}' requires positive project and environment IDs"
            )));
        }
        let query = temps_entities::projects::Entity::find_by_id(project_id)
            .filter(temps_entities::projects::Column::DeletedAt.is_null())
            .filter(temps_entities::projects::Column::IsDeleted.eq(false));
        let query = if lock { query.lock_shared() } else { query };
        if query.one(connection).await?.is_none() {
            return Err(ApiKeyServiceError::NotFound(format!(
                "Project {project_id} for API key '{key_name}' was not found"
            )));
        }
        if let Some(environment_id) = environment_id {
            let query = temps_entities::environments::Entity::find_by_id(environment_id)
                .filter(temps_entities::environments::Column::ProjectId.eq(project_id))
                .filter(temps_entities::environments::Column::DeletedAt.is_null());
            let query = if lock { query.lock_shared() } else { query };
            if query.one(connection).await?.is_none() {
                return Err(ApiKeyServiceError::NotFound(format!("Active environment {environment_id} in project {project_id} for API key '{key_name}' was not found")));
            }
        }
        Ok(())
    }

    /// Create a key for `user_id`, asked for by a person or by Temps itself.
    /// A request an API key made goes through
    /// [`Self::create_api_key_as`], which holds the new key to that one.
    pub async fn create_api_key(
        &self,
        user_id: i32,
        request: CreateApiKeyRequest,
    ) -> Result<CreateApiKeyResponse, ApiKeyServiceError> {
        self.create_key(user_id, None, request, None).await
    }

    /// Create a key for `user_id` on `caller`'s request. An API key issues
    /// only keys limited to its own networks and lifetime.
    ///
    /// Somebody who issued the calling key holds its secret, so they may be
    /// the one asking and may keep the new secret too: the new key records
    /// the same creator, and nobody approves what their own keys ask for
    /// (ADR-136).
    pub(crate) async fn create_api_key_as(
        &self,
        user_id: i32,
        request: CreateApiKeyRequest,
        caller: KeyCaller,
    ) -> Result<CreateApiKeyResponse, ApiKeyServiceError> {
        self.create_key(user_id, None, request, caller.api_key_id())
            .await
    }

    /// [`Self::create_api_key`] inside the caller's transaction, for a caller
    /// that commits something else with the key, such as its audit record.
    /// The key does not exist until `txn` commits.
    pub async fn create_api_key_in(
        &self,
        txn: &DatabaseTransaction,
        user_id: i32,
        request: CreateApiKeyRequest,
    ) -> Result<CreateApiKeyResponse, ApiKeyServiceError> {
        let validated = Self::validate_new_key(user_id, request)?;
        let limits = self.credential_limits().await?;
        self.insert_key(txn, user_id, None, validated, None, limits)
            .await
    }

    /// Issue a custom key for another user after the caller passes the instance admin guard.
    ///
    /// The key records the caller, who receives its secret. A caller using a
    /// key a third person issued is refused: that person may be the one
    /// asking, the key has room for one of the two, and the one left out
    /// could approve what the new key asks for (ADR-136).
    pub(crate) async fn create_api_key_for_user(
        &self,
        owner_user_id: i32,
        creator_user_id: i32,
        request: CreateApiKeyRequest,
        caller: KeyCaller,
    ) -> Result<CreateApiKeyResponse, ApiKeyServiceError> {
        if request.role_type != "custom" {
            return Err(ApiKeyServiceError::OwnerRequiresCustomRole { owner_user_id });
        }
        self.create_key(
            owner_user_id,
            Some(creator_user_id),
            request,
            caller.api_key_id(),
        )
        .await
    }

    async fn create_key(
        &self,
        user_id: i32,
        created_by_user_id: Option<i32>,
        request: CreateApiKeyRequest,
        caller_key_id: Option<i32>,
    ) -> Result<CreateApiKeyResponse, ApiKeyServiceError> {
        let validated = Self::validate_new_key(user_id, request)?;
        // Asked before the transaction opens, so no lock is held while a
        // provider reads its store.
        let limits = self.credential_limits().await?;
        let txn = self.db.begin().await?;
        let created = self
            .insert_key(
                &txn,
                user_id,
                created_by_user_id,
                validated,
                caller_key_id,
                limits,
            )
            .await?;
        txn.commit().await?;
        Ok(created)
    }

    /// The checks on a new key that need no database.
    fn validate_new_key(
        user_id: i32,
        request: CreateApiKeyRequest,
    ) -> Result<ValidatedKey, ApiKeyServiceError> {
        let name = normalize_key_name(&request.name)?;
        let request = CreateApiKeyRequest { name, ..request };
        if request.role_type == Role::VaultLauncher.to_string() {
            return Err(ApiKeyServiceError::AgentKeyIssuedFromVault {
                name: request.name,
                role_type: request.role_type,
            });
        }
        // Validate role type and permissions
        let permissions_json = if request.role_type == "custom" {
            // For custom role, validate that permissions are provided
            let permissions = match request.permissions.as_ref() {
                Some(permissions) if !permissions.is_empty() => permissions,
                _ => {
                    return Err(ApiKeyServiceError::ValidationError(
                        "Custom role requires at least one permission".to_string(),
                    ));
                }
            };

            // Validate each permission
            for perm_str in permissions {
                if Permission::from_str(perm_str).is_none() {
                    return Err(ApiKeyServiceError::ValidationError(format!(
                        "Invalid permission: {}",
                        perm_str
                    )));
                }
            }

            // Store permissions as JSON string
            Some(serde_json::to_string(&permissions).map_err(|e| {
                ApiKeyServiceError::InternalServerError(format!(
                    "Failed to serialize permissions for API key '{}' of user {}: {}",
                    request.name, user_id, e
                ))
            })?)
        } else {
            // For predefined roles, validate the role exists
            if Role::from_str(&request.role_type).is_none() {
                return Err(ApiKeyServiceError::ValidationError(
                    format!("Invalid role type: {}. Valid roles are: admin, platform_admin, user, reader, api_reader, or custom", request.role_type)
                ));
            }
            // A predefined role carries its own permissions; a list sent
            // with it would otherwise be dropped without a word.
            if request.permissions.as_ref().is_some_and(|p| !p.is_empty()) {
                return Err(ApiKeyServiceError::PermissionsNeedCustomRole {
                    role_type: request.role_type.clone(),
                });
            }
            None
        };

        if let Some(expires_at) = request.expires_at {
            require_future_expiry(&request.name, expires_at)?;
        }
        let requested_cidrs = request
            .allowed_cidrs
            .as_deref()
            .map(|requested| normalize_sources(&request.name, requested))
            .transpose()?;
        temps_authz::ApiKeyScope::from_ids(request.project_id, request.environment_id).map_err(
            |error| {
                ApiKeyServiceError::ValidationError(format!("API key '{}': {error}", request.name))
            },
        )?;
        Ok(ValidatedKey {
            request,
            permissions_json,
            requested_cidrs,
        })
    }

    /// Insert a validated key in `txn`, held to `limits` and to the key that
    /// asked for it (`caller_key_id`).
    async fn insert_key(
        &self,
        txn: &DatabaseTransaction,
        user_id: i32,
        created_by_user_id: Option<i32>,
        validated: ValidatedKey,
        caller_key_id: Option<i32>,
        limits: CredentialLimits,
    ) -> Result<CreateApiKeyResponse, ApiKeyServiceError> {
        let ValidatedKey {
            request,
            permissions_json,
            requested_cidrs,
        } = validated;
        if created_by_user_id.is_some() {
            let owner = users::Entity::find_by_id(user_id)
                .lock_shared()
                .one(txn)
                .await?
                .ok_or(ApiKeyServiceError::OwnerNotFound {
                    owner_user_id: user_id,
                })?;
            if owner.deleted_at.is_some() {
                return Err(ApiKeyServiceError::OwnerInactive {
                    owner_user_id: user_id,
                });
            }
            let owner_role = current_owner_role(txn, user_id).await?;
            for permission in request
                .permissions
                .iter()
                .flatten()
                .filter_map(|name| Permission::from_str(name))
            {
                if !owner_role.has_permission(&permission) {
                    return Err(ApiKeyServiceError::OwnerPermissionExceeded {
                        owner_user_id: user_id,
                        permission,
                    });
                }
            }
        }
        Self::validate_scope(
            txn,
            &request.name,
            request.project_id,
            request.environment_id,
            true,
        )
        .await?;
        // After the scope's rows: deleting an environment locks it, then its keys.
        let caller = CallerBounds::lock(txn, caller_key_id).await?;
        let allowed_cidrs = match &caller {
            Some(caller) => caller.networks_for_issued(requested_cidrs)?,
            None => requested_cidrs.flatten(),
        };
        let now = Utc::now();
        if let Some(expires_at) = request.expires_at {
            require_allowed_expiry(&limits, caller.as_ref(), &request.name, now, expires_at)?;
        }
        let created_by_user_id = match &caller {
            Some(caller) => caller.creator_of_issued(user_id, created_by_user_id)?,
            None => created_by_user_id,
        };
        // Check if name is unique for this user
        let existing_key = ApiKeyEntity::find()
            .filter(temps_entities::api_keys::Column::UserId.eq(user_id))
            .filter(temps_entities::api_keys::Column::Name.eq(&request.name))
            .one(txn)
            .await?;

        if existing_key.is_some() {
            return Err(ApiKeyServiceError::Conflict(
                "API key with this name already exists".to_string(),
            ));
        }

        // Generate API key
        let api_key = self.generate_api_key_for_scope(request.project_id);
        let key_hash = self.hash_api_key(&api_key);
        let key_prefix = api_key.chars().take(8).collect::<String>();

        // An asked-for expiry was checked against both limits above. The
        // default one is brought forward to the server's limit and then to
        // the calling key's own expiry: of the three, the shortest life wins.
        let expires_at = match request.expires_at {
            Some(expires_at) => Some(expires_at),
            None => {
                let default = Some(limits.clamp(
                    now,
                    now + chrono::Duration::days(DEFAULT_API_KEY_LIFETIME_DAYS),
                ));
                match &caller {
                    Some(caller) => caller.capped_expiry(default),
                    None => default,
                }
            }
        };

        let new_api_key = ApiKeyActiveModel {
            project_id: Set(request.project_id),
            environment_id: Set(request.environment_id),
            name: Set(request.name.clone()),
            key_hash: Set(key_hash),
            key_prefix: Set(key_prefix.clone()),
            user_id: Set(user_id),
            created_by_user_id: Set(created_by_user_id),
            role_type: Set(request.role_type.clone()),
            permissions: Set(permissions_json),
            is_active: Set(true),
            expires_at: Set(expires_at),
            last_used_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            allowed_cidrs: Set(allowed_cidrs),
            ..Default::default()
        };

        let api_key_model = new_api_key.insert(txn).await?;

        Ok(CreateApiKeyResponse {
            id: api_key_model.id,
            created_by_user_id: api_key_model.created_by_user_id,
            project_id: api_key_model.project_id,
            environment_id: api_key_model.environment_id,
            name: api_key_model.name,
            key_prefix,
            role_type: api_key_model.role_type,
            permissions: api_key_model
                .permissions
                .and_then(|p| serde_json::from_str(&p).ok()),
            api_key, // Only returned on creation
            expires_at: api_key_model.expires_at,
            created_at: api_key_model.created_at,
            allowed_cidrs: api_key_model.allowed_cidrs,
            warning: None,
        })
    }

    pub async fn list_api_keys(
        &self,
        user_id: i32,
        page: u64,
        page_size: u64,
    ) -> Result<ApiKeyListResponse, ApiKeyServiceError> {
        let now = Utc::now();
        let paginator = ApiKeyEntity::find()
            .filter(temps_entities::api_keys::Column::UserId.eq(user_id))
            .order_by_desc(temps_entities::api_keys::Column::CreatedAt)
            .paginate(self.db.as_ref(), page_size);

        let api_keys_models = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        // The notes are advice and stop nothing, so limits that cannot be
        // read must not hide the list a person needs to find and revoke a
        // key: it is then returned without notes.
        let limits = match self.credential_limits.limits().await {
            Ok(limits) => Some(limits),
            Err(error) => {
                warn!(user_id, %error, "Listing API keys without the notes of the limits");
                None
            }
        };
        let api_keys = api_keys_models
            .into_iter()
            .map(|model| {
                let rotated_at = model.rotated_at;
                // The key Temps gives a managed service ends with the
                // service and is not held to the limits: pointing it out
                // would ask for a fix nobody owes.
                let covered = model.service_id.is_none();
                let key = ApiKeyResponse::from_model_at(model, now);
                match &limits {
                    Some(limits) if covered => key.judged_by(limits, rotated_at, now),
                    _ => key,
                }
            })
            .collect();

        // `total` comes from the same aggregate as the summary, so the counts
        // always add up even when a key is created between the two queries.
        let summary = self.summarize_api_keys(user_id, now).await?;
        let total = summary.total();

        Ok(ApiKeyListResponse {
            api_keys,
            total,
            summary,
        })
    }

    /// Counts the user's keys by status at `now` in one aggregate query, with
    /// the same rules as [`ApiKeyStatus::at`] and [`api_key_expiring_soon`].
    async fn summarize_api_keys(
        &self,
        user_id: i32,
        now: UtcDateTime,
    ) -> Result<ApiKeySummary, ApiKeyServiceError> {
        use sea_orm::{FromQueryResult, Statement};

        let soon = now + chrono::Duration::days(API_KEY_EXPIRING_SOON_DAYS);
        let statement = Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            r#"SELECT
                COUNT(*) FILTER (WHERE is_active AND (expires_at IS NULL OR expires_at > $2)) AS active,
                COUNT(*) FILTER (WHERE expires_at IS NOT NULL AND expires_at <= $2) AS expired,
                COUNT(*) FILTER (WHERE NOT is_active AND (expires_at IS NULL OR expires_at > $2)) AS inactive,
                COUNT(*) FILTER (WHERE is_active AND expires_at > $2 AND expires_at <= $3) AS expiring_soon
            FROM api_keys
            WHERE user_id = $1"#,
            [user_id.into(), now.into(), soon.into()],
        );
        let row = ApiKeySummaryRow::find_by_statement(statement)
            .one(self.db.as_ref())
            .await?;
        let count = |n: i64| u64::try_from(n).unwrap_or(0);
        Ok(row.map_or_else(
            || ApiKeySummary {
                expiring_soon_days: API_KEY_EXPIRING_SOON_DAYS,
                ..ApiKeySummary::default()
            },
            |row| ApiKeySummary {
                active: count(row.active),
                expired: count(row.expired),
                inactive: count(row.inactive),
                expiring_soon: count(row.expiring_soon),
                expiring_soon_days: API_KEY_EXPIRING_SOON_DAYS,
            },
        ))
    }

    pub async fn get_api_key(
        &self,
        user_id: i32,
        api_key_id: i32,
    ) -> Result<ApiKeyResponse, ApiKeyServiceError> {
        let api_key = ApiKeyEntity::find_by_id(api_key_id)
            .filter(temps_entities::api_keys::Column::UserId.eq(user_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| ApiKeyServiceError::NotFound("API key not found".to_string()))?;

        Ok(ApiKeyResponse::from(api_key))
    }

    /// Update one of `user_id`'s keys. What `caller` may change (an agent
    /// key's expiry or networks, an expiry past its own, a wider list of
    /// networks) is decided against the row this transaction locks and
    /// writes, so a concurrent change cannot turn an unchanged value into an
    /// unauthorized one.
    pub async fn update_api_key(
        &self,
        user_id: i32,
        api_key_id: i32,
        request: UpdateApiKeyRequest,
        caller: KeyCaller,
    ) -> Result<ApiKeyResponse, ApiKeyServiceError> {
        // Asked before the row is locked, so the lock is not held while a
        // provider reads its store. Only a longer life needs the answer: a
        // provider that cannot give one must not stop a rename or a
        // shortening, so its error is raised where the limits are applied.
        let limits = match request.expires_at {
            Some(Some(_)) => Some(self.credential_limits.limits().await),
            Some(None) | None => None,
        };
        let txn = self.db.begin().await?;
        // The caller's own limits decide only how late an expiry may be.
        let bounding_key_id = match request.expires_at {
            Some(Some(_)) => caller.api_key_id(),
            Some(None) | None => None,
        };
        let (api_key, bounds) =
            lock_target_and_caller(&txn, user_id, api_key_id, bounding_key_id).await?;

        let name = request
            .name
            .as_deref()
            .map(normalize_key_name)
            .transpose()?;
        // Permissions are fixed at creation. Accepting a different list and
        // answering 200 would report a change that never happened.
        if let Some(requested) = request.permissions.as_deref() {
            let stored: Vec<String> = api_key
                .permissions
                .as_deref()
                .and_then(|p| serde_json::from_str(p).ok())
                .unwrap_or_default();
            if permission_set(requested) != permission_set(&stored) {
                return Err(ApiKeyServiceError::PermissionsImmutable { api_key_id });
            }
        }
        if api_key.bundle_id.is_some() {
            if request.is_active == Some(true) && !api_key.is_active {
                return Err(ApiKeyServiceError::AgentKeyRevoked { api_key_id });
            }
            // Only an administrator moves an agent key's expiry. Sending the
            // stored value back unchanged is allowed for anyone who may edit
            // the key, so a rename does not need an administrator.
            let changes_expiry = match request.expires_at {
                Some(Some(expires_at)) => api_key.expires_at != Some(expires_at),
                Some(None) => api_key.expires_at.is_some(),
                None => false,
            };
            if changes_expiry && !caller.is_admin {
                return Err(ApiKeyServiceError::AgentKeyAdminOnly {
                    api_key_id,
                    action: "change the expiry of",
                });
            }
            if let Some(Some(expires_at)) = request.expires_at {
                let latest = api_key.created_at + chrono::Duration::days(AGENT_KEY_MAX_DAYS);
                if expires_at > latest {
                    return Err(ApiKeyServiceError::AgentKeyExpiryTooLate { api_key_id, latest });
                }
            }
        }
        match request.expires_at {
            // The console's edit form sends the stored expiry back unchanged,
            // even one that has passed; renaming or deactivating an expired key
            // must not require extending it. Only a new expiry must be future.
            Some(Some(expires_at)) if api_key.expires_at == Some(expires_at) => {}
            Some(Some(expires_at)) => {
                let name = name.as_deref().unwrap_or(&api_key.name);
                require_future_expiry(name, expires_at)?;
                // Only a later expiry is held to anything: shortening a key
                // that is over a limit is always allowed.
                if api_key.expires_at.is_some_and(|stored| expires_at > stored) {
                    // An API key extends nothing past its own expiry, and so
                    // never itself. The server's limit is counted from the
                    // key's creation, so that extending it again and again
                    // does not get past it.
                    let limits = limits.transpose()?.unwrap_or_default();
                    require_allowed_expiry(
                        &limits,
                        bounds.as_ref(),
                        name,
                        api_key.created_at,
                        expires_at,
                    )?;
                }
            }
            // Removing an expiry would make the key never expire, which
            // creation does not allow either. `null` for a key without one
            // changes nothing.
            Some(None) if api_key.expires_at.is_some() => {
                return Err(ApiKeyServiceError::ExpiryRequired { api_key_id });
            }
            Some(None) | None => {}
        }

        // `None` keeps the stored list; an empty one removes the restriction.
        let allowed_cidrs = request
            .allowed_cidrs
            .as_deref()
            .map(|requested| normalize_sources(name.as_deref().unwrap_or(&api_key.name), requested))
            .transpose()?;

        // Where an agent key may be used from is its issuer's decision, like
        // its expiry; resending the stored list needs no administrator.
        if api_key.bundle_id.is_some()
            && !caller.is_admin
            && allowed_cidrs
                .as_ref()
                .is_some_and(|requested| *requested != api_key.allowed_cidrs)
        {
            return Err(ApiKeyServiceError::AgentKeyAdminOnly {
                api_key_id,
                action: "change the allowed networks of",
            });
        }

        if let Some(requested) = &allowed_cidrs {
            caller.check_networks(
                api_key_id,
                api_key.allowed_cidrs.as_deref(),
                requested.as_deref(),
            )?;
        }

        // Check if new name conflicts with existing keys
        if let Some(ref new_name) = name {
            if new_name != &api_key.name {
                let existing_key = ApiKeyEntity::find()
                    .filter(temps_entities::api_keys::Column::UserId.eq(user_id))
                    .filter(temps_entities::api_keys::Column::Name.eq(new_name))
                    .filter(temps_entities::api_keys::Column::Id.ne(api_key_id))
                    .one(&txn)
                    .await?;

                if existing_key.is_some() {
                    return Err(ApiKeyServiceError::Conflict(
                        "API key with this name already exists".to_string(),
                    ));
                }
            }
        }

        let stored_expiry = api_key.expires_at;
        let stored_cidrs = api_key.allowed_cidrs.clone();
        let mut api_key_active: ApiKeyActiveModel = api_key.into();

        if let Some(name) = name {
            api_key_active.name = Set(name);
        }
        if let Some(is_active) = request.is_active {
            api_key_active.is_active = Set(is_active);
        }
        // Only a new expiry is written: resending the stored one must not
        // overwrite an expiry another request changed in the meantime.
        if let Some(Some(expires_at)) = request.expires_at {
            if stored_expiry != Some(expires_at) {
                api_key_active.expires_at = Set(Some(expires_at));
            }
        }
        // Like the expiry: resending the stored list writes nothing.
        if let Some(allowed_cidrs) = allowed_cidrs {
            if allowed_cidrs != stored_cidrs {
                api_key_active.allowed_cidrs = Set(allowed_cidrs);
            }
        }
        api_key_active.updated_at = Set(Utc::now());

        let updated_api_key = api_key_active.update(&txn).await?;
        txn.commit().await?;

        Ok(ApiKeyResponse::from(updated_api_key))
    }

    /// Delete one of `user_id`'s keys, returning the deleted key's
    /// (secret-free) description so the caller can audit what was removed.
    pub async fn delete_api_key(
        &self,
        user_id: i32,
        api_key_id: i32,
    ) -> Result<ApiKeyResponse, ApiKeyServiceError> {
        let api_key = ApiKeyEntity::find_by_id(api_key_id)
            .filter(temps_entities::api_keys::Column::UserId.eq(user_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                ApiKeyServiceError::NotFound(format!(
                    "API key {api_key_id} not found for user {user_id}"
                ))
            })?;

        ApiKeyEntity::delete_by_id(api_key.id)
            .exec(self.db.as_ref())
            .await?;

        Ok(ApiKeyResponse::from(api_key))
    }

    pub async fn validate_api_key(
        &self,
        api_key: &str,
    ) -> Result<
        (
            users::Model,
            Option<Role>,
            Option<Vec<Permission>>,
            String,
            i32,
        ),
        ApiKeyServiceError,
    > {
        // No source address: a key that lists allowed networks is refused.
        let validated = self.validate_api_key_with_scope(api_key, None).await?;
        if validated.scope.is_some() || validated.bundle_id.is_some() {
            return Err(ApiKeyServiceError::Unauthorized(
                "Scoped API keys require a scope-aware authentication adapter".into(),
            ));
        }
        Ok((
            validated.user,
            validated.role,
            validated.permissions,
            validated.name,
            validated.id,
        ))
    }

    /// Validate a presented key.
    ///
    /// `source` is the address the request came from, resolved the way
    /// audit logging resolves it (`temps_core::resolve_client_ip_addr`:
    /// forwarded headers count only behind a trusted proxy). It is required
    /// by a key that lists `allowed_cidrs`: such a key is refused from an
    /// address outside them, and from an unknown one. A key without a list
    /// ignores it.
    pub async fn validate_api_key_with_scope(
        &self,
        api_key: &str,
        source: Option<std::net::IpAddr>,
    ) -> Result<ValidatedApiKey, ApiKeyServiceError> {
        let key_hash = self.hash_api_key(api_key);
        let key_prefix = api_key.chars().take(8).collect::<String>();

        let api_key_model = ApiKeyEntity::find()
            .filter(temps_entities::api_keys::Column::KeyHash.eq(&key_hash))
            .filter(temps_entities::api_keys::Column::KeyPrefix.eq(&key_prefix))
            .filter(temps_entities::api_keys::Column::IsActive.eq(true))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| ApiKeyServiceError::Unauthorized("Invalid API key".to_string()))?;

        if api_key.starts_with("tkp_") != api_key_model.project_id.is_some()
            || api_key.starts_with(AGENT_KEY_PREFIX) != api_key_model.bundle_id.is_some()
            || api_key_model.bundle_id.is_some()
                != (api_key_model.role_type == Role::VaultLauncher.to_string())
        {
            return Err(ApiKeyServiceError::Unauthorized(format!(
                "API key {} has an incompatible scope prefix",
                api_key_model.id
            )));
        }
        let validated = Self::current_grant(self.db.as_ref(), &api_key_model, source).await?;
        self.record_last_used(&api_key_model).await;
        Ok(validated)
    }

    /// What the stored key `api_key_model` grants right now to a request from
    /// `source`: refused once it expired, its scope or its owner is gone, or
    /// `source` is outside its networks, and capped by its owner's role.
    ///
    /// The caller has established that the key is active and that it is this
    /// key the request presented. Nothing is recorded as a use of the key.
    pub(crate) async fn current_grant(
        db: &sea_orm::DatabaseConnection,
        api_key_model: &temps_entities::api_keys::Model,
        source: Option<std::net::IpAddr>,
    ) -> Result<ValidatedApiKey, ApiKeyServiceError> {
        let scope = temps_authz::ApiKeyScope::from_ids(
            api_key_model.project_id,
            api_key_model.environment_id,
        )
        .map_err(|error| {
            ApiKeyServiceError::Unauthorized(format!("API key {}: {error}", api_key_model.id))
        })?;
        Self::validate_scope(
            db,
            &api_key_model.name,
            api_key_model.project_id,
            api_key_model.environment_id,
            false,
        )
        .await?;

        // Check if expired
        if let Some(expires_at) = api_key_model.expires_at {
            if expires_at <= Utc::now() {
                return Err(ApiKeyServiceError::Unauthorized(
                    "API key has expired".to_string(),
                ));
            }
        }

        // Before the key counts as used: a request from outside its allowed
        // networks neither authenticates nor stamps `last_used_at`.
        if !source::source_allowed(api_key_model.allowed_cidrs.as_deref(), source) {
            warn!(
                api_key_id = api_key_model.id,
                user_id = api_key_model.user_id,
                key_prefix = %api_key_model.key_prefix,
                source = %source.map_or_else(|| "unknown".to_string(), |ip| ip.to_string()),
                "API key {} was presented from a source address outside its allowed networks",
                api_key_model.id
            );
            return Err(ApiKeyServiceError::SourceNotAllowed {
                api_key_id: api_key_model.id,
            });
        }

        // Get user, excluding soft-deleted users
        let user = users::Entity::find_by_id(api_key_model.user_id)
            .filter(users::Column::DeletedAt.is_null())
            .one(db)
            .await?
            .ok_or_else(|| ApiKeyServiceError::NotFound("User not found or deleted".to_string()))?;

        // Parse role or permissions based on role_type
        let (role, permissions) = if api_key_model.role_type == "custom" {
            // For custom role, parse permissions from JSON
            let perms = if let Some(perms_json) = &api_key_model.permissions {
                let perm_strings: Vec<String> = serde_json::from_str(perms_json).map_err(|_| {
                    ApiKeyServiceError::InternalServerError(
                        "Invalid permissions in database".to_string(),
                    )
                })?;

                let mut permissions = Vec::new();
                for perm_str in perm_strings {
                    if let Some(perm) = Permission::from_str(&perm_str) {
                        permissions.push(perm);
                    }
                }
                Some(permissions)
            } else {
                return Err(ApiKeyServiceError::InternalServerError(
                    "Custom role but no permissions defined".to_string(),
                ));
            };
            (None, perms)
        } else {
            // For predefined roles
            let role = Role::from_str(&api_key_model.role_type).ok_or_else(|| {
                ApiKeyServiceError::InternalServerError("Invalid role type in database".to_string())
            })?;
            (Some(role), None)
        };

        // Bound the stored grant by what the owner holds now, not what they
        // held when the key was minted.
        let owner_role = current_owner_role(db, user.id).await?;
        let (role, permissions) = if role == Some(Role::VaultLauncher) {
            // Vault management is admin-only (ADR-103), so an agent key
            // speaks for its issuer only while that issuer is still an admin.
            if owner_role != Role::Admin {
                return Err(ApiKeyServiceError::Unauthorized(format!(
                    "Agent key {} was issued by user {}, who is no longer an admin",
                    api_key_model.id, user.id
                )));
            }
            (role, permissions)
        } else {
            cap_api_key_grant(role, permissions, &owner_role)
        };

        let credential = api_key_model
            .bundle_id
            .as_ref()
            .map(|_| temps_authz::AgentKeyCredential::new(api_key_model.key_hash.clone()));

        Ok(ValidatedApiKey {
            user,
            role,
            permissions,
            name: api_key_model.name.clone(),
            id: api_key_model.id,
            scope,
            bundle_id: api_key_model.bundle_id.clone(),
            credential,
            source_ip: source,
        })
    }

    /// Record that `api_key` just authenticated a request.
    ///
    /// Writes are throttled per key id so repeated validations within
    /// `LAST_USED_UPDATE_INTERVAL` skip the DB write, except a key's first
    /// use (`last_used_at` still empty), which is always written: the AI
    /// harness onboarding waits on exactly that timestamp, and a throttle
    /// primed under the same id (by the previous secret of a rotated key)
    /// must not hide it. The write is conditioned on the validated secret's
    /// hash. A failed write never fails the request; it is logged and the
    /// throttle entry dropped, so the next request retries.
    async fn record_last_used(&self, api_key: &temps_entities::api_keys::Model) {
        let first_use = api_key.last_used_at.is_none();
        // Always consult the throttle so a first use also starts the window.
        let throttle_allows = self.last_used_throttle.should_update(api_key.id);
        if !(first_use || throttle_allows) {
            return;
        }
        // Bound to the secret that was validated, not just the row: if the key
        // was rotated after validation read it, this matches no row, so the
        // replacement secret is never stamped as used by a request that sent
        // the old one. Zero rows affected is not an error for the request.
        let result = ApiKeyEntity::update_many()
            .col_expr(
                temps_entities::api_keys::Column::LastUsedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(temps_entities::api_keys::Column::Id.eq(api_key.id))
            .filter(temps_entities::api_keys::Column::KeyHash.eq(&api_key.key_hash))
            .exec(self.db.as_ref())
            .await;
        if let Err(error) = result {
            self.last_used_throttle.forget(api_key.id);
            warn!(
                api_key_id = api_key.id,
                user_id = api_key.user_id,
                key_prefix = %api_key.key_prefix,
                first_use,
                error = %error,
                "Failed to record last_used_at for API key {}; the request stays authenticated and the next one retries the write",
                api_key.id
            );
        }
    }

    /// The caller's AI harness connection status.
    ///
    /// Two indexed lookups on the caller's own keys: the dedicated
    /// [`AI_HARNESS_KEY_NAME`](crate::ai_harness::AI_HARNESS_KEY_NAME) key
    /// (names are unique per user), and, only while that key is unused, the
    /// most recently used device-login key created after it. Unlike the
    /// paginated key list it never misses the dedicated key behind newer ones.
    pub async fn ai_harness_status(
        &self,
        user_id: i32,
    ) -> Result<crate::ai_harness::AiHarnessStatusResponse, ApiKeyServiceError> {
        use temps_entities::api_keys::Column;

        let harness_key = ApiKeyEntity::find()
            .filter(Column::UserId.eq(user_id))
            .filter(Column::Name.eq(crate::ai_harness::AI_HARNESS_KEY_NAME))
            .one(self.db.as_ref())
            .await?;

        // The most recently used agent credential (device login or MCP
        // client key) of this user. With a dedicated key, only one created
        // after it counts (see `derive_ai_harness_status`); a used, unexpired
        // dedicated key or a deactivated one decides on its own.
        let agent_key_query = || {
            ApiKeyEntity::find()
                .filter(Column::UserId.eq(user_id))
                .filter(Column::IsActive.eq(true))
                .filter(Column::ProjectId.is_null())
                .filter(
                    Condition::any()
                        .add(Column::Name.starts_with(crate::ai_harness::CLI_DEVICE_KEY_PREFIX))
                        .add(Column::Name.starts_with(crate::ai_harness::MCP_CLIENT_KEY_PREFIX)),
                )
                .filter(Column::LastUsedAt.is_not_null())
                // An expired key is rejected; an older one still valid counts.
                .filter(
                    Condition::any()
                        .add(Column::ExpiresAt.is_null())
                        .add(Column::ExpiresAt.gt(Utc::now())),
                )
                .order_by_desc(Column::LastUsedAt)
        };
        let agent_key = match &harness_key {
            Some(key)
                if key.is_active
                    && (key.last_used_at.is_none() || crate::ai_harness::expired(key)) =>
            {
                agent_key_query()
                    .filter(Column::CreatedAt.gte(key.created_at))
                    .one(self.db.as_ref())
                    .await?
            }
            Some(_) => None,
            None => agent_key_query().one(self.db.as_ref()).await?,
        };

        Ok(crate::ai_harness::derive_ai_harness_status(
            harness_key.as_ref(),
            agent_key.as_ref(),
        ))
    }

    pub async fn deactivate_api_key(
        &self,
        user_id: i32,
        api_key_id: i32,
    ) -> Result<ApiKeyResponse, ApiKeyServiceError> {
        let request = UpdateApiKeyRequest {
            allowed_cidrs: None,
            name: None,
            is_active: Some(false),
            permissions: None,
            expires_at: None,
        };
        // Neither the networks nor the expiry change here.
        let caller = KeyCaller {
            is_admin: false,
            credential: CallerCredential::Machine,
        };
        self.update_api_key(user_id, api_key_id, request, caller)
            .await
    }

    pub async fn activate_api_key(
        &self,
        user_id: i32,
        api_key_id: i32,
    ) -> Result<ApiKeyResponse, ApiKeyServiceError> {
        let request = UpdateApiKeyRequest {
            allowed_cidrs: None,
            name: None,
            is_active: Some(true),
            permissions: None,
            expires_at: None,
        };
        // Neither the networks nor the expiry change here.
        let caller = KeyCaller {
            is_admin: false,
            credential: CallerCredential::Machine,
        };
        self.update_api_key(user_id, api_key_id, request, caller)
            .await
    }

    /// Rotate an API key's secret in place.
    ///
    /// Generates a brand new plaintext secret for the same key record (same
    /// id, name, role/permissions, and expiry policy), overwrites the stored
    /// hash so the old secret stops authenticating immediately, and returns
    /// the new plaintext secret exactly once -- mirroring `create_api_key`'s
    /// "only shown at creation/rotation time" contract.
    ///
    /// For a person's request; one an API key made goes through
    /// [`Self::rotate_api_key_as`].
    pub async fn rotate_api_key(
        &self,
        user_id: i32,
        api_key_id: i32,
    ) -> Result<CreateApiKeyResponse, ApiKeyServiceError> {
        self.rotate_key(user_id, api_key_id, None).await
    }

    /// [`Self::rotate_api_key`] on `caller`'s request. An API key receives
    /// the new secret, so the rotated key is held to the caller's networks
    /// and expiry; `warning` says so when that changed them.
    ///
    /// The rotated key keeps the creator it records, except when the calling
    /// key was issued by somebody else: they may be the one asking and may
    /// learn the new secret, so the key records them from now on. When it
    /// already records a third person the rotation is refused, because a
    /// request that person made with the old secret may be on its way: with
    /// nothing naming them any more, they could approve it (ADR-136).
    ///
    /// What was asked with the old secret and still waits is withdrawn.
    pub(crate) async fn rotate_api_key_as(
        &self,
        user_id: i32,
        api_key_id: i32,
        caller: KeyCaller,
    ) -> Result<CreateApiKeyResponse, ApiKeyServiceError> {
        self.rotate_key(user_id, api_key_id, caller.api_key_id())
            .await
    }

    async fn rotate_key(
        &self,
        user_id: i32,
        api_key_id: i32,
        caller_key_id: Option<i32>,
    ) -> Result<CreateApiKeyResponse, ApiKeyServiceError> {
        // Asked before the rows are locked, so no lock is held while a
        // provider reads its store. Its error is raised only for a key the
        // limits cover.
        let limits = self.credential_limits.limits().await;
        // Locked, so the limits computed below hold for the row written: an
        // expiry another request shortens meanwhile must not be overwritten
        // with the one read before it.
        let txn = self.db.begin().await?;
        let (api_key, bounds) =
            lock_target_and_caller(&txn, user_id, api_key_id, caller_key_id).await?;
        let created_by_user_id = match &bounds {
            Some(bounds) => bounds.creator_of_rotated(&api_key)?,
            None => api_key.created_by_user_id,
        };

        // An agent key keeps its bundle and gets a new tkv_ secret. Its
        // sessions run on the old secret's authority, so the hash change ends
        // them and their grants in this transaction (the
        // access_api_key_change trigger), like a revocation.
        let new_secret = if api_key.bundle_id.is_some() {
            generate_secret(AGENT_KEY_PREFIX)
        } else {
            self.generate_api_key_for_scope(api_key.project_id)
        };
        let key_hash = self.hash_api_key(&new_secret);
        let key_prefix = new_secret.chars().take(8).collect::<String>();
        // The new secret gets no longer life than a new key could have, and
        // an expiry where one is required. The old one stops working either
        // way, so this ends nothing in use. The key Temps gives a managed
        // service is not covered: it ends with the service.
        let now = Utc::now();
        let within_limits = if api_key.service_id.is_none() {
            limits?.rotated_expiry(now, api_key.expires_at)
        } else {
            api_key.expires_at
        };
        // On top of that, a key an API key rotates is held to that key's
        // networks and expiry: the shorter life wins.
        let (allowed_cidrs, expires_at) = match &bounds {
            Some(bounds) => (
                bounds.networks_for_rotated(api_key.allowed_cidrs.as_deref())?,
                bounds.capped_expiry(within_limits),
            ),
            None => (api_key.allowed_cidrs.clone(), within_limits),
        };
        // The warning is about what the calling key changed, not about the
        // server's limits, which every rotation is held to.
        let limited_by_caller =
            allowed_cidrs != api_key.allowed_cidrs || expires_at != within_limits;
        let warning = limited_by_caller.then(|| {
            format!(
                "API key {api_key_id} was rotated by an API key with stricter limits and now \
                 has those: it may be used from {}, and expires {}.",
                allowed_cidrs
                    .as_ref()
                    .map_or_else(|| "any address".to_string(), |list| list.join(", ")),
                expires_at.map_or_else(|| "never".to_string(), |at| at.to_rfc3339()),
            )
        });
        let changed = allowed_cidrs != api_key.allowed_cidrs || expires_at != api_key.expires_at;

        let mut api_key_active: ApiKeyActiveModel = api_key.into();
        if changed {
            api_key_active.allowed_cidrs = Set(allowed_cidrs);
            api_key_active.expires_at = Set(expires_at);
        }
        api_key_active.key_hash = Set(key_hash);
        api_key_active.key_prefix = Set(key_prefix.clone());
        // The old secret is gone, so any "last used" timestamp recorded
        // against it no longer means anything for the new secret. Until the
        // new one is used, the key counts as unused from this rotation.
        api_key_active.last_used_at = Set(None);
        api_key_active.created_by_user_id = Set(created_by_user_id);
        api_key_active.rotated_at = Set(Some(now));
        api_key_active.updated_at = Set(now);

        let updated = api_key_active.update(&txn).await?;
        crate::approvals::withdraw::withdraw_requests_of_key(&txn, api_key_id).await?;
        txn.commit().await?;

        Ok(CreateApiKeyResponse {
            id: updated.id,
            created_by_user_id: updated.created_by_user_id,
            project_id: updated.project_id,
            environment_id: updated.environment_id,
            name: updated.name,
            key_prefix,
            role_type: updated.role_type,
            permissions: updated
                .permissions
                .and_then(|p| serde_json::from_str(&p).ok()),
            api_key: new_secret, // Only returned on rotation
            expires_at: updated.expires_at,
            created_at: updated.created_at,
            allowed_cidrs: updated.allowed_cidrs,
            warning,
        })
    }

    /// Generate a service-scoped metrics ingest key (`si_` prefix).
    ///
    /// The key is tied to the given `service_id` and uses the
    /// `metrics_ingest` role.  It never expires — it lives until the
    /// external service is deleted (cascade via FK).
    ///
    /// Returns the plaintext key (caller must inject into the container;
    /// it is never stored in plaintext).
    pub async fn create_service_ingest_key(
        &self,
        service_id: i32,
        service_name: &str,
        system_user_id: i32,
    ) -> Result<String, ApiKeyServiceError> {
        let random_part: String = rand::rng()
            .sample_iter(&rand::distr::Alphanumeric)
            .take(40)
            .map(char::from)
            .collect();
        let api_key = format!("si_{}", random_part);

        let key_hash = self.hash_api_key(&api_key);
        let key_prefix = api_key.chars().take(8).collect::<String>();

        temps_entities::api_keys::ActiveModel {
            name: Set(format!("metrics-ingest-{}", service_name)),
            key_hash: Set(key_hash),
            key_prefix: Set(key_prefix),
            user_id: Set(system_user_id),
            role_type: Set("metrics_ingest".to_string()),
            is_active: Set(true),
            service_id: Set(Some(service_id)),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .map_err(ApiKeyServiceError::DatabaseError)?;

        Ok(api_key)
    }

    /// Revoke all metrics ingest keys for a given service.
    /// Called when the service is being deleted (belt-and-suspenders alongside CASCADE).
    pub async fn revoke_service_ingest_keys(
        &self,
        service_id: i32,
    ) -> Result<(), ApiKeyServiceError> {
        temps_entities::api_keys::Entity::delete_many()
            .filter(temps_entities::api_keys::Column::ServiceId.eq(service_id))
            .exec(self.db.as_ref())
            .await
            .map_err(ApiKeyServiceError::DatabaseError)?;
        Ok(())
    }

    fn generate_api_key_for_scope(&self, project_id: Option<i32>) -> String {
        let secret = self.generate_api_key();
        if project_id.is_some() {
            // Older servers refuse this prefix instead of dropping the scope.
            secret.replacen("tk_", "tkp_", 1)
        } else {
            secret
        }
    }

    fn generate_api_key(&self) -> String {
        generate_secret("tk_")
    }

    pub(crate) fn hash_api_key(&self, api_key: &str) -> String {
        hash_secret(api_key)
    }

    /// Insert an agent key (ADR-132) inside the caller's transaction, which
    /// also creates the key's consumer and its vault link: issuing all three
    /// commits or fails together. The caller has checked that the issuer is
    /// an admin and that the bundle is live, and read `limits` from the
    /// server's provider before opening the transaction. Issued by an API key
    /// (`caller_key_id`), the agent key gets that key's networks and may not
    /// outlive it; that key's row stays locked until the transaction ends.
    /// Returns the stored row and the secret, which is shown once and never
    /// stored.
    pub async fn insert_agent_key<C: sea_orm::ConnectionTrait>(
        db: &C,
        limits: &CredentialLimits,
        issuer_user_id: i32,
        name: &str,
        bundle_id: &str,
        expires_at: chrono::DateTime<Utc>,
        caller_key_id: Option<i32>,
    ) -> Result<
        (
            temps_entities::api_keys::Model,
            temps_core::secret_string::SecretString,
        ),
        ApiKeyServiceError,
    > {
        let name = normalize_key_name(name)?;
        require_future_expiry(&name, expires_at)?;
        let now = Utc::now();
        let latest = now + chrono::Duration::days(AGENT_KEY_MAX_DAYS);
        if expires_at > latest {
            return Err(ApiKeyServiceError::AgentKeyLifetimeTooLong { name, latest });
        }
        let caller = CallerBounds::lock(db, caller_key_id).await?;
        require_allowed_expiry(limits, caller.as_ref(), &name, now, expires_at)?;
        let allowed_cidrs = match &caller {
            Some(caller) => caller.networks_for_issued(None)?,
            None => None,
        };
        let taken = ApiKeyEntity::find()
            .filter(temps_entities::api_keys::Column::UserId.eq(issuer_user_id))
            .filter(temps_entities::api_keys::Column::Name.eq(&name))
            .one(db)
            .await?;
        if taken.is_some() {
            return Err(ApiKeyServiceError::Conflict(format!(
                "API key with name '{name}' already exists for user {issuer_user_id}"
            )));
        }
        let secret = generate_secret(AGENT_KEY_PREFIX);
        let row = ApiKeyActiveModel {
            name: Set(name),
            key_hash: Set(hash_secret(&secret)),
            key_prefix: Set(secret.chars().take(8).collect()),
            user_id: Set(issuer_user_id),
            created_by_user_id: Set(None),
            role_type: Set(Role::VaultLauncher.to_string()),
            permissions: Set(None),
            is_active: Set(true),
            expires_at: Set(Some(expires_at)),
            last_used_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            service_id: Set(None),
            project_id: Set(None),
            environment_id: Set(None),
            bundle_id: Set(Some(bundle_id.to_owned())),
            allowed_cidrs: Set(allowed_cidrs),
            ..Default::default()
        }
        .insert(db)
        .await?;
        Ok((row, temps_core::secret_string::SecretString::new(secret)))
    }
}

/// A new API key secret: `prefix` and 40 random alphanumerics.
fn generate_secret(prefix: &str) -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    let random_part: String = (0..40)
        .map(|_| {
            let idx = rng.random_range(0..CHARSET.len());
            CHARSET[idx] as char
        })
        .collect();
    format!("{prefix}{random_part}")
}

/// The stored form of an API key secret.
fn hash_secret(api_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(api_key.as_bytes());
    hex::encode(hasher.finalize())
}

/// The role a user holds *right now*, resolved from `user_roles` on every
/// call and never cached on a credential.
///
/// Delegates to `user_service::current_session_role`, the mapping the
/// session middleware applies to browser sessions, so an API key is bounded by
/// exactly what its owner would get by signing in. Public so crates that
/// re-resolve a key outside this service (plugin host bridge, AI tool
/// refresh) apply the same ceiling.
pub async fn current_owner_role<C: sea_orm::ConnectionTrait>(
    db: &C,
    user_id: i32,
) -> Result<Role, sea_orm::DbErr> {
    crate::user_service::current_session_role(db, user_id).await
}

/// Narrow an API key's stored grant to what its owner's current role still
/// grants, so a key can never exceed the user who owns it.
///
/// The role/permission set is copied onto the key row when it is minted and
/// is not rewritten when the owner is later demoted. Without this cap an
/// `admin` key (including the one `temps login` mints) keeps admin access
/// for its whole lifetime after `DELETE /users/{id}/roles/admin`.
///
/// - Predefined role whose permissions are all still held by the owner: the
///   role is kept as-is, so role checks such as `is_admin()` keep working.
/// - Predefined role that now exceeds the owner: the key degrades to a
///   custom grant of the intersection. `effective_role` becomes `Custom`, so
///   role-based checks (`is_admin`, `is_instance_admin`) no longer pass.
/// - Custom permission list: filtered to the permissions the owner holds.
///
/// Service ingest keys (`metrics_ingest`) carry an empty permission set, so
/// they are always a subset of any owner and pass through unchanged; they
/// authenticate only on the OTel `si_` path, which is bound to a service
/// row, not to user permissions. Deployment tokens (`dt_`) are not owned by
/// a user and never reach this function.
pub fn cap_api_key_grant(
    role: Option<Role>,
    permissions: Option<Vec<Permission>>,
    owner_role: &Role,
) -> (Option<Role>, Option<Vec<Permission>>) {
    let owner_permissions = owner_role.permissions();
    match role {
        Some(role) => {
            let role_permissions = role.permissions();
            if role_permissions
                .iter()
                .all(|permission| owner_permissions.contains(permission))
            {
                (Some(role), permissions)
            } else {
                let capped = role_permissions
                    .iter()
                    .filter(|permission| owner_permissions.contains(permission))
                    .copied()
                    .collect();
                (None, Some(capped))
            }
        }
        None => {
            let capped = permissions
                .unwrap_or_default()
                .into_iter()
                .filter(|permission| owner_permissions.contains(permission))
                .collect();
            (None, Some(capped))
        }
    }
}

#[cfg(test)]
mod agent_key_tests;
#[cfg(test)]
mod caller_lock_tests;
#[cfg(test)]
mod tests;
