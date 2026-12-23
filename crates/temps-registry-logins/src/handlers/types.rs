// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_core::secret_string::SecretString;
use temps_core::AuditLogger;
use utoipa::ToSchema;

use crate::check::CheckStatus;
use crate::services::{
    NewRegistryLogin, RegistryLogin, RegistryLoginChange, RegistryLoginService, RegistryLoginWatch,
};

pub struct RegistryLoginsAppState {
    pub logins: Arc<RegistryLoginService>,
    pub watch: Arc<RegistryLoginWatch>,
    pub audit_service: Arc<dyn AuditLogger>,
}

/// Whether the registry accepts the login
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RegistryLoginStatus {
    /// Not tried since it was saved
    Unchecked,
    Working,
    /// The registry refused the username and password
    Rejected,
    /// The registry gave no answer about the login
    Unreachable,
    /// This server may not connect to that address; images are still pulled
    /// with the login
    Blocked,
}

impl From<CheckStatus> for RegistryLoginStatus {
    fn from(status: CheckStatus) -> Self {
        match status {
            CheckStatus::Unchecked => Self::Unchecked,
            CheckStatus::Working => Self::Working,
            CheckStatus::Rejected => Self::Rejected,
            CheckStatus::Unreachable => Self::Unreachable,
            CheckStatus::Blocked => Self::Blocked,
        }
    }
}

/// A login to a container registry. The password is never returned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct RegistryLoginResponse {
    pub id: i32,
    #[schema(example = "CI robot")]
    pub name: String,
    /// Registry host, compared with the one an image names
    #[schema(example = "registry.example.com")]
    pub registry: String,
    /// The registry is reached over HTTP
    pub plain_http: bool,
    pub username: String,
    /// Always true: a login cannot be stored without a password
    pub has_password: bool,
    pub enabled: bool,
    /// The projects that may use it; absent when every project may
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_ids: Option<Vec<i32>>,
    /// This login was taken over from the Docker registry settings. This
    /// release keeps a copy there, not encrypted, so that the previous
    /// release still pulls private images after a downgrade
    pub from_settings: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    pub status: RegistryLoginStatus,
    /// Why the last check did not succeed
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<DateTime<Utc>>,
    /// Send it back with a change to have a newer one refused
    pub revision: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<RegistryLogin> for RegistryLoginResponse {
    fn from(login: RegistryLogin) -> Self {
        let row = login.row;
        Self {
            id: row.id,
            name: row.name,
            registry: row.registry,
            plain_http: row.plain_http,
            username: row.username,
            has_password: !row.password_encrypted.is_empty(),
            enabled: row.enabled,
            project_ids: login.project_ids,
            from_settings: row.from_settings,
            expires_at: row.expires_at,
            status: CheckStatus::from_stored(&row.check_status).into(),
            status_detail: row.check_detail,
            checked_at: row.checked_at,
            revision: row.revision,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

temps_core::paginated_response!(
    /// One page of registry logins, newest first.
    RegistryLoginList, RegistryLoginResponse
);

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateRegistryLoginRequest {
    /// Defaults to the registry host
    pub name: Option<String>,
    /// Registry host with an optional port; `http://` in front for a registry
    /// without TLS
    #[schema(example = "registry.example.com")]
    pub registry: String,
    pub username: String,
    /// Password or access token
    pub password: SecretString,
    /// The projects that may use it; leave it out for every project
    pub project_ids: Option<Vec<i32>>,
    /// When the password stops working, to be warned a week before
    pub expires_at: Option<DateTime<Utc>>,
    /// Defaults to true
    pub enabled: Option<bool>,
}

impl From<CreateRegistryLoginRequest> for NewRegistryLogin {
    fn from(request: CreateRegistryLoginRequest) -> Self {
        Self {
            name: request.name,
            registry: request.registry,
            username: request.username,
            password: request.password,
            project_ids: request.project_ids,
            expires_at: request.expires_at,
            enabled: request.enabled.unwrap_or(true),
        }
    }
}

/// A field left out keeps its value
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateRegistryLoginRequest {
    pub name: Option<String>,
    /// Moving a login to another registry needs its password again
    pub registry: Option<String>,
    pub username: Option<String>,
    pub password: Option<SecretString>,
    /// `null` gives it to every project
    #[serde(default, deserialize_with = "temps_core::nullable::deserialize")]
    #[schema(value_type = Option<Vec<i32>>, nullable)]
    pub project_ids: Option<Option<Vec<i32>>>,
    /// `null` removes the date
    #[serde(default, deserialize_with = "temps_core::nullable::deserialize")]
    #[schema(value_type = Option<DateTime<Utc>>, nullable)]
    pub expires_at: Option<Option<DateTime<Utc>>>,
    pub enabled: Option<bool>,
    /// The revision this change is based on; a newer one is refused with 409
    pub expected_revision: Option<i32>,
}

impl From<UpdateRegistryLoginRequest> for RegistryLoginChange {
    fn from(request: UpdateRegistryLoginRequest) -> Self {
        Self {
            name: request.name,
            registry: request.registry,
            username: request.username,
            password: request.password,
            project_ids: request.project_ids,
            expires_at: request.expires_at,
            enabled: request.enabled,
            expected_revision: request.expected_revision,
        }
    }
}
