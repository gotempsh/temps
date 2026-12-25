// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The images this build downloads on its own account, each with the digest
//! it runs, so an operator can read them or copy them to a mirror.

use temps_core::release_images as embedded;
use temps_image_pins::ImageUse;

use crate::types::{ReleaseImage, ReleaseImageUse};

/// Every image this build pins. Needs no database and no Docker daemon.
///
/// The sandbox images are built for each release, so only official releases
/// carry their digests; a local build lists the others.
pub fn release_images() -> Vec<ReleaseImage> {
    let platform = temps_image_pins::ALL.iter().map(|image| {
        entry(
            image.reference,
            match image.used_as {
                ImageUse::Service => ReleaseImageUse::Service,
                ImageUse::Helper => ReleaseImageUse::Helper,
            },
            image.purpose,
        )
    });
    let connectors = std::iter::once(entry(
        temps_connector_pins::cloudflared::IMAGE,
        ReleaseImageUse::Connector,
        "Cloudflare Tunnel connector",
    ));
    let sandboxes = [
        (
            Some(embedded::PREVIEW_GATEWAY.unwrap_or(embedded::LOCAL_PREVIEW_GATEWAY_IMAGE)),
            "Serves the previews of sandboxes",
        ),
        (embedded::DAEMON_NODEJS, "Agent workspace with Node.js"),
        (embedded::DAEMON_PYTHON, "Agent workspace with Python"),
        (embedded::DAEMON_ALL, "Agent workspace with every runtime"),
        (embedded::SANDBOX_NODE, "Node.js sandbox"),
        (embedded::SANDBOX_BUN, "Bun sandbox"),
        (embedded::SANDBOX_PYTHON, "Python sandbox"),
        (embedded::SANDBOX_RUST, "Rust sandbox"),
        (embedded::SANDBOX_GO, "Go sandbox"),
        (embedded::SANDBOX_FULL, "Sandbox with every runtime"),
    ]
    .into_iter()
    .filter_map(|(reference, purpose)| {
        reference.map(|reference| entry(reference, ReleaseImageUse::Sandbox, purpose))
    });
    platform.chain(connectors).chain(sandboxes).collect()
}

fn entry(reference: &str, used_as: ReleaseImageUse, purpose: &str) -> ReleaseImage {
    ReleaseImage {
        reference: reference.to_string(),
        digest: reference
            .rsplit_once('@')
            .map(|(_, digest)| digest.to_string())
            .unwrap_or_default(),
        used_as,
        purpose: purpose.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_listed_image_can_be_mirrored_by_digest() {
        let images = release_images();
        let mut seen = HashSet::new();
        for image in &images {
            let hex = image.digest.strip_prefix("sha256:").unwrap_or_default();
            assert_eq!(hex.len(), 64, "{} has no digest", image.reference);
            assert!(
                seen.insert(image.reference.clone()),
                "{} is listed twice",
                image.reference
            );
        }
        for used_as in [
            ReleaseImageUse::Service,
            ReleaseImageUse::Helper,
            ReleaseImageUse::Connector,
            ReleaseImageUse::Sandbox,
        ] {
            assert!(
                images.iter().any(|image| image.used_as == used_as),
                "no {used_as:?} image is listed"
            );
        }
    }
}
