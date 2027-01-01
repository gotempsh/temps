// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An environment's public TCP and UDP ports (ADR-142).
//!
//! - `GET /projects/{project_id}/environments/{environment_id}/public-ports`:
//!   the ports it holds, and whether it can have more (and if not, why).
//! - `POST` the same path: open a port at the next deployment.
//! - `DELETE .../public-ports/{port_id}`: close one, now.
//!
//! These are the environment's URLs and authorization. Everything behind
//! them (the rules, the types, the errors, the audit entries) is
//! `temps-workload-ports`; the servers' pools have their own routes there.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{delete, get};
use axum::{Extension, Json, Router};
use temps_auth::{project_permission_guard, project_scope_guard, RequireAuth};
use temps_core::detached_write::run_to_completion;
use temps_core::problemdetails::{Problem, ProblemDetails};
use temps_core::{
    AuditContext, AuditLogger, ProjectAccessChecker, RequestMetadata, CONTROL_PLANE_NODE_ID,
};
use temps_workload_ports::audit::{AuditedPort, PublicPortRemovedAudit, PublicPortsClaimedAudit};
use temps_workload_ports::error::PortHolder;
use temps_workload_ports::handlers::disclose_holder;
use temps_workload_ports::types::{
    CreatePublicPortRequest, CreatedPublicPorts, PortRange, PublicPort, PublicPortBlocker,
    PublicPortProtocol, PublicPortProtocolChoice, PublicPortServer,
    PublicPortService as PublicPortServiceResponse, PublicPortStatus, PublicPortsCapability,
    PublicPortsResponse, RemovedPublicPort, SuggestedPublicPort,
};
use temps_workload_ports::{Claimed, PublicPortError, Removal};
use utoipa::OpenApi;

use crate::services::public_ports::{workload, EnvironmentPublicPorts};

pub struct EnvironmentPublicPortsAppState {
    pub service: Arc<EnvironmentPublicPorts>,
    pub audit_service: Arc<dyn AuditLogger>,
    /// Team-based project access, when a plugin provides it.
    pub project_access_checker: Option<Arc<dyn ProjectAccessChecker>>,
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_environment_public_ports,
        create_environment_public_port,
        delete_environment_public_port
    ),
    components(schemas(
        PublicPortsResponse,
        PublicPortsCapability,
        PublicPortServer,
        PortRange,
        PublicPort,
        PublicPortProtocol,
        PublicPortProtocolChoice,
        PublicPortStatus,
        PublicPortServiceResponse,
        SuggestedPublicPort,
        PublicPortBlocker,
        CreatePublicPortRequest,
        CreatedPublicPorts,
        RemovedPublicPort
    ))
)]
pub struct EnvironmentPublicPortsApiDoc;

pub fn routes() -> Router<Arc<EnvironmentPublicPortsAppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/environments/{environment_id}/public-ports",
            get(get_environment_public_ports).post(create_environment_public_port),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/public-ports/{port_id}",
            delete(delete_environment_public_port),
        )
}

/// Whether the caller may know that `project_id` holds a port.
async fn may_read_project(
    auth: &temps_auth::AuthContext,
    project_id: i32,
    checker: &Option<Arc<dyn ProjectAccessChecker>>,
) -> Result<(), Problem> {
    project_permission_guard!(auth, ProjectsRead, project_id, checker);
    project_scope_guard!(auth, project_id);
    Ok(())
}

/// The environment's public TCP and UDP ports
///
/// The ports clients connect to directly, without the Temps proxy, with the
/// address to give them and whether each is open. `capability` says whether
/// its server can open ports now and, if not, what is missing; `blockers`
/// lists the environment's own settings that a public port does not work
/// with; `unprotected_by` names protections that are on and do not apply to
/// a public port.
#[utoipa::path(
    tag = "Environments",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/public-ports",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 200, description = "Public ports", body = PublicPortsResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Environment not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_environment_public_ports(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<EnvironmentPublicPortsAppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        EnvironmentsRead,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    let administrator = auth.has_permission(&temps_auth::Permission::SystemAdmin);
    let ports = state.service.status(project_id, environment_id).await?;
    Ok(Json(PublicPortsResponse::of(ports, administrator)))
}

