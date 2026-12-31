// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The data volume a service container leaves, or a new one would start on.

use std::time::Duration;

use temps_core::retry::RetryConfig;
use temps_service_protocol::LeftDataVolume;

use super::absent_removal::container_already_absent;

/// How long all of it may take: the control plane waits for the answer.
const LIMIT: Duration = Duration::from_secs(5);

/// How often Docker is asked while it answers with an error.
const ATTEMPTS: u32 = 2;

/// How long to wait before Docker is asked again.
const RETRY_AFTER: Duration = Duration::from_millis(250);

/// Whether Docker may well answer when it is asked again: it could not be reached,
/// or failed itself. What it refuses or does not have stays so.
fn may_pass(error: &bollard::errors::Error) -> bool {
    use bollard::errors::Error;
    match error {
        Error::DockerResponseServerError { status_code, .. } => {
            matches!(status_code, 408 | 429 | 500..=599)
        }
        Error::RequestTimeoutError
        | Error::IOError { .. }
        | Error::HyperResponseError { .. }
        | Error::HyperLegacyError { .. } => true,
        _ => false,
    }
}

/// Whether the data volume of service container `name` is there. Docker is asked
/// once more after an error that [may pass](may_pass): [`LeftDataVolume::Unknown`]
/// stops whatever the control plane was building.
pub(super) async fn look_up(docker: &bollard::Docker, name: &str) -> LeftDataVolume {
    let volume = format!("{name}_data");
    let again = RetryConfig::new(ATTEMPTS).with_base_delay(RETRY_AFTER);
    let inspected = tokio::time::timeout(
        LIMIT,
        again.retry_if(|| docker.inspect_volume(&volume), may_pass),
    )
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
