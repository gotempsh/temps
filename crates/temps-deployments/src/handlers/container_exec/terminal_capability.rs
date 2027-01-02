// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET .../terminal/capability`: whether the caller can open a terminal on a
//! container, asked before connecting. It mirrors the checks of
//! `verify_container_exec_access`, which still decides every request.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_auth::{
    permission_guard, project_access_guard, project_permission_guard, project_scope_guard,
    AuthContext, Permission, RequireAuth,
};
use temps_core::problemdetails::Problem;
use utoipa::ToSchema;

use crate::handlers::types::AppState;

/// Why a terminal cannot be opened on a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContainerTerminalBlocker {
    /// The host policy file of this server, or of the worker the container
    /// runs on, denies `container_exec` (ADR-135).
    DeniedByHostPolicy,
    /// The caller lacks the `containers:exec` permission.
    PermissionRequired,
    /// The container has (or had) host Docker access, so only an instance
    /// admin may open a shell in it.
    InstanceAdminRequired,
    /// The environment's "Container exec" setting is off.
    DisabledForEnvironment,
}

/// Whether the caller can open a terminal on a container, and if not, why.
///
/// A browser cannot read the status or body of a rejected WebSocket upgrade,
/// so the console asks here before it connects.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ContainerTerminalCapabilityResponse {
    pub available: bool,
    /// Set when `available` is false
    pub blocker: Option<ContainerTerminalBlocker>,
    /// Human-readable explanation, set when `available` is false
    pub reason: Option<String>,
    /// Console path where this can be changed, when a setting is the blocker
    #[schema(
        example = "/projects/my-app/environments?env=production&view=settings#setting-environment-container-exec"
    )]
    pub setup_path: Option<String>,
}

impl ContainerTerminalCapabilityResponse {
    fn available() -> Self {
        Self {
            available: true,
            blocker: None,
            reason: None,
            setup_path: None,
        }
    }

    fn blocked(
        blocker: ContainerTerminalBlocker,
        reason: impl Into<String>,
        setup_path: Option<String>,
    ) -> Self {
        Self {
            available: false,
            blocker: Some(blocker),
            reason: Some(reason.into()),
            setup_path,
        }
    }
}

/// What keeps this caller out of every container of the project, if anything:
/// their instance role or API key, or their role on the project. Ask only about
/// a caller who may enter the project.
async fn missing_permission(
    state: &AppState,
    auth: &AuthContext,
    project_id: i32,
) -> Result<Option<&'static str>, Problem> {
    if !auth.has_permission(&Permission::ContainersExec) {
        return Ok(Some(
            "Opening a terminal requires the containers:exec permission. Ask an instance admin.",
        ));
    }
    // The guard that decides the request itself. The instance permission and
    // the access to the project are there, so it refuses only for the role.
    let project_role = async {
        project_permission_guard!(
            auth,
            ContainersExec,
            project_id,
            state.project_access_checker
        );
        Ok::<(), Problem>(())
    };
    match project_role.await {
        Ok(()) => Ok(None),
        Err(refused) if refused.status_code == StatusCode::FORBIDDEN => Ok(Some(
            "Your role on this project does not include opening terminals. Ask a project owner or admin to make you a project admin.",
        )),
        Err(failed) => Err(failed),
    }
}

/// Check whether a terminal can be opened on a container
#[utoipa::path(
    tag = "Containers",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/terminal/capability",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID"),
    ),
    responses(
        (status = 200, description = "Whether a terminal can be opened, and why not", body = ContainerTerminalCapabilityResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Container not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_container_terminal_capability(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id)): Path<(i32, i32, String)>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<ContainerTerminalCapabilityResponse>, Problem> {
    // Whoever may open the terminal may ask about it. Everyone else is told
    // only what reading the environment shows them.
    if !auth.has_permission(&Permission::ContainersExec) {
        permission_guard!(auth, EnvironmentsRead);
    }
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let missing_permission = missing_permission(&state, &auth, project_id).await?;
    if missing_permission.is_some() {
        permission_guard!(auth, EnvironmentsRead);
    }

    let (container, environment) = state
        .deployment_service
        .get_container_detail(project_id, environment_id, container_id)
        .await?;

    if let Some(reason) = missing_permission {
        return Ok(Json(ContainerTerminalCapabilityResponse::blocked(
            ContainerTerminalBlocker::PermissionRequired,
            reason,
            None,
        )));
    }

    if let Err(denied) = state.deployment_service.ensure_container_exec_allowed() {
        return Ok(Json(ContainerTerminalCapabilityResponse::blocked(
            ContainerTerminalBlocker::DeniedByHostPolicy,
            denied.to_string(),
            None,
        )));
    }

    // The worker decides by its own file; this is what it last reported.
    if let Some(node_id) = container.node_id {
        if let Some(denied) = state
            .deployment_service
            .advertised_container_exec_denial(node_id)
            .await?
        {
            return Ok(Json(ContainerTerminalCapabilityResponse::blocked(
                ContainerTerminalBlocker::DeniedByHostPolicy,
                denied.to_string(),
                None,
            )));
        }
    }

    let project_slug = state.deployment_service.project_slug(project_id).await?;
    let socket_mounted = state
        .deployment_service
        .deployment_docker_socket_mounted(container.deployment_id)
        .await?;
    if crate::handlers::docker_socket::guard_exec(&project_slug, socket_mounted, &auth).is_err() {
        return Ok(Json(ContainerTerminalCapabilityResponse::blocked(
            ContainerTerminalBlocker::InstanceAdminRequired,
            "This container has access to the host's Docker engine, so only an instance admin can open a terminal in it.",
            None,
        )));
    }

    if !state
        .deployment_service
        .is_container_exec_enabled(project_id, environment_id)
        .await?
    {
        return Ok(Json(ContainerTerminalCapabilityResponse::blocked(
            ContainerTerminalBlocker::DisabledForEnvironment,
            "Container exec is turned off for this environment.",
            Some(format!(
                "/projects/{project_slug}/environments?env={}&view=settings#setting-environment-container-exec",
                environment.slug
            )),
        )));
    }

    Ok(Json(ContainerTerminalCapabilityResponse::available()))
}
