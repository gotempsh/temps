// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which credentials a scan uses for a registry (ADR-134 D7).
//!
//! The poller watches what the platform can already pull: it authenticates
//! with the instance-wide Docker registry setting when that setting names the
//! source's registry host, and anonymously otherwise. The pull path applies
//! the same rule, so a source never resolves a digest a deployment then
//! cannot pull.

use std::sync::Arc;

use async_trait::async_trait;
use temps_config::{ConfigService, DockerRegistrySettings};
use tracing::warn;
use url::Url;

use crate::image_ref::normalize_registry_host;
use crate::registry::{RegistryAccess, RegistryCredentials};

/// Supplies the access settings for a registry host.
#[async_trait]
pub trait RegistryAccessSource: Send + Sync {
    async fn access_for(&self, registry_host: &str) -> RegistryAccess;
}

/// Reads the instance's `docker_registry` setting on every scan, so a
/// credential rotated in settings is used by the next scan.
pub struct InstanceRegistryAccess {
    config: Arc<ConfigService>,
}

impl InstanceRegistryAccess {
    pub fn new(config: Arc<ConfigService>) -> Self {
        Self { config }
    }
}

#[async_trait]
impl RegistryAccessSource for InstanceRegistryAccess {
    async fn access_for(&self, registry_host: &str) -> RegistryAccess {
        match self.config.get_settings().await {
            Ok(settings) => access_from_settings(&settings.docker_registry, registry_host),
            Err(error) => {
                // Anonymous is the safe degradation: a public image still
                // scans, a private one fails with "refused access".
                warn!(
                    registry_host,
                    %error,
                    "Could not load the Docker registry setting; scanning anonymously"
                );
                RegistryAccess::default()
            }
        }
    }
}

/// The access the registry setting grants for `registry_host`: its
/// credentials and TLS options when it is enabled and names that host,
/// anonymous defaults otherwise.
pub fn access_from_settings(
    settings: &DockerRegistrySettings,
    registry_host: &str,
) -> RegistryAccess {
    if !settings.enabled {
        return RegistryAccess::default();
    }
    let configured_host = settings
        .registry_url
        .as_deref()
        .and_then(host_of_registry_url);
    if configured_host.as_deref() != Some(registry_host) {
        return RegistryAccess::default();
    }
    let credentials = match (&settings.username, &settings.password) {
        (Some(username), Some(password)) if !username.is_empty() && !password.is_empty() => {
            Some(RegistryCredentials {
                username: username.clone(),
                password: password.clone(),
            })
        }
        _ => None,
    };
    RegistryAccess {
        credentials,
        accept_invalid_certs: !settings.tls_verify,
        ca_certificate_pem: settings
            .ca_certificate
            .clone()
            .filter(|pem| !pem.trim().is_empty()),
    }
}

/// `host[:port]` of a registry URL as an operator writes it (`ghcr.io`,
/// `https://registry.example.com:5000/`, `https://index.docker.io/v1/`), in
/// the form an image source stores.
fn host_of_registry_url(registry_url: &str) -> Option<String> {
    let registry_url = registry_url.trim();
    if registry_url.is_empty() {
        return None;
    }
    let parsed = if registry_url.contains("://") {
        Url::parse(registry_url).ok()?
    } else {
        Url::parse(&format!("https://{registry_url}")).ok()?
    };
    let host = parsed.host_str()?;
    let host = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    normalize_registry_host(&host).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(registry_url: &str) -> DockerRegistrySettings {
        DockerRegistrySettings {
            enabled: true,
            registry_url: Some(registry_url.to_string()),
            username: Some("robot".to_string()),
            password: Some("s3cret".to_string()),
            tls_verify: true,
            ca_certificate: None,
        }
    }

    #[test]
    fn the_configured_host_gets_the_credentials() {
        for url in [
            "ghcr.io",
            "https://ghcr.io",
            "https://GHCR.io/",
            "https://ghcr.io/v2/",
        ] {
            let access = access_from_settings(&settings(url), "ghcr.io");
            assert_eq!(
                access.credentials.map(|c| c.username),
                Some("robot".to_string()),
                "{url}"
            );
        }
    }

    #[test]
    fn every_docker_hub_spelling_matches_docker_io() {
        for url in [
            "docker.io",
            "https://index.docker.io/v1/",
            "registry-1.docker.io",
        ] {
            assert!(
                access_from_settings(&settings(url), "docker.io")
                    .credentials
                    .is_some(),
                "{url}"
            );
        }
    }

    #[test]
    fn another_host_gets_nothing_from_the_setting() {
        let mut configured = settings("https://registry.example.com:5000");
        configured.tls_verify = false;
        configured.ca_certificate = Some("PEM".to_string());

        for other in ["registry.example.com", "ghcr.io", "docker.io"] {
            assert_eq!(
                access_from_settings(&configured, other),
                RegistryAccess::default(),
                "credentials and TLS exceptions are for the configured host only: {other}"
            );
        }
        let matching = access_from_settings(&configured, "registry.example.com:5000");
        assert!(matching.credentials.is_some());
        assert!(matching.accept_invalid_certs);
        assert_eq!(matching.ca_certificate_pem.as_deref(), Some("PEM"));
    }

    #[test]
    fn a_disabled_or_incomplete_setting_is_anonymous() {
        let mut disabled = settings("ghcr.io");
        disabled.enabled = false;
        assert_eq!(
            access_from_settings(&disabled, "ghcr.io"),
            RegistryAccess::default()
        );

        let mut no_password = settings("ghcr.io");
        no_password.password = None;
        assert_eq!(
            access_from_settings(&no_password, "ghcr.io").credentials,
            None
        );

        let mut no_url = settings("ghcr.io");
        no_url.registry_url = None;
        assert_eq!(
            access_from_settings(&no_url, "ghcr.io"),
            RegistryAccess::default()
        );
    }
}
