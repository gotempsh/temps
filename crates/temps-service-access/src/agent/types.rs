// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response bodies of agent keys, agent sessions and the agent
//! proxy settings (ADR-132).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::types::AccessServiceProvider;

/// Issue an agent key for one bundle of a vault.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct IssueAgentKeyRequest {
    /// A name to recognise the key by, such as the machine or agent using it.
    #[schema(example = "Laptop coding agent")]
    pub name: String,
    /// The bundle of this vault the key may start sessions for.
    #[schema(example = "bundle_0f9c2d5e7a8b4c1d9e0f1a2b3c4d5e6f")]
    pub bundle_id: String,
    /// When the key stops working: required, at most 90 days ahead.
    pub expires_at: DateTime<Utc>,
}

/// An agent key as listed on its vault. The secret is never included.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AgentKeyResponse {
    pub id: i32,
    pub name: String,
    /// The first characters of the key, to tell keys apart.
    #[schema(example = "tkv_Ab3d")]
    pub key_prefix: String,
    pub vault_id: String,
    pub bundle_id: String,
    pub bundle_name: String,
    /// False once the key is revoked; it then cannot be used again.
    pub active: bool,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    /// Sessions this key holds that have not ended or expired.
    pub live_sessions: i64,
    pub created_at: DateTime<Utc>,
}

/// A newly issued agent key. `api_key` is shown here once and never again.
#[derive(Serialize, ToSchema)]
pub struct IssuedAgentKeyResponse {
    pub key: AgentKeyResponse,
    /// The key itself. Store it where the agent runs; Temps keeps only a hash.
    #[schema(example = "tkv_Ab3dEf5gHi7jKl9mNo1pQr3sTu5vWx7yZa9bCd1e")]
    pub api_key: String,
    /// The command that runs an agent with this key, once the key is in
    /// `TEMPS_API_KEY`. It does not contain the key.
    #[schema(
        example = "TEMPS_URL=https://temps.example.com bunx @temps-sdk/cli vault run -- claude"
    )]
    pub command: String,
}

impl std::fmt::Debug for IssuedAgentKeyResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedAgentKeyResponse")
            .field("key", &self.key)
            .field("api_key", &"***")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AgentKeyList {
    pub items: Vec<AgentKeyResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AgentKeyQuery {
    /// Page number, from 1.
    pub page: Option<u64>,
    /// Keys per page: 20 by default, at most 100.
    pub page_size: Option<u64>,
}

/// Start a session for the calling agent key's bundle.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartAgentSessionRequest {
    /// Environment variable names the agent reads its credentials from, such
    /// as `ANTHROPIC_API_KEY`. Each gets a placeholder value: the proxy
    /// replaces whatever the agent sends with the real credential. Names for
    /// the bundle's known providers are added without asking.
    #[serde(default)]
    pub env: Vec<String>,
}

/// Where `temps vault run` relays the agent's connections.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AgentProxyEndpoint {
    #[schema(example = "temps.example.com")]
    pub host: String,
    #[schema(example = 7443)]
    pub port: u16,
    /// The name the listener's certificate is issued for; connect with it as
    /// the TLS server name.
    #[schema(example = "vault-agent-proxy.temps.invalid")]
    pub server_name: String,
    /// The listener's own certificate (PEM). Trust exactly this certificate.
    pub certificate_pem: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AgentPlaceholder {
    #[schema(example = "ANTHROPIC_API_KEY")]
    pub name: String,
    /// Not a secret: the proxy replaces it with the real credential.
    #[schema(example = "temps-vault-placeholder")]
    pub value: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AgentSessionService {
    pub id: String,
    pub name: String,
    #[schema(example = "https://api.anthropic.com")]
    pub origin: String,
    pub provider: Option<AccessServiceProvider>,
}

/// A started or renewed agent session. `token` is shown here once.
#[derive(Serialize, ToSchema)]
pub struct AgentSessionResponse {
    pub session_id: String,
    /// Sent as `Proxy-Authorization: Bearer <token>` on each connection to
    /// the proxy listener. Never give it to the agent process.
    pub token: String,
    pub expires_at: DateTime<Utc>,
    pub vault_id: String,
    pub bundle_id: String,
    /// The bundle version this session is pinned to.
    pub bundle_version: i32,
    pub proxy: AgentProxyEndpoint,
    /// The certificate authority the proxy signs intercepted connections
    /// with (PEM). The agent must trust it, on top of the system roots.
    pub ca_certificate_pem: String,
    pub placeholders: Vec<AgentPlaceholder>,
    pub services: Vec<AgentSessionService>,
}

impl std::fmt::Debug for AgentSessionResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentSessionResponse")
            .field("session_id", &self.session_id)
            .field("token", &"***")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// The agent proxy listener: its settings and whether it runs.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AgentProxyStatus {
    pub enabled: bool,
    pub port: u16,
    /// The local IP address the listener binds; `0.0.0.0` is every IPv4
    /// interface.
    #[schema(example = "0.0.0.0")]
    pub bind_address: String,
    /// The host name configured for agents; empty uses the external URL's.
    pub public_host: String,
    /// The host agents are told to connect to, when one is known.
    pub effective_host: Option<String>,
    /// Whether the listener is accepting connections now.
    pub listening: bool,
    /// Why agents cannot connect yet, when they cannot.
    pub reason: Option<String>,
    /// Where an administrator fixes it.
    #[schema(example = "/settings/vault-agent-proxy")]
    pub setup_path: Option<String>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PatchAgentProxySettings {
    pub enabled: Option<bool>,
    pub port: Option<u16>,
    pub public_host: Option<String>,
    /// An IP address of this server to listen on: `0.0.0.0` (every IPv4
    /// interface), `::` (every interface) or one interface's address.
    #[schema(example = "0.0.0.0")]
    pub bind_address: Option<String>,
}
