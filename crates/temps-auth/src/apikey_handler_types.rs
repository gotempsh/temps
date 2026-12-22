// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::{Deserialize, Serialize};
use temps_core::UtcDateTime;
use utoipa::ToSchema;

// Response DTOs are the service's own types, so the documented schema is
// exactly what the handlers serialize.
pub use crate::apikey_service::{
    ApiKeyListResponse, ApiKeyResponse, ApiKeyStatus, ApiKeySummary, CreateApiKeyResponse,
};

// Request DTOs
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateApiKeyRequest {
    /// Up to 255 characters, unique among the owner's keys. Surrounding
    /// whitespace is trimmed; a blank name is refused.
    pub name: String,
    /// A predefined role (`admin`, `platform_admin`, `user`, `reader`,
    /// `api_reader`) or `custom` for an explicit permission list.
    #[schema(example = "admin")]
    pub role_type: String,
    /// The key's permissions, required with `role_type: custom`. Any other
    /// role carries its own: a non-empty list with it is refused, while an
    /// empty list or none gives the role's permissions. Fixed once the key is
    /// created.
    #[schema(example = json!(["projects:read", "deployments:read"]))]
    pub permissions: Option<Vec<String>>,
    /// When the key stops working. Must be in the future. Defaults to 90
    /// days after creation when left out: API keys always expire. An API key
    /// cannot create one that outlives it.
    #[schema(value_type = Option<String>, format = "date-time", example = "2030-12-31T23:59:59Z")]
    pub expires_at: Option<UtcDateTime>,
    /// Optional user ID to own the key. Defaults to the caller. Only instance
    /// admins can choose another active user, with `role_type: custom` and an
    /// explicit list within that user's permissions. The owner's project
    /// access rules still apply, including access to unrestricted projects.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_user_id: Option<i32>,
    /// Immutable optional deployment resource scope.
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    /// Source networks the key may be used from: IP addresses or IPv4/IPv6
    /// CIDRs, at most 32. A request presenting the key from any other
    /// address is refused with 401. Left out or empty, the key works from
    /// any address. When an API key with such a list creates the key, a list
    /// left out is that key's own, and one given must lie within it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = json!(["203.0.113.0/24", "2001:db8::/32"]))]
    pub allowed_cidrs: Option<Vec<String>>,
}

#[derive(Debug, Default, Serialize, Deserialize, ToSchema)]
pub struct UpdateApiKeyRequest {
    /// New name, trimmed; a blank name is refused. Leave it out to keep the
    /// current one.
    pub name: Option<String>,
    pub is_active: Option<bool>,
    /// A key's permissions are fixed when it is created. The key's current
    /// permissions are accepted unchanged; any other list is refused with 400.
    /// To change them, create a new key and delete this one.
    #[schema(example = json!(["projects:read", "deployments:read"]))]
    pub permissions: Option<Vec<String>>,
    /// A new expiry, which must be in the future. Leave it out, or send the
    /// key's current expiry back unchanged (even one that has passed), to
    /// keep it: an expired key can be renamed or deactivated without
    /// extending it. API keys always expire, so `null` is refused for a key
    /// that has an expiry.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::apikey_service::explicit_null"
    )]
    #[schema(value_type = Option<String>, format = "date-time", example = "2030-12-31T23:59:59Z")]
    pub expires_at: Option<Option<UtcDateTime>>,
    /// Replaces the source networks the key may be used from (IP addresses
    /// or CIDRs, at most 32). An empty list removes the restriction; leave
    /// the field out to keep the stored one. An API key can only narrow the
    /// list; widening or clearing it takes a person signed in to the console,
    /// who may be asked to verify themselves (428).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = json!(["203.0.113.0/24"]))]
    pub allowed_cidrs: Option<Vec<String>>,
}

impl From<UpdateApiKeyRequest> for crate::apikey_service::UpdateApiKeyRequest {
    fn from(request: UpdateApiKeyRequest) -> Self {
        Self {
            name: request.name,
            is_active: request.is_active,
            permissions: request.permissions,
            expires_at: request.expires_at,
            allowed_cidrs: request.allowed_cidrs,
        }
    }
}

impl From<CreateApiKeyRequest> for crate::apikey_service::CreateApiKeyRequest {
    fn from(request: CreateApiKeyRequest) -> Self {
        Self {
            project_id: request.project_id,
            environment_id: request.environment_id,
            name: request.name,
            role_type: request.role_type,
            permissions: request.permissions,
            expires_at: request.expires_at,
            allowed_cidrs: request.allowed_cidrs,
        }
    }
}
