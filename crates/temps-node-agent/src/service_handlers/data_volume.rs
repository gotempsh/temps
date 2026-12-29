// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The data volume a service container leaves, or a new one would start on.

/// Whether the data volume of service container `name` is there. `None` if
/// Docker does not say.
pub(super) async fn exists(docker: &bollard::Docker, name: &str) -> Option<bool> {
    let volume = format!("{name}_data");
    let inspected = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        docker.inspect_volume(&volume),
    )
    .await;
    match inspected {
        Ok(Ok(_)) => Some(true),
        Ok(Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        })) => Some(false),
        Ok(Err(error)) => {
            tracing::warn!(%volume, %error, "Could not look up a service's data volume");
            None
        }
        Err(_) => {
            tracing::warn!(%volume, "Looking up a service's data volume timed out");
            None
        }
    }
}
