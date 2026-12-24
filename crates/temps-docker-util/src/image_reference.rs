// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Comparing image references the way Docker resolves them.

/// The one spelling an image reference is compared by, so that every way of
/// writing a Docker Hub name matches the others: `nginx:1`,
/// `docker.io/nginx:1`, `index.docker.io/library/nginx:1` and
/// `docker.io/library/nginx:1` all give `docker.io/library/nginx:1`, and
/// `org/app:1` gives `docker.io/org/app:1`. Docker resolves all of them to the
/// same local image, so a protection recorded under one spelling must cover a
/// candidate recorded under another.
///
/// A reference that names a registry host (its first component has a `.` or
/// `:`, or is `localhost`) keeps its registry, and a bare image ID is
/// returned unchanged.
///
/// A reference with neither a tag nor a digest gets `:latest`, the tag
/// Docker pulls and stores it under: `nginx` gives
/// `docker.io/library/nginx:latest`, so a deployment that recorded `nginx`
/// matches the local `nginx:latest` tag.
///
/// `temps-docker-housekeeping` has the same rule in SQL; keep them in
/// step.
pub fn canonical_image_reference(reference: &str) -> String {
    if reference.is_empty() || reference.starts_with("sha256:") {
        return reference.to_string();
    }
    let canonical = canonical_repository_spelling(reference);
    let has_tag = canonical
        .rsplit('/')
        .next()
        .is_some_and(|last| last.contains(':'));
    if canonical.contains('@') || has_tag {
        canonical
    } else {
        format!("{canonical}:latest")
    }
}

/// [`canonical_image_reference`] before the default tag: the registry and
/// repository spelled one way, tag or digest kept as written.
fn canonical_repository_spelling(reference: &str) -> String {
    let reference = match reference.strip_prefix("index.docker.io/") {
        Some(rest) => format!("docker.io/{rest}"),
        None => reference.to_string(),
    };
    if let Some(rest) = reference.strip_prefix("docker.io/") {
        return if rest.contains('/') {
            reference
        } else {
            format!("docker.io/library/{rest}")
        };
    }
    match reference.split_once('/') {
        None => format!("docker.io/library/{reference}"),
        Some((first, _)) if first.contains('.') || first.contains(':') || first == "localhost" => {
            reference
        }
        Some(_) => format!("docker.io/{reference}"),
    }
}

/// The registry Docker uses when a reference names none.
pub const DOCKER_HUB: &str = "docker.io";

/// The name Docker Hub used to have, which Docker still rewrites.
const LEGACY_DOCKER_HUB: &str = "index.docker.io";

/// Docker's limits: 128 characters for a tag, 255 for a repository path.
const MAX_TAG_LENGTH: usize = 128;
const MAX_REPOSITORY_LENGTH: usize = 255;

/// Why a reference is not one Temps can check. It never carries what stands
/// before an `@` that no digest follows: `user:password@host/app` is a common
/// way to write a login into a reference by mistake.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("'{reference}' is not a valid image reference: {reason}")]
pub struct ImageReferenceError {
    pub reference: String,
    pub reason: String,
}

/// An image reference split into the parts Docker sees, for a decision that
/// must not disagree with what Docker then pulls.
///
/// It follows the grammar Docker itself uses, with the same defaults (no
/// registry is Docker Hub, a one-word Docker Hub name is under `library/`),
/// and refuses what Docker reads in a way that is easy to misjudge: a login
/// before the host, an upper-case first component without a dot (Docker takes
/// it for a host), an IPv6 literal, a host ending in a dot, a digest other
/// than sha256, and a bare image ID.
///
/// [`canonical_image_reference`] compares spellings of references Docker has
/// already accepted and never fails; this one is for deciding.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImageReference {
    registry: String,
    repository: String,
    tag: Option<String>,
    digest: Option<String>,
}

impl ImageReference {
    pub fn parse(reference: &str) -> Result<Self, ImageReferenceError> {
        let invalid = |reason: &str| ImageReferenceError {
            reference: printable(reference),
            reason: reason.to_string(),
        };
        if reference.is_empty() {
            return Err(invalid("it is empty"));
        }
        if reference
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(invalid("it contains a space or a control character"));
        }
        if is_hex(reference, 64) || reference.starts_with("sha256:") {
            return Err(invalid(
                "it is an image ID, which names no registry or repository",
            ));
        }

