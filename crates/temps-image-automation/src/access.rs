// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which credentials a scan uses for a registry (ADR-140 D7).
//!
//! The poller watches what the platform can already pull: it authenticates
//! with the instance-wide Docker registry setting when that setting names the
//! source's registry host, and anonymously otherwise.
//!
//! "Names" means what it means to the pull path, which compares the setting's
//! `host[:port]` with the image reference's and knows no other spelling of a
//! registry. A setting written as `https://index.docker.io/v1/` is therefore
//! not used for a `docker.io/...` image by the pull, and must not be used by
//! the scan either: a scan that authenticated where the pull will not would
//! report a private image as found and queue a deployment that cannot pull it.

use std::sync::Arc;

use async_trait::async_trait;
use temps_config::{ConfigService, DockerRegistrySettings};
use tracing::warn;
use url::Url;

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
/// `https://registry.example.com:5000/`), lower-cased and with the scheme's
/// default port dropped. This is the pull path's own reading of the setting
/// (`PullExternalImageJob::registry_host_from_url` in `temps-deployments`),
/// deliberately without folding the spellings of Docker Hub together.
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
    let host = parsed.host_str()?.to_ascii_lowercase();
    Some(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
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
    fn docker_hub_is_matched_the_way_the_pull_matches_it() {
        // A followed Docker Hub image is stored and pulled as `docker.io/...`.
        for url in ["docker.io", "https://docker.io", "https://DOCKER.io/"] {
            assert!(
                access_from_settings(&settings(url), "docker.io")
                    .credentials
                    .is_some(),
                "{url}"
            );
        }
        // The pull does not treat these as Docker Hub, so the scan must not
        // either: it would find a private image the deployment cannot pull.
        for url in [
            "https://index.docker.io/v1/",
            "index.docker.io",
            "registry-1.docker.io",
            "registry.hub.docker.com",
        ] {
            assert_eq!(
                access_from_settings(&settings(url), "docker.io"),
                RegistryAccess::default(),
                "{url}"
            );
        }
    }

    #[test]
    fn the_default_port_of_the_scheme_is_not_part_of_the_host() {
        assert!(access_from_settings(
            &settings("https://registry.example.com:443"),
            "registry.example.com"
        )
        .credentials
        .is_some());
        assert_eq!(
            access_from_settings(
                &settings("https://registry.example.com:5000"),
                "registry.example.com"
            ),
            RegistryAccess::default()
        );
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
