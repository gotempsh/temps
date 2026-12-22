// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET`/`PUT /network-policy/project-isolation`: the setting, and what the
//! nodes confirmed ([`crate::isolation`]).

use super::*;
use crate::enforcement::NODE_MODE_SETUP_PATH;
use crate::isolation::{NamedFlow, NodeIsolation, ProjectIsolation};
use temps_workload_netpol::SegmentationMode;

/// One node on project isolation.
#[derive(Debug, Serialize, ToSchema)]
pub struct NodeProjectIsolationResponse {
    /// 0 is the control plane.
    pub node_id: i32,
    #[schema(example = "worker-1")]
    pub name: String,
    /// The node's network policy mode, the ceiling of what it does: `off`,
    /// `shadow` (at most observes) or `enforce`.
    #[schema(example = "enforce")]
    pub node_mode: String,
    /// `enforcing` and `observing` only while the node's last report says it
    /// found the rules in its kernel. Otherwise `off`, `pending` (not
    /// confirmed yet), `failed`, `unsupported` (a macOS worker, an older
    /// agent) or `unreachable`.
    #[schema(example = "enforcing")]
    pub state: String,
    /// Why the node does less than the setting asks for.
    pub reason: Option<String>,
    /// Containers on the same networks that belong to no project (helpers,
    /// backups, anything Temps did not start). They still reach, and are
    /// reached by, every workload there.
    pub unattributed_containers: u32,
}

impl From<NodeIsolation> for NodeProjectIsolationResponse {
    fn from(n: NodeIsolation) -> Self {
        Self {
            node_id: n.node_id,
            name: n.name,
            node_mode: n.mode.as_str().to_string(),
            state: n.state.as_str().to_string(),
            reason: n.reason,
            unattributed_containers: n.unattributed_containers,
        }
    }
}

/// One end of a flow between projects.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProjectIsolationWorkload {
    /// `deployment` (an environment), `service` or `sandbox`.
    #[schema(example = "deployment")]
    pub kind: String,
    pub id: i64,
    #[schema(example = "shop / production")]
    pub name: String,
}

/// Traffic from a workload to one it shares no project with.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProjectIsolationFlow {
    pub from: ProjectIsolationWorkload,
    pub to: ProjectIsolationWorkload,
    /// `tcp` or `udp`.
    #[schema(example = "tcp")]
    pub protocol: String,
    #[schema(example = 5432)]
    pub port: u16,
}

impl From<NamedFlow> for ProjectIsolationFlow {
    fn from(f: NamedFlow) -> Self {
        let end = |workload: WorkloadRef, name| ProjectIsolationWorkload {
            kind: workload.kind.as_str().to_string(),
            id: workload.id,
            name,
        };
        Self {
            from: end(f.flow.from, f.from_name),
            to: end(f.flow.to, f.to_name),
            protocol: f.flow.protocol,
            port: f.flow.port,
        }
    }
}

/// Whether workloads of different projects can reach each other.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProjectIsolationResponse {
    /// What the nodes are asked to do about traffic between projects: `off`,
    /// `observe` (list it) or `enforce` (refuse it).
    #[schema(example = "observe")]
    pub mode: String,
    /// The mode is `enforce` and every node that runs workloads confirmed
    /// that it refuses traffic between projects.
    pub configured: bool,
    /// Why projects are not isolated; absent when `configured`.
    pub reason: Option<String>,
    /// The console path where this is set; absent when `configured`.
    #[schema(example = "/settings/network-policy")]
    pub setup_path: Option<String>,
    pub nodes: Vec<NodeProjectIsolationResponse>,
    /// Traffic between projects in the last hour, at most 100 entries: what
    /// `enforce` would refuse, or refuses. An allow rule between the two
    /// workloads lets it through.
    pub flows: Vec<ProjectIsolationFlow>,
}

impl From<ProjectIsolation> for ProjectIsolationResponse {
    fn from(p: ProjectIsolation) -> Self {
        Self {
            mode: p.mode.as_str().to_string(),
            configured: p.isolated,
            reason: p.reason,
            setup_path: p.setup_path,
            nodes: p.nodes.into_iter().map(Into::into).collect(),
            flows: p.flows.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SetProjectIsolationRequest {
    /// `off`, `observe` or `enforce`.
    #[schema(example = "observe")]
    pub mode: String,
}

#[utoipa::path(
    tag = "Network Policy",
    get,
    path = "/network-policy/project-isolation",
    responses(
        (status = 200, description = "The setting, each node's state and recent traffic between projects", body = ProjectIsolationResponse),
        (status = 401, description = "Unauthorized", body = problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn get_project_isolation(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<NetworkPolicyAppState>>,
) -> Result<impl IntoResponse, Problem> {
    require_reader(&auth)?;
    let isolation = state.service.project_isolation().await?;
    Ok(Json(ProjectIsolationResponse::from(isolation)))
}

#[utoipa::path(
    tag = "Network Policy",
    put,
    path = "/network-policy/project-isolation",
    request_body = SetProjectIsolationRequest,
    responses(
        (status = 200, description = "The setting now in effect; nodes take it up on their next pass", body = ProjectIsolationResponse),
        (status = 400, description = "Not `off`, `observe` or `enforce`", body = problemdetails::ProblemDetails),
        (status = 401, description = "Unauthorized", body = problemdetails::ProblemDetails),
        (status = 403, description = "Instance administrators only", body = problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn set_project_isolation(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<NetworkPolicyAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<SetProjectIsolationRequest>,
) -> Result<impl IntoResponse, Problem> {
    require_admin(&auth)?;
    let mode: SegmentationMode = request
        .mode
        .parse()
        .map_err(|e: temps_workload_netpol::UnknownSegmentationMode| bad_request(e.to_string()))?;
    let (previous, settings) = state
        .service
        .set_project_isolation(mode, Some(auth.user_id()))
        .await?;
    let mut audit =
        NetworkPolicyAudit::new("NETWORK_POLICY_PROJECT_ISOLATION_UPDATED", &auth, &metadata);
    audit.previous_mode = Some(previous.as_str().to_string());
    audit.mode = Some(settings.project_isolation.as_str().to_string());
    audit.record(&state.audit).await;
    let isolation = match state.service.project_isolation().await {
        Ok(isolation) => isolation,
        // The change stands and is audited: answering 500 would have a
        // client write it twice.
        Err(e) => {
            warn!(error = %e, "Project isolation saved, but reading where the nodes stand failed");
            ProjectIsolation {
                mode: settings.project_isolation,
                isolated: false,
                reason: Some(
                    "The setting was saved. Where the nodes stand could not be read; reload to \
                     see it."
                        .to_string(),
                ),
                setup_path: Some(NODE_MODE_SETUP_PATH.to_string()),
                nodes: Vec::new(),
                flows: Vec::new(),
            }
        }
    };
    Ok(Json(ProjectIsolationResponse::from(isolation)))
}

#[cfg(test)]
mod tests;