        let (rest, digest) = match reference.split_once('@') {
            Some((rest, digest)) => {
                if !is_sha256_digest(digest) {
                    return Err(invalid(
                        "what follows '@' must be 'sha256:' and 64 lower-case hexadecimal digits",
                    ));
                }
                (rest, Some(digest.to_string()))
            }
            None => (reference, None),
        };

        let last_component = rest.rfind('/').map_or(0, |slash| slash + 1);
        let (name, tag) = match rest[last_component..].find(':') {
            Some(colon) => {
                let (name, tag) = rest.split_at(last_component + colon);
                let tag = &tag[1..];
                if !is_tag(tag) {
                    return Err(invalid(
                        "a tag is up to 128 letters, digits, '_', '.' and '-', and starts with a letter, a digit or '_'",
                    ));
                }
                (name, Some(tag.to_string()))
            }
            None => (rest, None),
        };

        let (registry, repository) = match name.split_once('/') {
            Some((first, path)) if names_a_registry(first) => {
                if !is_registry(first) {
                    return Err(invalid(
                        "its registry must be a host name or IPv4 address, with an optional port",
                    ));
                }
                (first, path.to_string())
            }
            _ => (DOCKER_HUB, name.to_string()),
        };
        let registry = if registry == LEGACY_DOCKER_HUB {
            DOCKER_HUB
        } else {
            registry
        };
        if registry != DOCKER_HUB
            && (registry.eq_ignore_ascii_case(DOCKER_HUB)
                || registry.eq_ignore_ascii_case(LEGACY_DOCKER_HUB))
        {
            return Err(invalid("write 'docker.io' in lower case"));
        }
        let repository = if registry == DOCKER_HUB && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository
        };
        if repository.len() > MAX_REPOSITORY_LENGTH {
            return Err(invalid("its repository is longer than 255 characters"));
        }
        if !repository.split('/').all(is_path_component) {
            return Err(invalid(
                "each part of its repository must be lower-case letters and digits, separated by '.', '_', '__' or '-'",
            ));
        }

        Ok(Self {
            registry: registry.to_string(),
            repository,
            tag,
            digest,
        })
    }

    /// The registry host as written, `docker.io` when the reference names
    /// none.
    pub fn registry(&self) -> &str {
        &self.registry
    }

    /// The registry host as it is compared: host names have no case, and the
    /// HTTPS port is the default one.
    pub fn comparable_registry(&self) -> String {
        let host = self.registry.to_ascii_lowercase();
        match host.strip_suffix(":443") {
            Some(without_port) => without_port.to_string(),
            None => host,
        }
    }

    /// The path below the registry, with Docker Hub's `library/` filled in.
    pub fn repository(&self) -> &str {
        &self.repository
    }

    pub fn tag(&self) -> Option<&str> {
        self.tag.as_deref()
    }

    /// `sha256:` and the 64 digits, when the reference carries one.
    pub fn digest(&self) -> Option<&str> {
        self.digest.as_deref()
    }

    /// The registry and repository, without tag or digest.
    pub fn name(&self) -> String {
        format!("{}/{}", self.registry, self.repository)
    }

    /// `name@sha256:…` when the reference carries a digest. The tag is left
    /// out: Docker ignores it once there is a digest, and several Docker
    /// endpoints refuse a reference with both.
    pub fn pinned(&self) -> Option<String> {
        self.digest
            .as_ref()
            .map(|digest| format!("{}@{digest}", self.name()))
    }

    /// What to ask a registry for: the digest when there is one, otherwise
    /// the tag, spelled out. Docker's API reads a name with neither as a
    /// request for every tag.
    pub fn pull_reference(&self) -> String {
        self.pinned()
            .unwrap_or_else(|| format!("{}:{}", self.name(), self.tag().unwrap_or("latest")))
    }

    /// This image at `digest`, whatever the reference carried before.
    pub fn at_digest(&self, digest: &str) -> Result<Self, ImageReferenceError> {
        if !is_sha256_digest(digest) {
            return Err(ImageReferenceError {
                reference: format!("{}@{}", self.name(), printable(digest)),
                reason: "a digest is 'sha256:' and 64 lower-case hexadecimal digits".to_string(),
            });
        }
        Ok(Self {
            digest: Some(digest.to_string()),
            ..self.clone()
        })
    }

    /// Whether both name the same repository on the same registry.
    pub fn same_repository(&self, other: &Self) -> bool {
        self.repository == other.repository
            && self.comparable_registry() == other.comparable_registry()
    }
}

