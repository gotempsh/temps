// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The data volume a service container leaves, or a new one would start on.

use temps_service_protocol::LeftDataVolume;

/// Whether the data volume of service container `name` is there.
pub(super) async fn look_up(docker: &bollard::Docker, name: &str) -> LeftDataVolume {
    let volume = format!("{name}_data");
    let inspected = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        docker.inspect_volume(&volume),
    )
    .await;
    match inspected {
        Ok(Ok(_)) => LeftDataVolume::Present,
        Ok(Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        })) => LeftDataVolume::Absent,
        Ok(Err(error)) => {
            tracing::warn!(%volume, %error, "Could not look up a service's data volume");
            LeftDataVolume::Unknown
        }
        Err(_) => {
            tracing::warn!(%volume, "Looking up a service's data volume timed out");
            LeftDataVolume::Unknown
        }
    }
}
