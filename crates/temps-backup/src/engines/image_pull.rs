// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared helper for ensuring a Docker image is locally cached before
//! `create_container`.
//!
//! Without this, fresh prod hosts 404 on `create_container` with
//! "No such image: …" because the engine assumed Docker would auto-pull
//! (it doesn't — bare `create_container` against a missing image fails).

use bollard::Docker;
use tracing::{debug, info};

use crate::execution::engine_v2::BackupError;

/// An image that is on the host, under the name to create a container from.
///
/// That can differ from the name that was asked for, and the host may not know
/// the other one.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "create the container from this image; the host may not have the name that was pulled"]
pub struct PulledImage(String);

impl PulledImage {
    pub fn into_reference(self) -> String {
        self.0
    }
}

/// Ensure `image_tag` is pulled and available locally, and return the
/// reference to create the container from. No-op if Docker already has the
/// image cached; otherwise streams a pull and returns after the daemon
/// reports completion.
///
/// A helper Temps pins (`temps-image-pins`) comes back as its digest, whatever
/// the host calls by the tag. Any other image comes back as it was given, and
/// a copy already on the host is used as it is.
///
/// Pull failures are mapped to `BackupError::Failed` so the engine's caller
/// surfaces a useful message ("failed to pull '…': …") instead of a generic
/// 404 on the subsequent `create_container` call.
///
/// `engine` is the engine key (e.g. `"control_plane"`, `"postgres_pgdump"`);
/// errors carry it in logs so failures land on the right engine in the UI.
pub async fn ensure_image_pulled_v2(
    image_tag: &str,
    engine: &str,
) -> Result<PulledImage, BackupError> {
    let docker = connect_to_docker("ensure_image_pulled_v2", engine)?;
    let failed = |e: temps_docker_util::DockerUtilError| BackupError::Failed {
        reason: format!("failed to pull '{}': {}", image_tag, e.cause_text()),
    };

    let helper = temps_image_pins::find(image_tag)
        .filter(|pin| pin.used_as == temps_image_pins::ImageUse::Helper);
    if let Some(pin) = helper {
        let image = temps_image_pins::ready(&docker, pin, None)
            .await
            .map_err(failed)?;
        return Ok(PulledImage(image.to_string()));
    }

    if docker.inspect_image(image_tag).await.is_ok() {
        return Ok(PulledImage(image_tag.to_string()));
    }

    info!(
        image_tag,
        engine, "ensure_image_pulled_v2: image not cached, pulling"
    );

    temps_image_pins::pull(&docker, image_tag, None)
        .await
        .map_err(failed)?;
    info!(image_tag, engine, "Docker pull complete");
    Ok(PulledImage(image_tag.to_string()))
}

/// Refresh an image from its registry even if the same tag exists locally.
///
/// This is reserved for short-lived helpers that receive credentials. A local
/// actor must not be able to pre-populate a trusted tag and have that image run
/// with backup credentials.
pub async fn force_pull_image_v2(image_tag: &str, engine: &str) -> Result<(), BackupError> {
    let docker = connect_to_docker("force_pull_image_v2", engine)?;

    info!(
        image_tag,
        engine, "force_pull_image_v2: refreshing image from registry"
    );
    pull_image(&docker, image_tag, engine).await
}

fn connect_to_docker(operation: &str, engine: &str) -> Result<Docker, BackupError> {
    Docker::connect_with_local_defaults().map_err(|error| BackupError::Failed {
        reason: format!("{operation} ({engine}): failed to connect to Docker: {error}"),
    })
}

fn split_image_tag(image_tag: &str) -> (&str, Option<&str>) {
    if image_tag.contains("@sha256:") {
        return (image_tag, None);
    }

    match image_tag.rsplit_once(':') {
        Some((image, tag)) if !tag.contains('/') => (image, Some(tag)),
        _ => (image_tag, Some("latest")),
    }
}

async fn pull_image(docker: &Docker, image_tag: &str, engine: &str) -> Result<(), BackupError> {
    let (image, tag) = split_image_tag(image_tag);
    temps_docker_util::pull_image_with_progress(
        docker,
        temps_docker_util::PullSpec::new(image).tag(tag),
        |info| {
            if let Some(status) = &info.status {
                debug!(image_tag, engine, "Docker pull: {}", status);
            }
        },
    )
    .await
    .map_err(|e| BackupError::Failed {
        reason: format!("failed to pull '{}': {}", image_tag, e.cause_text()),
    })?;

    info!(image_tag, engine, "Docker pull complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::split_image_tag;

    #[test]
    fn split_image_tag_handles_explicit_and_implicit_tags() {
        assert_eq!(
            split_image_tag("minio/mc:RELEASE.2025-08-13T08-35-41Z"),
            ("minio/mc", Some("RELEASE.2025-08-13T08-35-41Z"))
        );
        assert_eq!(split_image_tag("minio/mc"), ("minio/mc", Some("latest")));
    }

    #[test]
    fn split_image_tag_does_not_treat_registry_port_as_tag() {
        assert_eq!(
            split_image_tag("registry.example.test:5000/minio/mc"),
            ("registry.example.test:5000/minio/mc", Some("latest"))
        );
    }

    #[test]
    fn split_image_tag_preserves_digest_reference() {
        let image = "minio/mc@sha256:0123456789abcdef";
        assert_eq!(split_image_tag(image), (image, None));
        let tagged_image = "mongo:7.0.39-jammy@sha256:0123456789abcdef";
        assert_eq!(split_image_tag(tagged_image), (tagged_image, None));
    }
}
