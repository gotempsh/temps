// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing a service whose container Docker no longer has: idempotent,
//! and clearing its data volume under the name's create claim.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use bollard::query_parameters::InspectContainerOptions;

use super::{error_response, ok_response, CreateInProgress};

/// Whether removing a container failed only because Docker has no such
/// container.
pub(super) fn container_already_absent(error: &bollard::errors::Error) -> bool {
    matches!(
        error,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

/// The removal of service `name` whose container Docker no longer has.
///
/// Its data volume is cleared too, so a member re-added under the same
/// name starts from a fresh volume, never on a surviving `pg_autoctl.cfg`
/// with the old member's identity. That is done holding the name's create
/// claim ([`CreateInProgress`]), the one every create of `name` takes for
/// its whole run, and only once the container is confirmed still absent
/// under it: a create running now refuses the removal (409, retry), and a
/// create that finished meanwhile owns the volume, which is left alone. A
/// volume that cannot be removed fails the removal, so it is not reported
/// complete while the old identity survives.
pub(super) async fn remove_absent_service_volumes(
    docker: &bollard::Docker,
    name: &str,
    volume_names: std::collections::HashSet<String>,
) -> axum::response::Response {
    let Some(_claim) = CreateInProgress::claim(name) else {
        tracing::warn!(service = %name, "Refusing to clear an absent service's volumes: a create for this name is running");
        return error_response(
            StatusCode::CONFLICT,
            format!(
                "Service '{}' has no container, but a create for this name is running on this \
                 node, so its data volume cannot be cleared now; retry the removal",
                name
            ),
        )
        .into_response();
    };
    match docker
        .inspect_container(name, None::<InspectContainerOptions>)
        .await
    {
        Err(error) if container_already_absent(&error) => {}
        Ok(_) => {
            tracing::info!(
                service = %name,
                "A same-name service container was created after this removal found none; \
                 leaving its volumes to it"
            );
            return ok_response("already absent".to_string()).into_response();
        }
        Err(error) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "Failed to confirm service '{}' is still absent before clearing its data \
                     volume: {}",
                    name, error
                ),
            )
            .into_response();
        }
    }
    for volume_name in volume_names {
        match docker
            .remove_volume(
                &volume_name,
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await
        {
            Ok(()) => {
                tracing::info!(service = %name, volume = %volume_name, "Data volume of an absent service removed");
            }
            Err(error) if container_already_absent(&error) => {}
            Err(error) => {
                tracing::error!(service = %name, volume = %volume_name, "Failed to remove the data volume of an absent service: {}", error);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "Service '{}' has no container, but its data volume '{}' could not be \
                         removed: {}; retry the removal so a re-added service does not inherit it",
                        name, volume_name, error
                    ),
                )
                .into_response();
            }
        }
    }
    tracing::info!(service = %name, "Service container was already absent; its data volumes are cleared");
    ok_response("already absent".to_string()).into_response()
}
