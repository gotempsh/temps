// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The repository an image source follows, and the reference it deploys.
//!
//! A source names a repository (`ghcr.io/org/app`), never a tag or a digest:
//! the policy chooses the tag and the reconciler pins the digest.

use thiserror::Error;

/// Host an image reference uses for Docker Hub.
pub const DOCKER_HUB_HOST: &str = "docker.io";
/// Host Docker Hub serves its registry API from.
const DOCKER_HUB_API_HOST: &str = "registry-1.docker.io";
/// Names that all mean Docker Hub in an image reference or a registry URL.
const DOCKER_HUB_ALIASES: [&str; 4] = [
    "docker.io",
    "index.docker.io",
    "registry-1.docker.io",
    "registry.hub.docker.com",
];

const MAX_HOST_LENGTH: usize = 253;
const MAX_REPOSITORY_LENGTH: usize = 255;
const MAX_TAG_LENGTH: usize = 128;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ImageRefError {
    #[error("The image is empty; name a repository such as ghcr.io/org/app")]
    Empty,

    #[error(
        "Image '{image}' includes a tag or a digest; name only the repository \
         (for example ghcr.io/org/app) and let the policy choose the tag"
    )]
    HasTagOrDigest { image: String },

    #[error("Image '{image}' has an invalid registry host '{host}': {reason}")]
    InvalidHost {
        image: String,
        host: String,
        reason: String,
    },

    #[error("Image '{image}' has an invalid repository '{repository}': {reason}")]
    InvalidRepository {
        image: String,
        repository: String,
        reason: String,
    },
}

/// A repository in a registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRepository {
    /// Host as written in an image reference; Docker Hub is `docker.io`.
    pub registry_host: String,
    /// Path within the registry (`library/nginx`, `org/app`).
    pub repository: String,
}

impl ImageRepository {
    /// Parse what a person types: `nginx`, `org/app`, `ghcr.io/org/app`,
    /// `registry.example.com:5000/team/app`.
    pub fn parse(image: &str) -> Result<Self, ImageRefError> {
        let image = image.trim();
        if image.is_empty() {
            return Err(ImageRefError::Empty);
        }
        if image.contains('@') {
            return Err(ImageRefError::HasTagOrDigest {
                image: image.to_string(),
            });
        }

        let (first, rest) = match image.split_once('/') {
            Some((first, rest)) => (first, Some(rest)),
            None => (image, None),
        };
        let first_is_host =
            rest.is_some() && (first.contains('.') || first.contains(':') || first == "localhost");

        let (host, repository) = if first_is_host {
            (first.to_ascii_lowercase(), rest.unwrap_or_default())
        } else {
            (DOCKER_HUB_HOST.to_string(), image)
        };

        // A colon left in the repository is a tag (`app:1.2`); a registry
        // port only ever appears in the host.
        if repository.contains(':') {
            return Err(ImageRefError::HasTagOrDigest {
                image: image.to_string(),
            });
        }

        let registry_host =
            normalize_registry_host(&host).map_err(|reason| ImageRefError::InvalidHost {
                image: image.to_string(),
                host: host.clone(),
                reason,
            })?;

        let repository = if registry_host == DOCKER_HUB_HOST && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository.to_string()
        };
        validate_repository(&repository).map_err(|reason| ImageRefError::InvalidRepository {
            image: image.to_string(),
            repository: repository.clone(),
            reason,
        })?;

        Ok(Self {
            registry_host,
            repository,
        })
    }

    /// Rebuild from the two stored columns.
    pub fn from_parts(registry_host: &str, repository: &str) -> Self {
        Self {
            registry_host: registry_host.to_string(),
            repository: repository.to_string(),
        }
    }

    /// `host/repository`, the reference without a tag.
    pub fn name(&self) -> String {
        format!("{}/{}", self.registry_host, self.repository)
    }

    /// `host/repository@digest`: the immutable reference a deployment runs.
    pub fn pinned(&self, digest: &str) -> String {
        format!("{}/{}@{}", self.registry_host, self.repository, digest)
    }

    /// Host the registry API is served from.
    pub fn api_host(&self) -> &str {
        if self.registry_host == DOCKER_HUB_HOST {
            DOCKER_HUB_API_HOST
        } else {
            &self.registry_host
        }
    }
}

