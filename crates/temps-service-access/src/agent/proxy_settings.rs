// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The agent proxy listener's settings: a section of the instance settings
//! row, changed only here, and applied to the listener at once.

use std::sync::Arc;

use temps_config::VaultAgentProxySettings;

use super::gateway::listener::ListenerState;
use super::types::{AgentProxyStatus, PatchAgentProxySettings};
use super::{AgentAccessError, AgentAccessService, PROXY_SETUP_PATH};

/// The host agents connect to: the configured one, else the external URL's.
pub fn effective_host(public_host: &str, external_url: Option<&str>) -> Option<String> {
    let configured = public_host.trim();
    if !configured.is_empty() {
        return Some(configured.to_owned());
    }
    url::Url::parse(external_url?)
        .ok()?
        .host_str()
        .map(str::to_owned)
}

fn validate(patch: &PatchAgentProxySettings) -> Result<(), AgentAccessError> {
    if patch.port == Some(0) {
        return Err(AgentAccessError::ProxySetting {
            field: "port",
            reason: "must be between 1 and 65535",
        });
    }
    if let Some(host) = &patch.public_host {
        let host = host.trim();
        let valid = host.len() <= 253
            && host.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')
            });
        if !valid {
            return Err(AgentAccessError::ProxySetting {
                field: "public_host",
                reason: "must be a host name or IP address, without a scheme, port or path",
            });
        }
    }
    Ok(())
}

impl AgentAccessService {
    pub async fn proxy_status(&self) -> Result<AgentProxyStatus, AgentAccessError> {
        let settings =
            self.config
                .get_settings()
                .await
                .map_err(|source| AgentAccessError::Settings {
                    operation: "reading the agent proxy status",
                    source,
                })?;
        Ok(self.status_of(
            &settings.vault_agent_proxy,
            settings.external_url.as_deref(),
        ))
    }

    fn status_of(
        &self,
        proxy: &VaultAgentProxySettings,
        external_url: Option<&str>,
    ) -> AgentProxyStatus {
        let effective = effective_host(&proxy.public_host, external_url);
        let state = self.gateway.supervisor().state();
        let listening = matches!(state, ListenerState::Listening { .. });
        let reason = match (&state, proxy.enabled, &effective) {
            (_, false, _) => Some(
                "The agent proxy is off, so agent keys cannot start sessions. Turn it on to let `temps vault run` reach this instance.".to_owned(),
            ),
            (ListenerState::Failed { reason, .. }, true, _) => Some(reason.clone()),
            (_, true, None) => Some(
                "Set a public host, or an external URL, so agents know where to connect.".to_owned(),
            ),
            (ListenerState::Stopped, true, Some(_)) => {
                Some("The listener is starting.".to_owned())
            }
            (ListenerState::Listening { .. }, true, Some(_)) => None,
        };
        AgentProxyStatus {
            enabled: proxy.enabled,
            port: proxy.port,
            public_host: proxy.public_host.clone(),
            effective_host: effective,
            listening,
            setup_path: reason.as_ref().map(|_| PROXY_SETUP_PATH.to_owned()),
            reason,
        }
    }

    /// Saves the settings and starts, moves or stops the listener to match.
    pub async fn update_proxy_settings(
        &self,
        patch: PatchAgentProxySettings,
    ) -> Result<(AgentProxyStatus, VaultAgentProxySettings), AgentAccessError> {
        validate(&patch)?;
        let saved = self
            .config
            .update_vault_agent_proxy_settings(|proxy| {
                if let Some(enabled) = patch.enabled {
                    proxy.enabled = enabled;
                }
                if let Some(port) = patch.port {
                    proxy.port = port;
                }
                if let Some(host) = &patch.public_host {
                    proxy.public_host = host.trim().to_owned();
                }
            })
            .await
            .map_err(|source| AgentAccessError::Settings {
                operation: "saving the agent proxy settings",
                source,
            })?;
        let current = self.apply_stored_proxy_settings().await?;
        let external =
            self.config
                .get_external_url()
                .await
                .map_err(|source| AgentAccessError::Settings {
                    operation: "reading the external URL",
                    source,
                })?;
        Ok((self.status_of(&current, external.as_deref()), saved))
    }

    /// Reads the stored settings and applies them to the listener, under
    /// `proxy_apply`. Applying what this request saved instead would let a
    /// save that committed earlier, but applied later, undo a newer one: an
    /// older enable reopening the port after a newer disable.
    async fn apply_stored_proxy_settings(
        &self,
    ) -> Result<VaultAgentProxySettings, AgentAccessError> {
        let _apply = self.proxy_apply.lock().await;
        let current = self
            .config
            .get_settings_uncached()
            .await
            .map_err(|source| AgentAccessError::Settings {
                operation: "reading the agent proxy settings to apply",
                source,
            })?
            .vault_agent_proxy;
        self.gateway
            .supervisor()
            .apply(&self.gateway, current.enabled, current.port)
            .await;
        // Turning the proxy off cuts the tunnels already open, now rather
        // than on the next tick.
        if let Err(error) = self.gateway.apply_now().await {
            tracing::warn!(%error, "Agent proxy did not apply its new settings at once; it retries within 10 seconds");
        }
        Ok(current)
    }

    /// Starts the listener the stored settings ask for, at startup.
    pub async fn start_proxy(self: &Arc<Self>) {
        let _apply = self.proxy_apply.lock().await;
        match self.config.get_settings_uncached().await {
            Ok(settings) => {
                let proxy = settings.vault_agent_proxy;
                self.gateway
                    .supervisor()
                    .apply(&self.gateway, proxy.enabled, proxy.port)
                    .await;
            }
            Err(error) => {
                tracing::error!(%error, "Cannot read the agent proxy settings; the listener stays off until they are saved again");
            }
        }
        self.gateway.start();
    }
}
