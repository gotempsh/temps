// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sandbox placement (ADR-048): which node a new sandbox runs on.
//!
//! * The operator allow-list lives in `AppSettings.agent_sandbox.allowed_node_ids`.
//!   `None` = every node (the default); the control plane is id `0`.
//! * An explicit request (`node: "worker-1"`, `"7"`, `"control-plane"`) must
//!   name an allowed, active node — otherwise the create fails with a typed
//!   error. There is never a silent fallback to another node.
//! * Without a request, the control plane is used when it is allowed, so a
//!   single-node install behaves exactly as before. When the operator has
//!   excluded it, the allowed active worker with the fewest live sandboxes
//!   wins (ties → lowest id).
//! * A dedicated node (`temps.sh/role=dedicated`) is never chosen
//!   automatically; it takes a sandbox only when the request names it.
//! * On a control plane that runs no workloads (ADR 063) the control plane
//!   is never a candidate, whatever the allow-list says: an explicit request
//!   for it is refused, and automatic placement with no usable worker fails
//!   with the worker-node-required problem pointing at Settings → Nodes.

use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, FromQueryResult, QueryFilter, QueryOrder,
    QuerySelect,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use temps_entities::{nodes, sandboxes};
use utoipa::ToSchema;

use crate::error::SandboxError;

/// Id the placement API uses for the control plane (it has no `nodes` row).
/// Matches `CONTROL_PLANE_NODE_ID` used for services.
pub const CONTROL_PLANE_NODE_ID: i32 = 0;
/// Name the placement API and responses use for the control plane.
pub const CONTROL_PLANE_NAME: &str = "control-plane";

/// Only `active` nodes accept new sandboxes. Draining/drained nodes keep the
/// sandboxes they host but get no new ones.
const PLACEABLE_STATUS: &str = "active";

/// Operator allow-list. `None` = all nodes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlacementPolicy {
    pub allowed_node_ids: Option<Vec<i32>>,
    /// This server is a control plane that runs no workloads (ADR 063), so
    /// the control plane itself never takes a sandbox. `false` (the
    /// default) on every install that runs workloads.
    pub control_plane_runs_no_workloads: bool,
}

impl PlacementPolicy {
    pub fn allows(&self, node_id: i32) -> bool {
        if node_id == CONTROL_PLANE_NODE_ID && self.control_plane_runs_no_workloads {
            return false;
        }
        self.allowed_node_ids
            .as_ref()
            .is_none_or(|ids| ids.contains(&node_id))
    }
}

/// Why the control plane takes no sandboxes on a server that runs no
/// workloads; shown in the placement listing and on its node page.
pub const CONTROL_PLANE_RUNS_NO_WORKLOADS_REASON: &str =
    "this control plane runs no workloads; sandboxes run on worker nodes";

/// How a caller named a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestedNode {
    ControlPlane,
    Id(i32),
    Name(String),
}

impl RequestedNode {
    pub fn parse(raw: &str) -> Self {
        let value = raw.trim();
        match value {
            "0" | CONTROL_PLANE_NAME | "control_plane" | "local" => Self::ControlPlane,
            _ => match value.parse::<i32>() {
                Ok(id) if id > 0 => Self::Id(id),
                _ => Self::Name(value.to_string()),
            },
        }
    }
}

/// `allowed` without ids of nodes that no longer exist. The control plane
/// (`0`) always exists.
pub fn existing_node_ids(allowed: Option<Vec<i32>>, workers: &[WorkerNode]) -> Option<Vec<i32>> {
    allowed.map(|ids| {
        ids.into_iter()
            .filter(|id| *id == CONTROL_PLANE_NODE_ID || workers.iter().any(|w| w.id == *id))
            .collect()
    })
}

/// Pick the `requested` node out of a [`describe`] listing.
pub fn find_node(nodes: Vec<PlacementNode>, requested: &RequestedNode) -> Option<PlacementNode> {
    nodes.into_iter().find(|n| match requested {
        RequestedNode::ControlPlane => n.is_control_plane,
        RequestedNode::Id(id) => !n.is_control_plane && n.id == *id,
        RequestedNode::Name(name) => !n.is_control_plane && n.name == *name,
    })
}

/// One row of `GET /sandboxes/placement`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PlacementNode {
    /// Node id; `0` for the control plane.
    pub id: i32,
    pub name: String,
    pub is_control_plane: bool,
    /// Node status (`active`, `offline`, `draining`, …). Always `active`
    /// for the control plane.
    pub status: String,
    /// Allowed by the operator's sandbox placement settings.
    pub allowed: bool,
    /// Can take a new sandbox right now (allowed and active).
    pub eligible: bool,
    /// Why the node is not eligible, when it isn't.
    pub reason: Option<String>,
    /// Sandboxes on the node whose compute is running.
    pub running_sandboxes: u64,
    /// Sandboxes on the node still being created: the image is being pulled
    /// or the container started. Their rows already say `running`, so they
    /// are counted here instead of in `running_sandboxes`.
    #[serde(default)]
    pub starting_sandboxes: u64,
    /// Sandboxes on the node that are stopped: they keep their files and
    /// placement and can be resumed, but use no CPU or memory.
    pub stopped_sandboxes: u64,
    /// Every sandbox the node holds that is not destroyed: running, stopped
    /// and starting.
    pub hosted_sandboxes: u64,
    /// Deprecated: the same number as `hosted_sandboxes`. It counts stopped
    /// sandboxes too, which the name did not say; read `running_sandboxes`
    /// and `stopped_sandboxes` instead.
    #[schema(deprecated)]
    pub live_sandboxes: u64,
    /// Labelled `temps.sh/role=dedicated`: automatic placement never picks
    /// it, but a sandbox that requests it by id or name may still run there
    /// when it is `eligible`. Always `false` for the control plane.
    #[serde(default)]
    pub dedicated: bool,
    /// Whether the node would take a sandbox created without a node, were it
    /// allowed: `false` for a dedicated worker, a control plane that runs no
    /// workloads, and a node that cannot take sandboxes right now (offline,
    /// build-only, being evicted). Lets a client tell, before saving an
    /// allow-list, whether sandboxes created without a node would fail.
    #[serde(default)]
    pub takes_unrequested_sandboxes: bool,
    /// Every backend a sandbox can ask for, and whether this node can run
    /// it. A node that cannot says why, so a client can show the choice and
    /// its fix rather than hide it.
    #[serde(default)]
    pub backends: Vec<NodeBackend>,
}

/// Whether one node can run sandboxes on one backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NodeBackend {
    pub backend: temps_sandbox_providers::SandboxBackend,
    pub available: bool,
    /// Why the node cannot run it, and how to fix that when it can be fixed.
    pub reason: Option<String>,
}

/// Why a worker node cannot run `backend`: its agent creates Docker
/// containers only (ADR-048).
pub fn worker_backend_unavailable(backend: temps_sandbox_providers::SandboxBackend) -> String {
    format!(
        "the {backend} backend is not available on worker nodes, which run docker \
         sandboxes only; use the docker backend or the control plane"
    )
}

/// What a worker node can run, for [`PlacementNode::backends`].
pub fn worker_backends() -> Vec<NodeBackend> {
    temps_sandbox_providers::SELECTABLE_SANDBOX_BACKENDS
        .into_iter()
        .map(|backend| {
            let available = temps_sandbox_providers::WORKER_SANDBOX_BACKENDS.contains(&backend);
            NodeBackend {
                backend,
                available,
                reason: (!available).then(|| worker_backend_unavailable(backend)),
            }
        })
        .collect()
}

/// Why an otherwise active worker cannot take new sandboxes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    /// A build-only node (`temps.sh/role=builder`).
    BuildOnly,
    /// A dedicated edge (`temps.sh/role=edge`, ADR-119 D1): it takes public
    /// traffic and runs nothing else.
    Edge,
    /// No heartbeat within [`HEARTBEAT_THRESHOLD_SECS`].
    NoHeartbeat,
    /// The node's agent address is plain `http://`. A sandbox call carries
    /// the node token, environment variables and file contents, so it is
    /// only made over an mTLS (`https://`) node address.
    PlainHttp,
    /// An eviction of this node's sandboxes is running.
    Evicting,
}

