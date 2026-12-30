// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The data volume a service container leaves, or a new one would start on.

use std::time::Duration;

use temps_service_protocol::LeftDataVolume;

use super::absent_removal::container_already_absent;

/// How long all of it may take: the control plane waits for the answer.
const LIMIT: Duration = Duration::from_secs(5);

/// How long to wait before Docker is asked again after an error.
const RETRY_AFTER: Duration = Duration::from_millis(250);

/// Whether the data volume of service container `name` is there. Docker is asked
/// once more after an error: [`LeftDataVolume::Unknown`] stops whatever the
/// control plane was building.
pub(super) async fn look_up(docker: &bollard::Docker, name: &str) -> LeftDataVolume {
    let volume = format!("{name}_data");
    let inspected = tokio::time::timeout(LIMIT, async {
        match docker.inspect_volume(&volume).await {
            Err(error) if !container_already_absent(&error) => {
                tracing::warn!(%volume, %error, "Could not look up a service's data volume; asking again");
                tokio::time::sleep(RETRY_AFTER).await;
                docker.inspect_volume(&volume).await
            }
            answered => answered,
        }
    })
    .await;
    match inspected {
        Ok(Ok(_)) => LeftDataVolume::Present,
        Ok(Err(error)) if container_already_absent(&error) => LeftDataVolume::Absent,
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