/// Open a public port
///
/// Claims a TCP or UDP port (or one number on both) on the environment's
/// server, from the ports an administrator opened there. It opens at the next
/// deployment. The environment then runs one replica on that server, and a
/// deployment stops the old container before it starts the new one.
///
/// Clients connect to the server directly, so TLS, sign-in, passwords, IP
/// rules, rate limits and Shield do not apply. When any of them is on, the
/// request must say `acknowledge_unprotected: true`.
#[utoipa::path(
    tag = "Environments",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/public-ports",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    request_body = CreatePublicPortRequest,
    responses(
        (status = 201, description = "Port claimed. It opens at the next deployment", body = CreatedPublicPorts),
        (status = 400, description = "Invalid port, name or service, or a port outside the pool", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Environment not found", body = ProblemDetails),
        (status = 409, description = "The port is taken, or no port is free", body = ProblemDetails),
        (status = 422, description = "The server opens no public ports, a setting is in the way, or bypassed protections were not acknowledged (`reason_code` says which)", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_environment_public_port(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<EnvironmentPublicPortsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Json(request): Json<CreatePublicPortRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        EnvironmentsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    // On its own task: a client that disconnects cannot stop it between the
    // claim and its audit entry.
    let created = run_to_completion(
        format!("claim a public port for environment {environment_id}"),
        async move {
            let acknowledged_unprotected = request.acknowledge_unprotected;
            let claimed = state
                .service
                .claim(project_id, environment_id, request.into())
                .await;
            let Claimed { claims, server } = match claimed {
                Ok(claimed) => claimed,
                Err(error) => {
                    let holder = match &error {
                        PublicPortError::PortTaken {
                            holder: PortHolder::Project { project_id, .. },
                            ..
                        } => Some(*project_id),
                        _ => None,
                    };
                    let may_see = match holder {
                        Some(holder) => {
                            may_read_project(&auth, holder, &state.project_access_checker)
                                .await
                                .is_ok()
                        }
                        None => false,
                    };
                    return Err(disclose_holder(error, |_| may_see));
                }
            };
            let event = PublicPortsClaimedAudit {
                context,
                project_id,
                workload: workload(environment_id).to_string(),
                node_id: server.node_id.unwrap_or(CONTROL_PLANE_NODE_ID),
                ports: claims.iter().map(AuditedPort::from).collect(),
                acknowledged_unprotected,
            };
            if let Err(error) = state.audit_service.create_audit_log(&event).await {
                tracing::error!(%error, project_id, environment_id, "public ports: failed to audit a claim");
            }
            Ok(CreatedPublicPorts {
                ports: claims
                    .into_iter()
                    .map(|claim| PublicPort::of(claim, &server))
                    .collect(),
            })
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(created)))
}

/// Close a public port
///
/// A port no container publishes is free at once (`freed: true`). One that is
/// open is closed by the deployment that is under way, or else by redeploying
/// the version that runs now without it: the port is `releasing`, and nobody
/// else can claim it, until that is done. While a deployment is opening the
/// port it cannot be closed: wait for that one, or cancel it. The environment
/// stays on its server.
#[utoipa::path(
    tag = "Environments",
    delete,
    path = "/projects/{project_id}/environments/{environment_id}/public-ports/{port_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("port_id" = i64, Path, description = "Public port ID")
    ),
    responses(
        (status = 200, description = "Closed, or closing", body = RemovedPublicPort),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Environment or port not found", body = ProblemDetails),
        (status = 409, description = "A deployment is opening it now, or the redeploy that closes it could not start: it is still held", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_environment_public_port(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<EnvironmentPublicPortsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id, port_id)): Path<(i32, i32, i64)>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        EnvironmentsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    let removed = run_to_completion(
        format!("remove public port {port_id} of environment {environment_id}"),
        async move {
            let removal = state
                .service
                .remove(project_id, environment_id, port_id)
                .await?;
            let freed = matches!(removal, Removal::Freed(_));
            // Given up either way, so it is in the log also when what closes
            // it did not start.
            let event = PublicPortRemovedAudit {
                context,
                project_id,
                workload: workload(environment_id).to_string(),
                node_id: removal.claim().node_id.unwrap_or(CONTROL_PLANE_NODE_ID),
                port: AuditedPort::from(removal.claim()),
                freed,
            };
            if let Err(error) = state.audit_service.create_audit_log(&event).await {
                tracing::error!(%error, project_id, environment_id, port_id, "public ports: failed to audit a removal");
            }
            match removal {
                Removal::Stuck { error, .. } => Err(error.into()),
                Removal::Freed(_) | Removal::Releasing(_) => {
                    Ok(RemovedPublicPort { id: port_id, freed })
                }
            }
        },
    )
    .await?;
    Ok(Json(removed))
}