impl Blocked {
    /// Phrased to follow "Node 'x' is …" (see [`SandboxError::NodeNotReady`]).
    pub fn status_phrase(&self) -> &'static str {
        match self {
            Blocked::BuildOnly => "a build-only node",
            Blocked::Edge => "an edge node, which takes public traffic and runs no sandboxes",
            Blocked::NoHeartbeat => "not sending heartbeats",
            Blocked::PlainHttp => {
                "reachable only over a plain http:// address (sandboxes need an https (mTLS) \
                 node address; re-join the node with `temps join` to give it one)"
            }
            Blocked::Evicting => "having its sandboxes evicted",
        }
    }

    /// The reason shown in the placement listing.
    pub fn reason(&self) -> String {
        match self {
            Blocked::PlainHttp => {
                "node address uses http://; sandboxes need an https (mTLS) node address".to_string()
            }
            Blocked::Evicting => "sandboxes on this node are being evicted".to_string(),
            Blocked::BuildOnly | Blocked::Edge | Blocked::NoHeartbeat => {
                format!("node is {}", self.status_phrase())
            }
        }
    }
}

/// A worker as far as placement cares.
#[derive(Debug, Clone)]
pub struct WorkerNode {
    pub id: i32,
    pub name: String,
    pub status: String,
    /// Why an otherwise active node cannot take sandboxes.
    pub blocked: Option<Blocked>,
    /// Labelled `temps.sh/role=dedicated`: only an explicit request may
    /// place a sandbox on it.
    pub dedicated: bool,
}

/// Why a worker cannot take a new sandbox right now.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unplaceable<'a> {
    /// Its status is not `active` (offline, draining, …).
    Status(&'a str),
    Blocked(&'a Blocked),
}

impl Unplaceable<'_> {
    /// Phrased to follow "Node 'x' is …".
    fn status_phrase(&self) -> String {
        match self {
            Unplaceable::Status(status) => (*status).to_string(),
            Unplaceable::Blocked(blocked) => blocked.status_phrase().to_string(),
        }
    }

    fn reason(&self) -> String {
        match self {
            Unplaceable::Status(status) => format!("node is {status}"),
            Unplaceable::Blocked(blocked) => blocked.reason(),
        }
    }
}

impl WorkerNode {
    /// `Err` when the node cannot take a new sandbox right now.
    fn placeable(&self) -> Result<(), Unplaceable<'_>> {
        if self.status != PLACEABLE_STATUS {
            return Err(Unplaceable::Status(&self.status));
        }
        match &self.blocked {
            Some(blocked) => Err(Unplaceable::Blocked(blocked)),
            None => Ok(()),
        }
    }
}

/// Mark the workers whose sandboxes are being evicted: they take no new
/// sandboxes until the eviction finishes.
pub fn mark_evicting(workers: &mut [WorkerNode], evicting: &std::collections::HashSet<i32>) {
    for w in workers.iter_mut().filter(|w| evicting.contains(&w.id)) {
        w.blocked = Some(Blocked::Evicting);
    }
}

/// Whether a node agent address is mTLS (`https://`).
pub fn is_https_address(address: &str) -> bool {
    address
        .trim()
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

/// Node label marking a build-only node; same contract as the deploy
/// scheduler (`temps_deployments::services::node_scheduler`).
const NODE_ROLE_LABEL: &str = "temps.sh/role";
const BUILDER_NODE_ROLE: &str = "builder";
const DEDICATED_NODE_ROLE: &str = "dedicated";

/// A node that has not sent a heartbeat for this long is treated as down,
/// matching the deploy scheduler's threshold.
const HEARTBEAT_THRESHOLD_SECS: i64 = 90;

/// Where placement wants a new sandbox, before any chosen worker is asked
/// whether it can run one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Candidates {
    ControlPlane,
    /// The worker the caller asked for by name or id.
    Requested {
        id: i32,
        name: String,
    },
    /// Allowed, placeable workers, best first (fewest live sandboxes, ties
    /// to the lowest id). Never empty.
    Ranked(Vec<(i32, String)>),
}

