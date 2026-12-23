// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The one spelling a registry is compared by.
//!
//! A login is sent to the registry an image names and to no other, so both
//! sides go through here: hosts are compared whole, never by prefix or
//! suffix, and `registry.example.com.evil.test` is simply another host.

use temps_docker_util::image_reference::canonical_image_reference;
use thiserror::Error;
use url::Url;

/// How Docker names its own registry in an image reference.
pub const DOCKER_HUB: &str = "docker.io";

/// Other names people know Docker Hub by.
const DOCKER_HUB_ALIASES: [&str; 5] = [
    "index.docker.io",
    "registry-1.docker.io",
    "registry.docker.io",
    "registry.hub.docker.com",
    "hub.docker.com",
];

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RegistryAddressError {
    #[error("The registry is empty; give its host, such as 'ghcr.io'")]
    Empty,
    #[error(
        "'{input}' is not a registry host; give the host and an optional port, such as \
         'registry.example.com:5000'"
    )]
    Invalid { input: String },
    #[error(
        "'{input}' has more than a host: a login is for the whole registry, so give '{host}' only"
    )]
    NotJustAHost { input: String, host: String },
    #[error(
        "'http://{host}:443' asks for no TLS on the HTTPS port; give '{host}' if the registry \
         uses TLS, or the port it answers plain HTTP on"
    )]
    PlainHttpOnHttpsPort { host: String },
}

/// A registry, as stored with a login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryAddress {
    /// `host[:port]`, lower case, without the default HTTPS port.
    pub host: String,
    pub plain_http: bool,
}

impl RegistryAddress {
    /// Parse what a person typed: a host, or a URL with nothing after it.
    pub fn parse(input: &str) -> Result<Self, RegistryAddressError> {
        let (address, path) = Self::split(input)?;
        if address.plain_http && names_https_port(input) {
            return Err(RegistryAddressError::PlainHttpOnHttpsPort { host: address.host });
        }
        // Docker's own configuration files spell a registry with its API path.
        if matches!(path.as_str(), "" | "/" | "/v1/" | "/v2/" | "/v1" | "/v2") {
            Ok(address)
        } else {
            Err(RegistryAddressError::NotJustAHost {
                input: input.trim().to_string(),
                host: address.host,
            })
        }
    }

    /// [`Self::parse`] for the login of the settings document, which always
    /// ignored a path. Empty means Docker Hub, as the console said it did.
    pub fn from_settings(registry_url: Option<&str>) -> Result<Self, RegistryAddressError> {
        match registry_url.map(str::trim).filter(|url| !url.is_empty()) {
            Some(url) => Self::split(url).map(|(address, _)| Self {
                // Tried on the port it names; port 80 is another service.
                plain_http: address.plain_http && !names_https_port(url),
                ..address
            }),
            None => Ok(Self {
                host: DOCKER_HUB.to_string(),
                plain_http: false,
            }),
        }
    }

    fn split(input: &str) -> Result<(Self, String), RegistryAddressError> {
        let input = input.trim();
        if input.is_empty() {
            return Err(RegistryAddressError::Empty);
        }
        let invalid = || RegistryAddressError::Invalid {
            // A URL may carry a password; the message must not repeat it.
            input: input.rsplit('@').next().unwrap_or_default().to_string(),
        };
        let (scheme, rest) = input.split_once("://").unwrap_or(("https", input));
        let plain_http = match scheme.to_ascii_lowercase().as_str() {
            "https" => false,
            "http" => true,
            _ => return Err(invalid()),
        };
        // Parsed as HTTPS whatever the scheme, so that only port 443 counts
        // as the default: `reg:80/app` names a port in an image reference.
        let url = Url::parse(&format!("https://{rest}")).map_err(|_| invalid())?;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        let host = url.host_str().filter(|host| !host.is_empty());
        let host = match (host, url.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_string(),
            (None, _) => return Err(invalid()),
        };
        Ok((
            Self {
                host: comparable_host(&host),
                plain_http,
            },
            url.path().to_string(),
        ))
    }

    /// What Docker calls the registry when it stores a login.
    pub fn server_address(host: &str) -> String {
        if host == DOCKER_HUB {
            "https://index.docker.io/v1/".to_string()
        } else {
            host.to_string()
        }
    }

    /// The address in the form the settings document keeps.
    pub fn to_settings_url(&self) -> String {
        let scheme = if self.plain_http { "http" } else { "https" };
        format!("{scheme}://{}", self.host)
    }
}

/// Whether an address says port 443 itself, which the parsed URL leaves out.
fn names_https_port(input: &str) -> bool {
    let rest = input.split_once("://").map_or(input, |(_, rest)| rest);
    let authority = rest.trim().split('/').next().unwrap_or_default();
    // `[::443]` is an address, not a port.
    authority.ends_with(":443")
}

