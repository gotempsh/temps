// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing a service container by its identity, not only its name (see
//! [`temps_service_protocol::removal`]).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use std::sync::Arc;
use temps_service_protocol::removal::{self, ContainerRemoval, RemovalError};

use super::{error_response, ok_response, removal_to_its_end, CreateInProgress};
use crate::handlers::{AgentResponse, AgentState};

/// Remove a service container and its data volumes, only if the container that
/// has the name is still the one with the given ID.
///
/// The name's create claim is held from the comparison until the volumes are
/// gone, so no create on this node takes the name, and the volume with it,
/// in between, also when the caller hangs up halfway. Every step can be
/// repeated, so such a caller asks again.
#[utoipa::path(
    tag = "Services",
    delete,
    path = "/agent/services/{name}/containers/{container_id}",
    params(
        ("name" = String, Path, description = "Service container name"),
        ("container_id" = String, Path, description = "Docker's full ID of the container expected under that name")
    ),
    responses(
        (status = 200, description = "What became of the container: removed, already absent, or replaced by another one, in which case nothing was touched", body = AgentResponse<ContainerRemoval>),
        (status = 400, description = "Not a container ID"),
        (status = 401, description = "Unauthorized"),
        (status = 409, description = "A create or a removal for this name is running, or the container was renamed; nothing was touched"),
        (status = 500, description = "Remove failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn remove_service_container(
    State(state): State<Arc<AgentState>>,
    Path((name, container_id)): Path<(String, String)>,
) -> impl IntoResponse {
    let removal = remove_if_still_the_same(state, name.clone(), container_id);
    removal_to_its_end(name, removal).await
}

/// [`remove_service_container`], detached from its request.
async fn remove_if_still_the_same(
    state: Arc<AgentState>,
    name: String,
    container_id: String,
) -> axum::response::Response {
    if container_id.is_empty() || !container_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!("'{container_id}' is not a container ID, so service '{name}' was not removed"),
        )
        .into_response();
    }
    let Some(docker) = state.docker.as_ref() else {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Docker client not available".to_string(),
        )
        .into_response();
    };
    let Some(_claim) = CreateInProgress::claim(&name) else {
        tracing::warn!(service = %name, %container_id, "Refusing to remove a service container: a create or removal for this name is running");
        return error_response(
            StatusCode::CONFLICT,
            format!(
                "A create or removal for service '{name}' is still running on this node, so its \
                 container was not removed; retry in a moment"
            ),
        )
        .into_response();
    };
    tracing::info!(service = %name, %container_id, "Removing service container by its ID");
    match removal::remove_service_container(docker, &name, Some(&container_id)).await {
        Ok(outcome) => {
            match &outcome {
                ContainerRemoval::Removed { .. } => state.lifecycle_fence.forget(&name),
                // Nothing was removed: a container that has the name now, or
                // is about to, may own the fence's stop record.
                ContainerRemoval::Absent { .. } => {}
                ContainerRemoval::Replaced {
                    container_id: found,
                } => tracing::warn!(
                    service = %name,
                    expected = %container_id,
                    found = %found,
                    "Service container was not removed: its name belongs to another container now"
                ),
            }
            ok_response(outcome).into_response()
        }
        Err(error) => {
            tracing::error!(service = %name, %container_id, %error, "Failed to remove service container");
            let status = match &error {
                RemovalError::Renamed { .. } => StatusCode::CONFLICT,
                RemovalError::LookUp { .. }
                | RemovalError::NoId { .. }
                | RemovalError::Remove { .. } => StatusCode::INTERNAL_SERVER_ERROR,
            };
            error_response(status, error.to_string()).into_response()
        }
    }
}

#[cfg(test)]
mod tests;