/// The digest a registry pull reported, from one status line of Docker's pull
/// stream (`Digest: sha256:…`). It names exactly what was pulled, which
/// inspecting the tag afterwards does not once another pull has moved it.
pub fn digest_from_pull_status(status: &str) -> Option<&str> {
    let digest = status.trim().strip_prefix("Digest:")?.trim();
    is_sha256_digest(digest).then_some(digest)
}

/// The digest under which `reference`'s own repository serves an image, from
/// the `RepoDigests` Docker lists for it. An image pulled from several
/// repositories lists one for each, in no useful order. `None` when its
/// repository is not among them, or is there with more than one digest.
pub fn digest_in_repository(reference: &ImageReference, repo_digests: &[String]) -> Option<String> {
    let mut digests = repo_digests
        .iter()
        .filter_map(|candidate| ImageReference::parse(candidate).ok())
        .filter(|candidate| candidate.same_repository(reference))
        .filter_map(|candidate| candidate.digest);
    let found = digests.next()?;
    digests.all(|other| other == found).then_some(found)
}

/// The name to `docker save` an image under when it is known by digest: an
/// archive saved by digest names no image, so whoever loads it could not find
/// it again. One of the image's own `tags`, of the same repository when there
/// is one; `reference` itself when it is not a digest. With no such tag, its
/// [`transferred_name`] if it has that. `None` when the image has a digest
/// only.
pub fn name_to_export(reference: &str, tags: &[String]) -> Option<String> {
    if !reference.contains('@') {
        return Some(reference.to_string());
    }
    let wanted = ImageReference::parse(reference).ok();
    // The archive names the image on the node too, where such a name stands
    // for one digest.
    let own_name = tags.iter().find(|tag| is_named_after(tag, reference));
    let mut tags = tags.iter().filter(|tag| !is_transferred_name(tag));
    let same_repository = |tag: &&String| {
        matches!(
            (&wanted, ImageReference::parse(tag)),
            (Some(wanted), Ok(tag)) if tag.same_repository(wanted)
        )
    };
    tags.clone()
        .find(same_repository)
        .or_else(|| tags.next())
        .or(own_name)
        .cloned()
}

/// Starts the tag of [`transferred_name`]; the digest's 64 digits follow.
const TRANSFERRED_TAG_PREFIX: &str = "temps-";

/// The name a node keeps its copy of `reference` under when this server sent
/// it. An archive carries no registry digest, and a copy kept under an
/// ordinary tag becomes another image as soon as a newer one arrives under
/// that tag. This name is made from the digest, so it always means the same
/// image. `None` when `reference` is not a digest.
pub fn transferred_name(reference: &str) -> Option<String> {
    let reference = ImageReference::parse(reference).ok()?;
    let digits = reference.digest()?.strip_prefix("sha256:")?;
    Some(format!(
        "{}:{TRANSFERRED_TAG_PREFIX}{digits}",
        reference.name()
    ))
}

/// Whether an image with this `id` and these `repo_digests` is, by its
/// content, the one the digest in `reference` names. The ID is that digest on
/// Docker's containerd image store, and a pulled image lists it. `false` also
/// when the daemon says neither: a name alone never counts, because anybody
/// who can push to the repository can give a tag any name.
pub fn is_content_of(reference: &str, id: &str, repo_digests: &[String]) -> bool {
    let Ok(reference) = ImageReference::parse(reference) else {
        return false;
    };
    let Some(digest) = reference.digest() else {
        return false;
    };
    id == digest || digest_in_repository(&reference, repo_digests).as_deref() == Some(digest)
}

