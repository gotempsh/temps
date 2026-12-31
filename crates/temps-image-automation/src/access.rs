// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which credentials a scan uses for a registry (ADR-140 D7).
//!
//! The poller watches what the platform can already pull, so it asks what
//! the pull asks: [`RegistryCredentialSource::credentials`] with the source's
//! project and the image it follows. That is the project's own login for the
//! registry the image names, else the login that serves every project, else
//! nothing. A scan that authenticated where the pull will not would report a
//! private image as found and queue a deployment that cannot pull it; one
//! that used another project's login would read a repository its project was
//! never given.
//!
//! A registry login carries no certificate settings. The two the instance's
//! `docker_registry` setting has (skip verification, an extra certificate
//! authority) still apply, and only to the registry that setting names, in
//! the spelling logins are compared by.

use std::sync::Arc;

use async_trait::async_trait;
use temps_config::{ConfigService, DockerRegistrySettings};
use temps_registry_logins::address::{registry_of_image, RegistryAddress};
use temps_registry_logins::RegistryCredentialSource;
use tracing::warn;

use crate::image_ref::ImageRepository;
use crate::registry::{RegistryAccess, RegistryCredentials};

/// Supplies the access settings for a scan.
#[async_trait]
pub trait RegistryAccessSource: Send + Sync {
    /// How a scan for `project_id` reaches the registry of `repository`.
    async fn access_for(&self, project_id: i32, repository: &ImageRepository) -> RegistryAccess;
}

/// Asks for the login on every scan, so a password rotated or a login turned
/// off is in effect from the next scan.
pub struct InstanceRegistryAccess {
    logins: Arc<dyn RegistryCredentialSource>,
    config: Arc<ConfigService>,
}

impl InstanceRegistryAccess {
    pub fn new(logins: Arc<dyn RegistryCredentialSource>, config: Arc<ConfigService>) -> Self {
        Self { logins, config }
    }
}

#[async_trait]
impl RegistryAccessSource for InstanceRegistryAccess {
    async fn access_for(&self, project_id: i32, repository: &ImageRepository) -> RegistryAccess {
        // The pull is handed the same reference with a digest added, which
        // names the same registry.
        let image = repository.name();
        let credentials = self
            .logins
            .credentials(project_id, &image)
            .await
            .map(|login| RegistryCredentials {
                username: login.username,
                password: login.password.into_exposed(),
            });
        let tls = match self.config.get_settings().await {
            Ok(settings) => tls_from_settings(&settings.docker_registry, &image),
            Err(error) => {
                // The default trust store is the safe degradation: a registry
                // with a public certificate still scans.
                warn!(
                    project_id,
                    registry_host = %repository.registry_host,
                    %error,
                    "Could not load the Docker registry setting; scanning with the default \
                     certificate checks"
                );
                RegistryAccess::default()
            }
        };
        RegistryAccess { credentials, ..tls }
    }
}

