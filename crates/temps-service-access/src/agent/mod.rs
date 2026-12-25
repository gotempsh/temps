// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Vault access for outside agents (ADR-132, phase 2).
//!
//! - An administrator issues an agent key (`tkv_`) for one bundle of a vault
//!   ([`keys`]). Issuing it creates the key's consumer and its link to the
//!   vault in one transaction; revoking it revokes the link, which revokes
//!   the key's sessions and grants (database triggers).
//! - The key starts, renews and ends ordinary access sessions of that bundle
//!   ([`sessions`]), pinned to the bundle version current at start.
//! - `temps vault run` relays the agent's connections to the agent proxy
//!   ([`gateway`]), which serves each live session through the same data
//!   plane sandboxes use.

pub mod error;
pub mod gateway;
pub mod keys;
pub mod proxy_settings;
pub mod sessions;
pub mod types;

use std::sync::Arc;

use sea_orm::DatabaseConnection;

pub use error::AgentAccessError;
pub use gateway::AgentGateway;

/// Agent session tokens start with this, so the listener can tell one from a
/// sandbox credential or an API key without a lookup.
pub const SESSION_TOKEN_PREFIX: &str = "tvs_";
/// What an agent's credential variables are set to. Not a secret: the proxy
/// replaces whatever credential header the agent sends with the real one.
pub const PLACEHOLDER_VALUE: &str = "temps-vault-placeholder";
/// Live sessions one key may hold at once: a session and its renewal
/// overlap, and a few agents may share a key.
pub const MAX_SESSIONS_PER_KEY: i64 = 4;
/// Live agent sessions an instance serves: one data plane binding each.
pub const MAX_LIVE_SESSIONS: i64 = temps_service_access_runtime::MAX_WORKER_BINDINGS as i64;
/// The shortest session worth starting.
pub const MIN_SESSION_SECONDS: i64 = 60;
/// Where an administrator turns the agent proxy on.
pub const PROXY_SETUP_PATH: &str = "/settings/vault-agent-proxy";

/// Keys, sessions and the proxy settings of agent vault access.
pub struct AgentAccessService {
    db: Arc<DatabaseConnection>,
    config: Arc<temps_config::ConfigService>,
    gateway: Arc<AgentGateway>,
    /// Held while the stored proxy settings are read and applied to the
    /// listener, so applies run in commit order and the last one applies the
    /// latest settings.
    proxy_apply: tokio::sync::Mutex<()>,
    /// Counts the proxy settings saved, from 1 for the settings stored at
    /// startup.
    proxy_saved: std::sync::atomic::AtomicU64,
    /// The last of [`Self::proxy_saved`] the listener has applied. Below it,
    /// a saved setting is not yet in force, and the resync applies the
    /// stored settings again.
    proxy_applied: std::sync::atomic::AtomicU64,
    /// Whether the access data model's copy is complete (ADR-131).
    foundation_copy: crate::foundation_copy::FoundationCopy,
    /// Says how long an agent key may live at most, below its own ceiling.
    credential_limits: Arc<dyn temps_core::CredentialLimitsProvider>,
}

impl AgentAccessService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        config: Arc<temps_config::ConfigService>,
        gateway: Arc<AgentGateway>,
    ) -> Self {
        Self {
            db,
            config,
            gateway,
            proxy_apply: tokio::sync::Mutex::new(()),
            proxy_saved: std::sync::atomic::AtomicU64::new(1),
            proxy_applied: std::sync::atomic::AtomicU64::new(0),
            foundation_copy: Default::default(),
            credential_limits: Arc::new(temps_core::CredentialLimitsSlot::new()),
        }
    }

    /// Hold the agent keys this service issues to what `provider` returns.
    /// Without it the default limits apply.
    pub fn with_credential_limits(
        mut self,
        provider: Arc<dyn temps_core::CredentialLimitsProvider>,
    ) -> Self {
        self.credential_limits = provider;
        self
    }

    /// The URL `temps vault run` reaches this instance's API at.
    pub async fn external_url(&self) -> String {
        match self.config.get_external_url_or_default().await {
            Ok(url) => url.trim_end_matches('/').to_owned(),
            Err(error) => {
                tracing::warn!(%error, "Cannot read the external URL for the agent command");
                "https://<your-temps-url>".to_owned()
            }
        }
    }

    pub fn gateway(&self) -> &Arc<AgentGateway> {
        &self.gateway
    }

    /// The consumer ID ADR-131 gives an API key.
    pub fn consumer_id(api_key_id: i32) -> String {
        crate::access_log::api_key_consumer_id(api_key_id)
    }
}

/// A configuration service over `db` for tests that build the plugin.
#[cfg(test)]
pub(crate) fn test_config(db: Arc<DatabaseConnection>) -> Arc<temps_config::ConfigService> {
    let server = temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_owned(),
        "postgresql://test".to_owned(),
        None,
        Some("127.0.0.1:8000".to_owned()),
    )
    .expect("valid test server config");
    Arc::new(temps_config::ConfigService::new(Arc::new(server), db))
}
