// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The servers' pools, and the errors every kind's handlers return.
//!
//! - `GET /nodes/public-port-pools`: every server's pool and the ports in use.
//! - `PUT /nodes/{node_id}/public-port-pool`: open or close ports on one.
//!
//! Instance administrators only: a pool decides what projects may open on a
//! machine, and the list names projects across the instance.

use std::sync::Arc;

use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, put};
use axum::{Json, Router};
use temps_authz::{permission_guard, RequireAuth};
use temps_core::detached_write::run_to_completion;
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditContext, AuditLogger, RequestMetadata};
use utoipa::OpenApi;

use crate::audit::{AuditedPool, PublicPortPoolUpdatedAudit};
use crate::error::{PortHolder, PublicPortError};
use crate::service::PublicPortService;
use crate::types::{
    stored_node, PortRange, PublicPortInUse, PublicPortPool, PublicPortPoolsResponse,
    PublicPortProtocol, PublicPortStatus, PublicPortsCapability, UpdatePublicPortPoolRequest,
};

/// A claim on a port somebody else holds.
pub const PORT_TAKEN_PROBLEM_TYPE: &str = "https://temps.sh/probs/public-port-taken";
/// A pool somebody else saved since it was read.
pub const POOL_CHANGED_PROBLEM_TYPE: &str = "https://temps.sh/probs/public-port-pool-changed";
/// A server that opens no ports, with `reason_code`.
pub const UNAVAILABLE_PROBLEM_TYPE: &str = "https://temps.sh/probs/public-ports-unavailable";
/// A claim that must acknowledge the protections it bypasses.
pub const UNACKNOWLEDGED_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/public-port-unprotected-not-acknowledged";

fn titled(noun: &str, rest: &str) -> String {
    let mut chars = noun.chars();
    let first = chars.next().map(|first| first.to_ascii_uppercase());
    first.into_iter().chain(chars).chain(rest.chars()).collect()
}

