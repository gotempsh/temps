// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The agent proxy listener's settings: a section of the instance settings
//! row, changed only here, and applied to the listener at once.

use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use temps_config::VaultAgentProxySettings;

use super::gateway::listener::ListenerState;
use super::types::{AgentProxyStatus, PatchAgentProxySettings};
use super::{AgentAccessError, AgentAccessService, PROXY_SETUP_PATH};

/// How often a saved setting not yet in force is applied again.
const PROXY_RESYNC_INTERVAL: Duration = Duration::from_secs(10);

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

/// The bind address a patch asks for, parsed. Only an IP address: a host
/// name would bind whatever it resolves to at the time.
fn bind_address(patch: &PatchAgentProxySettings) -> Result<Option<IpAddr>, AgentAccessError> {
    let Some(raw) = &patch.bind_address else {
        return Ok(None);
    };
    raw.trim()
        .parse::<IpAddr>()
        .map(Some)
        .map_err(|_| AgentAccessError::ProxySetting {
            field: "bind_address",
            reason: "must be an IP address of this server, such as 0.0.0.0 (every IPv4 interface), :: (every interface) or 10.0.0.5, without a port",
        })
}

fn validate(patch: &PatchAgentProxySettings) -> Result<(), AgentAccessError> {
    bind_address(patch)?;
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
            bind_address: proxy.bind_address.to_string(),
            public_host: proxy.public_host.clone(),
            effective_host: effective,
            listening,
            setup_path: reason.as_ref().map(|_| PROXY_SETUP_PATH.to_owned()),
            reason,
        }
    }

    /// Saves the settings and starts, moves or stops the listener to match.
    /// The save and the apply run in a task of their own, so a request
    /// dropped after the save still applies it. `on_saved` runs in that task
    /// once the save commits, before the apply: the caller's audit entry, so
    /// it is written once whether the request is dropped or the apply fails.
    pub async fn update_proxy_settings<F, Fut>(
        self: &Arc<Self>,
        patch: PatchAgentProxySettings,
        on_saved: F,
    ) -> Result<(AgentProxyStatus, VaultAgentProxySettings), AgentAccessError>
    where
        F: FnOnce(VaultAgentProxySettings) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        validate(&patch)?;
        let bind = bind_address(&patch)?;
        let service = Arc::clone(self);
        let (current, saved) =
            tokio::spawn(async move { service.save_and_apply(patch, bind, on_saved).await })
                .await
                .map_err(|source| AgentAccessError::ProxySettingsTask { source })??;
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

    async fn save_and_apply<F, Fut>(
        &self,
        patch: PatchAgentProxySettings,
        bind: Option<IpAddr>,
        on_saved: F,
    ) -> Result<(VaultAgentProxySettings, VaultAgentProxySettings), AgentAccessError>
    where
        F: FnOnce(VaultAgentProxySettings) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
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
                if let Some(bind) = bind {
                    proxy.bind_address = bind;
                }
            })
            .await
            .map_err(|source| AgentAccessError::Settings {
                operation: "saving the agent proxy settings",
                source,
            })?;
        self.proxy_saved.fetch_add(1, Ordering::SeqCst);
        on_saved(saved.clone()).await;
        let current = self.apply_stored_proxy_settings().await?;
        Ok((current, saved))
    }

    /// Applies the stored settings again if a save is not yet in force: its
    /// apply failed to read them, or the instance started without them.
    pub(super) async fn resync_proxy_settings(&self) {
        if self.proxy_applied.load(Ordering::SeqCst) >= self.proxy_saved.load(Ordering::SeqCst) {
            return;
        }
        if let Err(error) = self.apply_stored_proxy_settings().await {
            tracing::warn!(%error, "Agent proxy settings are saved but not applied; retrying in 10 seconds");
        }
    }

    /// Reads the stored settings and applies them to the listener, under
    /// `proxy_apply`. Applying what this request saved instead would let a
    /// save that committed earlier, but applied later, undo a newer one: an
    /// older enable reopening the port after a newer disable.
    async fn apply_stored_proxy_settings(
        &self,
    ) -> Result<VaultAgentProxySettings, AgentAccessError> {
        let _apply = self.proxy_apply.lock().await;
        // Read before the settings: a save committed after this read is
        // counted above it and applied again by the resync.
        let generation = self.proxy_saved.load(Ordering::SeqCst);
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
            .apply(&self.gateway, current.enabled, current.listen_address())
            .await;
        // Turning the proxy off cuts the tunnels already open, now rather
        // than on the next tick.
        if let Err(error) = self.gateway.apply_now().await {
            tracing::warn!(%error, "Agent proxy did not apply its new settings at once; it retries within 10 seconds");
        }
        self.proxy_applied.fetch_max(generation, Ordering::SeqCst);
        Ok(current)
    }

    /// Holds the apply, as a save still applying would.
    #[cfg(test)]
    pub(crate) async fn hold_proxy_apply(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.proxy_apply.lock().await
    }

    /// Starts the listener the stored settings ask for, at startup, and the
    /// resync that applies any saved setting not yet in force.
    pub async fn start_proxy(self: &Arc<Self>) {
        {
            let _apply = self.proxy_apply.lock().await;
            let generation = self.proxy_saved.load(Ordering::SeqCst);
            match self.config.get_settings_uncached().await {
                Ok(settings) => {
                    let proxy = settings.vault_agent_proxy;
                    self.gateway
                        .supervisor()
                        .apply(&self.gateway, proxy.enabled, proxy.listen_address())
                        .await;
                    self.proxy_applied.fetch_max(generation, Ordering::SeqCst);
                }
                Err(error) => {
                    tracing::error!(%error, "Cannot read the agent proxy settings; the listener stays off and they are read again in 10 seconds");
                }
            }
        }
        self.gateway.start();
        // Weak: the resync ends once the service is dropped.
        let service = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(PROXY_RESYNC_INTERVAL).await;
                let Some(service) = service.upgrade() else {
                    break;
                };
                service.resync_proxy_settings().await;
            }
        });
    }
}