/// Lowercase `host[:port]`, with every Docker Hub alias folded to
/// `docker.io`. Returns why the host is not acceptable otherwise.
pub fn normalize_registry_host(host: &str) -> Result<String, String> {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return Err("it is empty".to_string());
    }
    if host.len() > MAX_HOST_LENGTH {
        return Err(format!("it is longer than {MAX_HOST_LENGTH} characters"));
    }
    if host.starts_with('[') {
        return Err("IPv6 literals are not supported; use a host name".to_string());
    }
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host.as_str(), None),
    };
    if name.is_empty() {
        return Err("it has no host name".to_string());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        return Err("only letters, digits, '.' and '-' are allowed".to_string());
    }
    if name.starts_with(['.', '-']) || name.ends_with(['.', '-']) || name.contains("..") {
        return Err("labels must not be empty or start or end with '-'".to_string());
    }
    let port = match port {
        Some(port) => match port.parse::<u16>() {
            Ok(number) if number != 0 => Some(number),
            _ => return Err(format!("'{port}' is not a port between 1 and 65535")),
        },
        None => None,
    };
    // `docker.io:443` is Docker Hub too: left as written it would keep its
    // port, miss the `library/` namespace and be asked at a host that
    // answers with a redirect, which is not followed.
    if matches!(port, None | Some(443)) && DOCKER_HUB_ALIASES.contains(&name) {
        return Ok(DOCKER_HUB_HOST.to_string());
    }
    Ok(host)
}

fn validate_repository(repository: &str) -> Result<(), String> {
    if repository.is_empty() {
        return Err("it is empty".to_string());
    }
    if repository.len() > MAX_REPOSITORY_LENGTH {
        return Err(format!(
            "it is longer than {MAX_REPOSITORY_LENGTH} characters"
        ));
    }
    for component in repository.split('/') {
        let bytes = component.as_bytes();
        let alphanumeric = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let (Some(first), Some(last)) = (bytes.first(), bytes.last()) else {
            return Err("it has an empty path component".to_string());
        };
        if !alphanumeric(first) || !alphanumeric(last) {
            return Err(format!(
                "component '{component}' must start and end with a lowercase letter or a digit"
            ));
        }
        if !bytes
            .iter()
            .all(|b| alphanumeric(b) || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(format!(
                "component '{component}' may only hold lowercase letters, digits, '.', '_' and '-'"
            ));
        }
    }
    Ok(())
}

