// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Errors of agent keys, agent sessions and the agent proxy (ADR-132).

use thiserror::Error;

#[derive(Debug, Error)]
pub enum AgentAccessError {
    #[error("Vault {vault_id} was not found or is retired")]
    VaultNotFound { vault_id: String },
    #[error("Bundle {bundle_id} is not a live bundle of vault {vault_id}")]
    BundleNotFound { vault_id: String, bundle_id: String },
    #[error("Agent key {api_key_id} was not issued for vault {vault_id}")]
    KeyNotFound { vault_id: String, api_key_id: i32 },
    #[error("Agent session {session_id} was not started by agent key {api_key_id}")]
    SessionNotFound { session_id: String, api_key_id: i32 },
    #[error("Agent key {api_key_id} is revoked or expired, so it cannot start or renew sessions")]
    KeyInactive { api_key_id: i32 },
    #[error(
        "Agent key {api_key_id} was rotated after this request authenticated; use the new secret"
    )]
    KeyRotated { api_key_id: i32 },
    #[error("Agent session {session_id} was not served by the agent proxy ({reason}), {cleanup}; start a new session")]
    SessionNotServed {
        session_id: String,
        /// The bundle version the session was started at, for its audit.
        bundle_version: i32,
        #[source]
        reason: NotServed,
        /// Whether ending the unserved session committed.
        cleanup: UnservedCleanup,
    },
    #[error("Agent session {session_id} has ended, but the agent proxy has not confirmed its connections are closed ({source}); end it again to confirm")]
    SessionNotCut {
        session_id: String,
        #[source]
        source: crate::agent::gateway::GatewayError,
    },
    #[error("Agent key {api_key_id} of vault {vault_id} is revoked, but the agent proxy has not confirmed its sessions are cut ({source}); they stop within 30 seconds at the latest, and revoking it again confirms")]
    KeyNotCut {
        vault_id: String,
        api_key_id: i32,
        #[source]
        source: crate::agent::gateway::GatewayError,
    },
    #[error("Agent key {api_key_id} has no live link to its vault; the link was revoked")]
    LinkRevoked { api_key_id: i32 },
    #[error("Agent session {session_id} has ended; start a new session")]
    SessionEnded { session_id: String },
    #[error("Invalid agent access {field}: {reason}")]
    Validation { field: &'static str, reason: String },
    #[error("Service {service_id} in bundle {bundle_id} cannot be reached by an agent: {reason}")]
    UnsupportedService {
        bundle_id: String,
        service_id: String,
        reason: &'static str,
    },
    #[error("Agent key {api_key_id} already has {live} live sessions, the most one key may hold")]
    TooManyKeySessions { api_key_id: i32, live: i64 },
    #[error(
        "This instance already serves {live} live agent sessions, the most its agent proxy holds"
    )]
    ProxyFull { live: i64 },
    #[error("The agent proxy listener is off; an administrator turns it on in Settings, Vault agent proxy")]
    ProxyDisabled,
    #[error("Invalid agent proxy setting {field}: {reason}")]
    ProxySetting {
        field: &'static str,
        reason: &'static str,
    },
    #[error("Cannot issue agent key {name} for bundle {bundle_id}: {source}")]
    IssueKey {
        name: String,
        bundle_id: String,
        #[source]
        source: temps_auth::ApiKeyServiceError,
    },
    #[error("Cannot {operation} for agent access {id}: database operation failed")]
    Database {
        operation: &'static str,
        id: String,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error(
        "Cannot read or save the agent proxy settings while {operation}: settings storage failed"
    )]
    Settings {
        operation: &'static str,
        #[source]
        source: temps_config::ConfigServiceError,
    },
    #[error(
        "The agent proxy settings update stopped before reporting its result; \
         the settings may have been saved, and are applied within 10 seconds if so"
    )]
    ProxySettingsTask {
        #[source]
        source: tokio::task::JoinError,
    },
    #[error("The agent proxy could not {operation}: {reason}")]
    Gateway {
        operation: &'static str,
        reason: String,
    },
}

impl AgentAccessError {
    pub fn database(
        operation: &'static str,
        id: impl Into<String>,
        source: sea_orm::DbErr,
    ) -> Self {
        Self::Database {
            operation,
            id: id.into(),
            source,
        }
    }

    pub fn validation(field: &'static str, reason: impl Into<String>) -> Self {
        Self::Validation {
            field,
            reason: reason.into(),
        }
    }
}

/// What became of a session the agent proxy did not serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnservedCleanup {
    /// Ended, with its grants.
    Ended,
    /// Ending it did not commit after retrying: it stays live, though no
    /// caller holds its token, until it expires.
    Pending {
        expires_at: chrono::DateTime<chrono::Utc>,
    },
}

impl std::fmt::Display for UnservedCleanup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ended => f.write_str("so it was ended"),
            Self::Pending { expires_at } => write!(
                f,
                "and ending it is still pending: it stays live, unused, until it expires at {}",
                expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ),
        }
    }
}

/// Why the agent proxy did not serve a session it was asked to.
#[derive(Debug, thiserror::Error)]
pub enum NotServed {
    #[error(transparent)]
    Apply(#[from] crate::agent::gateway::GatewayError),
    #[error("its policy had no room for this session")]
    NoRoom,
}