impl From<PublicPortError> for Problem {
    fn from(error: PublicPortError) -> Self {
        let detail = error.to_string();
        match error {
            PublicPortError::WorkloadNotFound { noun, .. } => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title(titled(noun, " Not Found"))
                    .with_detail(detail)
            }
            PublicPortError::ClaimNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Public Port Not Found")
                .with_detail(detail),
            PublicPortError::ServerNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Server Not Found")
                .with_detail(detail),
            PublicPortError::KindNotSupported { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Public Ports Not Supported")
                    .with_detail(detail)
            }
            PublicPortError::Unavailable { refusal, .. } => {
                problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_type(UNAVAILABLE_PROBLEM_TYPE)
                    .with_title("Public Ports Unavailable")
                    .with_detail(detail)
                    .with_value("reason_code", refusal.code())
            }
            PublicPortError::Blocked { code, .. } => {
                problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_type("https://temps.sh/probs/public-port-blocked")
                    .with_title("Public Port Not Possible")
                    .with_detail(detail)
                    .with_value("reason_code", code)
            }
            PublicPortError::NotAcknowledged { .. } => {
                problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_type(UNACKNOWLEDGED_PROBLEM_TYPE)
                    .with_title("Protections Will Not Apply")
                    .with_detail(detail)
            }
            PublicPortError::InvalidClaim { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Public Port")
                .with_detail(detail),
            PublicPortError::OutsidePool { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_type("https://temps.sh/probs/public-port-outside-pool")
                .with_title("Port Not Open For Projects")
                .with_detail(detail),
            // Says nothing of who holds it: that is for `disclose_holder`.
            PublicPortError::PortTaken { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_type(PORT_TAKEN_PROBLEM_TYPE)
                .with_title("Public Port Taken")
                .with_detail(format!("{detail}. Choose another, or let Temps pick one")),
            PublicPortError::PoolExhausted { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("No Free Public Port")
                .with_detail(detail),
            PublicPortError::InvalidPool { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Port Pool")
                .with_detail(detail),
            PublicPortError::PoolInUse { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Ports In Use")
                .with_detail(detail),
            PublicPortError::PublishAddressInUse { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Ports In Use")
                    .with_detail(detail)
            }
            PublicPortError::PoolChanged { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_type(POOL_CHANGED_PROBLEM_TYPE)
                .with_title("Pool Changed Meanwhile")
                .with_detail(detail),
            PublicPortError::NotRedeployed { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Redeploy Did Not Start")
                .with_detail(detail),
            PublicPortError::RepublishFailed { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_type("https://temps.sh/probs/public-port-still-open")
                .with_title("Public Port Still Open")
                .with_detail(detail),
            PublicPortError::StillDeploying { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_type("https://temps.sh/probs/public-port-deploying")
                .with_title("Deployment In Progress")
                .with_detail(detail),
            PublicPortError::Database { operation, source } => {
                tracing::error!(operation, error = %source, "public ports: database error");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_detail(format!("Could not finish {operation}"))
            }
        }
    }
}

/// The problem for `error`, naming who holds a taken port when `may_see`
/// says the caller can see that project. Without it the answer is the same
/// whoever holds the port.
pub fn disclose_holder(error: PublicPortError, may_see: impl FnOnce(i32) -> bool) -> Problem {
    let holder = match &error {
        PublicPortError::PortTaken { holder, .. } => Some(holder.clone()),
        _ => None,
    };
    let problem = Problem::from(error);
    match holder {
        Some(PortHolder::Project { project_id, name }) if may_see(project_id) => problem
            .with_value("held_by_project_id", project_id)
            .with_value("held_by_project", name),
        Some(
            PortHolder::Project { .. } | PortHolder::DatabaseCluster | PortHolder::OtherProcess,
        )
        | None => problem,
    }
}

pub struct PublicPortPoolsAppState {
    pub service: Arc<PublicPortService>,
    pub audit: Arc<dyn AuditLogger>,
}

#[derive(OpenApi)]
#[openapi(
    paths(list_public_port_pools, update_public_port_pool),
    components(schemas(
        PublicPortPoolsResponse,
        PublicPortPool,
        PublicPortsCapability,
        PublicPortInUse,
        PublicPortProtocol,
        PublicPortStatus,
        PortRange,
        UpdatePublicPortPoolRequest
    ))
)]
pub struct PublicPortPoolsApiDoc;

pub fn router(state: Arc<PublicPortPoolsAppState>) -> Router {
    Router::new()
        .route("/nodes/public-port-pools", get(list_public_port_pools))
        .route(
            "/nodes/{node_id}/public-port-pool",
            put(update_public_port_pool),
        )
        .with_state(state)
}

/// Every server's public ports
///
/// Which TCP and UDP ports each server gives out to projects, whether it can
/// open any (and if not, what is missing), and which project holds each port
/// in use. The control plane is server `0`.
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/nodes/public-port-pools",
    responses(
        (status = 200, description = "Every server's pool", body = PublicPortPoolsResponse),
        (status = 401, description = "Unauthorized", body = problemdetails::ProblemDetails),
        (status = 403, description = "Instance administrators only", body = problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
async fn list_public_port_pools(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<PublicPortPoolsAppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);
    let on = state.service.enabled();
    let servers = state
        .service
        .servers()
        .await?
        .into_iter()
        .map(|(server, held)| PublicPortPool::of(server, held, on))
        .collect();
    Ok(Json(PublicPortPoolsResponse { servers }))
}

/// Open or close public ports on a server
///
/// Replaces the server's pool: the TCP and UDP ports projects may claim on
/// it. Opening a port here opens nothing by itself; a project has to claim
/// it. Ports Temps uses, and the range the server gives to outgoing
/// connections, are refused. So is dropping a port a project holds, or
/// changing the address ports are published on while one is open. Send the
/// `revision` you read, so a change somebody made meanwhile is not undone.
#[utoipa::path(
    tag = "Nodes",
    put,
    path = "/nodes/{node_id}/public-port-pool",
    params(("node_id" = i32, Path, description = "Server ID; 0 is the control plane")),
    request_body = UpdatePublicPortPoolRequest,
    responses(
        (status = 200, description = "The pool as it is now", body = PublicPortPool),
        (status = 400, description = "Invalid range or address", body = problemdetails::ProblemDetails),
        (status = 401, description = "Unauthorized", body = problemdetails::ProblemDetails),
        (status = 403, description = "Instance administrators only", body = problemdetails::ProblemDetails),
        (status = 404, description = "Server not found", body = problemdetails::ProblemDetails),
        (status = 409, description = "A project holds a port this would drop or move, or the pool changed since `revision`", body = problemdetails::ProblemDetails),
        (status = 422, description = "This server opens no public ports (`reason_code` says why)", body = problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
async fn update_public_port_pool(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<PublicPortPoolsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(node_id): Path<i32>,
    Json(request): Json<UpdatePublicPortPoolRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    // On its own task: a client that disconnects cannot stop it between the
    // change and its audit entry.
    let pool = run_to_completion(
        format!("change the public port pool of server {node_id}"),
        async move {
            let node = stored_node(node_id);
            // Both as the change's own transaction saw them: a later change
            // must not end up in this one's entry.
            let (previous, current) = state.service.set_pool(node, request.into()).await?;
            let event = PublicPortPoolUpdatedAudit {
                context,
                node_id,
                node_name: current.name.clone(),
                previous: AuditedPool::from(&previous),
                current: AuditedPool::from(&current),
            };
            if let Err(error) = state.audit.create_audit_log(&event).await {
                tracing::error!(%error, node_id, "public ports: failed to audit a pool change");
            }
            let held = state.service.held_on(node).await?;
            Ok(PublicPortPool::of(current, held, state.service.enabled()))
        },
    )
    .await?;
    Ok(Json(pool))
}