fn comparable_host(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix(":443").unwrap_or(&host);
    if DOCKER_HUB_ALIASES.contains(&host) {
        DOCKER_HUB.to_string()
    } else {
        host.to_string()
    }
}

/// The registry an image is pulled from, spelled like
/// [`RegistryAddress::host`]. `None` for a bare image ID, which no registry
/// serves.
pub fn registry_of_image(image: &str) -> Option<String> {
    let image = image.trim();
    // Docker reads a first part with an uppercase letter as a host even
    // without a dot or a port: a repository name cannot have one.
    if let Some((host, _)) = image.split_once('/') {
        if host.chars().any(char::is_uppercase) {
            return Some(comparable_host(host));
        }
    }
    let canonical = canonical_image_reference(image);
    let (host, _) = canonical.split_once('/')?;
    Some(comparable_host(host))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(input: &str) -> String {
        RegistryAddress::parse(input).unwrap().host
    }

    #[test]
    fn a_registry_has_one_spelling() {
        for input in [
            "registry.example.com",
            " https://Registry.Example.com/ ",
            "registry.example.com:443",
            "https://registry.example.com/v2/",
        ] {
            assert_eq!(host(input), "registry.example.com", "{input}");
        }
        for input in [
            "docker.io",
            "https://index.docker.io/v1/",
            "registry-1.docker.io",
            "https://hub.docker.com",
        ] {
            assert_eq!(host(input), DOCKER_HUB, "{input}");
        }
        assert_eq!(host("localhost:5000"), "localhost:5000");
        assert_eq!(host("http://[fd00::1]:5000"), "[fd00::1]:5000");
        let plain = RegistryAddress::parse("http://registry.internal:80").unwrap();
        assert_eq!(plain.host, "registry.internal:80");
        assert!(plain.plain_http);
        assert_eq!(
            RegistryAddress::parse(&plain.to_settings_url()).unwrap(),
            plain
        );
    }

    #[test]
    fn anything_but_a_host_is_refused() {
        assert_eq!(
            RegistryAddress::parse("  "),
            Err(RegistryAddressError::Empty)
        );
        assert_eq!(
            RegistryAddress::parse("ghcr.io/team"),
            Err(RegistryAddressError::NotJustAHost {
                input: "ghcr.io/team".to_string(),
                host: "ghcr.io".to_string()
            })
        );
        for input in ["ftp://registry.example.com", "https://", "a b", "reg?x=1"] {
            assert!(
                matches!(
                    RegistryAddress::parse(input),
                    Err(RegistryAddressError::Invalid { .. })
                ),
                "{input}"
            );
        }
    }

    #[test]
    fn plain_http_on_the_https_port_is_not_checked_on_port_80() {
        for input in ["http://registry.example.com:443", "http://[::1]:443/"] {
            assert!(
                matches!(
                    RegistryAddress::parse(input),
                    Err(RegistryAddressError::PlainHttpOnHttpsPort { .. })
                ),
                "{input}"
            );
        }
        assert!(RegistryAddress::parse("http://[::443]").unwrap().plain_http);
        let kept = RegistryAddress::from_settings(Some("http://registry.example.com:443")).unwrap();
        assert_eq!(kept.host, "registry.example.com");
        assert!(!kept.plain_http);
    }

    #[test]
    fn a_password_in_the_address_is_not_repeated() {
        let error = RegistryAddress::parse("https://me:hunter2@registry.example.com").unwrap_err();
        assert!(!error.to_string().contains("hunter2"), "{error}");
        assert!(!error.to_string().contains("me:"), "{error}");
    }

    #[test]
    fn the_settings_login_may_have_a_path_or_no_address() {
        assert_eq!(
            RegistryAddress::from_settings(Some("https://ghcr.io/team"))
                .unwrap()
                .host,
            "ghcr.io"
        );
        for empty in [None, Some(""), Some("  ")] {
            assert_eq!(
                RegistryAddress::from_settings(empty).unwrap().host,
                DOCKER_HUB
            );
        }
    }

    #[test]
    fn an_image_belongs_to_exactly_its_own_registry() {
        for (image, registry) in [
            ("nginx", DOCKER_HUB),
            ("team/app:1", DOCKER_HUB),
            ("index.docker.io/team/app", DOCKER_HUB),
            ("GHCR.io/team/app:1", "ghcr.io"),
            ("registry.example.com:443/app", "registry.example.com"),
            ("registry.example.com:5000/app", "registry.example.com:5000"),
            ("localhost:5000/app@sha256:00", "localhost:5000"),
            ("Builds/team/app:1", "builds"),
            (
                "registry.example.com.evil.test/app",
                "registry.example.com.evil.test",
            ),
        ] {
            assert_eq!(registry_of_image(image).as_deref(), Some(registry));
        }
        assert_eq!(registry_of_image("sha256:abc"), None);
    }
}
