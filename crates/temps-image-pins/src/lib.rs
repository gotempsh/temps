// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The database and helper images Temps runs, pinned by digest.
//!
//! A tag can be moved: by its publisher, or by whoever takes over the
//! publisher's account. Each release therefore carries the digest of every
//! image it downloads on its own account ([`ALL`], in `images.rs`), and an
//! operator can copy that list to a mirror before installing.
//!
//! Two ways to use a pin:
//!
//! - a helper Temps starts itself names [`PinnedImage::reference`]
//!   (`repo:tag@sha256:…`), which [`ready`] downloads, and Docker accepts
//!   nothing else;
//! - a managed service keeps the plain tag in its stored configuration, and
//!   [`pull`] makes that tag mean the pinned digest on this host. The
//!   configuration and the reference its container was created from do not
//!   change, so an upgrade of Temps recreates no container, and the previous
//!   release still understands every service after a downgrade.
//!
//! `scripts/image_pins.py` updates the digests and CI checks them.

mod images;
mod pull;

pub use images::*;
pub use pull::{pull, ready, PullOutcome};

use temps_docker_util::image_reference::canonical_image_reference;

/// What Temps uses a pinned image for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageUse {
    /// A managed service (database, cache, object store) runs it for as long
    /// as the service exists.
    Service,
    /// A short-lived container for one task: a backup, a copy, a scan.
    Helper,
}

/// One image, at the digest this release was built with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinnedImage {
    /// `repo:tag`, as services store it. `None` for an image that is only
    /// published for use by digest.
    pub tagged: Option<&'static str>,
    /// The digest of the multi-architecture index, `sha256:…`.
    pub digest: &'static str,
    /// The full reference to run: `repo:tag@sha256:…`, or `repo@sha256:…`.
    /// Docker verifies the digest and ignores the tag.
    pub reference: &'static str,
    pub used_as: ImageUse,
    /// What Temps runs it for, as shown to an operator.
    pub purpose: &'static str,
}

/// The pin for `reference`, when it is the tag of an image in [`ALL`] in any
/// spelling Docker treats as the same (`mongo:7`, `docker.io/library/mongo:7`).
/// A reference that carries a digest already says what to run: no pin.
pub fn find(reference: &str) -> Option<&'static PinnedImage> {
    if reference.contains('@') {
        return None;
    }
    let wanted = canonical_image_reference(reference);
    ALL.iter().copied().find(|image| {
        image
            .tagged
            .is_some_and(|tagged| canonical_image_reference(tagged) == wanted)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_pin_is_a_full_lowercase_sha256_of_one_image() {
        let mut seen = HashSet::new();
        for image in ALL {
            let hex = image.digest.strip_prefix("sha256:").unwrap_or_default();
            assert!(
                hex.len() == 64
                    && hex
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{} has a bad digest",
                image.reference
            );
            assert!(image.reference.ends_with(&format!("@{}", image.digest)));
            if let Some(tagged) = image.tagged {
                assert_eq!(image.reference, format!("{tagged}@{}", image.digest));
            }
            assert!(!image.purpose.is_empty(), "{}", image.reference);
            assert!(seen.insert(image.reference), "{} twice", image.reference);
        }
    }

    #[test]
    fn a_tag_is_found_in_every_spelling_docker_treats_as_the_same() {
        for spelling in [
            "gotempsh/postgres-walg:18-bookworm",
            "docker.io/gotempsh/postgres-walg:18-bookworm",
            "index.docker.io/gotempsh/postgres-walg:18-bookworm",
        ] {
            assert_eq!(find(spelling), Some(&POSTGRES_WALG_18), "{spelling}");
        }
        assert_eq!(find("docker.io/library/mongo:7"), Some(&MONGO_7));
        assert_eq!(find("busybox"), Some(&BUSYBOX));
    }

    #[test]
    fn another_registry_tag_or_an_explicit_digest_is_not_pinned() {
        for reference in [
            "gotempsh/postgres-walg:18.3-bookworm",
            "ghcr.io/gotempsh/postgres-walg:18-bookworm",
            "registry.example.com/gotempsh/postgres-walg:18-bookworm",
            "docker.io.example.com/library/mongo:7",
            "redis:8",
            POSTGRES_WALG_18.reference,
            "",
        ] {
            assert_eq!(find(reference), None, "{reference}");
        }
    }
}