/// Pure placement decision, separated from the database for testing.
/// `live` maps node id → live sandbox count (control plane under id 0).
pub fn candidates(
    policy: &PlacementPolicy,
    workers: &[WorkerNode],
    live: &HashMap<i32, u64>,
    requested: Option<&RequestedNode>,
) -> Result<Candidates, SandboxError> {
    match requested {
        Some(RequestedNode::ControlPlane) => {
            if policy.control_plane_runs_no_workloads {
                return Err(SandboxError::control_plane_requested_without_workloads());
            }
            if policy.allows(CONTROL_PLANE_NODE_ID) {
                Ok(Candidates::ControlPlane)
            } else {
                Err(SandboxError::NodeNotAllowed {
                    node: CONTROL_PLANE_NAME.to_string(),
                })
            }
        }
        Some(req) => {
            let node = workers
                .iter()
                .find(|w| match req {
                    RequestedNode::Id(id) => w.id == *id,
                    RequestedNode::Name(name) => w.name == *name,
                    RequestedNode::ControlPlane => false,
                })
                .ok_or_else(|| SandboxError::NodeNotFound {
                    node: match req {
                        RequestedNode::Id(id) => id.to_string(),
                        RequestedNode::Name(name) => name.clone(),
                        RequestedNode::ControlPlane => CONTROL_PLANE_NAME.to_string(),
                    },
                })?;
            if !policy.allows(node.id) {
                return Err(SandboxError::NodeNotAllowed {
                    node: node.name.clone(),
                });
            }
            if let Err(why) = node.placeable() {
                return Err(SandboxError::NodeNotReady {
                    node: node.name.clone(),
                    status: why.status_phrase(),
                });
            }
            Ok(Candidates::Requested {
                id: node.id,
                name: node.name.clone(),
            })
        }
        None => {
            if policy.allows(CONTROL_PLANE_NODE_ID) {
                return Ok(Candidates::ControlPlane);
            }
            let (mut ranked, dedicated): (Vec<&WorkerNode>, Vec<&WorkerNode>) = workers
                .iter()
                .filter(|w| policy.allows(w.id) && w.placeable().is_ok())
                .partition(|w| !w.dedicated);
            if ranked.is_empty() {
                if dedicated.is_empty() {
                    if policy.control_plane_runs_no_workloads {
                        return Err(SandboxError::NoWorkerNodeForSandboxes {
                            detail: why_no_worker(policy, workers),
                        });
                    }
                    return Err(SandboxError::NoPlacementNode);
                }
                return Err(SandboxError::DedicatedNodesOnly {
                    nodes: dedicated
                        .iter()
                        .map(|w| {
                            format!(
                                "node {} ({}) is dedicated ({NODE_ROLE_LABEL}={DEDICATED_NODE_ROLE}) \
                                 and only takes sandboxes that request it",
                                w.id, w.name
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("; "),
                });
            }
            ranked.sort_by_key(|w| (live.get(&w.id).copied().unwrap_or(0), w.id));
            Ok(Candidates::Ranked(
                ranked.into_iter().map(|w| (w.id, w.name.clone())).collect(),
            ))
        }
    }
}

/// Why automatic placement found no worker, naming each one: the detail of
/// [`SandboxError::NoWorkerNodeForSandboxes`].
fn why_no_worker(policy: &PlacementPolicy, workers: &[WorkerNode]) -> String {
    if workers.is_empty() {
        return "no worker node has joined it yet".to_string();
    }
    let reasons: Vec<String> = workers
        .iter()
        .map(|w| {
            let why = if !policy.allows(w.id) {
                "excluded by sandbox placement settings".to_string()
            } else {
                match w.placeable() {
                    Err(why) => why.reason(),
                    // Only dedicated workers are placeable but unranked, and
                    // those are reported by `DedicatedNodesOnly` instead.
                    Ok(()) => "only takes sandboxes that request it".to_string(),
                }
            };
            format!("node '{}': {why}", w.name)
        })
        .collect();
    format!(
        "none of its worker nodes can take one ({})",
        reasons.join("; ")
    )
}

/// [`candidates`] without asking any worker: the node placement would try
/// first (`None` = control plane).
pub fn choose(
    policy: &PlacementPolicy,
    workers: &[WorkerNode],
    live: &HashMap<i32, u64>,
    requested: Option<&RequestedNode>,
) -> Result<Option<i32>, SandboxError> {
    Ok(match candidates(policy, workers, live, requested)? {
        Candidates::ControlPlane => None,
        Candidates::Requested { id, .. } => Some(id),
        Candidates::Ranked(ranked) => ranked.first().map(|(id, _)| *id),
    })
}

/// Asks a worker whether it can run a sandbox right now.
#[async_trait::async_trait]
pub trait NodeProbe: Send + Sync {
    /// `Err(reason)` when it cannot (unreachable, Docker down, an agent
    /// that predates sandbox support). The reason is shown after the node's
    /// name, so it need not repeat it.
    async fn check(&self, node_id: i32) -> Result<(), String>;
}

/// Most workers one automatic placement asks before giving up: a cluster
/// of broken workers must not turn one create into a long series of
/// timeouts.
pub const MAX_PROBED_CANDIDATES: usize = 3;

/// How long one worker gets to answer whether it can run a sandbox.
pub const NODE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Settle [`candidates`] into a node by asking the chosen worker(s) whether
/// they can run a sandbox. The control plane is never asked (single-node
/// installs make no node calls). An explicitly requested worker that cannot
/// run one is an error naming it; automatic placement moves on to the next
/// candidate, up to [`MAX_PROBED_CANDIDATES`].
pub async fn settle(
    candidates: Candidates,
    probe: &dyn NodeProbe,
) -> Result<Option<i32>, SandboxError> {
    match candidates {
        Candidates::ControlPlane => Ok(None),
        Candidates::Requested { id, name } => match probe.check(id).await {
            Ok(()) => Ok(Some(id)),
            Err(reason) => {
                tracing::warn!(
                    node_id = id,
                    node = %name,
                    %reason,
                    "sandbox placement: requested node cannot run sandboxes"
                );
                Err(SandboxError::NodeNotReady {
                    node: name,
                    status: format!("not ready to run sandboxes ({reason})"),
                })
            }
        },
        Candidates::Ranked(ranked) => {
            let mut failures = Vec::new();
            for (id, name) in ranked.into_iter().take(MAX_PROBED_CANDIDATES) {
                match probe.check(id).await {
                    Ok(()) => return Ok(Some(id)),
                    Err(reason) => {
                        tracing::warn!(
                            node_id = id,
                            node = %name,
                            %reason,
                            "sandbox placement: skipping a node that cannot run sandboxes"
                        );
                        failures.push(format!("node '{name}': {reason}"));
                    }
                }
            }
            Err(SandboxError::NoReadyPlacementNode {
                reasons: failures.join("; "),
            })
        }
    }
}

/// Reports every worker ready. For tests that don't exercise probing.
#[cfg(test)]
pub(crate) struct EveryNodeReady;

#[cfg(test)]
#[async_trait::async_trait]
impl NodeProbe for EveryNodeReady {
    async fn check(&self, _node_id: i32) -> Result<(), String> {
        Ok(())
    }
}

/// [`NodeProbe`] over the worker's agent API (`/agent/sandboxes/status`),
/// using the same resolver (and so the same mTLS client) as every other
/// sandbox call to that node.
pub struct ResolverNodeProbe {
    resolver: std::sync::Arc<dyn temps_sandbox_providers::node_routing::RemoteNodeResolver>,
    timeout: std::time::Duration,
}

impl ResolverNodeProbe {
    pub fn new(
        resolver: std::sync::Arc<dyn temps_sandbox_providers::node_routing::RemoteNodeResolver>,
    ) -> Self {
        Self {
            resolver,
            timeout: NODE_PROBE_TIMEOUT,
        }
    }
}

#[async_trait::async_trait]
impl NodeProbe for ResolverNodeProbe {
    async fn check(&self, node_id: i32) -> Result<(), String> {
        let ask = async {
            let provider = self
                .resolver
                .provider_for(node_id)
                .await
                .map_err(|e| e.to_string())?;
            if provider.is_available().await {
                return Ok(());
            }
            // `is_available` only says no; the status call says why (an
            // agent without sandbox support answers a bare 404, which the
            // remote provider reports as "upgrade temps on the node").
            match provider.image_status().await {
                Err(e) => Err(e.to_string()),
                Ok(_) => Err("Docker is not available on the node, so it cannot run \
                              sandboxes; check Docker on the node"
                    .to_string()),
            }
        };
        let answer = match tokio::time::timeout(self.timeout, ask).await {
            Ok(answer) => answer,
            Err(_) => Err(format!(
                "the node did not answer a sandbox status check within {}s",
                self.timeout.as_secs()
            )),
        };
        // Part of this text comes from the worker.
        answer.map_err(|reason| crate::services::sandbox_service::bounded_reason(&reason))
    }
}

/// Annotate every node (control plane first) with its placement state.
pub fn describe(
    policy: &PlacementPolicy,
    workers: &[WorkerNode],
    counts: &HashMap<i32, NodeSandboxCounts>,
) -> Vec<PlacementNode> {
    let counts_of = |id: i32| counts.get(&id).copied().unwrap_or_default();
    let control_plane_counts = counts_of(CONTROL_PLANE_NODE_ID);
    let cp_allowed = policy.allows(CONTROL_PLANE_NODE_ID);
    let cp_reason = if policy.control_plane_runs_no_workloads {
        Some(CONTROL_PLANE_RUNS_NO_WORKLOADS_REASON.to_string())
    } else {
        (!cp_allowed).then(|| "excluded by sandbox placement settings".to_string())
    };
    let mut out = vec![PlacementNode {
        id: CONTROL_PLANE_NODE_ID,
        name: CONTROL_PLANE_NAME.to_string(),
        is_control_plane: true,
        status: PLACEABLE_STATUS.to_string(),
        allowed: cp_allowed,
        eligible: cp_allowed,
        reason: cp_reason,
        running_sandboxes: control_plane_counts.running,
        starting_sandboxes: control_plane_counts.starting,
        stopped_sandboxes: control_plane_counts.stopped,
        hosted_sandboxes: control_plane_counts.hosted(),
        live_sandboxes: control_plane_counts.hosted(),
        dedicated: false,
        takes_unrequested_sandboxes: !policy.control_plane_runs_no_workloads,
        // Known only to the control plane's own provider; the service fills
        // it in.
        backends: Vec::new(),
    }];
    for w in workers {
        let allowed = policy.allows(w.id);
        let placeable = w.placeable();
        let active = placeable.is_ok();
        let reason = match (allowed, placeable) {
            (false, _) => Some("excluded by sandbox placement settings".to_string()),
            (true, Err(why)) => Some(why.reason()),
            (true, Ok(())) => None,
        };
        out.push(PlacementNode {
            id: w.id,
            name: w.name.clone(),
            is_control_plane: false,
            status: w.status.clone(),
            allowed,
            eligible: allowed && active,
            reason,
            running_sandboxes: counts_of(w.id).running,
            starting_sandboxes: counts_of(w.id).starting,
            stopped_sandboxes: counts_of(w.id).stopped,
            hosted_sandboxes: counts_of(w.id).hosted(),
            live_sandboxes: counts_of(w.id).hosted(),
            dedicated: w.dedicated,
            takes_unrequested_sandboxes: active && !w.dedicated,
            backends: worker_backends(),
        });
    }
    out
}

/// Load every worker node, ordered by id.
pub async fn load_workers(db: &DatabaseConnection) -> Result<Vec<WorkerNode>, SandboxError> {
    let now = chrono::Utc::now();
    Ok(nodes::Entity::find()
        .order_by_asc(nodes::Column::Id)
        .all(db)
        .await?
        .into_iter()
        .filter_map(|n| classify(n, now))
        .collect())
}

/// Whether a `nodes.role` is the control plane's own row.
pub fn is_control_plane_role(role: &str) -> bool {
    role == "control-plane"
}

/// Turn a node row into a sandbox worker, or `None` for the control plane,
/// which is never a sandbox worker even if it has a row. Build-only nodes,
/// nodes with a plain `http://` agent address and active nodes with stale
/// heartbeats are kept but blocked, so the operator sees why they don't take
/// sandboxes.
pub fn classify(n: nodes::Model, now: chrono::DateTime<chrono::Utc>) -> Option<WorkerNode> {
    if is_control_plane_role(&n.role) {
        return None;
    }
    let role = n.labels.get(NODE_ROLE_LABEL).and_then(|v| v.as_str());
    let build_only = role == Some(BUILDER_NODE_ROLE);
    let dedicated = role == Some(DEDICATED_NODE_ROLE);
    let stale = n
        .last_heartbeat
        .is_none_or(|at| (now - at).num_seconds() > HEARTBEAT_THRESHOLD_SECS);
    let blocked = if temps_core::node_labels::is_edge_node(&n.role, &n.labels) {
        Some(Blocked::Edge)
    } else if build_only {
        Some(Blocked::BuildOnly)
    } else if !is_https_address(&n.address) {
        Some(Blocked::PlainHttp)
    } else if n.status == PLACEABLE_STATUS && stale {
        Some(Blocked::NoHeartbeat)
    } else {
        None
    };
    Some(WorkerNode {
        id: n.id,
        name: n.name,
        status: n.status,
        blocked,
        dedicated,
    })
}

/// The sandboxes one node holds, by state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NodeSandboxCounts {
    /// Compute running.
    pub running: u64,
    /// Stopped: files and placement kept, no compute.
    pub stopped: u64,
    /// Still being created: the row says `running` (or a state this release
    /// does not know) but no container is up yet.
    pub starting: u64,
}

impl NodeSandboxCounts {
    /// Every sandbox the node holds that is not destroyed.
    pub fn hosted(&self) -> u64 {
        self.running + self.stopped + self.starting
    }

    /// Move `count` sandboxes this process is still creating from `running`
    /// to `starting`: the create inserts the row as `running` before the
    /// image pull, so the stored status alone cannot tell them apart.
    fn mark_starting(&mut self, count: u64) {
        let moved = count.min(self.running);
        self.running -= moved;
        self.starting += moved;
    }

    fn add(&mut self, status: &str, count: u64) {
        match status {
            "running" => self.running += count,
            "stopped" => self.stopped += count,
            // Any state a later release adds: held by the node, neither
            // running nor stopped yet.
            _ => self.starting += count,
        }
    }
}

#[derive(FromQueryResult)]
struct NodeStatusCount {
    node_id: Option<i32>,
    status: String,
    count: i64,
}

/// Fold `(node, status, count)` rows into per-node counts; the control plane
/// (`node_id` NULL) is id 0.
fn fold_counts(
    rows: impl IntoIterator<Item = (Option<i32>, String, i64)>,
) -> HashMap<i32, NodeSandboxCounts> {
    let mut counts: HashMap<i32, NodeSandboxCounts> = HashMap::new();
    for (node_id, status, count) in rows {
        counts
            .entry(node_id.unwrap_or(CONTROL_PLANE_NODE_ID))
            .or_default()
            .add(&status, u64::try_from(count).unwrap_or(0));
    }
    counts
}

/// Move the creates still in progress, `(node, count)` with the control
/// plane as `None`, from `running` to `starting` in `counts`.
fn apply_starting(
    counts: &mut HashMap<i32, NodeSandboxCounts>,
    starting: impl IntoIterator<Item = (Option<i32>, i64)>,
) {
    for (node_id, count) in starting {
        if let Some(node) = counts.get_mut(&node_id.unwrap_or(CONTROL_PLANE_NODE_ID)) {
            node.mark_starting(u64::try_from(count).unwrap_or(0));
        }
    }
}

#[derive(FromQueryResult)]
struct NodeCount {
    node_id: Option<i32>,
    count: i64,
}

/// Sandboxes per node and state (not destroyed); the control plane is id 0.
/// `creating` are the public ids of the sandboxes this process is still
/// creating, counted as starting rather than running.
pub async fn sandbox_counts(
    db: &DatabaseConnection,
    creating: &[String],
) -> Result<HashMap<i32, NodeSandboxCounts>, SandboxError> {
    let rows = sandboxes::Entity::find()
        .select_only()
        .column(sandboxes::Column::NodeId)
        .column(sandboxes::Column::Status)
        .column_as(
            sea_orm::sea_query::Expr::col(sandboxes::Column::Id).count(),
            "count",
        )
        .filter(sandboxes::Column::Status.ne("destroyed"))
        .group_by(sandboxes::Column::NodeId)
        .group_by(sandboxes::Column::Status)
        .into_model::<NodeStatusCount>()
        .all(db)
        .await?;
    let mut counts = fold_counts(rows.into_iter().map(|r| (r.node_id, r.status, r.count)));
    if creating.is_empty() {
        return Ok(counts);
    }
    let starting = sandboxes::Entity::find()
        .select_only()
        .column(sandboxes::Column::NodeId)
        .column_as(
            sea_orm::sea_query::Expr::col(sandboxes::Column::Id).count(),
            "count",
        )
        .filter(sandboxes::Column::Status.eq("running"))
        .filter(sandboxes::Column::PublicId.is_in(creating.iter().map(String::as_str)))
        .group_by(sandboxes::Column::NodeId)
        .into_model::<NodeCount>()
        .all(db)
        .await?;
    apply_starting(
        &mut counts,
        starting.into_iter().map(|r| (r.node_id, r.count)),
    );
    Ok(counts)
}

/// Sandboxes held per node (not destroyed, whatever their state): what
/// automatic placement balances, since a stopped sandbox keeps its files on
/// the node and can be resumed there. The control plane is id 0.
pub fn hosted_counts(counts: &HashMap<i32, NodeSandboxCounts>) -> HashMap<i32, u64> {
    counts
        .iter()
        .map(|(node, counts)| (*node, counts.hosted()))
        .collect()
}

/// [`hosted_counts`] read from the database. Whether a sandbox is still
/// starting does not change what a node holds.
pub async fn live_counts(db: &DatabaseConnection) -> Result<HashMap<i32, u64>, SandboxError> {
    Ok(hosted_counts(&sandbox_counts(db, &[]).await?))
}

/// Whether a sandbox created without a node could be placed right now, and
/// why not. Shown on the placement settings so an allow-list that leaves
/// automatic placement nowhere to go (only dedicated workers, say) is caught
/// when it is saved rather than on the next create.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AutomaticPlacement {
    /// A create that names no node would find a node.
    pub available: bool,
    /// Why it would not, phrased as the create would fail; `null` when
    /// `available`.
    pub reason: Option<String>,
}

/// Every node's placement state and where automatic placement would go.
#[derive(Debug, Clone)]
pub struct PlacementOverview {
    pub nodes: Vec<PlacementNode>,
    pub automatic_placement: AutomaticPlacement,
}

/// [`AutomaticPlacement`] for `policy`: what [`candidates`] answers for a
/// create without a node. Nodes are not probed.
pub fn automatic_placement(
    policy: &PlacementPolicy,
    workers: &[WorkerNode],
    live: &HashMap<i32, u64>,
) -> AutomaticPlacement {
    match candidates(policy, workers, live, None) {
        Ok(_) => AutomaticPlacement {
            available: true,
            reason: None,
        },
        Err(error) => AutomaticPlacement {
            available: false,
            reason: Some(format!(
                "new sandboxes created without a node will fail: {error}"
            )),
        },
    }
}

/// Display names for a set of node ids (missing ids are simply absent).
pub async fn node_names(
    db: &DatabaseConnection,
    ids: impl IntoIterator<Item = i32>,
) -> Result<HashMap<i32, String>, SandboxError> {
    let ids: Vec<i32> = ids.into_iter().collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(nodes::Entity::find()
        .filter(nodes::Column::Id.is_in(ids))
        .all(db)
        .await?
        .into_iter()
        .map(|n| (n.id, n.name))
        .collect())
}

/// Validate an allow-list before it is saved: every id must be the control
/// plane or an existing node, with no duplicates.
pub fn validate_allowed_ids(ids: &[i32], workers: &[WorkerNode]) -> Result<(), SandboxError> {
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if !seen.insert(*id) {
            return Err(SandboxError::Validation {
                message: format!("node id {id} is listed more than once"),
            });
        }
        if *id != CONTROL_PLANE_NODE_ID && !workers.iter().any(|w| w.id == *id) {
            return Err(SandboxError::Validation {
                message: format!(
                    "node id {id} does not exist (use 0 for the control plane; list nodes with GET /sandboxes/placement)"
                ),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;

    pub(crate) fn node_row(
        role: &str,
        status: &str,
        heartbeat_age_secs: Option<i64>,
    ) -> nodes::Model {
        let now = chrono::Utc::now();
        nodes::Model {
            architecture: None,
            id: 7,
            name: "worker-7".to_string(),
            token_hash: "hash".to_string(),
            token_encrypted: None,
            address: "https://10.100.0.7:3100".to_string(),
            private_address: "10.100.0.7".to_string(),
            public_endpoint: None,
            wg_public_key: None,
            mesh_wg_public_key: None,
            mesh_wg_endpoint: None,
            mesh_wg_address: None,
            role: role.to_string(),
            status: status.to_string(),
            labels: serde_json::json!({}),
            capacity: serde_json::json!({}),
            last_heartbeat: heartbeat_age_secs.map(|s| now - chrono::Duration::seconds(s)),
            edge_public_key: None,
            compute_cidr: None,
            underlay_address: None,
            failover_at: None,
            drain_requested_at: None,
            dns_resolver_running: None,
            dns_resolver_tasks_alive: None,
            dns_resolver_last_sync_at: None,
            dns_resolver_consecutive_failures: 0,
            dns_resolver_last_error: None,
            dns_resolver_record_count: None,
            deployments_without_resolver: None,
            build_limits: None,
            public_ingress_enabled: false,
            public_ingress_running: None,
            public_ingress_last_error: None,
            public_ingress_certificate_count: None,
            public_ingress_route_count: None,
            public_ingress_unsupported_route_count: None,
            public_ingress_unsupported_reasons: serde_json::json!([]),
            public_ingress_lease_secs: None,
            occupied_ranges: None,
            overlay_status: None,
            overlay_last_error: None,
            overlay_ready_cidr: None,
            overlay_remediation: None,
            overlay_network_name: None,
            reported_labels: None,
            overlay_vxlan_vni: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn classify_skips_the_control_plane_row() {
        let now = chrono::Utc::now();
        assert!(classify(node_row("control-plane", "active", Some(1)), now).is_none());
    }

    #[test]
    fn classify_places_a_healthy_worker() {
        let now = chrono::Utc::now();
        let w = classify(node_row("worker", "active", Some(10)), now).unwrap();
        assert_eq!((w.id, w.blocked), (7, None));
    }

    #[test]
    fn classify_blocks_build_only_nodes_whatever_their_health() {
        let now = chrono::Utc::now();
        let mut row = node_row("worker", "active", Some(10));
        row.labels = serde_json::json!({ "temps.sh/role": "builder" });
        let w = classify(row, now).unwrap();
        assert_eq!(w.blocked, Some(Blocked::BuildOnly));
    }

    /// ADR-119 D1: an edge takes no sandbox, by its label or by the role
    /// column the old `temps edge` command set.
    #[test]
    fn classify_blocks_edge_nodes_whatever_their_health() {
        let now = chrono::Utc::now();
        let mut labelled = node_row("worker", "active", Some(10));
        labelled.labels = serde_json::json!({ "temps.sh/role": "edge" });
        let w = classify(labelled, now).unwrap();
        assert_eq!(w.blocked, Some(Blocked::Edge));
        assert!(w.placeable().is_err());

        let w = classify(node_row("edge", "active", Some(10)), now).unwrap();
        assert_eq!(w.blocked, Some(Blocked::Edge));
        assert!(Blocked::Edge.reason().contains("edge node"));
    }

    /// Sandbox calls carry the node token, env vars and file contents, so a
    /// node whose agent is only reachable over plain http:// takes none.
    #[test]
    fn classify_marks_dedicated_nodes_without_blocking_them() {
        let now = chrono::Utc::now();
        let mut row = node_row("worker", "active", Some(10));
        row.labels = serde_json::json!({ "temps.sh/role": "dedicated" });
        let w = classify(row, now).unwrap();
        assert!(w.dedicated);
        // Still placeable: an explicit request may use it.
        assert_eq!(w.blocked, None);
        assert!(w.placeable().is_ok());

        let w = classify(node_row("worker", "active", Some(10)), now).unwrap();
        assert!(!w.dedicated);
        let mut builder = node_row("worker", "active", Some(10));
        builder.labels = serde_json::json!({ "temps.sh/role": "builder" });
        let w = classify(builder, now).unwrap();
        assert!(!w.dedicated);
        assert_eq!(w.blocked, Some(Blocked::BuildOnly));
    }

    #[test]
    fn classify_blocks_plain_http_nodes() {
        let now = chrono::Utc::now();
        let mut row = node_row("worker", "active", Some(10));
        row.address = "http://10.100.0.7:3100".to_string();
        let w = classify(row, now).unwrap();
        assert_eq!(w.blocked, Some(Blocked::PlainHttp));
        let rows = describe(&all(), &[w], &HashMap::new());
        assert!(!rows[1].eligible);
        assert_eq!(
            rows[1].reason.as_deref(),
            Some("node address uses http://; sandboxes need an https (mTLS) node address")
        );

        let mut upper = node_row("worker", "active", Some(10));
        upper.address = " HTTPS://10.100.0.7:3100".to_string();
        assert_eq!(classify(upper, now).unwrap().blocked, None);
    }

    #[test]
    fn https_addresses_are_recognised() {
        assert!(is_https_address("https://10.0.0.1:3100"));
        assert!(is_https_address("HTTPS://node"));
        assert!(!is_https_address("http://10.0.0.1:3100"));
        assert!(!is_https_address("10.0.0.1:3100"));
        assert!(!is_https_address("https:/x"));
        assert!(!is_https_address(""));
    }

    #[test]
    fn classify_blocks_active_nodes_with_stale_or_missing_heartbeats() {
        let now = chrono::Utc::now();
        let stale = classify(
            node_row("worker", "active", Some(HEARTBEAT_THRESHOLD_SECS + 5)),
            now,
        )
        .unwrap();
        assert_eq!(stale.blocked, Some(Blocked::NoHeartbeat));
        let never = classify(node_row("worker", "active", None), now).unwrap();
        assert_eq!(never.blocked, Some(Blocked::NoHeartbeat));
        // A node already known to be offline reports its status instead.
        let offline = classify(node_row("worker", "offline", None), now).unwrap();
        assert_eq!(offline.blocked, None);
        assert_eq!(offline.placeable(), Err(Unplaceable::Status("offline")));
    }

    fn workers() -> Vec<WorkerNode> {
        vec![
            WorkerNode {
                id: 3,
                name: "worker-1".into(),
                status: "active".into(),
                blocked: None,
                dedicated: false,
            },
            WorkerNode {
                id: 4,
                name: "worker-2".into(),
                status: "active".into(),
                blocked: None,
                dedicated: false,
            },
            WorkerNode {
                id: 5,
                name: "worker-3".into(),
                status: "offline".into(),
                blocked: None,
                dedicated: false,
            },
        ]
    }

    fn all() -> PlacementPolicy {
        PlacementPolicy::default()
    }

    fn only(ids: &[i32]) -> PlacementPolicy {
        PlacementPolicy {
            allowed_node_ids: Some(ids.to_vec()),
            ..Default::default()
        }
    }

    /// A control plane that runs no workloads (ADR 063), with `allowed`
    /// as its allow-list.
    fn no_workloads(allowed: Option<&[i32]>) -> PlacementPolicy {
        PlacementPolicy {
            allowed_node_ids: allowed.map(<[i32]>::to_vec),
            control_plane_runs_no_workloads: true,
        }
    }

    #[test]
    fn without_local_workloads_the_control_plane_is_never_chosen() {
        let live = HashMap::from([(0, 0), (3, 5), (4, 1)]);
        // Even an allow-list that names the control plane, and even when it
        // is the emptiest node, automatic placement ranks workers only.
        for allowed in [None, Some(&[0, 3, 4][..]), Some(&[0, 4][..])] {
            let policy = no_workloads(allowed);
            assert!(!policy.allows(CONTROL_PLANE_NODE_ID));
            assert_eq!(
                choose(&policy, &workers(), &live, None).unwrap(),
                Some(4),
                "{allowed:?}"
            );
            match candidates(&policy, &workers(), &live, None).unwrap() {
                Candidates::Ranked(ranked) => {
                    assert!(ranked.iter().all(|(id, _)| *id != CONTROL_PLANE_NODE_ID))
                }
                other => panic!("expected ranked workers, got {other:?}"),
            }
        }
    }

    #[test]
    fn without_local_workloads_an_explicit_control_plane_request_is_refused() {
        let cp = RequestedNode::parse("control-plane");
        let err = choose(&no_workloads(None), &workers(), &HashMap::new(), Some(&cp)).unwrap_err();
        assert!(matches!(err, SandboxError::NoLocalHost { .. }), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("runs no workloads"), "{message}");
        assert!(message.contains("Leave `node` empty"), "{message}");
        // Named workers are still placed as asked.
        let w2 = RequestedNode::parse("worker-2");
        assert_eq!(
            choose(&no_workloads(None), &workers(), &HashMap::new(), Some(&w2)).unwrap(),
            Some(4)
        );
    }

    #[test]
    fn without_local_workloads_and_no_worker_the_error_points_at_worker_nodes() {
        let err = choose(&no_workloads(None), &[], &HashMap::new(), None).unwrap_err();
        match &err {
            SandboxError::NoWorkerNodeForSandboxes { detail } => {
                assert_eq!(detail, "no worker node has joined it yet")
            }
            other => panic!("expected NoWorkerNodeForSandboxes, got {other:?}"),
        }

        // Workers exist but none can take one: each is named with why.
        let mut ws = workers();
        ws[0].blocked = Some(Blocked::BuildOnly);
        let err = choose(&no_workloads(Some(&[0, 3, 5])), &ws, &HashMap::new(), None).unwrap_err();
        let SandboxError::NoWorkerNodeForSandboxes { detail } = &err else {
            panic!("expected NoWorkerNodeForSandboxes, got {err:?}");
        };
        assert!(
            detail.contains("node 'worker-1': node is a build-only node"),
            "{detail}"
        );
        assert!(
            detail.contains("node 'worker-2': excluded by sandbox placement settings"),
            "{detail}"
        );
        assert!(
            detail.contains("node 'worker-3': node is offline"),
            "{detail}"
        );

        // The same server running workloads keeps the old error.
        let err = choose(&only(&[5]), &workers(), &HashMap::new(), None).unwrap_err();
        assert!(matches!(err, SandboxError::NoPlacementNode));
    }

    #[test]
    fn without_local_workloads_the_listing_explains_the_control_plane() {
        let rows = describe(&no_workloads(None), &workers(), &HashMap::new());
        assert!(rows[0].is_control_plane);
        assert!(!rows[0].allowed);
        assert!(!rows[0].eligible);
        assert_eq!(
            rows[0].reason.as_deref(),
            Some(CONTROL_PLANE_RUNS_NO_WORKLOADS_REASON)
        );
        assert!(rows[1].eligible, "workers are unaffected");
        // A full install still reports the allow-list reason.
        let rows = describe(&only(&[3]), &workers(), &HashMap::new());
        assert_eq!(
            rows[0].reason.as_deref(),
            Some("excluded by sandbox placement settings")
        );
    }

    #[tokio::test]
    async fn without_local_workloads_settling_never_lands_on_the_control_plane() {
        let probe = EveryNodeReady;
        let placed = settle(
            candidates(&no_workloads(None), &workers(), &HashMap::new(), None).unwrap(),
            &probe,
        )
        .await
        .unwrap();
        assert_eq!(placed, Some(3));
    }

    #[test]
    fn parses_node_references() {
        assert_eq!(
            RequestedNode::parse("control-plane"),
            RequestedNode::ControlPlane
        );
        assert_eq!(RequestedNode::parse("0"), RequestedNode::ControlPlane);
        assert_eq!(RequestedNode::parse(" 7 "), RequestedNode::Id(7));
        assert_eq!(
            RequestedNode::parse("worker-1"),
            RequestedNode::Name("worker-1".into())
        );
        assert_eq!(RequestedNode::parse("-3"), RequestedNode::Name("-3".into()));
    }

    #[test]
    fn default_placement_keeps_single_node_behaviour() {
        let live = HashMap::new();
        assert_eq!(choose(&all(), &[], &live, None).unwrap(), None);
        assert_eq!(choose(&all(), &workers(), &live, None).unwrap(), None);
    }

    #[test]
    fn default_placement_without_control_plane_picks_least_loaded_active_worker() {
        let live = HashMap::from([(3, 2), (4, 1), (5, 0)]);
        // worker-3 has 0 but is offline; worker-2 has fewer than worker-1.
        assert_eq!(
            choose(&only(&[3, 4, 5]), &workers(), &live, None).unwrap(),
            Some(4)
        );
        // Tie → lowest id.
        let live = HashMap::from([(3, 1), (4, 1)]);
        assert_eq!(
            choose(&only(&[3, 4]), &workers(), &live, None).unwrap(),
            Some(3)
        );
    }

    #[test]
    fn no_eligible_node_is_an_error() {
        let err = choose(&only(&[5]), &workers(), &HashMap::new(), None).unwrap_err();
        assert!(matches!(err, SandboxError::NoPlacementNode));
        let err = choose(&only(&[]), &workers(), &HashMap::new(), None).unwrap_err();
        assert!(matches!(err, SandboxError::NoPlacementNode));
    }

    #[test]
    fn explicit_node_by_name_or_id() {
        let live = HashMap::new();
        let by_name = RequestedNode::parse("worker-2");
        assert_eq!(
            choose(&all(), &workers(), &live, Some(&by_name)).unwrap(),
            Some(4)
        );
        let by_id = RequestedNode::parse("3");
        assert_eq!(
            choose(&all(), &workers(), &live, Some(&by_id)).unwrap(),
            Some(3)
        );
        let cp = RequestedNode::parse("control-plane");
        assert_eq!(choose(&all(), &workers(), &live, Some(&cp)).unwrap(), None);
    }

    #[test]
    fn explicit_node_never_falls_back() {
        let live = HashMap::new();
        let missing = RequestedNode::parse("nope");
        assert!(matches!(
            choose(&all(), &workers(), &live, Some(&missing)).unwrap_err(),
            SandboxError::NodeNotFound { .. }
        ));
        let offline = RequestedNode::parse("worker-3");
        assert!(matches!(
            choose(&all(), &workers(), &live, Some(&offline)).unwrap_err(),
            SandboxError::NodeNotReady { .. }
        ));
        let disallowed = RequestedNode::parse("worker-2");
        assert!(matches!(
            choose(&only(&[0, 3]), &workers(), &live, Some(&disallowed)).unwrap_err(),
            SandboxError::NodeNotAllowed { .. }
        ));
        let cp = RequestedNode::parse("control-plane");
        assert!(matches!(
            choose(&only(&[3]), &workers(), &live, Some(&cp)).unwrap_err(),
            SandboxError::NodeNotAllowed { .. }
        ));
    }

    #[test]
    fn blocked_nodes_are_skipped_and_refused_by_name() {
        let mut ws = workers();
        // worker-1 (id 3) is build-only; worker-2 (id 4) is the only choice.
        ws[0].blocked = Some(Blocked::BuildOnly);
        let live = HashMap::new();
        assert_eq!(choose(&only(&[3, 4]), &ws, &live, None).unwrap(), Some(4));
        let err = choose(
            &all(),
            &ws,
            &live,
            Some(&RequestedNode::Name("worker-1".into())),
        )
        .unwrap_err();
        assert!(
            matches!(&err, SandboxError::NodeNotReady { status, .. } if status == "a build-only node"),
            "{err:?}"
        );
        let rows = describe(&all(), &ws, &HashMap::new());
        let w1 = rows.iter().find(|n| n.id == 3).unwrap();
        assert!(!w1.eligible);
        assert_eq!(w1.reason.as_deref(), Some("node is a build-only node"));
    }

    #[test]
    fn existing_node_ids_drops_removed_nodes_only() {
        assert_eq!(existing_node_ids(None, &workers()), None);
        assert_eq!(
            existing_node_ids(Some(vec![0, 3, 42, 5]), &workers()),
            Some(vec![0, 3, 5])
        );
        assert_eq!(existing_node_ids(Some(vec![]), &workers()), Some(vec![]));
    }

    #[test]
    fn find_node_resolves_control_plane_ids_and_names() {
        let rows = || describe(&all(), &workers(), &HashMap::new());
        let find = |raw: &str| find_node(rows(), &RequestedNode::parse(raw)).map(|n| n.id);
        assert_eq!(find("control-plane"), Some(CONTROL_PLANE_NODE_ID));
        assert_eq!(find("0"), Some(CONTROL_PLANE_NODE_ID));
        assert_eq!(find("4"), Some(4));
        assert_eq!(find("worker-3"), Some(5), "offline nodes are still listed");
        assert_eq!(find("worker-9"), None);
        assert_eq!(find("9"), None);
        // The control plane's display name is not a worker name.
        let by_name = RequestedNode::Name(CONTROL_PLANE_NAME.into());
        assert!(find_node(rows(), &by_name).is_none());
    }

    #[test]
    fn describe_marks_eligibility_and_reasons() {
        let counts = HashMap::from([(
            3,
            NodeSandboxCounts {
                running: 2,
                stopped: 13,
                starting: 1,
            },
        )]);
        let rows = describe(&only(&[0, 3, 5]), &workers(), &counts);
        assert_eq!(rows.len(), 4);
        assert!(rows[0].is_control_plane && rows[0].eligible);
        assert!(rows[1].eligible);
        assert_eq!(rows[1].running_sandboxes, 2);
        assert_eq!(rows[1].stopped_sandboxes, 13);
        assert_eq!(rows[1].starting_sandboxes, 1);
        assert_eq!(rows[1].hosted_sandboxes, 16);
        assert_eq!(rows[1].live_sandboxes, 16, "kept for older clients");
        assert_eq!(rows[0].hosted_sandboxes, 0);
        assert!(rows[0].takes_unrequested_sandboxes);
        assert!(
            rows[2].takes_unrequested_sandboxes,
            "an excluded but active worker would take them were it allowed"
        );
        assert!(!rows[3].takes_unrequested_sandboxes, "offline");
        assert!(!rows[2].allowed && !rows[2].eligible);
        assert!(rows[3].allowed && !rows[3].eligible);
        assert_eq!(rows[3].reason.as_deref(), Some("node is offline"));
    }

    #[test]
    fn allow_list_validation() {
        assert!(validate_allowed_ids(&[0, 3], &workers()).is_ok());
        assert!(validate_allowed_ids(&[], &workers()).is_ok());
        assert!(validate_allowed_ids(&[99], &workers()).is_err());
        assert!(validate_allowed_ids(&[3, 3], &workers()).is_err());
    }

    /// A node whose sandboxes are being evicted takes no new ones: automatic
    /// placement skips it, an explicit request is refused naming it, and the
    /// listing says why.
    #[test]
    fn a_node_being_evicted_is_not_placeable() {
        let mut ws = workers();
        mark_evicting(&mut ws, &std::collections::HashSet::from([3]));
        let live = HashMap::new();

        assert_eq!(choose(&only(&[3, 4]), &ws, &live, None).unwrap(), Some(4));
        let err = choose(&all(), &ws, &live, Some(&RequestedNode::Id(3))).unwrap_err();
        assert!(
            matches!(&err, SandboxError::NodeNotReady { node, .. } if node == "worker-1"),
            "{err:?}"
        );
        assert!(
            err.to_string().contains("having its sandboxes evicted"),
            "{err}"
        );
        let rows = describe(&all(), &ws, &HashMap::new());
        let w1 = rows.iter().find(|n| n.id == 3).unwrap();
        assert!(!w1.eligible);
        assert_eq!(
            w1.reason.as_deref(),
            Some("sandboxes on this node are being evicted")
        );
        // Only the evicted node is affected.
        assert!(rows.iter().find(|n| n.id == 4).unwrap().eligible);
    }

    /// worker-1 (id 3) dedicated, worker-2 (id 4) ordinary.
    fn workers_with_dedicated() -> Vec<WorkerNode> {
        let mut ws = workers();
        ws[0].dedicated = true;
        ws
    }

    #[test]
    fn automatic_placement_never_picks_a_dedicated_node() {
        // worker-1 has fewer sandboxes but is dedicated.
        let live = HashMap::from([(3, 0), (4, 5)]);
        assert_eq!(
            candidates(&only(&[3, 4]), &workers_with_dedicated(), &live, None).unwrap(),
            Candidates::Ranked(vec![(4, "worker-2".into())])
        );
    }

    #[test]
    fn explicit_request_may_use_a_dedicated_node_by_id_or_name() {
        let live = HashMap::new();
        let ws = workers_with_dedicated();
        assert_eq!(
            choose(&only(&[3, 4]), &ws, &live, Some(&RequestedNode::Id(3))).unwrap(),
            Some(3)
        );
        assert_eq!(
            choose(
                &only(&[3, 4]),
                &ws,
                &live,
                Some(&RequestedNode::Name("worker-1".into()))
            )
            .unwrap(),
            Some(3)
        );
        // The operator allow-list still applies to an explicit request.
        let err = choose(&only(&[4]), &ws, &live, Some(&RequestedNode::Id(3))).unwrap_err();
        assert!(
            matches!(err, SandboxError::NodeNotAllowed { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn only_dedicated_nodes_left_is_a_typed_error_naming_them() {
        let err = choose(
            &only(&[3]),
            &workers_with_dedicated(),
            &HashMap::new(),
            None,
        )
        .unwrap_err();
        match &err {
            SandboxError::DedicatedNodesOnly { nodes } => assert_eq!(
                nodes,
                "node 3 (worker-1) is dedicated (temps.sh/role=dedicated) and only takes \
                 sandboxes that request it"
            ),
            other => panic!("expected DedicatedNodesOnly, got {other:?}"),
        }
        assert!(err.to_string().contains("as `node`"), "{err}");
        // With nothing dedicated in the allowed set the old error stands.
        let err = choose(
            &only(&[5]),
            &workers_with_dedicated(),
            &HashMap::new(),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, SandboxError::NoPlacementNode), "{err:?}");
    }

    /// The control plane stays the default when allowed, exactly as on a
    /// single-node install; a dedicated worker does not change that.
    #[test]
    fn control_plane_default_is_unchanged_by_dedicated_workers() {
        assert_eq!(
            choose(&all(), &workers_with_dedicated(), &HashMap::new(), None).unwrap(),
            None
        );
    }

    #[test]
    fn describe_flags_dedicated_nodes() {
        let rows = describe(&all(), &workers_with_dedicated(), &HashMap::new());
        assert!(!rows[0].dedicated, "the control plane is never dedicated");
        let w1 = rows.iter().find(|n| n.id == 3).unwrap();
        assert!(w1.dedicated && w1.eligible && w1.reason.is_none());
        assert!(!rows.iter().find(|n| n.id == 4).unwrap().dedicated);
    }

    #[test]
    fn candidates_rank_every_eligible_worker() {
        let live = HashMap::from([(3, 2), (4, 1)]);
        let mut ws = workers();
        ws.push(WorkerNode {
            id: 6,
            name: "worker-6".into(),
            status: "active".into(),
            blocked: None,
            dedicated: false,
        });
        assert_eq!(
            candidates(&only(&[3, 4, 5, 6]), &ws, &live, None).unwrap(),
            Candidates::Ranked(vec![
                (6, "worker-6".into()),
                (4, "worker-2".into()),
                (3, "worker-1".into()),
            ])
        );
        assert_eq!(
            candidates(&all(), &ws, &live, None).unwrap(),
            Candidates::ControlPlane
        );
        assert_eq!(
            candidates(
                &all(),
                &ws,
                &live,
                Some(&RequestedNode::Name("worker-2".into()))
            )
            .unwrap(),
            Candidates::Requested {
                id: 4,
                name: "worker-2".into()
            }
        );
    }

    /// Answers per node id and records which nodes were asked.
    struct FakeProbe {
        answers: HashMap<i32, Result<(), String>>,
        asked: std::sync::Mutex<Vec<i32>>,
    }

    impl FakeProbe {
        fn new(answers: &[(i32, Result<(), &str>)]) -> Self {
            Self {
                answers: answers
                    .iter()
                    .map(|(id, r)| (*id, r.map_err(str::to_string)))
                    .collect(),
                asked: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn asked(&self) -> Vec<i32> {
            self.asked.lock().expect("asked").clone()
        }
    }

    #[async_trait::async_trait]
    impl NodeProbe for FakeProbe {
        async fn check(&self, node_id: i32) -> Result<(), String> {
            self.asked.lock().expect("asked").push(node_id);
            self.answers
                .get(&node_id)
                .cloned()
                .unwrap_or_else(|| Err("not configured".to_string()))
        }
    }

    #[tokio::test]
    async fn the_control_plane_is_never_probed() {
        let probe = FakeProbe::new(&[]);
        assert_eq!(
            settle(Candidates::ControlPlane, &probe).await.unwrap(),
            None
        );
        assert!(probe.asked().is_empty());
    }

    #[tokio::test]
    async fn default_placement_skips_a_worker_that_cannot_run_sandboxes() {
        let probe = FakeProbe::new(&[(6, Err("Docker is not available on the node")), (4, Ok(()))]);
        let ranked = Candidates::Ranked(vec![
            (6, "worker-6".into()),
            (4, "worker-2".into()),
            (3, "worker-1".into()),
        ]);

        assert_eq!(settle(ranked, &probe).await.unwrap(), Some(4));
        assert_eq!(probe.asked(), vec![6, 4], "stops at the first that works");
    }

    #[tokio::test]
    async fn default_placement_gives_up_after_a_bounded_number_of_workers() {
        let probe = FakeProbe::new(&[
            (1, Err("Docker is not available on the node")),
            (2, Err("upgrade temps on the node")),
            (3, Err("did not answer")),
            (4, Ok(())),
        ]);
        let ranked = Candidates::Ranked((1..=4).map(|id| (id, format!("worker-{id}"))).collect());

        let err = settle(ranked, &probe).await.unwrap_err();

        assert_eq!(probe.asked(), vec![1, 2, 3]);
        assert_eq!(MAX_PROBED_CANDIDATES, 3);
        let message = err.to_string();
        assert!(
            matches!(err, SandboxError::NoReadyPlacementNode { .. }),
            "{message}"
        );
        for expected in [
            "node 'worker-1': Docker is not available on the node",
            "node 'worker-2': upgrade temps on the node",
            "node 'worker-3': did not answer",
        ] {
            assert!(message.contains(expected), "{message}");
        }
    }

    #[tokio::test]
    async fn a_requested_worker_that_cannot_run_sandboxes_is_refused_by_name() {
        let probe = FakeProbe::new(&[(4, Err("upgrade temps on the node"))]);
        let requested = Candidates::Requested {
            id: 4,
            name: "worker-2".into(),
        };

        let err = settle(requested, &probe).await.unwrap_err();

        assert!(
            matches!(&err, SandboxError::NodeNotReady { node, status }
                if node == "worker-2" && status.contains("upgrade temps on the node")),
            "{err:?}"
        );
        assert_eq!(probe.asked(), vec![4], "no fallback to another node");
    }

    #[tokio::test]
    async fn a_requested_worker_that_can_run_sandboxes_is_used() {
        let probe = FakeProbe::new(&[(4, Ok(()))]);
        let requested = Candidates::Requested {
            id: 4,
            name: "worker-2".into(),
        };
        assert_eq!(settle(requested, &probe).await.unwrap(), Some(4));
    }

    /// A resolver whose node never answers, or answers as configured.
    struct StaticResolver(Arc<dyn temps_sandbox_providers::SandboxProvider>);

    #[async_trait::async_trait]
    impl temps_sandbox_providers::node_routing::RemoteNodeResolver for StaticResolver {
        async fn provider_for(
            &self,
            _node_id: i32,
        ) -> Result<
            Arc<dyn temps_sandbox_providers::SandboxProvider>,
            temps_agent_core::error::AgentError,
        > {
            Ok(self.0.clone())
        }
    }

    struct UnresolvableNode;

    #[async_trait::async_trait]
    impl temps_sandbox_providers::node_routing::RemoteNodeResolver for UnresolvableNode {
        async fn provider_for(
            &self,
            node_id: i32,
        ) -> Result<
            Arc<dyn temps_sandbox_providers::SandboxProvider>,
            temps_agent_core::error::AgentError,
        > {
            Err(
                temps_agent_core::error::AgentError::SandboxNodeUnavailable {
                    node_id,
                    node_name: "worker-2".into(),
                    reason: "the node is offline".into(),
                },
            )
        }
    }

    #[tokio::test]
    async fn resolver_probe_reports_why_a_node_cannot_run_sandboxes() {
        // A node the resolver refuses (offline, http://, no token): its
        // reason is passed on.
        let probe = ResolverNodeProbe::new(Arc::new(UnresolvableNode));
        let reason = probe.check(4).await.unwrap_err();
        assert!(reason.contains("the node is offline"), "{reason}");

        // A provider that reports itself available passes.
        let probe = ResolverNodeProbe::new(Arc::new(StaticResolver(Arc::new(
            temps_sandbox_providers::local::LocalSandboxProvider::new(),
        ))));
        assert_eq!(probe.check(4).await, Ok(()));
    }

    #[tokio::test]
    async fn resolver_probe_gives_up_on_a_node_that_does_not_answer() {
        struct Hangs;
        #[async_trait::async_trait]
        impl temps_sandbox_providers::node_routing::RemoteNodeResolver for Hangs {
            async fn provider_for(
                &self,
                _node_id: i32,
            ) -> Result<
                Arc<dyn temps_sandbox_providers::SandboxProvider>,
                temps_agent_core::error::AgentError,
            > {
                std::future::pending().await
            }
        }
        let probe = ResolverNodeProbe {
            resolver: Arc::new(Hangs),
            timeout: std::time::Duration::from_millis(20),
        };
        let reason = probe.check(4).await.unwrap_err();
        assert!(reason.contains("did not answer"), "{reason}");
    }

    /// A worker runs Docker sandboxes only (ADR-048): the placement listing
    /// says so per backend, with the alternative, rather than leaving the
    /// console to discover it from a failed create.
    #[test]
    fn a_worker_offers_docker_and_explains_the_other_backends() {
        use temps_sandbox_providers::SandboxBackend;
        let rows = describe(&all(), &workers(), &HashMap::new());

        // The control plane's backends come from its provider, not from here.
        assert!(rows[0].is_control_plane && rows[0].backends.is_empty());
        let worker = &rows[1];
        let available: Vec<_> = worker
            .backends
            .iter()
            .filter(|b| b.available)
            .map(|b| b.backend)
            .collect();
        assert_eq!(available, vec![SandboxBackend::Docker]);
        for backend in worker.backends.iter().filter(|b| !b.available) {
            let reason = backend.reason.as_deref().unwrap_or_default();
            assert!(
                reason.contains(&backend.backend.to_string()) && reason.contains("control plane"),
                "{backend:?}"
            );
        }
    }

    /// The reported setup: control plane unticked, the only allowed node a
    /// dedicated worker. Nothing can take a sandbox created without a node,
    /// and the status says so in the words the create would fail with.
    #[test]
    fn only_dedicated_workers_allowed_leaves_automatic_placement_nowhere() {
        let status = automatic_placement(&only(&[3]), &workers_with_dedicated(), &HashMap::new());
        assert!(!status.available);
        let reason = status.reason.expect("a reason");
        assert!(
            reason.starts_with("new sandboxes created without a node will fail"),
            "{reason}"
        );
        assert!(reason.contains("dedicated"), "{reason}");

        // An ordinary worker beside it takes them.
        let status =
            automatic_placement(&only(&[3, 4]), &workers_with_dedicated(), &HashMap::new());
        assert_eq!(
            status,
            AutomaticPlacement {
                available: true,
                reason: None
            }
        );
        // So does the control plane.
        assert!(
            automatic_placement(&only(&[0, 3]), &workers_with_dedicated(), &HashMap::new())
                .available
        );
        let rows = describe(&only(&[3]), &workers_with_dedicated(), &HashMap::new());
        assert!(
            !rows
                .iter()
                .find(|n| n.id == 3)
                .unwrap()
                .takes_unrequested_sandboxes
        );
        assert!(
            rows.iter()
                .find(|n| n.id == 4)
                .unwrap()
                .takes_unrequested_sandboxes
        );
        let rows = describe(&no_workloads(None), &workers(), &HashMap::new());
        assert!(
            !rows[0].takes_unrequested_sandboxes,
            "a control plane without workloads"
        );
        // An empty list disables sandbox creation, and says so.
        assert!(!automatic_placement(&only(&[]), &workers(), &HashMap::new()).available);
    }

    #[test]
    fn counts_are_split_by_state_per_node() {
        let counts = fold_counts([
            (None, "running".to_string(), 1),
            (Some(3), "running".to_string(), 2),
            (Some(3), "stopped".to_string(), 13),
            (Some(3), "pending".to_string(), 1),
            (Some(4), "stopped".to_string(), 5),
        ]);
        assert_eq!(
            counts[&3],
            NodeSandboxCounts {
                running: 2,
                stopped: 13,
                starting: 1
            }
        );
        assert_eq!(counts[&3].hosted(), 16);
        assert_eq!(counts[&CONTROL_PLANE_NODE_ID].running, 1);
        assert_eq!(counts[&4].running, 0);
        // Placement still balances on every sandbox a node holds: a stopped
        // one keeps its files there and is resumed there.
        assert_eq!(hosted_counts(&counts)[&4], 5);
    }

    /// A create inserts its row as `running` before the image pull; while
    /// it is in progress the node reports it as starting, and what the node
    /// holds is unchanged.
    #[test]
    fn creates_in_progress_count_as_starting_not_running() {
        let mut counts = fold_counts([
            (None, "running".to_string(), 3),
            (Some(4), "running".to_string(), 1),
            (Some(4), "stopped".to_string(), 2),
        ]);
        apply_starting(&mut counts, [(None, 2), (Some(4), 1), (Some(9), 1)]);
        assert_eq!(counts[&CONTROL_PLANE_NODE_ID].running, 1);
        assert_eq!(counts[&CONTROL_PLANE_NODE_ID].starting, 2);
        assert_eq!(counts[&CONTROL_PLANE_NODE_ID].hosted(), 3);
        assert_eq!(
            counts[&4],
            NodeSandboxCounts {
                running: 0,
                stopped: 2,
                starting: 1
            }
        );
        assert!(
            !counts.contains_key(&9),
            "a node with no sandbox rows is not invented"
        );
        // Never more starting than running rows.
        apply_starting(&mut counts, [(Some(4), 5)]);
        assert_eq!(counts[&4].starting, 1);
    }
}
