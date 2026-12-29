// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The name of a container that a request names by its ID.

use bollard::query_parameters::InspectContainerOptions;

/// Why the name of a container known by its ID could not be told.
#[derive(Debug, thiserror::Error)]
pub(super) enum ContainerNameError {
    #[error("could not look up the name of container '{container_id}': {source}")]
    LookUp {
        container_id: String,
        source: bollard::errors::Error,
    },
    #[error("Docker gave no name for container '{container_id}'")]
    NoName { container_id: String },
}

/// The name of the container `reference` stands for. A stop can name a container
/// by Docker's full ID, to reach that one and no other, while a start of it comes
/// under its name: both have to be ordered under the same one.
pub(super) async fn name_of_container(
    docker: &bollard::Docker,
    reference: &str,
) -> Result<String, ContainerNameError> {
    let is_id = reference.len() == 64 && reference.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !is_id {
        return Ok(reference.to_string());
    }
    let container = docker
        .inspect_container(reference, None::<InspectContainerOptions>)
        .await
        .map_err(|source| ContainerNameError::LookUp {
            container_id: reference.to_string(),
            source,
        })?;
    container
        .name
        .map(|name| name.trim_start_matches('/').to_string())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ContainerNameError::NoName {
            container_id: reference.to_string(),
        })
}