/// Whether `tag` is the [`transferred_name`] of `reference`, in any spelling
/// (Docker lists `nginx:1` for `docker.io/library/nginx:1`).
pub fn is_named_after(tag: &str, reference: &str) -> bool {
    transferred_name(reference)
        .is_some_and(|name| canonical_image_reference(tag) == canonical_image_reference(&name))
}

fn is_transferred_name(name: &str) -> bool {
    name.rsplit_once(':')
        .and_then(|(_, tag)| tag.strip_prefix(TRANSFERRED_TAG_PREFIX))
        .is_some_and(|digits| is_hex(digits, 64))
}

/// `sha256:` and 64 lower-case hexadecimal digits, the only digest Temps
/// accepts for an image.
pub fn is_sha256_digest(digest: &str) -> bool {
    digest
        .strip_prefix("sha256:")
        .is_some_and(|hex| is_hex(hex, 64))
}

fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Docker's test for whether the first component of a name is a registry.
fn names_a_registry(first: &str) -> bool {
    first.contains('.')
        || first.contains(':')
        || first == "localhost"
        || first.bytes().any(|b| b.is_ascii_uppercase())
}

fn is_registry(registry: &str) -> bool {
    let (host, port) = match registry.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (registry, None),
    };
    // Docker takes an upper-case word for a host ("Team/app"), where the
    // person almost certainly meant a Docker Hub organisation.
    if port.is_none() && !host.contains('.') && host != "localhost" {
        return false;
    }
    let port_is_valid = port.is_none_or(|port| {
        !port.starts_with('0')
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok()
    });
    port_is_valid
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn is_tag(tag: &str) -> bool {
    tag.len() <= MAX_TAG_LENGTH
        && tag
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*`
fn is_path_component(component: &str) -> bool {
    let alphanumeric = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    if !component.starts_with(alphanumeric) || !component.ends_with(alphanumeric) {
        return false;
    }
    component
        .split(alphanumeric)
        .filter(|separator| !separator.is_empty())
        .all(|separator| {
            matches!(separator, "." | "_" | "__") || separator.bytes().all(|b| b == b'-')
        })
}

/// A rejected reference as an error may repeat it: without a login written
/// before the host, and not longer than a message can carry.
fn printable(reference: &str) -> String {
    let (name, digest) = match reference.rfind("@sha256:") {
        Some(at) => reference.split_at(at),
        None => (reference, ""),
    };
    let shown = match name.rsplit_once('@') {
        Some((_, after)) => format!("***@{after}{digest}"),
        None => reference.to_string(),
    };
    const LIMIT: usize = 300;
    if shown.chars().count() > LIMIT {
        let head: String = shown.chars().take(LIMIT).collect();
        format!("{head}…")
    } else {
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn parsed(reference: &str) -> ImageReference {
        ImageReference::parse(reference).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn short_and_long_docker_hub_names_are_the_same_image() {
        for spelling in [
            "nginx",
            "library/nginx",
            "docker.io/nginx",
            "docker.io/library/nginx",
            "index.docker.io/nginx",
            "index.docker.io/library/nginx",
        ] {
            assert_eq!(parsed(spelling).name(), "docker.io/library/nginx");
        }
        assert_eq!(parsed("org/app:1").name(), "docker.io/org/app");
    }

    #[test]
    fn a_registry_keeps_its_host_and_port() {
        let reference = parsed("Registry.Example.com:5000/team/app:v1");
        assert_eq!(reference.registry(), "Registry.Example.com:5000");
        assert_eq!(reference.comparable_registry(), "registry.example.com:5000");
        assert_eq!(reference.repository(), "team/app");
        assert_eq!(reference.tag(), Some("v1"));
        assert_eq!(parsed("localhost/app").registry(), "localhost");
        assert_eq!(parsed("registry:5000/app").registry(), "registry:5000");
    }

    /// Without a slash there is no registry, so the colon starts a tag.
    #[test]
    fn a_colon_without_a_slash_is_a_tag() {
        let reference = parsed("registry:5000");
        assert_eq!(reference.name(), "docker.io/library/registry");
        assert_eq!(reference.tag(), Some("5000"));
    }

    #[test]
    fn the_https_port_is_the_default_port() {
        assert!(parsed("git.example.com:443/a/b").same_repository(&parsed("GIT.example.com/a/b")));
        assert!(!parsed("git.example.com:8443/a/b").same_repository(&parsed("git.example.com/a/b")));
        assert!(!parsed("git.example.com/a/b").same_repository(&parsed("git.example.com/a/c")));
    }

    #[test]
    fn a_pinned_reference_drops_the_tag() {
        let reference = parsed(&format!("ghcr.io/org/app:v1@{DIGEST}"));
        assert_eq!(reference.digest(), Some(DIGEST));
        assert_eq!(
            reference.pinned().as_deref(),
            Some(format!("ghcr.io/org/app@{DIGEST}").as_str())
        );
        assert_eq!(parsed("ghcr.io/org/app:v1").pinned(), None);
        assert_eq!(
            reference.pull_reference(),
            format!("ghcr.io/org/app@{DIGEST}")
        );
        assert_eq!(
            parsed("ghcr.io/org/app:v1").pull_reference(),
            "ghcr.io/org/app:v1"
        );
        assert_eq!(
            parsed("nginx").pull_reference(),
            "docker.io/library/nginx:latest"
        );
        assert_eq!(
            parsed("nginx:1").at_digest(DIGEST).unwrap().pinned(),
            Some(format!("docker.io/library/nginx@{DIGEST}"))
        );
        assert!(parsed("nginx:1").at_digest("latest").is_err());
    }

    #[test]
    fn references_docker_would_read_differently_are_refused() {
        let id = &DIGEST["sha256:".len()..];
        for reference in [
            "",
            " nginx",
            "nginx\n",
            "nginx:",
            "nginx:-x",
            "nginx:a:b",
            "Nginx",
            "Team/app",
            "ghcr.io/Org/app",
            "ghcr.io/org//app",
            "ghcr.io/org/app/",
            "ghcr.io/",
            "/app",
            "ghcr.io/org/../app",
            "ghcr.io/org/a___b",
            "ghcr.io./org/app",
            "Docker.io/nginx",
            "INDEX.docker.io/nginx",
            "ghcr.io:/org/app",
            "ghcr.io:0443/org/app",
            "ghcr.io:99999/org/app",
            "-bad.example.com/app",
            "[::1]:5000/app",
            "https://ghcr.io/org/app",
            "user:secret@ghcr.io/org/app",
            "ghcr.io/org/app@sha256:abc",
            "ghcr.io/org/app@sha512:abc",
            &format!("ghcr.io/org/app@{}", DIGEST.to_uppercase()),
            &format!("ghcr.io/org/app@{DIGEST}@{DIGEST}"),
            &format!("nginx:{}", "a".repeat(129)),
            &format!("ghcr.io/{}", "a".repeat(256)),
            DIGEST,
            id,
        ] {
            assert!(
                ImageReference::parse(reference).is_err(),
                "'{reference}' was accepted"
            );
        }
    }

    #[test]
    fn an_error_never_repeats_a_login_written_into_the_reference() {
        for reference in [
            "user:hunter2@ghcr.io/org/app".to_string(),
            format!("user:hunter2@ghcr.io/org/app@{DIGEST}"),
            format!("user:p@hunter2@ghcr.io/org/app@{DIGEST}"),
        ] {
            let message = ImageReference::parse(&reference).unwrap_err().to_string();
            assert!(!message.contains("hunter2"), "{message}");
            assert!(message.contains("ghcr.io/org/app"), "{message}");
        }
    }

    #[test]
    fn a_pull_reports_its_digest_on_one_line() {
        assert_eq!(
            digest_from_pull_status(&format!("Digest: {DIGEST}")),
            Some(DIGEST)
        );
        for status in [
            "Status: Downloaded newer image for nginx:1",
            "Digest: sha256:short",
            "Pulling from library/nginx",
        ] {
            assert_eq!(digest_from_pull_status(status), None);
        }
    }

    /// The same image pushed to two repositories: the first digest listed is
    /// often the other repository's.
    #[test]
    fn the_digest_is_the_one_of_the_references_own_repository() {
        let other = DIGEST.replace("0123", "aaaa");
        let listed = [
            format!("ghcr.io/other/app@{other}"),
            format!("nginx@{DIGEST}"),
        ];
        assert_eq!(
            digest_in_repository(&parsed("docker.io/library/nginx:1"), &listed).as_deref(),
            Some(DIGEST)
        );
        assert_eq!(digest_in_repository(&parsed("redis:7"), &listed), None);
        let ambiguous = [format!("nginx@{DIGEST}"), format!("nginx@{other}")];
        assert_eq!(digest_in_repository(&parsed("nginx"), &ambiguous), None);
    }

    #[test]
    fn an_image_known_by_digest_is_exported_under_one_of_its_tags() {
        let pinned = format!("ghcr.io/org/app@{DIGEST}");
        let tags = [
            "ghcr.io/other/app:v1".to_string(),
            "ghcr.io/org/app:v2".to_string(),
        ];
        assert_eq!(
            name_to_export(&pinned, &tags).as_deref(),
            Some("ghcr.io/org/app:v2")
        );
        assert_eq!(
            name_to_export(&pinned, &tags[..1]).as_deref(),
            Some("ghcr.io/other/app:v1")
        );
        assert_eq!(name_to_export(&pinned, &[]), None);
        assert_eq!(
            name_to_export("ghcr.io/org/app:v9", &tags).as_deref(),
            Some("ghcr.io/org/app:v9")
        );
    }

    #[test]
    fn a_copy_sent_to_a_node_is_named_after_its_digest() {
        let digits = DIGEST.strip_prefix("sha256:").unwrap();
        let name = transferred_name(&format!("ghcr.io/org/app@{DIGEST}")).unwrap();
        assert_eq!(name, format!("ghcr.io/org/app:temps-{digits}"));
        assert!(ImageReference::parse(&name).is_ok(), "{name}");
        assert_eq!(transferred_name("ghcr.io/org/app:v2"), None);

        // Such a name is sent along only when it stands for this very image
        // and nothing else names it: on the node, another image's name could
        // replace the copy it stands for.
        let pinned = format!("ghcr.io/org/app@{}", DIGEST);
        let tags = [name.clone(), "ghcr.io/org/app:v2".to_string()];
        assert_eq!(
            name_to_export(&pinned, &tags).as_deref(),
            Some("ghcr.io/org/app:v2")
        );
        assert_eq!(name_to_export(&pinned, &tags[..1]), Some(name));
        // Docker lists the images of Docker Hub by their short name.
        let short = format!("nginx:temps-{digits}");
        let hub = format!("docker.io/library/nginx@{DIGEST}");
        assert_eq!(
            name_to_export(&hub, std::slice::from_ref(&short)),
            Some(short)
        );
        let other = format!("ghcr.io/org/app:temps-{}", "b".repeat(64));
        assert_eq!(name_to_export(&pinned, &[other]), None);
    }

    #[test]
    fn an_image_is_known_by_its_content_and_not_by_its_name() {
        let pinned = format!("ghcr.io/org/app@{DIGEST}");
        let other = format!("sha256:{}", "b".repeat(64));
        assert!(is_content_of(&pinned, DIGEST, &[]));
        assert!(is_content_of(
            &pinned,
            &other,
            std::slice::from_ref(&pinned)
        ));
        assert!(!is_content_of(&pinned, &other, &[]));
        assert!(!is_content_of(
            &pinned,
            &other,
            &[format!("ghcr.io/org/app@{other}")]
        ));
        assert!(!is_content_of("ghcr.io/org/app:v1", DIGEST, &[]));
    }

    /// Housekeeping and retention compare spellings with
    /// [`canonical_image_reference`]; the two must name the same image.
    #[test]
    fn it_agrees_with_the_canonical_spelling() {
        for reference in [
            "nginx",
            "nginx:1.27",
            "org/app",
            "docker.io/nginx:1",
            "index.docker.io/org/app:2",
            "ghcr.io/org/app:v1",
            "localhost:5000/app",
            "registry.example.com:5000/a/b/c:x",
        ] {
            let reference_parsed = parsed(reference);
            assert_eq!(
                canonical_image_reference(reference),
                format!(
                    "{}:{}",
                    reference_parsed.name(),
                    reference_parsed.tag().unwrap_or("latest")
                )
            );
        }
    }
}