/// Whether `tag` is a tag a registry can serve: 1 to 128 of
/// `[A-Za-z0-9_.-]`, not starting with `.` or `-`.
pub fn is_valid_tag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    bytes.len() <= MAX_TAG_LENGTH
        && (first.is_ascii_alphanumeric() || *first == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Whether `digest` is a content digest in the form a registry reports and
/// an engine pulls by: `sha256:` and 64 lowercase hex digits, or `sha512:`
/// and 128.
pub fn is_valid_digest(digest: &str) -> bool {
    let hex_of = |hex: &str, length: usize| {
        hex.len() == length
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    match digest.split_once(':') {
        Some(("sha256", hex)) => hex_of(hex, 64),
        Some(("sha512", hex)) => hex_of(hex, 128),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(image: &str) -> (String, String) {
        let repository = ImageRepository::parse(image).expect("valid image");
        (repository.registry_host, repository.repository)
    }

    #[test]
    fn docker_hub_names_get_the_hub_host_and_the_library_namespace() {
        assert_eq!(
            parsed("nginx"),
            ("docker.io".into(), "library/nginx".into())
        );
        assert_eq!(parsed("org/app"), ("docker.io".into(), "org/app".into()));
        assert_eq!(
            parsed("index.docker.io/org/app"),
            ("docker.io".into(), "org/app".into())
        );
        assert_eq!(
            parsed("docker.io/nginx"),
            ("docker.io".into(), "library/nginx".into())
        );
        // The default HTTPS port names the same registry.
        assert_eq!(
            parsed("docker.io:443/nginx"),
            ("docker.io".into(), "library/nginx".into())
        );
        assert_eq!(
            parsed("index.docker.io:443/org/app"),
            ("docker.io".into(), "org/app".into())
        );
        // Another port is somebody's own registry behind that name.
        assert_eq!(
            parsed("docker.io:5000/nginx"),
            ("docker.io:5000".into(), "nginx".into())
        );
    }

    #[test]
    fn an_explicit_registry_keeps_its_host_and_port() {
        assert_eq!(
            parsed("GHCR.io/org/app"),
            ("ghcr.io".into(), "org/app".into())
        );
        assert_eq!(
            parsed("registry.example.com:5000/team/app"),
            ("registry.example.com:5000".into(), "team/app".into())
        );
        assert_eq!(
            parsed(" localhost/app "),
            ("localhost".into(), "app".into())
        );
    }

    #[test]
    fn a_tag_or_a_digest_is_refused() {
        for image in [
            "nginx:1.27",
            "ghcr.io/org/app:latest",
            "registry.example.com:5000/app:v1",
            "ghcr.io/org/app@sha256:0000",
        ] {
            assert!(
                matches!(
                    ImageRepository::parse(image),
                    Err(ImageRefError::HasTagOrDigest { .. })
                ),
                "{image}"
            );
        }
    }

    #[test]
    fn hosts_that_could_smuggle_a_url_are_refused() {
        for image in [
            "user:pass@evil.example/app",
            "evil.example:99999/app",
            "evil.example:0/app",
            "[::1]:5000/app",
            "-evil.example/app",
            "evil..example/app",
            "evil.example?x=1/app",
        ] {
            assert!(ImageRepository::parse(image).is_err(), "{image}");
        }
        assert_eq!(ImageRepository::parse("  "), Err(ImageRefError::Empty));
    }

    #[test]
    fn repositories_must_be_lowercase_paths() {
        for image in [
            "ghcr.io/Org/app",
            "ghcr.io/org//app",
            "ghcr.io/org/app/",
            "ghcr.io/org/-app",
            "ghcr.io/org/a b",
            "ghcr.io/org/../app",
        ] {
            assert!(
                matches!(
                    ImageRepository::parse(image),
                    Err(ImageRefError::InvalidRepository { .. })
                ),
                "{image}"
            );
        }
    }

    #[test]
    fn the_pinned_reference_names_the_digest_and_the_api_host_is_the_hub_registry() {
        let hub = ImageRepository::parse("nginx").expect("valid image");
        assert_eq!(hub.api_host(), "registry-1.docker.io");
        assert_eq!(hub.name(), "docker.io/library/nginx");
        let digest = format!("sha256:{}", "a".repeat(64));
        assert_eq!(
            hub.pinned(&digest),
            format!("docker.io/library/nginx@{digest}")
        );

        let other = ImageRepository::parse("ghcr.io/org/app").expect("valid image");
        assert_eq!(other.api_host(), "ghcr.io");
    }

    #[test]
    fn tags_and_digests_are_validated() {
        assert!(is_valid_tag("v1.2.3"));
        assert!(is_valid_tag("_internal"));
        assert!(is_valid_tag(&"a".repeat(128)));
        assert!(!is_valid_tag(""));
        assert!(!is_valid_tag(".hidden"));
        assert!(!is_valid_tag("-flag"));
        assert!(!is_valid_tag("a/b"));
        assert!(!is_valid_tag("a b"));
        assert!(!is_valid_tag(&"a".repeat(129)));

        assert!(is_valid_digest(&format!("sha256:{}", "0".repeat(64))));
        assert!(is_valid_digest(&format!("sha512:{}", "f".repeat(128))));
        assert!(!is_valid_digest(&format!("sha256:{}", "0".repeat(63))));
        assert!(!is_valid_digest(&format!("sha256:{}", "G".repeat(64))));
        assert!(!is_valid_digest(&format!("md5:{}", "0".repeat(32))));
        assert!(!is_valid_digest("latest"));
    }

    #[test]
    fn registry_hosts_from_settings_fold_hub_aliases() {
        assert_eq!(
            normalize_registry_host("Index.Docker.io"),
            Ok("docker.io".to_string())
        );
        assert_eq!(
            normalize_registry_host("ghcr.io"),
            Ok("ghcr.io".to_string())
        );
        assert_eq!(
            normalize_registry_host("registry-1.docker.io:443"),
            Ok("docker.io".to_string())
        );
        assert_eq!(
            normalize_registry_host("ghcr.io:443"),
            Ok("ghcr.io:443".to_string())
        );
        assert!(normalize_registry_host("docker.io:0").is_err());
        assert!(normalize_registry_host("").is_err());
    }
}