/// The certificate settings the registry setting holds for the registry
/// `image` names: its own when it is enabled and names that registry, the
/// defaults otherwise. Never credentials: those are the registry login's.
pub fn tls_from_settings(settings: &DockerRegistrySettings, image: &str) -> RegistryAccess {
    if !settings.enabled {
        return RegistryAccess::default();
    }
    // An empty address means Docker Hub to a login. A certificate exception
    // is only for a registry somebody wrote down.
    let configured = settings
        .registry_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .and_then(|url| RegistryAddress::from_settings(Some(url)).ok());
    let Some(configured) = configured else {
        return RegistryAccess::default();
    };
    if registry_of_image(image).as_deref() != Some(configured.host.as_str()) {
        return RegistryAccess::default();
    }
    RegistryAccess {
        credentials: None,
        accept_invalid_certs: !settings.tls_verify,
        ca_certificate_pem: settings
            .ca_certificate
            .clone()
            .filter(|pem| !pem.trim().is_empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_registry_logins::services::NewRegistryLogin;
    use temps_registry_logins::RegistryLoginService;

    use crate::test_support::{database, PROJECT};

    fn settings(registry_url: &str) -> DockerRegistrySettings {
        DockerRegistrySettings {
            enabled: true,
            registry_url: Some(registry_url.to_string()),
            username: Some("robot".to_string()),
            password: Some("s3cret".to_string()),
            tls_verify: false,
            ca_certificate: Some("PEM".to_string()),
        }
    }

    /// Whether the setting's certificate exceptions apply to `image`.
    fn applies(registry_url: &str, image: &str) -> bool {
        let access = tls_from_settings(&settings(registry_url), image);
        assert_eq!(access.credentials, None, "never a login: {registry_url}");
        assert_eq!(
            access.accept_invalid_certs,
            access.ca_certificate_pem.is_some(),
            "both exceptions or neither: {registry_url}"
        );
        access.accept_invalid_certs
    }

    #[test]
    fn the_configured_host_gets_the_certificate_settings() {
        for url in [
            "ghcr.io",
            "https://ghcr.io",
            "https://GHCR.io/",
            "https://ghcr.io/v2/",
        ] {
            assert!(applies(url, "ghcr.io/org/app"), "{url}");
        }
    }

    #[test]
    fn docker_hub_is_matched_the_way_the_pull_matches_it() {
        // A followed Docker Hub image is stored and pulled as `docker.io/...`,
        // and a login for any of Docker Hub's names pulls it.
        for url in [
            "docker.io",
            "https://docker.io",
            "https://DOCKER.io/",
            "https://index.docker.io/v1/",
            "index.docker.io",
            "registry-1.docker.io",
            "registry.hub.docker.com",
        ] {
            assert!(applies(url, "docker.io/library/nginx"), "{url}");
        }
        assert!(!applies("docker.io.example.com", "docker.io/library/nginx"));
    }

    #[test]
    fn the_default_port_of_the_scheme_is_not_part_of_the_host() {
        assert!(applies(
            "https://registry.example.com:443",
            "registry.example.com/team/app"
        ));
        assert!(!applies(
            "https://registry.example.com:5000",
            "registry.example.com/team/app"
        ));
        // Nor of an image that spells it out.
        assert!(applies(
            "registry.example.com",
            "registry.example.com:443/team/app"
        ));
    }

    #[test]
    fn another_host_gets_nothing_from_the_setting() {
        let configured = "https://registry.example.com:5000";
        for other in [
            "registry.example.com/team/app",
            "ghcr.io/team/app",
            "docker.io/team/app",
            "registry.example.com.evil.test:5000/team/app",
        ] {
            assert_eq!(
                tls_from_settings(&settings(configured), other),
                RegistryAccess::default(),
                "certificate exceptions are for the configured host only: {other}"
            );
        }
        let matching =
            tls_from_settings(&settings(configured), "registry.example.com:5000/team/app");
        assert!(matching.accept_invalid_certs);
        assert_eq!(matching.ca_certificate_pem.as_deref(), Some("PEM"));
    }

    #[test]
    fn a_disabled_or_unaddressed_setting_changes_nothing() {
        let mut disabled = settings("ghcr.io");
        disabled.enabled = false;
        assert_eq!(
            tls_from_settings(&disabled, "ghcr.io/org/app"),
            RegistryAccess::default()
        );

        // No address is Docker Hub to a login, and nothing to a certificate
        // exception.
        for registry_url in [None, Some(String::new()), Some("  ".to_string())] {
            let mut unaddressed = settings("ghcr.io");
            unaddressed.registry_url = registry_url;
            for image in ["ghcr.io/org/app", "docker.io/library/nginx"] {
                assert_eq!(
                    tls_from_settings(&unaddressed, image),
                    RegistryAccess::default(),
                    "{image}"
                );
            }
        }

        let mut verified = settings("ghcr.io");
        verified.tls_verify = true;
        verified.ca_certificate = Some("  ".to_string());
        assert_eq!(
            tls_from_settings(&verified, "ghcr.io/org/app"),
            RegistryAccess::default()
        );
    }

    /// The password the setting holds is not what a scan sends: only a
    /// registry login is.
    #[test]
    fn the_setting_never_supplies_a_password() {
        let access = tls_from_settings(&settings("ghcr.io"), "ghcr.io/org/app");
        assert_eq!(access.credentials, None);
        assert!(!format!("{access:?}").contains("s3cret"));
    }

    fn login(registry: &str, username: &str, project_ids: Option<Vec<i32>>) -> NewRegistryLogin {
        NewRegistryLogin {
            name: Some(username.to_string()),
            registry: registry.to_string(),
            username: username.to_string(),
            password: format!("{username}-password").into(),
            project_ids,
            expires_at: None,
            enabled: true,
        }
    }

    /// A scan authenticates as the pull of the same image for the same
    /// project would: with that project's login for that registry, and with
    /// nobody else's.
    #[tokio::test]
    async fn a_scan_uses_the_login_its_project_pulls_the_image_with() {
        const OTHER_PROJECT: i32 = 7102;
        let Some(database) = database().await else {
            return;
        };
        let db = database.connection_arc();
        sea_orm::ConnectionTrait::execute_unprepared(
            db.as_ref(),
            &format!(
                "INSERT INTO projects(id, name, repo_name, repo_owner, directory, main_branch, \
                     preset, slug, created_at, updated_at) \
                 VALUES ({OTHER_PROJECT}, 'Blog', 'repo', 'owner', '/', 'main', 'dockerfile', \
                     'blog', now(), now());"
            ),
        )
        .await
        .expect("seed the other project");
        let server = temps_config::ServerConfig::new(
            "127.0.0.1:0".to_string(),
            "postgresql://test@localhost/test".to_string(),
            None,
            None,
        )
        .expect("server config");
        let config = Arc::new(ConfigService::new(Arc::new(server), db.clone()));
        let logins = Arc::new(RegistryLoginService::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new(&"0".repeat(64)).expect("key")),
            config.clone(),
        ));
        let access = InstanceRegistryAccess::new(logins.clone(), config);
        let followed = ImageRepository::parse("ghcr.io/org/app").expect("image");
        let username = |access: RegistryAccess| access.credentials.map(|login| login.username);

        assert_eq!(
            access.access_for(PROJECT, &followed).await,
            RegistryAccess::default(),
            "no login, no credentials"
        );

        let own_login = logins
            .create(login("ghcr.io", "shop-robot", Some(vec![PROJECT])))
            .await
            .expect("the project's own login");
        let own = access.access_for(PROJECT, &followed).await;
        assert_eq!(
            own.credentials,
            Some(RegistryCredentials {
                username: "shop-robot".to_string(),
                password: "shop-robot-password".to_string(),
            })
        );
        assert!(!own.accept_invalid_certs);
        assert_eq!(own.ca_certificate_pem, None);
        assert_eq!(
            access.access_for(OTHER_PROJECT, &followed).await,
            RegistryAccess::default(),
            "a login limited to one project is not used for another's scan"
        );
        for elsewhere in ["docker.io/library/nginx", "ghcr.io.example.com/org/app"] {
            let elsewhere = ImageRepository::parse(elsewhere).expect("image");
            assert_eq!(
                access.access_for(PROJECT, &elsewhere).await,
                RegistryAccess::default(),
                "a login is sent to its own registry only: {elsewhere:?}"
            );
        }

        // An image that names the default port is on the registry a login
        // without one is for.
        logins
            .create(login("registry.example.com", "port-robot", None))
            .await
            .expect("a login for another registry");
        let with_port = ImageRepository::parse("registry.example.com:443/team/app").expect("image");
        assert_eq!(
            username(access.access_for(PROJECT, &with_port).await).as_deref(),
            Some("port-robot")
        );

        logins
            .create(login("ghcr.io", "shared-robot", None))
            .await
            .expect("the login for every project");
        assert_eq!(
            username(access.access_for(OTHER_PROJECT, &followed).await).as_deref(),
            Some("shared-robot")
        );
        assert_eq!(
            username(access.access_for(PROJECT, &followed).await).as_deref(),
            Some("shop-robot"),
            "the project's own login goes before the one for every project"
        );

        logins
            .update(
                own_login.id(),
                temps_registry_logins::services::RegistryLoginChange {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("turn the login off");
        assert_eq!(
            username(access.access_for(PROJECT, &followed).await).as_deref(),
            Some("shared-robot"),
            "a login that was turned off is not used by the next scan"
        );
    }
}
