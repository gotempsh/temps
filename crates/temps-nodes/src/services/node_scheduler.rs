// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Node scheduler — selects which nodes each replica deploys to.
//!
//! **Single-node invariant:** if `nodes` table has zero active rows,
//! all replicas deploy locally (identical to current behavior).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::node_service::{NodeError, NodeService};
use temps_core::docker_socket_grant::DockerSocketGrant;
use temps_core::node_placement::NodePlacementBlock;
use temps_entities::nodes;
pub(crate) use temps_entities::nodes::label_value_matches;
use temps_entities::nodes::node_matches_labels;

/// Node label that designates a build-only node.
///
/// A node joined with `--labels temps.sh/role=builder` receives source builds
/// from a control plane without a Docker daemon and never hosts application
/// replicas. It speaks the same `POST /agent/images/build` protocol as any
/// worker; the label only changes where the scheduler sends work.
pub const NODE_ROLE_LABEL: &str = temps_core::node_labels::NODE_ROLE_LABEL;
/// Value of [`NODE_ROLE_LABEL`] that marks a build-only node.
pub const BUILDER_NODE_ROLE: &str = temps_core::node_labels::BUILDER_NODE_ROLE;
/// Value of [`NODE_ROLE_LABEL`] that marks a dedicated node.
///
/// A node joined with `--labels temps.sh/role=dedicated` only runs
/// environments that name it by ID in `target_nodes`. Unpinned placement,
/// label-selector placement, the worker-build fallback and automatic sandbox
/// placement all pass it over, so a hardware host (KVM, GPU) or an isolated
/// machine never fills up with arbitrary workloads. Workloads already running
/// on a node when it becomes dedicated are left where they are; the label only
/// affects future placement decisions. The values a worker may set are
/// checked by `temps_core::node_labels` (ADR-091).
pub const DEDICATED_NODE_ROLE: &str = temps_core::node_labels::DEDICATED_NODE_ROLE;

/// Value of [`NODE_ROLE_LABEL`] that marks a dedicated edge (ADR-119 D1).
///
/// A node joined with `--labels temps.sh/role=edge` takes public traffic for
/// every app and forwards it to the worker that runs the container. It never
/// hosts a replica, a compose stack, a build or a plugin build, pinned or
/// not: an edge is placed for where its visitors are, often far from the
/// rest of the cluster and on a small machine.
pub const EDGE_NODE_ROLE: &str = temps_core::node_labels::EDGE_NODE_ROLE;

/// Whether `node` is a dedicated edge: labelled `temps.sh/role=edge`, or
/// registered by the old `temps edge` command (`nodes.role = "edge"`).
pub fn is_edge_node(node: &nodes::Model) -> bool {
    temps_core::node_labels::is_edge_node(&node.role, &node.labels)
}

/// The node's `temps.sh/role` label value, if it has one.
fn node_role(node: &nodes::Model) -> Option<&str> {
    node.labels
        .get(NODE_ROLE_LABEL)
        .and_then(|value| value.as_str())
}

/// Whether `node` is reserved for image builds.
pub fn is_build_only_node(node: &nodes::Model) -> bool {
    node_role(node) == Some(BUILDER_NODE_ROLE)
}

/// Whether `node` only runs environments that pin it by ID.
pub fn is_dedicated_node(node: &nodes::Model) -> bool {
    node_role(node) == Some(DEDICATED_NODE_ROLE)
}

/// Whether a placement may use `node` as far as the dedicated role goes:
/// always for an ordinary node, and for a dedicated node only when
/// `target_node_ids` names it. A label selector matching the node is not
/// enough — matching `gpu=true` is not the same as asking for this machine.
fn dedicated_node_admits(node: &nodes::Model, target_node_ids: Option<&[i32]>) -> bool {
    !is_dedicated_node(node) || target_node_ids.is_some_and(|ids| ids.contains(&node.id))
}

/// Describes where a replica should be deployed.
#[derive(Debug, Clone)]
pub enum NodeAssignment {
    /// Deploy to the local Docker daemon (single-node mode or control plane).
    Local,
    /// Deploy to a remote worker node.
    Remote {
        node_id: i32,
        node_name: String,
        /// Agent API URL
        address: String,
        /// WireGuard or private IP
        private_address: String,
        /// Container platform this node runs (`linux/amd64`, `linux/arm64`),
        /// as last reported by its agent. `None` for a node that has not
        /// reported one yet — the deploy path then validates against the
        /// agent's health endpoint before transferring an image.
        platform: Option<String>,
    },
}

impl NodeAssignment {
    /// Returns true if this is a local deployment.
    pub fn is_local(&self) -> bool {
        matches!(self, NodeAssignment::Local)
    }

    /// Get the node_id if this is a remote assignment, None if local.
    pub fn node_id(&self) -> Option<i32> {
        match self {
            NodeAssignment::Local => None,
            NodeAssignment::Remote { node_id, .. } => Some(*node_id),
        }
    }

    /// Get the private address for cross-node networking.
    /// Returns None for local assignments.
    pub fn private_address(&self) -> Option<&str> {
        match self {
            NodeAssignment::Local => None,
            NodeAssignment::Remote {
                private_address, ..
            } => Some(private_address),
        }
    }

    /// Container platform of the target, when known.
    ///
    /// `None` for `Local` (the caller knows the control plane's own platform)
    /// and for a remote node that hasn't reported one.
    pub fn platform(&self) -> Option<&str> {
        match self {
            NodeAssignment::Local => None,
            NodeAssignment::Remote { platform, .. } => platform.as_deref(),
        }
    }
}

/// Why a node was dropped from the scheduling pool.
///
/// Carried out of the scheduler so the *deploy log* can say it — these used to
/// be `tracing` lines only, which meant a user whose node was skipped saw
/// nothing at all and had no way to tell a deliberate exclusion from a node
/// that was simply never considered.
#[derive(Debug, Clone, PartialEq)]
pub enum ExclusionReason {
    /// The node runs an architecture no image was built for.
    IncompatibleArchitecture {
        node_platform: String,
        image_platforms: Vec<String>,
    },
    /// The node never reported an architecture, so it was kept in the pool but
    /// its compatibility could not be verified.
    UnverifiedArchitecture,
    /// The project is granted host Docker access somewhere, but not on this
    /// node (ADR 045). Placing it here would quietly start it without the
    /// socket it exists to use.
    DockerSocketNotGranted { project_slug: String },
    /// The node is labelled `temps.sh/role=builder`: it builds images and
    /// never hosts application replicas.
    BuildOnlyNode,
    /// The node is a dedicated edge (`temps.sh/role=edge`): it takes public
    /// traffic and never hosts workloads, even when a placement names it.
    EdgeNode,
    /// The node is labelled `temps.sh/role=dedicated` and this placement does
    /// not name it in `target_nodes`.
    DedicatedNode,
    /// The node is online but cannot take workloads: its disk is almost full,
    /// or app ports are never published on its address. Like load it does not
    /// fail an anti-affinity placement; the node is skipped and reported.
    Blocked(NodePlacementBlock),
    /// `target_nodes` names an ID that no node has: the node was removed (a
    /// machine that rejoins gets a new ID). Permanent until the placement is
    /// edited, so it counts toward the anti-affinity shortfall.
    TargetNodeMissing,
    /// `target_nodes` names a node that exists but cannot take replicas now
    /// (offline, draining, no recent heartbeat). Transient, so like load it
    /// does not fail an anti-affinity placement; it is reported instead.
    TargetNodeUnavailable { state: String },
}

impl std::fmt::Display for ExclusionReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExclusionReason::IncompatibleArchitecture {
                node_platform,
                image_platforms,
            } => write!(
                f,
                "runs {}, and this deployment only has images for [{}]",
                node_platform,
                image_platforms.join(", ")
            ),
            ExclusionReason::UnverifiedArchitecture => write!(
                f,
                "has not reported its architecture, so image compatibility could not be \
                 verified — upgrade the node agent"
            ),
            ExclusionReason::DockerSocketNotGranted { project_slug } => write!(
                f,
                "does not grant project '{project_slug}' host Docker access — set \
                 {}={project_slug} on that host and restart its agent, or remove the grant \
                 everywhere to deploy without the socket",
                temps_core::docker_socket_grant::DOCKER_SOCKET_PROJECTS_ENV
            ),
            ExclusionReason::BuildOnlyNode => write!(
                f,
                "is a build-only node ({NODE_ROLE_LABEL}={BUILDER_NODE_ROLE}) and never hosts \
                 application replicas"
            ),
            ExclusionReason::EdgeNode => write!(
                f,
                "is an edge node ({NODE_ROLE_LABEL}={EDGE_NODE_ROLE}): it takes public traffic \
                 and never hosts application replicas"
            ),
            ExclusionReason::DedicatedNode => write!(
                f,
                "is dedicated ({NODE_ROLE_LABEL}={DEDICATED_NODE_ROLE}) and only runs \
                 environments that pin it in target_nodes"
            ),
            ExclusionReason::Blocked(block) => write!(f, "{block}"),
            ExclusionReason::TargetNodeMissing => write!(
                f,
                "is listed in target_nodes but does not exist (it was removed; a machine \
                 that rejoins gets a new node ID) — update the environment's target nodes"
            ),
            ExclusionReason::TargetNodeUnavailable { state } => write!(
                f,
                "is listed in target_nodes but is {state}, so it cannot take replicas right now"
            ),
        }
    }
}

/// A node the scheduler dropped (or kept but could not verify), with why.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeExclusion {
    pub node_id: i32,
    pub node_name: String,
    pub reason: ExclusionReason,
    /// `false` for [`ExclusionReason::UnverifiedArchitecture`], where the node
    /// stays schedulable and this is a warning rather than an exclusion.
    pub excluded: bool,
}

impl std::fmt::Display for NodeExclusion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "'{}' {}", self.node_name, self.reason)
    }
}

/// Where a project granted host Docker access (ADR 045) may be placed.
///
/// Only constructed when the **control plane's own** environment declares the
/// project. Its absence is the common case and means the gate does not apply
/// at all. A worker's heartbeat can never bring this into existence — see
/// [`docker_socket_gate`].
#[derive(Debug, Clone)]
struct DockerSocketGate {
    project_slug: String,
    /// Worker nodes advertising the grant, of any status. Placement is
    /// restricted to these plus (separately) the control plane.
    granting_node_ids: std::collections::HashSet<i32>,
    /// Names of the same nodes, for the failure message — an operator needs to
    /// be told *which* host to bring back, not just that there isn't one.
    granting_node_names: Vec<String>,
}

/// Inputs to one placement pass.
///
/// A struct rather than a growing positional argument list, so the call site
/// names what it is asking for — in particular `project_slug`, which decides
/// whether the ADR-045 host Docker socket gate applies at all.
#[derive(Debug, Clone, Copy)]
pub struct ReplicaPlacementRequest<'a> {
    pub replica_count: u32,
    pub labels: Option<&'a serde_json::Value>,
    pub target_node_ids: Option<&'a [i32]>,
    pub anti_affinity: bool,
    pub exclude_node_ids: &'a [i32],
    pub image_platforms: &'a [String],
    /// Slug of the project being placed, when known.
    ///
    /// `None` disables the Docker socket gate entirely — the historical
    /// behaviour, and the right answer for callers that are not placing an
    /// application deployment.
    pub project_slug: Option<&'a str>,
    /// Keep the control plane out of the pool, so only worker nodes are
    /// considered. Used to pick a worker to take a build off the control
    /// plane; `false` for every replica placement.
    pub exclude_control_plane: bool,
}

/// Result of a scheduling pass: where the replicas go, plus what was left out.
#[derive(Debug, Clone)]
pub struct SchedulingOutcome {
    /// One entry per replica.
    pub assignments: Vec<NodeAssignment>,
    /// Nodes excluded or flagged, for the deploy log. Empty on the common path.
    pub exclusions: Vec<NodeExclusion>,
    /// Whether the ADR-045 host Docker socket gate applied to this placement,
    /// i.e. the control plane declares this project and every assignment was
    /// therefore restricted to hosts that grant it.
    ///
    /// Carried out of the scheduler so the deploy step can *verify* it: a host
    /// that then reports it did not mount the socket fails the deployment
    /// instead of quietly running a service without the thing it exists to
    /// use. `false` on every ordinary placement.
    pub docker_socket_required: bool,
    /// Placement-wide warnings for the deploy log, e.g. anti-affinity that
    /// had to put more than one replica on a node.
    pub warnings: Vec<String>,
}

/// Scheduling strategy for distributing replicas across nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SchedulingStrategy {
    /// Pure round-robin — ignores resource utilization.
    RoundRobin,
    /// Prefer nodes with the lowest resource utilization.
    /// Falls back to round-robin when no capacity data is available.
    #[default]
    LeastLoaded,
}

/// Default maximum load score (0.0–1.0). Nodes at or above this threshold
/// are excluded from scheduling unless all nodes exceed it.
const DEFAULT_MAX_LOAD_THRESHOLD: f64 = 0.90;

/// Most platforms a single deployment will be cross-built for, including the
/// control plane's own.
///
/// Each one costs a full image build — emulated, and therefore slow — on the
/// control plane, so this bounds the work one deploy can queue no matter how
/// many distinct architectures the fleet reports. Four covers every realistic
/// mixed fleet (amd64 + arm64, plus room to spare); beyond that, splitting the
/// deployment per architecture with target nodes/labels is the right answer.
const MAX_CROSS_BUILD_PLATFORMS: usize = 4;

/// Synthetic node ID used by the API and console for the control plane.
///
/// Worker nodes are persisted with positive serial IDs. The control plane is
/// not a row in `nodes`, so placement selectors use `0` to name the local
/// Docker daemon explicitly.
pub const CONTROL_PLANE_NODE_ID: i32 = 0;

/// Console path an operator visits to join a worker node.
///
/// Shipped in the capability response so the client deep-links to the fix
/// instead of hard-coding a route that can move.
pub const NODE_SETUP_PATH: &str = temps_core::WORKER_NODE_SETUP_PATH;

/// Whether this installation can place a workload anywhere at all.
///
/// A control plane with `--profile control-plane` and no joined worker node
/// can accept a deployment request and then never start anything. Rather than
/// letting each surface discover that by failing, this is published up front
/// so the console can render an onboarding state ("no worker node has joined
/// yet", with a link to join one) instead of an empty or broken screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulingCapability {
    /// Whether the control plane itself may run containers.
    pub local_workloads: bool,
    /// Worker nodes that are `active`, have heartbeated recently and can take
    /// deployments. Excludes the control plane, which is never a row in
    /// `nodes`.
    pub active_worker_nodes: u32,
    /// Whether any workload can be placed: local workloads, or ≥1 worker.
    pub schedulable: bool,
    /// Why nothing can be scheduled, when `schedulable` is false.
    pub reason: Option<String>,
}

impl SchedulingCapability {
    /// The one sentence shown when nothing can be scheduled. Stated as a fact
    /// about this install, not as an error, because it is the expected state
    /// of a freshly-installed control plane.
    pub const NO_TARGET_REASON: &'static str =
        "This control plane runs no local workloads and no worker node has joined yet.";

    /// Derive the capability from its inputs. Pure, so the rule lives in one
    /// place and is testable without a database. `blocked` are the workers
    /// that are online but cannot take workloads; they are not part of
    /// `active_worker_nodes`.
    pub fn evaluate(
        local_workloads: bool,
        active_worker_nodes: u32,
        blocked: &[(&str, NodePlacementBlock)],
    ) -> Self {
        let schedulable = local_workloads || active_worker_nodes > 0;
        Self {
            local_workloads,
            active_worker_nodes,
            schedulable,
            reason: (!schedulable).then(|| {
                if blocked.is_empty() {
                    return Self::NO_TARGET_REASON.to_string();
                }
                format!(
                    "This control plane runs no local workloads and no worker node can take \
                     deployments: {}.",
                    blocked
                        .iter()
                        .map(|(name, block)| format!("'{name}' {block}"))
                        .collect::<Vec<_>>()
                        .join("; ")
                )
            }),
        }
    }
}

/// Schedules replicas across available nodes using resource-aware placement.
///
/// Default strategy is `LeastLoaded`: each replica is assigned to the node
/// with the lowest combined resource utilization (CPU + memory). When capacity
/// data is unavailable for all nodes, it falls back to round-robin.
///
/// Nodes whose load score exceeds `max_load_threshold` (default 90%) are
/// excluded from the scheduling pool. If **all** nodes exceed the threshold,
/// the limit is relaxed so that scheduling can still proceed (best-effort).
pub struct NodeScheduler {
    node_service: Arc<NodeService>,
    /// Round-robin counter (fallback when no capacity data available)
    counter: AtomicUsize,
    /// Heartbeat threshold in seconds — nodes with older heartbeats are excluded
    heartbeat_threshold_secs: i64,
    /// Scheduling strategy
    strategy: SchedulingStrategy,
    /// Nodes with a load score at or above this value are excluded from the
    /// scheduling pool. Range 0.0–1.0. Defaults to 0.90 (90%).
    max_load_threshold: f64,
    /// Container platform of the control plane itself (the `Local` slot),
    /// pinned to a fixed value. Tests use this; production wires
    /// `platform_source` instead so the value can't go stale.
    /// `None` (with no source) disables platform filtering for `Local`,
    /// preserving the old behaviour for callers that don't wire it up.
    local_platform: Option<String>,
    /// Live source for the control plane's platform.
    ///
    /// Read on every use rather than snapshotted at construction: the
    /// `DockerRuntime` discovers the daemon's architecture asynchronously and
    /// retries after a failure, so a value captured at startup can be the
    /// binary's architecture forever — on a cross-architecture `DOCKER_HOST`
    /// that is exactly the wrong answer, and it would drive both the
    /// scheduling filter and the cross-build decision.
    platform_source: Option<Arc<dyn temps_deployer::ImageBuilder>>,
    /// Whether the control plane may host application containers itself.
    ///
    /// `false` in the `control-plane` serve profile, where this process has no
    /// Docker daemon and exists purely to orchestrate remote worker nodes.
    /// `NodeAssignment::Local` is then never produced: a replica placed there
    /// could never start, and the historical "no eligible node -> fall back to
    /// Local" behaviour would turn a scheduling problem into a container that
    /// silently never comes up.
    local_workloads_enabled: bool,
    /// The **control plane's own** host Docker socket grant (ADR 045), read
    /// from this process's environment at startup.
    ///
    /// Used for exactly one thing: deciding whether the `Local` slot is an
    /// eligible placement for a granted project. It says nothing about worker
    /// nodes — each of those answers for itself through its heartbeat.
    docker_socket_grant: DockerSocketGrant,
}

impl NodeScheduler {
    pub fn new(node_service: Arc<NodeService>) -> Self {
        Self {
            node_service,
            counter: AtomicUsize::new(0),
            heartbeat_threshold_secs: nodes::PLACEMENT_HEARTBEAT_THRESHOLD_SECS,
            strategy: SchedulingStrategy::default(),
            max_load_threshold: DEFAULT_MAX_LOAD_THRESHOLD,
            local_platform: None,
            platform_source: None,
            local_workloads_enabled: true,
            docker_socket_grant: DockerSocketGrant::default(),
        }
    }

    /// Resolve the ADR-045 gate for `project_slug`, or `None` when this
    /// control plane does not declare it.
    ///
    /// `None` is the overwhelmingly common answer and means "ordinary
    /// placement, socket never mounted" — the behaviour of every install that
    /// never set the variable.
    ///
    /// Costs a second query only when the gate actually applies: an
    /// undeclared project never reads the node table here.
    ///
    /// When it does apply, it matches against **all** nodes rather than only
    /// active ones on purpose: a project granted solely on a node that is
    /// currently offline must fail with "that host is not schedulable right
    /// now", not silently land somewhere that would start it without the
    /// socket. The match itself is done by Postgres
    /// (`NodeService::granting_node_ids_and_names`), not by loading every
    /// node's full row (heartbeat capacity blob and all) to filter in Rust —
    /// this runs on every placement of a declared project.
    async fn resolve_docker_socket_gate(
        &self,
        project_slug: &str,
    ) -> Result<Option<DockerSocketGate>, NodeError> {
        if !self.docker_socket_grant.declares(project_slug) {
            return Ok(None);
        }
        let granting_nodes = self
            .node_service
            .granting_node_ids_and_names(project_slug)
            .await?;
        Ok(docker_socket_gate(project_slug, &granting_nodes))
    }

    /// Declare which projects the **control plane** grants host Docker access
    /// to, so a granted project can be placed on the `Local` slot.
    pub fn with_docker_socket_grant(mut self, grant: DockerSocketGrant) -> Self {
        self.docker_socket_grant = grant;
        self
    }

    /// The control plane's own grant, for the projects capability response.
    pub fn docker_socket_grant(&self) -> &DockerSocketGrant {
        &self.docker_socket_grant
    }

    /// Declare whether the control plane itself may host replicas.
    ///
    /// Wired from the serve profile's `LocalWorkloadPolicy`. When disabled,
    /// scheduling with no eligible remote node returns
    /// [`NodeError::LocalWorkloadsDisabled`] instead of silently assigning
    /// every replica to a node that cannot run them.
    pub fn with_local_workloads_enabled(mut self, enabled: bool) -> Self {
        self.local_workloads_enabled = enabled;
        self
    }

    /// Whether this scheduler may place replicas on the control plane itself.
    pub fn local_workloads_enabled(&self) -> bool {
        self.local_workloads_enabled
    }

    /// Whether anything can be scheduled right now, and why not if it can't.
    ///
    /// Counts the same active worker nodes the placement path considers (same
    /// heartbeat threshold), so the answer the console shows cannot disagree
    /// with what a deploy would actually do. The control plane is excluded
    /// from the count: it is not a `nodes` row, and `local_workloads` already
    /// reports it.
    pub async fn scheduling_capability(&self) -> Result<SchedulingCapability, NodeError> {
        let nodes = self
            .node_service
            .list_active(self.heartbeat_threshold_secs)
            .await?;

        let workers: Vec<&nodes::Model> = nodes
            .iter()
            .filter(|node| {
                node.id != CONTROL_PLANE_NODE_ID
                    && node.role != "control-plane"
                    && !is_build_only_node(node)
                    && !is_edge_node(node)
            })
            .collect();
        let blocked: Vec<(&str, NodePlacementBlock)> = workers
            .iter()
            .filter_map(|node| Some((node.name.as_str(), node.placement_block()?)))
            .collect();

        Ok(SchedulingCapability::evaluate(
            self.local_workloads_enabled,
            (workers.len() - blocked.len()) as u32,
            &blocked,
        ))
    }

    /// Resolve the control plane's platform from the live image builder, so a
    /// platform discovered (or corrected) after startup is picked up.
    pub fn with_platform_source(
        mut self,
        image_builder: Arc<dyn temps_deployer::ImageBuilder>,
    ) -> Self {
        self.platform_source = Some(image_builder);
        self
    }

    /// The control plane's container platform, or `None` when it isn't known.
    ///
    /// Reads the platform the builder **confirmed** with its daemon, never the
    /// compiled-in fallback: with a cross-architecture `DOCKER_HOST` those
    /// differ, and acting on the fallback would give the primary (unsuffixed)
    /// tag to the wrong architecture — which the `Local` assignment then
    /// deploys, since it carries no platform of its own.
    ///
    /// `None` disables platform filtering for `Local` and suppresses
    /// cross-builds, which is the pre-multi-arch behaviour: degrade rather
    /// than decide on a guess.
    fn local_platform(&self) -> Option<String> {
        if let Some(source) = self.platform_source.as_ref() {
            if let Some(platform) = source.discovered_platform() {
                let platform = platform.trim();
                if !platform.is_empty() {
                    return Some(temps_deployer::platform::canonicalize_platform(platform));
                }
            }
            return None;
        }
        self.local_platform.clone()
    }

    /// Declare the control plane's own container platform so the `Local` slot
    /// participates in architecture filtering like any worker node.
    pub fn with_local_platform(mut self, platform: impl Into<String>) -> Self {
        let platform = platform.into();
        let platform = platform.trim();
        if !platform.is_empty() {
            self.local_platform = Some(temps_deployer::platform::canonicalize_platform(platform));
        }
        self
    }

    pub fn with_strategy(mut self, strategy: SchedulingStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Set the maximum load threshold. Nodes at or above this score are
    /// excluded from scheduling. Must be between 0.0 and 1.0.
    pub fn with_max_load_threshold(mut self, threshold: f64) -> Self {
        self.max_load_threshold = threshold.clamp(0.0, 1.0);
        self
    }

    /// The unified scheduler's configuration equivalent to this scheduler's
    /// (ADR-055 Phase 5): the same load threshold, control-plane policy and
    /// platform, and the same platform matcher. The shadow run and the
    /// `enforce` path build their scheduler from it, so the two only differ
    /// where ADR-055 says they do.
    pub fn unified_scheduler_config(&self) -> temps_workload_plane::SchedulerConfig {
        let mut config =
            temps_workload_plane::SchedulerConfig::new(temps_deployer::platform::platforms_match);
        config.max_load_threshold = self.max_load_threshold;
        config.local_workloads_enabled = self.local_workloads_enabled;
        config.local_platform = self.local_platform();
        config
    }

    /// Seconds since the last heartbeat after which a node is not placed on.
    pub fn heartbeat_threshold_secs(&self) -> i64 {
        self.heartbeat_threshold_secs
    }

    /// Get a reference to the underlying node service.
    /// The worker node `node_id` when it is active and has heartbeated within
    /// the scheduler's threshold, i.e. when a deployment may be sent to it.
    pub async fn active_node(&self, node_id: i32) -> Result<Option<nodes::Model>, NodeError> {
        Ok(self
            .node_service
            .list_active(self.heartbeat_threshold_secs)
            .await?
            .into_iter()
            .find(|node| node.id == node_id))
    }

    pub fn node_service(&self) -> &NodeService {
        &self.node_service
    }

    /// Whether the control plane itself can run one of `image_platforms`.
    ///
    /// True when there is no constraint (empty slice) or when the control
    /// plane's platform was never declared — in both cases we keep the
    /// historical "Local always works" behaviour rather than inventing a
    /// restriction the caller didn't ask for.
    fn local_supports(&self, image_platforms: &[String]) -> bool {
        if image_platforms.is_empty() {
            return true;
        }
        match self.local_platform() {
            Some(local) => image_platforms
                .iter()
                .any(|p| temps_deployer::platform::platforms_match(p, &local)),
            None => true,
        }
    }

    /// Pick the build-only node that should build an image for `platform`.
    ///
    /// Returns `None` when no active node labelled
    /// `temps.sh/role=builder` reports that architecture; the caller then
    /// builds on the node that will run the image. Among several candidates
    /// the lowest id wins so the choice is deterministic; each agent already
    /// bounds its own concurrent image operations, so a busy builder queues
    /// rather than overloads. Load-aware selection is future work.
    pub async fn select_builder_node(
        &self,
        platform: &str,
    ) -> Result<Option<nodes::Model>, NodeError> {
        let active_nodes = self
            .node_service
            .list_active(self.heartbeat_threshold_secs)
            .await?;
        Ok(pick_builder_node(active_nodes, platform))
    }

    /// Pick a build-only node of any buildable architecture, for builds
    /// whose output does not depend on the architecture (a static site,
    /// whose image never runs). Same deterministic lowest-id rule as
    /// [`Self::select_builder_node`].
    /// Every build-only node of `platform`, lowest id first: the candidates,
    /// in the order [`Self::select_builder_node`] would prefer them, for a
    /// caller that falls back to the next one when a builder cannot be
    /// reached.
    pub async fn select_builder_nodes(
        &self,
        platform: &str,
    ) -> Result<Vec<nodes::Model>, NodeError> {
        let active_nodes = self
            .node_service
            .list_active(self.heartbeat_threshold_secs)
            .await?;
        Ok(builder_nodes_for(active_nodes, Some(platform)))
    }

    /// The workers a plugin build may run on, best first: build-only nodes,
    /// then ordinary workers. A dedicated node is passed over (it only runs
    /// what names it) and so is the control plane itself.
    pub async fn plugin_build_nodes(&self) -> Result<Vec<nodes::Model>, NodeError> {
        let active_nodes = self
            .node_service
            .list_active(self.heartbeat_threshold_secs)
            .await?;
        Ok(plugin_build_candidates(active_nodes))
    }

    pub async fn select_any_builder_node(&self) -> Result<Option<nodes::Model>, NodeError> {
        let active_nodes = self
            .node_service
            .list_active(self.heartbeat_threshold_secs)
            .await?;
        Ok(pick_builder_node_for(active_nodes, None))
    }

    /// Container platforms a build must cover for this deployment to be
    /// schedulable everywhere it could land.
    ///
    /// Returns the control plane's platform first (it always participates in
    /// scheduling, so its architecture is always needed) followed by every
    /// *other* architecture reported by an eligible worker node.
    ///
    /// Returns an **empty vec** for the common case — a cluster where every
    /// node shares the control plane's architecture, or where the control
    /// plane's own platform is unknown. Callers treat that as "build once,
    /// natively", which is byte-for-byte the pre-multi-arch behaviour: no
    /// cluster that doesn't need cross-building pays for it.
    ///
    /// `labels` and `target_node_ids` are the same selectors the scheduler
    /// applies when placing replicas, so we never cross-build for an
    /// architecture this deployment could not be placed on anyway.
    pub async fn required_build_platforms(
        &self,
        labels: Option<&serde_json::Value>,
        target_node_ids: Option<&[i32]>,
    ) -> Result<Vec<String>, NodeError> {
        self.required_build_platforms_for_project(labels, target_node_ids, None)
            .await
    }

    /// Project-aware discovery must apply the same host-socket eligibility
    /// gate as placement. Worker advertisements alone never create that gate.
    pub async fn required_build_platforms_for_project(
        &self,
        labels: Option<&serde_json::Value>,
        target_node_ids: Option<&[i32]>,
        project_slug: Option<&str>,
    ) -> Result<Vec<String>, NodeError> {
        let local = self.local_platform();

        // With local workloads enabled, an unknown control-plane platform is
        // the historical "build once, natively" case.
        //
        // With them DISABLED there is no local daemon to discover a platform
        // from, so `local` is always `None` — and returning empty here would
        // silently mean "build for the builder's architecture", which is the
        // one architecture no replica will ever run on. The build set must
        // come from the nodes that will actually run the image instead.
        if local.is_none() && self.local_workloads_enabled {
            return Ok(Vec::new());
        }

        let target_node_ids = placement_node_ids(target_node_ids);
        let active_nodes = self
            .node_service
            .list_active(self.heartbeat_threshold_secs)
            .await?;

        let socket_gate = match project_slug {
            Some(slug) => self.resolve_docker_socket_gate(slug).await?,
            None => None,
        };

        let selector_map = labels
            .map(|selector| {
                selector.as_object().ok_or_else(|| NodeError::Validation {
                    message: "target_labels must be a JSON object".to_string(),
                })
            })
            .transpose()?;

        let mut platforms: Vec<String> = Vec::new();
        for node in active_nodes {
            if socket_gate
                .as_ref()
                .is_some_and(|gate| !gate.granting_node_ids.contains(&node.id))
            {
                continue;
            }
            // Build-only nodes and edges never run the image, so their
            // architecture is not a platform any replica needs.
            if is_build_only_node(&node) || is_edge_node(&node) {
                continue;
            }
            // Placement skips a blocked node, so nothing runs its image.
            if node.placement_block().is_some() {
                continue;
            }
            // An unpinned dedicated node never takes a replica of this
            // deployment, so building for its architecture would be wasted.
            if !dedicated_node_admits(&node, target_node_ids) {
                continue;
            }
            if let Some(target_ids) = target_node_ids {
                if !target_ids.contains(&node.id) {
                    continue;
                }
            }
            if let (Some(selector), Some(selector_map)) = (labels, selector_map) {
                if !selector_map.is_empty() && !node_matches_labels(&node.labels, selector) {
                    continue;
                }
            }
            // A node that never reported its architecture can't be built for.
            // The deploy path warns about those separately; guessing here
            // would mean paying for an emulated build on a hunch.
            let Some(node_platform) = node.architecture.as_deref() else {
                continue;
            };
            // Skip a node that shares the control plane's architecture: its
            // image comes from the native build. Only meaningful when the
            // control plane is itself a placement target — with local
            // workloads disabled nothing lands here, so every target node's
            // architecture has to be built for explicitly.
            if let Some(local) = local.as_deref() {
                if self.local_workloads_enabled
                    && temps_deployer::platform::platforms_match(node_platform, local)
                {
                    continue;
                }
            }
            // The architecture arrives over the network from the node itself,
            // and whatever lands here is handed to `docker build --platform`
            // for EVERY deployment this node is eligible for. An unrecognised
            // value would fail all of those builds, so a single buggy — or
            // hostile — node must not be able to do that. Such a node simply
            // never matches an image and is skipped by the placement filter,
            // which is the safe outcome.
            if !temps_deployer::platform::is_buildable_platform(node_platform) {
                tracing::warn!(
                    node_id = node.id,
                    node_name = %node.name,
                    reported_platform = %node_platform,
                    "Ignoring node architecture for cross-builds: not a platform Docker can \
                     build for. Deployments will not be scheduled onto this node."
                );
                continue;
            }
            let canonical = temps_deployer::platform::canonicalize_platform(node_platform);
            if !platforms.contains(&canonical) {
                platforms.push(canonical);
            }
        }

        if platforms.is_empty() {
            if !self.local_workloads_enabled {
                // Nothing to build for, and no local slot to fall back on:
                // either no node is eligible, or none has reported an
                // architecture yet. Say so — a silent empty vec here becomes
                // a native build producing an image no target can run.
                tracing::warn!(
                    "No eligible worker node reported an architecture, and this process runs no local workloads, so no build platform could be derived. The build will run for the builder's own architecture, which may not match any node. Check that a node is active and has completed a heartbeat (`temps join`)."
                );
            }
            return Ok(Vec::new());
        }

        platforms.sort();

        // Local first: it owns the unsuffixed tag, keeping image names stable
        // for the machine that builds and stores them. Only when the control
        // plane is a placement target — otherwise it owns no replica, and
        // prepending its architecture would pay for a build nothing runs.
        if self.local_workloads_enabled {
            if let Some(local) = local {
                platforms.insert(0, local);
            }
        }

        // Every extra platform is a full image build on the control plane,
        // usually emulated. Cap the fan-out so a cluster reporting many
        // architectures can't turn one deploy into an unbounded build queue,
        // and say which ones were dropped rather than silently truncating.
        if platforms.len() > MAX_CROSS_BUILD_PLATFORMS {
            let dropped: Vec<String> = platforms.split_off(MAX_CROSS_BUILD_PLATFORMS);
            tracing::warn!(
                kept = ?platforms,
                dropped = ?dropped,
                max = MAX_CROSS_BUILD_PLATFORMS,
                "Cluster reports more architectures than one deployment will cross-build for; \
                 nodes running the dropped platforms will not be scheduled onto. Use target \
                 nodes/labels to split these deployments per architecture."
            );
        }

        Ok(platforms)
    }

    /// Schedule `replica_count` replicas across available nodes.
    ///
    /// Returns a Vec of `NodeAssignment` — one per replica.
    ///
    /// **Behavior:**
    /// - If `target_node_ids` is set → only schedule on those nodes (ID `0`
    ///   explicitly selects the control plane; error if no selected target is eligible)
    /// - If `labels` is set → filter nodes by label matching:
    ///   - **Same key with array value** → OR (node must match any value)
    ///   - **Different keys** → AND (node must satisfy all keys)
    ///   - Example: `{"region": ["us", "asia"], "gpu": "true"}` matches nodes
    ///     where (region=us OR region=asia) AND gpu=true
    /// - If no active worker nodes exist → all replicas are `Local`
    /// - If active workers exist → distribute across **local + remote** nodes,
    ///   using the configured scheduling strategy (LeastLoaded by default)
    pub async fn schedule_replicas(
        &self,
        replica_count: u32,
        labels: Option<&serde_json::Value>,
        target_node_ids: Option<&[i32]>,
        anti_affinity: bool,
    ) -> Result<Vec<NodeAssignment>, NodeError> {
        self.schedule_replicas_excluding(
            replica_count,
            labels,
            target_node_ids,
            anti_affinity,
            &[],
            &[],
        )
        .await
        .map(|outcome| outcome.assignments)
    }

    /// Like [`schedule_replicas`] but additionally accepts `exclude_node_ids` —
    /// nodes that already host containers for the current environment. During a
    /// rolling update, the outgoing containers haven't been removed yet, so the
    /// scheduler should avoid those nodes when anti-affinity is enabled.
    ///
    /// Excluded nodes are removed from the pool **only** when anti-affinity is
    /// on and there are enough remaining nodes. If excluding them would leave
    /// zero nodes, the exclusion is relaxed (best-effort).
    /// `image_platforms` lists the container platforms an image exists for
    /// (e.g. `["linux/amd64", "linux/arm64"]` after a multi-arch build). Nodes
    /// that can't run any of them are dropped from the pool. An empty slice
    /// means "unknown / unconstrained" and disables the check, which is what
    /// callers that don't build images (or pre-multi-arch call sites) pass.
    pub async fn schedule_replicas_excluding(
        &self,
        replica_count: u32,
        labels: Option<&serde_json::Value>,
        target_node_ids: Option<&[i32]>,
        anti_affinity: bool,
        exclude_node_ids: &[i32],
        image_platforms: &[String],
    ) -> Result<SchedulingOutcome, NodeError> {
        self.schedule_placement(ReplicaPlacementRequest {
            replica_count,
            labels,
            target_node_ids,
            anti_affinity,
            exclude_node_ids,
            image_platforms,
            project_slug: None,
            exclude_control_plane: false,
        })
        .await
    }

    /// Full placement pass, including the ADR-045 Docker socket gate.
    ///
    /// Takes a struct rather than an eighth positional argument: the existing
    /// six are already hard to read at a call site, and the new one changes
    /// the security properties of the placement, which should be named.
    pub async fn schedule_placement(
        &self,
        request: ReplicaPlacementRequest<'_>,
    ) -> Result<SchedulingOutcome, NodeError> {
        let ReplicaPlacementRequest {
            replica_count,
            labels,
            target_node_ids,
            anti_affinity,
            exclude_node_ids,
            image_platforms,
            project_slug,
            exclude_control_plane,
        } = request;
        let target_node_ids = placement_node_ids(target_node_ids);
        let targets_control_plane =
            target_node_ids.is_some_and(|ids| ids.contains(&CONTROL_PLANE_NODE_ID));
        let active_nodes = self
            .node_service
            .list_active(self.heartbeat_threshold_secs)
            .await?;

        let selector_map = labels
            .map(|selector| {
                selector.as_object().ok_or_else(|| NodeError::Validation {
                    message: "target_labels must be a JSON object".to_string(),
                })
            })
            .transpose()?;

        // Filter by target node IDs if specified
        let mut eligible_nodes: Vec<_> = if let Some(target_ids) = target_node_ids {
            active_nodes
                .into_iter()
                .filter(|n| target_ids.contains(&n.id))
                .collect()
        } else {
            active_nodes
        };
        // Targets that are not active nodes. Counted here, before any other
        // filter, so a node dropped later for its labels or architecture is
        // not misreported as missing.
        let inactive_target_ids: Vec<i32> = target_node_ids
            .map(|ids| {
                ids.iter()
                    .copied()
                    .filter(|id| {
                        *id != CONTROL_PLANE_NODE_ID
                            && !eligible_nodes.iter().any(|node| node.id == *id)
                    })
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect()
            })
            .unwrap_or_default();

        // Filter by label selectors if specified
        if let (Some(selector), Some(selector_map)) = (labels, selector_map) {
            if !selector_map.is_empty() {
                eligible_nodes.retain(|node| node_matches_labels(&node.labels, selector));
            }
        }

        // Collected rather than only logged: the caller writes these into the
        // deploy log, which is the only place the user can see them.
        let mut exclusions: Vec<NodeExclusion> = Vec::new();

        // A target that is not an active node used to vanish from the pool
        // without a word, and anti-affinity then quietly stacked replicas on
        // the targets that were left. Name each one and why.
        if !inactive_target_ids.is_empty() {
            // Only to say *why*; a failed read must not fail the placement.
            let known = match self.node_service.list_all().await {
                Ok(known) => Some(known),
                Err(error) => {
                    tracing::warn!(
                        target_node_ids = ?inactive_target_ids,
                        "Could not read nodes to explain inactive placement targets: {error}"
                    );
                    None
                }
            };
            for id in &inactive_target_ids {
                let exclusion = match known
                    .as_ref()
                    .map(|known| known.iter().find(|node| node.id == *id))
                {
                    None => NodeExclusion {
                        node_id: *id,
                        node_name: format!("node {id}"),
                        reason: ExclusionReason::TargetNodeUnavailable {
                            state: "not an active node".to_string(),
                        },
                        excluded: true,
                    },
                    Some(Some(node)) => NodeExclusion {
                        node_id: node.id,
                        node_name: node.name.clone(),
                        reason: ExclusionReason::TargetNodeUnavailable {
                            state: if node.status == "active" {
                                format!(
                                    "not sending heartbeats (none in the last {}s)",
                                    self.heartbeat_threshold_secs
                                )
                            } else {
                                node.status.clone()
                            },
                        },
                        excluded: true,
                    },
                    Some(None) => NodeExclusion {
                        node_id: *id,
                        node_name: format!("node {id}"),
                        reason: ExclusionReason::TargetNodeMissing,
                        excluded: true,
                    },
                };
                tracing::warn!(
                    node_id = exclusion.node_id,
                    node_name = %exclusion.node_name,
                    "Placement target is not an active node: {}",
                    exclusion.reason
                );
                exclusions.push(exclusion);
            }
        }

        // Build-only nodes are never placement targets, even when named
        // explicitly: they exist to keep build load off application hosts.
        eligible_nodes.retain(|node| {
            if !is_build_only_node(node) {
                return true;
            }
            exclusions.push(NodeExclusion {
                node_id: node.id,
                node_name: node.name.clone(),
                reason: ExclusionReason::BuildOnlyNode,
                excluded: true,
            });
            false
        });

        // Edges (ADR-119 D1) are never placement targets either: they are
        // placed for their visitors, not for capacity.
        eligible_nodes.retain(|node| {
            if !is_edge_node(node) {
                return true;
            }
            exclusions.push(NodeExclusion {
                node_id: node.id,
                node_name: node.name.clone(),
                reason: ExclusionReason::EdgeNode,
                excluded: true,
            });
            false
        });

        // Dedicated nodes only take environments that pin them by ID. With
        // `target_nodes` set, nodes it does not name are already gone, so in
        // practice this drops dedicated nodes from unpinned placements —
        // including ones whose label selector matches them.
        eligible_nodes.retain(|node| {
            if dedicated_node_admits(node, target_node_ids) {
                return true;
            }
            tracing::info!(
                node_id = node.id,
                node_name = %node.name,
                "Excluding node from scheduling: it is dedicated and this placement does not \
                 pin it in target_nodes"
            );
            exclusions.push(NodeExclusion {
                node_id: node.id,
                node_name: node.name.clone(),
                reason: ExclusionReason::DedicatedNode,
                excluded: true,
            });
            false
        });

        // Online, but nothing placed there would run: the disk is almost full
        // or app ports are never published on the node's address. Passed over
        // like an overloaded node, and reported in the deploy log.
        eligible_nodes.retain(|node| {
            let Some(block) = node.placement_block() else {
                return true;
            };
            tracing::warn!(
                node_id = node.id,
                node_name = %node.name,
                reason = block.code(),
                "Excluding node from scheduling: it {block}"
            );
            exclusions.push(NodeExclusion {
                node_id: node.id,
                node_name: node.name.clone(),
                reason: ExclusionReason::Blocked(block),
                excluded: true,
            });
            false
        });

        // ADR 045 Docker socket gate.
        //
        // The control plane cannot know whether a project "needs" the socket
        // from anything API-writable — such a flag would be a path to host
        // root. What it can know is what the operator **declared** in this
        // process's own `TEMPS_DOCKER_SOCKET_PROJECTS`. That declaration, and
        // only it, creates the gate; worker heartbeats then narrow which hosts
        // are eligible. An undeclared project is placed exactly as it was
        // before ADR 045, whatever any node advertises.
        let socket_gate = match project_slug {
            Some(slug) => self.resolve_docker_socket_gate(slug).await?,
            None => None,
        };
        let docker_socket_required = socket_gate.is_some();
        // The `Local` slot answers from the control plane's own environment,
        // never from anything a worker or a request said. (A gate only exists
        // when that environment declares the project, so this is true whenever
        // one does — stated as the rule rather than as a constant, because the
        // rule is what must not drift.)
        let local_grants_socket = socket_gate
            .as_ref()
            .is_none_or(|gate| self.docker_socket_grant.allows(&gate.project_slug));
        if let Some(gate) = &socket_gate {
            eligible_nodes.retain(|node| {
                let grants = gate.granting_node_ids.contains(&node.id);
                if !grants {
                    tracing::info!(
                        node_id = node.id,
                        node_name = %node.name,
                        project_slug = %gate.project_slug,
                        "Excluding node from scheduling: it does not grant this project host \
                         Docker access"
                    );
                    exclusions.push(NodeExclusion {
                        node_id: node.id,
                        node_name: node.name.clone(),
                        reason: ExclusionReason::DockerSocketNotGranted {
                            project_slug: gate.project_slug.clone(),
                        },
                        excluded: true,
                    });
                }
                grants
            });

            // Nothing left anywhere. Fail here, before a single image is
            // built or transferred, rather than letting the deployment land
            // somewhere that would silently omit the socket.
            if eligible_nodes.is_empty() && !(self.local_workloads_enabled && local_grants_socket) {
                let blocked: Vec<String> = exclusions
                    .iter()
                    .filter(|e| {
                        matches!(e.reason, ExclusionReason::Blocked(_))
                            && gate.granting_node_ids.contains(&e.node_id)
                    })
                    .map(ToString::to_string)
                    .collect();
                return Err(NodeError::DockerSocketNotSchedulable {
                    project_slug: gate.project_slug.clone(),
                    reason: if !blocked.is_empty() {
                        format!(
                            "no host that grants it can take it right now: {}",
                            blocked.join("; ")
                        )
                    } else if gate.granting_node_names.is_empty() {
                        "only this control plane grants it, and this control plane cannot host \
                         the workload (local workloads are disabled, or the requested \
                         placement excludes it)"
                            .to_string()
                    } else {
                        format!(
                            "the only host(s) that grant it ({}) are not schedulable right now \
                             — inactive, draining, dedicated to environments that pin them, or \
                             excluded by the requested node/label placement",
                            gate.granting_node_names.join(", ")
                        )
                    },
                });
            }
        }

        // Architecture filter. A node whose Docker daemon runs a different
        // architecture than every image we have cannot start the container —
        // it would pull the tar, create the container, and die with
        // `exec format error`. Drop it here so the failure is a scheduling
        // decision with a readable message instead of a crash loop.
        let local_compatible = self.local_supports(image_platforms);
        if !image_platforms.is_empty() {
            eligible_nodes.retain(|node| {
                match node.architecture.as_deref() {
                    Some(node_platform) => {
                        let compatible = image_platforms
                            .iter()
                            .any(|p| temps_deployer::platform::platforms_match(p, node_platform));
                        if !compatible {
                            tracing::info!(
                                node_id = node.id,
                                node_name = %node.name,
                                node_platform = %node_platform,
                                image_platforms = ?image_platforms,
                                "Excluding node from scheduling: no image for its architecture"
                            );
                            exclusions.push(NodeExclusion {
                                node_id: node.id,
                                node_name: node.name.clone(),
                                reason: ExclusionReason::IncompatibleArchitecture {
                                    node_platform: node_platform.to_string(),
                                    image_platforms: image_platforms.to_vec(),
                                },
                                excluded: true,
                            });
                        }
                        compatible
                    }
                    // Unknown architecture: a pre-multi-arch agent, or one that
                    // hasn't heartbeated since the upgrade. Keep the historical
                    // behaviour (schedule there) rather than draining a cluster
                    // mid-upgrade — the deploy path validates before transfer.
                    None => {
                        tracing::warn!(
                            node_id = node.id,
                            node_name = %node.name,
                            "Node has not reported its architecture; assuming it is compatible. \
                             Upgrade the agent so the scheduler can verify this."
                        );
                        exclusions.push(NodeExclusion {
                            node_id: node.id,
                            node_name: node.name.clone(),
                            reason: ExclusionReason::UnverifiedArchitecture,
                            // Kept in the pool — this is a warning, not a drop.
                            excluded: false,
                        });
                        true
                    }
                }
            });
        }

        // Anti-affinity asks for one replica per node. When an architecture
        // exclusion is what puts that out of reach, say so instead of silently
        // stacking — reporting "3 replicas deployed" when all three share a
        // node defeats the point of asking for the spread.
        //
        // This has to run BEFORE the `eligible_nodes.is_empty()` fallback
        // below: when the filter removes *every* remote node, that fallback
        // returns `replica_count` Local assignments and the check would never
        // be reached — which is exactly the case a mixed cluster hits first.
        //
        // Deliberately gated on an exclusion having happened. A cluster that
        // simply has fewer nodes than replicas keeps the long-standing,
        // documented wrap-around: anti-affinity defaults to `true`, so failing
        // there would break every multi-replica deployment on a single-node
        // install.
        //
        // Counted before the load-threshold filter further down: load is
        // transient and relaxing it is correct; an architecture mismatch or a
        // missing socket grant is permanent.
        //
        // Named `hard_exclusions`, not `architecture_exclusions`: the ADR-045
        // socket gate drops nodes into this same list, and reporting one of
        // those as an architecture problem would send an operator to rebuild
        // an image that was never the issue. `exclusion_cause` below is what
        // keeps the message honest about which it was.
        let hard_exclusions: Vec<&NodeExclusion> =
            exclusions.iter().filter(|e| e.excluded).collect();
        // The anti-affinity shortfall check below ignores dedicated nodes: a
        // node that never belonged to this deployment's pool is no different
        // from a node that does not exist. Counting it would make marking a
        // node dedicated break every unpinned multi-replica deployment that
        // previously wrapped around on the nodes it has.
        // Nor a targeted node that is offline or draining: that is transient,
        // like load, and failing would also stop the failover redeploy that
        // moves its replicas while it is down. It is reported in the deploy
        // log, and the stacking is warned about below.
        let shortfall_exclusions: Vec<&NodeExclusion> = hard_exclusions
            .iter()
            .copied()
            .filter(|e| {
                !matches!(
                    e.reason,
                    ExclusionReason::DedicatedNode
                        | ExclusionReason::Blocked(_)
                        | ExclusionReason::TargetNodeUnavailable { .. }
                )
            })
            .collect();
        let has_node_constraints = target_node_ids.is_some()
            || selector_map.is_some_and(|selector_map| !selector_map.is_empty());
        // The control plane is represented by synthetic node ID 0 in the API,
        // but it has no row in `nodes`. An explicit `[0]` target therefore
        // selects Local rather than producing an empty worker set. Label
        // selectors still exclude Local because the synthetic control-plane
        // node currently has no operator labels.
        let has_label_constraints = selector_map.is_some_and(|map| !map.is_empty());
        let local_matches_constraints =
            !has_label_constraints && target_node_ids.is_none_or(|_| targets_control_plane);
        // Five independent reasons Local can drop out of the pool: the caller
        // wants a worker (a build moved off the control plane), it cannot run
        // the image, it does not satisfy an explicit placement constraint,
        // this process is not allowed to run workloads at all, or — for a
        // project granted host Docker access somewhere — this control plane's
        // own environment does not grant it (ADR 045).
        let include_local = !exclude_control_plane
            && self.local_workloads_enabled
            && local_compatible
            && local_matches_constraints
            && local_grants_socket;

        // An explicit "deploy to the control plane" request (synthetic node ID
        // 0) in a profile that runs no workloads is not a constraint the
        // scheduler can satisfy by picking differently — say exactly that.
        if targets_control_plane && !self.local_workloads_enabled {
            return Err(NodeError::LocalWorkloadsDisabled {
                requested_replicas: replica_count,
            });
        }

        // A worker is online but cannot take it, and nothing else can: say
        // what is wrong with that worker rather than ask for another one.
        if eligible_nodes.is_empty()
            && !include_local
            && hard_exclusions
                .iter()
                .any(|e| matches!(e.reason, ExclusionReason::Blocked(_)))
        {
            return Err(NodeError::WorkersBlocked {
                excluded: hard_exclusions
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join("; "),
            });
        }

        // Every node that could have taken this deployment is dedicated to
        // other environments. Name them, and how to use one, rather than
        // reporting a generic "no node" that sends the operator looking for a
        // broken worker.
        if eligible_nodes.is_empty()
            && !include_local
            && hard_exclusions
                .iter()
                .any(|e| e.reason == ExclusionReason::DedicatedNode)
        {
            return Err(NodeError::DedicatedNodesNotPinned {
                excluded: hard_exclusions
                    .iter()
                    .map(|e| format!("node {} ({}) {}", e.node_id, e.node_name, e.reason))
                    .collect::<Vec<_>>()
                    .join("; "),
            });
        }

        if has_node_constraints && eligible_nodes.is_empty() && !include_local {
            let excluded = if hard_exclusions.is_empty() {
                "no active node matched the requested node IDs or labels".to_string()
            } else {
                hard_exclusions
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            return Err(NodeError::PlacementConstraintsUnsatisfied { excluded });
        }
        let compatible_slots = usize::from(include_local) + eligible_nodes.len();
        if anti_affinity
            && !shortfall_exclusions.is_empty()
            && (compatible_slots as u32) < replica_count
        {
            return Err(NodeError::InsufficientCompatibleNodes {
                replicas: replica_count,
                available: compatible_slots,
                cause: exclusion_cause(&shortfall_exclusions).to_string(),
                excluded: shortfall_exclusions
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join("; "),
            });
        }

        if eligible_nodes.is_empty() {
            if !self.local_workloads_enabled {
                // Distinct from NoCompatibleNode: nothing is wrong with the
                // image or the cluster's architectures — this control plane
                // simply does not run workloads, so the answer is "join a
                // worker node", not "rebuild for another platform".
                return Err(NodeError::LocalWorkloadsDisabled {
                    requested_replicas: replica_count,
                });
            }
            if !include_local {
                // Nowhere to put this: the control plane can't run the image
                // or does not satisfy the explicit placement constraint, and
                // no compatible worker is available. Failing here beats
                // silently violating placement or starting an invalid image.
                return Err(NodeError::NoCompatibleNode {
                    image_platforms: image_platforms.join(", "),
                    local_platform: self
                        .local_platform()
                        .unwrap_or_else(|| "unknown".to_string()),
                });
            }
            let assignments = vec![NodeAssignment::Local; replica_count as usize];
            let warnings = anti_affinity_warnings(anti_affinity, &assignments);
            return Ok(SchedulingOutcome {
                assignments,
                exclusions,
                docker_socket_required,
                warnings,
            });
        }

        // Build the scheduling pool: Local (control plane) + remote worker nodes
        // The control plane joins the pool only when it can actually run the
        // image — on a heterogeneous cluster it is just another node with an
        // architecture.
        let full_pool: Vec<PoolEntry> = include_local
            .then_some(PoolEntry {
                assignment: NodeAssignment::Local,
                load_score: None, // Local node has no capacity reporting
            })
            .into_iter()
            .chain(eligible_nodes.iter().map(|node| PoolEntry {
                assignment: NodeAssignment::Remote {
                    node_id: node.id,
                    node_name: node.name.clone(),
                    address: node.address.clone(),
                    private_address: node.data_address().to_string(),
                    platform: node.architecture.clone(),
                },
                load_score: compute_load_score(&node.capacity),
            }))
            .collect();

        // Filter out nodes that exceed the max load threshold.
        // Nodes without capacity data (load_score = None) are always eligible.
        // If ALL nodes with capacity data exceed the threshold, relax the limit
        // so scheduling can still proceed (best-effort).
        let pool: Vec<PoolEntry> = {
            let under_threshold: Vec<PoolEntry> = full_pool
                .into_iter()
                .filter(|e| match e.load_score {
                    Some(score) => score < self.max_load_threshold,
                    None => true, // No data → eligible
                })
                .collect();

            if under_threshold.is_empty() {
                tracing::warn!(
                    threshold = self.max_load_threshold,
                    "All nodes exceed max load threshold ({:.0}%), scheduling best-effort",
                    self.max_load_threshold * 100.0
                );
                // Re-build full pool (moved above)
                include_local
                    .then_some(PoolEntry {
                        assignment: NodeAssignment::Local,
                        load_score: None,
                    })
                    .into_iter()
                    .chain(eligible_nodes.iter().map(|node| PoolEntry {
                        assignment: NodeAssignment::Remote {
                            node_id: node.id,
                            node_name: node.name.clone(),
                            address: node.address.clone(),
                            private_address: node.data_address().to_string(),
                            platform: node.architecture.clone(),
                        },
                        load_score: compute_load_score(&node.capacity),
                    }))
                    .collect()
            } else {
                under_threshold
            }
        };

        // When anti-affinity is enabled, exclude nodes that already host containers
        // for the current environment (rolling update awareness). If excluding them
        // would leave zero nodes, relax the exclusion.
        let pool = if anti_affinity && !exclude_node_ids.is_empty() {
            let filtered: Vec<PoolEntry> = pool
                .into_iter()
                .filter(|e| {
                    // Local node is excluded if exclude_node_ids contains a sentinel
                    // value (not applicable — Local has no node_id), so always keep it.
                    match &e.assignment {
                        NodeAssignment::Local => true,
                        NodeAssignment::Remote { node_id, .. } => {
                            !exclude_node_ids.contains(node_id)
                        }
                    }
                })
                .collect();

            if filtered.is_empty() {
                tracing::warn!(
                    excluded = ?exclude_node_ids,
                    "All nodes are excluded for anti-affinity, relaxing exclusion"
                );
                // Re-build: we can't use pool since it was moved, rebuild from eligible_nodes
                include_local
                    .then_some(PoolEntry {
                        assignment: NodeAssignment::Local,
                        load_score: None,
                    })
                    .into_iter()
                    .chain(eligible_nodes.iter().map(|node| PoolEntry {
                        assignment: NodeAssignment::Remote {
                            node_id: node.id,
                            node_name: node.name.clone(),
                            address: node.address.clone(),
                            private_address: node.data_address().to_string(),
                            platform: node.architecture.clone(),
                        },
                        load_score: compute_load_score(&node.capacity),
                    }))
                    .collect()
            } else {
                filtered
            }
        } else {
            pool
        };

        let least_loaded = self.strategy == SchedulingStrategy::LeastLoaded
            && pool.iter().any(|e| e.load_score.is_some());
        // Replicas already on each pool node break ties between nodes of
        // about the same load, so consecutive deployments spread instead of
        // all landing on the node whose noise reads lowest.
        let running = if least_loaded {
            self.running_replicas(&pool).await
        } else {
            Vec::new()
        };
        let assignments = if anti_affinity && pool.len() > 1 {
            // Anti-affinity: spread replicas across different nodes first,
            // then wrap around when we have more replicas than nodes.
            if least_loaded {
                schedule_anti_affinity_least_loaded(&pool, replica_count, &running)
            } else {
                schedule_anti_affinity_round_robin(&pool, replica_count)
            }
        } else if least_loaded {
            schedule_least_loaded(&pool, replica_count, &running)
        } else {
            self.schedule_round_robin(&pool, replica_count)
        };

        let warnings = anti_affinity_warnings(anti_affinity, &assignments);
        Ok(SchedulingOutcome {
            assignments,
            exclusions,
            docker_socket_required,
            warnings,
        })
    }

    /// Record that a deploy is starting replicas on these assignments, so
    /// placements that follow count them before their containers are
    /// registered. Only a caller that acts on the placement records it: a
    /// shadow comparison, an explanation or a plan asks the same question
    /// without placing anything.
    pub fn record_placed(&self, assignments: &[NodeAssignment]) {
        self.node_service.record_placements(
            assignments
                .iter()
                .map(|assignment| assignment.node_id().unwrap_or(CONTROL_PLANE_NODE_ID)),
        );
    }

    /// Get the assignment for a single replica (convenience wrapper).
    pub async fn schedule_single(
        &self,
        labels: Option<&serde_json::Value>,
    ) -> Result<NodeAssignment, NodeError> {
        let mut assignments = self.schedule_replicas(1, labels, None, false).await?;
        Ok(assignments.remove(0))
    }

    /// The replicas each pool entry already runs or was just given, in pool
    /// order. A failed count degrades to load-only ranking (all zero) rather
    /// than failing the placement.
    async fn running_replicas(&self, pool: &[PoolEntry]) -> Vec<u32> {
        match self.node_service.committed_replica_counts().await {
            Ok(counts) => pool
                .iter()
                .map(|entry| counts.get(&entry.node_id()).copied().unwrap_or(0))
                .collect(),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "Could not count the replicas running on each node; ranking by load only"
                );
                vec![0; pool.len()]
            }
        }
    }

    fn schedule_round_robin(&self, pool: &[PoolEntry], replica_count: u32) -> Vec<NodeAssignment> {
        let mut assignments = Vec::with_capacity(replica_count as usize);
        for _ in 0..replica_count {
            let idx = self.counter.fetch_add(1, Ordering::Relaxed) % pool.len();
            assignments.push(pool[idx].assignment.clone());
        }
        assignments
    }
}

/// Build the ADR-045 placement gate for one project from the nodes already
/// established to grant it.
///
/// **An advertisement never creates a gate on its own** — that rule is
/// enforced by the caller (`resolve_docker_socket_gate`), which only reaches
/// this function once the control plane's own
/// `TEMPS_DOCKER_SOCKET_PROJECTS` already declares `project_slug`; a
/// misconfigured or compromised worker cannot advertise any slug into
/// eligibility by itself. `granting_nodes` is expected to already be
/// filtered to advertisers of this exact slug (`NodeService::granting_node_ids_and_names`),
/// so this function only assembles the gate's shape — it deliberately does
/// not re-derive membership, so a caller cannot pass an unrelated node list
/// and have it silently narrowed here instead of at the query.
fn docker_socket_gate(
    project_slug: &str,
    granting_nodes: &[(i32, String)],
) -> Option<DockerSocketGate> {
    let granting_node_ids = granting_nodes.iter().map(|(id, _)| *id).collect();
    let granting_node_names = granting_nodes
        .iter()
        .map(|(_, name)| name.clone())
        .collect();

    Some(DockerSocketGate {
        project_slug: project_slug.to_string(),
        granting_node_ids,
        granting_node_names,
    })
}

/// A warning when anti-affinity was asked for but some replicas share a node,
/// so the deploy log says so instead of only listing the placements.
fn anti_affinity_warnings(anti_affinity: bool, assignments: &[NodeAssignment]) -> Vec<String> {
    if !anti_affinity || assignments.len() < 2 {
        return Vec::new();
    }
    let distinct: std::collections::HashSet<Option<i32>> = assignments
        .iter()
        .map(|assignment| match assignment {
            NodeAssignment::Local => None,
            NodeAssignment::Remote { node_id, .. } => Some(*node_id),
        })
        .collect();
    if distinct.len() >= assignments.len() {
        return Vec::new();
    }
    vec![format!(
        "anti-affinity is on, but {} replicas share {} node(s): not enough eligible nodes for \
         one replica each. Add an eligible node, lower the replica count, or check the \
         skipped nodes above",
        assignments.len(),
        distinct.len()
    )]
}

/// One phrase naming why these nodes were dropped from the pool.
///
/// The exclusion list mixes causes — an architecture mismatch and the ADR-045
/// Docker socket gate both land in it — and the shortfall error used to be
/// worded as if every entry were an architecture problem. An operator told to
/// "rebuild for another platform" when the real cause was a missing socket
/// grant would chase the wrong fix, so the summary is derived from what is
/// actually in the list.
fn exclusion_cause(exclusions: &[&NodeExclusion]) -> &'static str {
    let mut architecture = false;
    let mut docker_socket = false;
    let mut build_only = false;
    let mut edge = false;
    let mut missing_target = false;
    for exclusion in exclusions {
        match exclusion.reason {
            ExclusionReason::IncompatibleArchitecture { .. } => architecture = true,
            ExclusionReason::DockerSocketNotGranted { .. } => docker_socket = true,
            ExclusionReason::BuildOnlyNode => build_only = true,
            ExclusionReason::EdgeNode => edge = true,
            // Filtered out before the shortfall check ever sees the list; a
            // dedicated node is not part of an unpinned deployment's pool.
            ExclusionReason::DedicatedNode => {}
            // Never `excluded: true`; it is a warning, not a drop.
            ExclusionReason::UnverifiedArchitecture => {}
            ExclusionReason::TargetNodeMissing => missing_target = true,
            // Filtered out before the shortfall check, like dedicated nodes.
            ExclusionReason::TargetNodeUnavailable { .. } | ExclusionReason::Blocked(_) => {}
        }
    }
    if missing_target {
        return if architecture || docker_socket || build_only || edge {
            "some are listed in target_nodes but no longer exist, and others cannot run it"
        } else {
            "they are listed in target_nodes but no longer exist"
        };
    }
    if edge && !build_only && !architecture && !docker_socket {
        return "they are edge nodes (temps.sh/role=edge), which take public traffic and never \
                host replicas";
    }
    if (build_only || edge) && !architecture && !docker_socket {
        return if edge {
            "they are build-only (temps.sh/role=builder) or edge (temps.sh/role=edge) nodes, \
             which never host replicas"
        } else {
            "they are build-only nodes (temps.sh/role=builder), which never host replicas"
        };
    }
    match (architecture, docker_socket) {
        (true, true) => {
            "some nodes have no image for their architecture and others do not grant this \
             project host Docker access (ADR 045)"
        }
        (true, false) => "there is no image for their architecture",
        (false, true) => "they do not grant this project host Docker access (ADR 045)",
        // No hard exclusion carries a cause we can name; the per-node list
        // below still says what happened.
        (false, false) => "they were dropped from the scheduling pool",
    }
}

/// Normalize a `target_nodes` selector: an empty list names no node, so it
/// expresses *no* constraint — exactly how an empty `target_labels` object is
/// already treated a few lines below where both are applied.
///
/// Without this, `target_nodes: []` filters every node out of the pool and the
/// deployment fails as unschedulable while blaming nodes it never named. It
/// also matters for unpinning: `PUT .../settings` reads `None` as "leave
/// unchanged", so an empty list is the only way an operator (or a UI node
/// picker with everything deselected) can clear a pin. Treating that as "pin to
/// nothing" would strand the environment permanently.
///
/// This is not a way around the placement hardening: a caller that can send an
/// empty list can equally omit the field, and both mean unconstrained
/// scheduling. A list that *does* name nodes is still honoured strictly.
pub fn placement_node_ids(target_node_ids: Option<&[i32]>) -> Option<&[i32]> {
    target_node_ids.filter(|ids| !ids.is_empty())
}

/// Entry in the scheduling pool with optional resource load score.
struct PoolEntry {
    assignment: NodeAssignment,
    /// Load score 0.0–1.0 where 0.0 = idle, 1.0 = fully loaded.
    /// None means no capacity data is available.
    load_score: Option<f64>,
}

impl PoolEntry {
    /// The node id containers on this entry are stored with (the control
    /// plane's are stored without one, counted as [`CONTROL_PLANE_NODE_ID`]).
    fn node_id(&self) -> i32 {
        match &self.assignment {
            NodeAssignment::Local => CONTROL_PLANE_NODE_ID,
            NodeAssignment::Remote { node_id, .. } => *node_id,
        }
    }
}

/// The load each pool entry ranks with (see
/// [`temps_workload_plane::scheduler::ranking_loads`]): a worker that has
/// not reported its capacity yet ranks with the least-loaded node, the
/// control plane (which reports none) at the neutral 0.5.
fn ranking_loads(pool: &[PoolEntry]) -> Vec<f64> {
    temps_workload_plane::scheduler::ranking_loads(
        &pool
            .iter()
            .map(|e| (e.load_score, matches!(e.assignment, NodeAssignment::Local)))
            .collect::<Vec<_>>(),
    )
}

/// Compute a load score from a node's capacity JSON.
///
/// Returns a score between 0.0 (idle) and 1.0 (fully loaded).
/// The score is a weighted average: 60% CPU, 40% memory.
/// Returns None if no usable metrics are present.
fn compute_load_score(capacity: &serde_json::Value) -> Option<f64> {
    let obj = capacity.as_object()?;

    let cpu_percent = obj.get("cpu_percent").and_then(|v| v.as_f64());

    let mem_percent = match (
        obj.get("memory_used_bytes").and_then(|v| v.as_f64()),
        obj.get("memory_total_bytes").and_then(|v| v.as_f64()),
    ) {
        (Some(used), Some(total)) if total > 0.0 => Some((used / total) * 100.0),
        _ => None,
    };

    match (cpu_percent, mem_percent) {
        (Some(cpu), Some(mem)) => Some((cpu * 0.6 + mem * 0.4) / 100.0),
        (Some(cpu), None) => Some(cpu / 100.0),
        (None, Some(mem)) => Some(mem / 100.0),
        (None, None) => None,
    }
}

/// Assign replicas to the least-loaded nodes.
///
/// For each replica, picks the node with the lowest effective load score;
/// nodes within [`temps_workload_plane::scheduler::LOAD_TIE_TOLERANCE`] of
/// it count as tied, and the one running the fewest replicas (`running`,
/// in pool order) wins. A worker without capacity data ranks with the
/// least-loaded node, the control plane at a neutral 0.5. After assigning a
/// replica, the node's effective score is bumped by a small increment and
/// its replica count by one, to spread replicas across nodes with similar
/// load.
fn schedule_least_loaded(
    pool: &[PoolEntry],
    replica_count: u32,
    running: &[u32],
) -> Vec<NodeAssignment> {
    // Effective scores — mutated as we assign replicas
    let mut scores = ranking_loads(pool);
    let mut running: Vec<u32> = (0..pool.len())
        .map(|i| running.get(i).copied().unwrap_or(0))
        .collect();

    // Bump per assignment: roughly "one replica's worth" of load spread
    // across the pool. This prevents piling all replicas on one low-load node.
    let bump = if pool.is_empty() {
        0.0
    } else {
        1.0 / pool.len() as f64
    };

    let mut assignments = Vec::with_capacity(replica_count as usize);

    for _ in 0..replica_count {
        let best_idx =
            temps_workload_plane::scheduler::pick_least_loaded(&scores, &running, |_| true)
                .unwrap_or(0);

        assignments.push(pool[best_idx].assignment.clone());
        scores[best_idx] += bump;
        running[best_idx] += 1;
    }

    assignments
}

/// Anti-affinity round-robin: assign each replica to a different node before
/// wrapping around. Guarantees no two replicas share a node until all nodes
/// have been used once.
fn schedule_anti_affinity_round_robin(
    pool: &[PoolEntry],
    replica_count: u32,
) -> Vec<NodeAssignment> {
    let mut assignments = Vec::with_capacity(replica_count as usize);
    for i in 0..replica_count {
        let idx = (i as usize) % pool.len();
        assignments.push(pool[idx].assignment.clone());
    }
    assignments
}

/// Anti-affinity least-loaded: assign each replica to the least-loaded node
/// that hasn't been used yet in the current round. Once all nodes are used,
/// start a new round with reset tracking.
fn schedule_anti_affinity_least_loaded(
    pool: &[PoolEntry],
    replica_count: u32,
    running: &[u32],
) -> Vec<NodeAssignment> {
    let mut scores = ranking_loads(pool);
    let mut running: Vec<u32> = (0..pool.len())
        .map(|i| running.get(i).copied().unwrap_or(0))
        .collect();

    let mut assignments = Vec::with_capacity(replica_count as usize);
    let mut used_in_round: Vec<bool> = vec![false; pool.len()];
    let mut used_count = 0;

    for _ in 0..replica_count {
        // If all nodes used in this round, reset for next round
        if used_count >= pool.len() {
            used_in_round.fill(false);
            used_count = 0;
        }

        // Find the least-loaded node that hasn't been used in this round
        let best_idx = temps_workload_plane::scheduler::pick_least_loaded(&scores, &running, |i| {
            !used_in_round[i]
        })
        .unwrap_or(0);

        assignments.push(pool[best_idx].assignment.clone());
        used_in_round[best_idx] = true;
        used_count += 1;
        running[best_idx] += 1;

        // Bump score for future rounds
        let bump = if pool.is_empty() {
            0.0
        } else {
            1.0 / pool.len() as f64
        };
        scores[best_idx] += bump;
    }

    assignments
}

/// Choose a build-only node for `platform` from `nodes` (see
/// [`NodeScheduler::select_builder_node`]).
fn pick_builder_node(nodes: Vec<nodes::Model>, platform: &str) -> Option<nodes::Model> {
    pick_builder_node_for(nodes, Some(platform))
}

/// The lowest-id active build-only node whose architecture is buildable and,
/// when `platform` is given, matches it.
/// Order the nodes a plugin build may use: build-only nodes first, then
/// ordinary workers, each by id. The binary is compiled for the control
/// plane's platform whatever the worker's own architecture, so architecture
/// plays no part.
fn plugin_build_candidates(nodes: Vec<nodes::Model>) -> Vec<nodes::Model> {
    let mut candidates: Vec<nodes::Model> = nodes
        .into_iter()
        .filter(|node| {
            node.id != CONTROL_PLANE_NODE_ID && !is_dedicated_node(node) && !is_edge_node(node)
        })
        .collect();
    candidates.sort_by_key(|node| (!is_build_only_node(node), node.id));
    candidates
}

fn pick_builder_node_for(nodes: Vec<nodes::Model>, platform: Option<&str>) -> Option<nodes::Model> {
    builder_nodes_for(nodes, platform).into_iter().next()
}

/// Every active build-only node whose architecture is buildable and, when
/// `platform` is given, matches it, lowest id first.
fn builder_nodes_for(nodes: Vec<nodes::Model>, platform: Option<&str>) -> Vec<nodes::Model> {
    let mut builders: Vec<nodes::Model> = nodes
        .into_iter()
        .filter(|node| {
            is_build_only_node(node)
                && !is_edge_node(node)
                && node.id != CONTROL_PLANE_NODE_ID
                && node.architecture.as_deref().is_some_and(|node_platform| {
                    temps_deployer::platform::is_buildable_platform(node_platform)
                        && platform.is_none_or(|platform| {
                            temps_deployer::platform::platforms_match(node_platform, platform)
                        })
                })
        })
        .collect();
    builders.sort_by_key(|node| node.id);
    builders
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_entities::nodes;

    fn make_node(id: i32, name: &str) -> nodes::Model {
        nodes::Model {
            architecture: None,
            id,
            name: name.to_string(),
            token_hash: "hash".to_string(),
            token_encrypted: None,
            address: format!("https://10.100.0.{}:3100", id),
            private_address: format!("10.100.0.{}", id),
            public_endpoint: None,
            wg_public_key: None,
            role: "worker".to_string(),
            status: "active".to_string(),
            labels: serde_json::json!({}),
            capacity: serde_json::json!({}),
            last_heartbeat: Some(chrono::Utc::now()),
            edge_public_key: None,
            compute_cidr: None,
            underlay_address: None,
            mesh_wg_public_key: None,
            mesh_wg_endpoint: None,
            mesh_wg_address: None,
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn make_node_with_capacity(id: i32, name: &str, capacity: serde_json::Value) -> nodes::Model {
        let mut node = make_node(id, name);
        node.capacity = capacity;
        node
    }

    fn make_node_with_labels(id: i32, name: &str, labels: serde_json::Value) -> nodes::Model {
        let mut node = make_node(id, name);
        node.labels = labels;
        node
    }

    #[test]
    fn plugin_builds_prefer_build_only_nodes_and_pass_over_dedicated_ones() {
        let labelled = |id: i32, role: &str| {
            make_node_with_labels(
                id,
                &format!("n{id}"),
                serde_json::json!({ NODE_ROLE_LABEL: role }),
            )
        };
        let ordered: Vec<i32> = plugin_build_candidates(vec![
            make_node(3, "worker-3"),
            labelled(4, DEDICATED_NODE_ROLE),
            make_node(2, "worker-2"),
            labelled(7, BUILDER_NODE_ROLE),
        ])
        .iter()
        .map(|node| node.id)
        .collect();
        assert_eq!(ordered, vec![7, 2, 3]);
    }

    fn make_node_with_arch(id: i32, name: &str, architecture: &str) -> nodes::Model {
        let mut node = make_node(id, name);
        node.architecture = Some(architecture.to_string());
        node
    }

    fn scheduler_with_nodes(nodes_list: Vec<nodes::Model>, local: &str) -> NodeScheduler {
        NodeScheduler::new(Arc::new(NodeService::new(Arc::new(mock_db_with_nodes(
            nodes_list,
        )))))
        .with_local_platform(local)
    }

    /// A connection whose single `list_active` query returns `nodes_list`.
    ///
    /// Separate from `scheduler_with_nodes` because the control-plane profile
    /// tests need a scheduler with **no** local platform declared — that is
    /// precisely the state a process with no Docker daemon is in, and
    /// `with_local_platform` would paper over it.
    fn mock_db_with_nodes(nodes_list: Vec<nodes::Model>) -> sea_orm::DatabaseConnection {
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![nodes_list])
            .into_connection()
    }

    // ── ADR 045: host Docker socket placement gate ───────────────────────

    mod docker_socket_placement_gate {
        use super::*;

        #[tokio::test]
        async fn worker_build_platforms_match_socket_gated_placement() {
            let mut arm = granting_node(1, "granted-arm", &["node-daemon"]);
            arm.architecture = Some("linux/arm64".into());
            let mut amd = granting_node(2, "ungranted-amd", &[]);
            amd.architecture = Some("linux/amd64".into());
            let active = vec![arm.clone(), amd];
            let declared = DockerSocketGrant::parse(Some("node-daemon"));
            let discovery = scheduler_for_gate(active.clone(), vec![arm.clone()], declared.clone())
                .with_local_workloads_enabled(false);
            assert_eq!(
                discovery
                    .required_build_platforms_for_project(None, None, Some("node-daemon"))
                    .await
                    .unwrap(),
                vec!["linux/arm64"]
            );
            let scheduler =
                scheduler_for_gate(active, vec![arm], declared).with_local_workloads_enabled(false);
            let outcome = scheduler
                .schedule_placement(placement(1, Some("node-daemon")))
                .await
                .unwrap();
            assert_eq!(outcome.assignments[0].node_id(), Some(1));
        }

        #[tokio::test]
        async fn worker_build_platforms_do_not_let_advertisements_create_a_gate() {
            let mut arm = granting_node(1, "advertising-arm", &["app"]);
            arm.architecture = Some("linux/arm64".into());
            let mut amd = granting_node(2, "ordinary-amd", &[]);
            amd.architecture = Some("linux/amd64".into());
            let scheduler =
                scheduler_for_gate(vec![arm, amd], vec![], DockerSocketGrant::default())
                    .with_local_workloads_enabled(false);
            assert_eq!(
                scheduler
                    .required_build_platforms_for_project(None, None, Some("app"))
                    .await
                    .unwrap(),
                vec!["linux/amd64", "linux/arm64"]
            );
        }

        #[tokio::test]
        async fn worker_build_platforms_intersect_socket_grants_and_explicit_targets() {
            let mut arm = granting_node(1, "granted-arm", &["node-daemon"]);
            arm.architecture = Some("linux/arm64".into());
            let mut amd = granting_node(2, "ungranted-amd", &[]);
            amd.architecture = Some("linux/amd64".into());
            let scheduler = scheduler_for_gate(
                vec![arm.clone(), amd],
                vec![arm],
                DockerSocketGrant::parse(Some("node-daemon")),
            )
            .with_local_workloads_enabled(false);
            assert!(scheduler
                .required_build_platforms_for_project(None, Some(&[2]), Some("node-daemon"))
                .await
                .unwrap()
                .is_empty());
        }

        fn granting_node(id: i32, name: &str, slugs: &[&str]) -> nodes::Model {
            make_node_with_capacity(
                id,
                name,
                serde_json::json!({ "docker_socket_projects": slugs }),
            )
        }

        /// `schedule_placement` queries `list_active` first, then `list_all`
        /// for the gate, so the mock must answer both in that order. A
        /// placement whose project is not declared never runs the second
        /// query; the extra result set is simply unused.
        fn scheduler_for_gate(
            active: Vec<nodes::Model>,
            all: Vec<nodes::Model>,
            declared: DockerSocketGrant,
        ) -> NodeScheduler {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![active, all])
                .into_connection();
            NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
                .with_local_platform("linux/amd64")
                .with_docker_socket_grant(declared)
        }

        fn placement<'a>(
            replica_count: u32,
            project_slug: Option<&'a str>,
        ) -> ReplicaPlacementRequest<'a> {
            ReplicaPlacementRequest {
                replica_count,
                labels: None,
                target_node_ids: None,
                anti_affinity: false,
                exclude_node_ids: &[],
                image_platforms: &[],
                project_slug,
                exclude_control_plane: false,
            }
        }

        // ── The rule itself, pure ────────────────────────────────────────

        /// The finding this rule exists for: a worker that advertises a slug
        /// the control plane never declared must not become the only eligible
        /// placement for it — nor, once drained, deny it. Checked as an async
        /// test against `resolve_docker_socket_gate`, since the declared-vs-not
        /// decision (unlike node-matching, now done in SQL — see
        /// `NodeService::granting_node_ids_and_names`) still lives in pure
        /// Rust ahead of any query. Queuing zero query results proves it: if
        /// the gate resolver queried the database for an undeclared project,
        /// this test would panic on an empty result queue instead of
        /// returning `Ok(None)`.
        #[tokio::test]
        async fn an_advertisement_never_creates_a_gate() {
            let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
            let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
                .with_docker_socket_grant(DockerSocketGrant::default());
            let gate = scheduler
                .resolve_docker_socket_gate("node-daemon")
                .await
                .expect("an undeclared project never queries the node table");
            assert!(gate.is_none());
        }

        /// `docker_socket_gate` only assembles the struct from nodes already
        /// established to grant the slug — the exact-match filtering itself
        /// is now a SQL predicate (`NodeService::granting_node_ids_and_names`),
        /// so this is exercised with an already-filtered `(id, name)` list,
        /// as if that query had already run.
        #[test]
        fn assembles_the_gate_from_the_nodes_already_known_to_grant_it() {
            let gate = docker_socket_gate("node-daemon", &[(1, "node-daemon-host".to_string())])
                .expect("a declared project always produces a gate");

            assert_eq!(gate.project_slug, "node-daemon");
            assert!(gate.granting_node_ids.contains(&1));
            assert_eq!(gate.granting_node_names, vec!["node-daemon-host"]);
        }

        #[test]
        fn a_declared_project_nobody_advertises_still_gates() {
            // The gate exists, with an empty node set: placement then falls to
            // the control plane (if it runs workloads) or fails — never to an
            // arbitrary node.
            let gate = docker_socket_gate("node-daemon", &[])
                .expect("the declaration alone creates the gate");
            assert!(gate.granting_node_ids.is_empty());
        }

        // ── End to end through placement ─────────────────────────────────

        #[tokio::test]
        async fn an_undeclared_project_is_scheduled_normally() {
            // The state of every install that never set the variable on the
            // control plane: the gate must not narrow the pool at all, even
            // though a node advertises the slug.
            let nodes = vec![
                granting_node(1, "advertising", &["node-daemon"]),
                make_node(2, "worker-2"),
            ];
            let scheduler = scheduler_for_gate(
                nodes.clone(),
                nodes,
                DockerSocketGrant::parse(Some("some-other-project")),
            );

            let outcome = scheduler
                .schedule_placement(placement(2, Some("node-daemon")))
                .await
                .expect("ungated placement succeeds");

            assert_eq!(outcome.assignments.len(), 2);
            assert!(
                !outcome.docker_socket_required,
                "an advertisement must not make the socket required"
            );
            assert!(
                outcome.exclusions.is_empty(),
                "no node should be excluded for a project the control plane never declared"
            );
        }

        #[tokio::test]
        async fn a_declared_project_excludes_nodes_that_do_not_advertise_it() {
            let granting = granting_node(1, "node-daemon-host", &["node-daemon"]);
            let plain = make_node(2, "worker-2");
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![
                    vec![granting.clone(), plain.clone()],
                    vec![granting, plain],
                ])
                .into_connection();
            // Local workloads off, so the only question is which *node* the
            // gate leaves in the pool.
            let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
                .with_docker_socket_grant(DockerSocketGrant::parse(Some("node-daemon")))
                .with_local_workloads_enabled(false);

            let outcome = scheduler
                .schedule_placement(placement(2, Some("node-daemon")))
                .await
                .expect("one granting node is enough");

            assert!(outcome.docker_socket_required);
            for assignment in &outcome.assignments {
                match assignment {
                    NodeAssignment::Remote { node_id, .. } => assert_eq!(*node_id, 1),
                    NodeAssignment::Local => {
                        panic!("this control plane runs no workloads")
                    }
                }
            }

            let excluded: Vec<&NodeExclusion> =
                outcome.exclusions.iter().filter(|e| e.excluded).collect();
            assert_eq!(excluded.len(), 1);
            assert_eq!(excluded[0].node_name, "worker-2");
            assert_eq!(
                excluded[0].reason,
                ExclusionReason::DockerSocketNotGranted {
                    project_slug: "node-daemon".to_string()
                }
            );
            // The deploy log renders this verbatim, so it must name the fix.
            let rendered = excluded[0].to_string();
            assert!(
                rendered.contains("TEMPS_DOCKER_SOCKET_PROJECTS=node-daemon"),
                "{rendered}"
            );
        }

        /// A replica shortfall caused by the socket gate must say so. The
        /// exclusion list is shared with the architecture filter, and the
        /// shortfall error used to be worded as if every entry in it were an
        /// image-architecture problem — sending the operator to rebuild an
        /// image that was never the issue.
        #[tokio::test]
        async fn a_shortfall_caused_by_the_socket_gate_names_the_socket_gate() {
            // Two active workers, only one of which grants the project; the
            // control plane declares it and can host one replica. Three
            // replicas with anti-affinity is therefore out of reach, and the
            // node that was dropped was dropped by the gate, not the image.
            let granting = granting_node(1, "node-daemon-host", &["node-daemon"]);
            let plain = make_node(2, "worker-2");
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![
                    vec![granting.clone(), plain.clone()],
                    vec![granting, plain],
                ])
                .into_connection();
            let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
                .with_local_platform("linux/amd64")
                .with_docker_socket_grant(DockerSocketGrant::parse(Some("node-daemon")));

            let error = scheduler
                .schedule_placement(ReplicaPlacementRequest {
                    replica_count: 3,
                    labels: None,
                    target_node_ids: None,
                    anti_affinity: true,
                    exclude_node_ids: &[],
                    image_platforms: &[],
                    project_slug: Some("node-daemon"),
                    exclude_control_plane: false,
                })
                .await
                .expect_err("three spread replicas cannot fit on two eligible hosts");

            match error {
                NodeError::InsufficientCompatibleNodes {
                    replicas,
                    available,
                    ref cause,
                    ref excluded,
                } => {
                    assert_eq!(replicas, 3);
                    assert_eq!(available, 2, "Local + the granting node");
                    assert!(excluded.contains("worker-2"), "got: {excluded}");
                    // The point of the test: no architecture blame for a
                    // socket-gate exclusion.
                    assert!(
                        cause.contains("host Docker access"),
                        "the cause must name the socket gate: {cause}"
                    );
                    assert!(
                        !cause.contains("architecture"),
                        "nothing here is an architecture problem: {cause}"
                    );
                    let rendered = error.to_string();
                    assert!(rendered.contains("ADR 045"), "{rendered}");
                }
                other => panic!("expected InsufficientCompatibleNodes, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn a_declared_project_nobody_grants_is_not_schedulable() {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![
                    vec![make_node(2, "worker-2")],
                    vec![make_node(2, "worker-2")],
                ])
                .into_connection();
            let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
                .with_docker_socket_grant(DockerSocketGrant::parse(Some("node-daemon")))
                .with_local_workloads_enabled(false);

            let error = scheduler
                .schedule_placement(placement(1, Some("node-daemon")))
                .await
                .expect_err("placement must be refused, not silently relocated");

            match error {
                NodeError::DockerSocketNotSchedulable {
                    ref project_slug, ..
                } => assert_eq!(project_slug, "node-daemon"),
                other => panic!("expected DockerSocketNotSchedulable, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn a_project_granted_only_on_an_inactive_node_fails_before_anything_is_built() {
            // The node grants it but is not in `list_active` — offline,
            // draining, or stale heartbeat.
            let offline = granting_node(7, "node-daemon-host", &["node-daemon"]);
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![
                    vec![make_node(2, "worker-2")],
                    vec![offline, make_node(2, "worker-2")],
                ])
                .into_connection();
            let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
                .with_docker_socket_grant(DockerSocketGrant::parse(Some("node-daemon")))
                .with_local_workloads_enabled(false);

            let error = scheduler
                .schedule_placement(placement(1, Some("node-daemon")))
                .await
                .expect_err("placement must be refused, not silently relocated");

            match error {
                NodeError::DockerSocketNotSchedulable {
                    ref project_slug,
                    ref reason,
                } => {
                    assert_eq!(project_slug, "node-daemon");
                    assert!(
                        reason.contains("node-daemon-host"),
                        "the operator must be told which host to bring back: {reason}"
                    );
                    // The deploy log renders the whole error: it must say both
                    // halves of the fix.
                    let rendered = error.to_string();
                    assert!(
                        rendered.contains("Declare it on the control plane"),
                        "{rendered}"
                    );
                }
                other => panic!("expected DockerSocketNotSchedulable, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn the_control_plane_is_eligible_when_its_own_environment_declares_it() {
            // No worker advertises it; the control plane's own grant does, and
            // it runs workloads, so `Local` is the placement.
            let scheduler = scheduler_for_gate(
                vec![make_node(2, "worker-2")],
                vec![make_node(2, "worker-2")],
                DockerSocketGrant::parse(Some("node-daemon")),
            );

            let outcome = scheduler
                .schedule_placement(placement(1, Some("node-daemon")))
                .await
                .expect("the control plane grants it, so Local is eligible");

            assert_eq!(outcome.assignments.len(), 1);
            assert!(matches!(outcome.assignments[0], NodeAssignment::Local));
            assert!(outcome.docker_socket_required);
        }

        #[tokio::test]
        async fn a_project_no_host_mentions_at_all_is_never_gated() {
            // Belt and braces on the rule that makes this safe to ship: if the
            // slug appears in nobody's grant, placement is exactly what it was
            // before ADR 045 and the socket is never mounted.
            let scheduler = scheduler_for_gate(
                vec![make_node(1, "worker-1")],
                vec![make_node(1, "worker-1")],
                DockerSocketGrant::default(),
            );

            let outcome = scheduler
                .schedule_placement(placement(1, Some("infra-agent")))
                .await
                .expect("ordinary placement");

            assert_eq!(outcome.assignments.len(), 1);
            assert!(outcome.exclusions.is_empty());
            assert!(!outcome.docker_socket_required);
        }

        #[tokio::test]
        async fn a_placement_with_no_project_slug_never_queries_the_gate() {
            // Callers that are not placing an application deployment keep the
            // historical behaviour — and must not pay for a second query.
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![make_node(1, "worker-1")]])
                .into_connection();
            let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
                .with_local_platform("linux/amd64")
                .with_docker_socket_grant(DockerSocketGrant::parse(Some("node-daemon")));

            let outcome = scheduler
                .schedule_placement(placement(1, None))
                .await
                .expect("placement without a slug succeeds on one query");

            assert_eq!(outcome.assignments.len(), 1);
            assert!(!outcome.docker_socket_required);
        }

        #[tokio::test]
        async fn an_undeclared_project_never_queries_the_node_table_for_the_gate() {
            // The gate's second query is skipped entirely when the control
            // plane does not declare the project — the common path must not
            // pay for a feature nobody turned on.
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![make_node(1, "worker-1")]])
                .into_connection();
            let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
                .with_local_platform("linux/amd64")
                .with_docker_socket_grant(DockerSocketGrant::default());

            let outcome = scheduler
                .schedule_placement(placement(1, Some("node-daemon")))
                .await
                .expect("placement succeeds on one query");

            assert_eq!(outcome.assignments.len(), 1);
        }
    }

    // ── Scheduling capability (onboarding surface) ───────────────────────

    #[test]
    fn capability_is_schedulable_when_local_workloads_are_allowed() {
        let capability = SchedulingCapability::evaluate(true, 0, &[]);
        assert!(capability.schedulable);
        assert_eq!(capability.active_worker_nodes, 0);
        assert!(capability.reason.is_none());
    }

    #[test]
    fn capability_is_schedulable_when_a_worker_has_joined() {
        let capability = SchedulingCapability::evaluate(false, 1, &[]);
        assert!(capability.schedulable);
        assert!(capability.reason.is_none());
    }

    #[test]
    fn capability_explains_itself_when_nothing_can_run() {
        let capability = SchedulingCapability::evaluate(false, 0, &[]);
        assert!(!capability.schedulable);
        // The client renders this verbatim; an empty reason would leave a
        // self-hosted operator with a dead console and no explanation.
        assert_eq!(
            capability.reason.as_deref(),
            Some(SchedulingCapability::NO_TARGET_REASON)
        );
    }

    #[tokio::test]
    async fn capability_counts_active_workers_and_ignores_the_control_plane() {
        let mut control_plane = make_node(CONTROL_PLANE_NODE_ID, "control-plane");
        control_plane.role = "control-plane".to_string();

        let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(
            mock_db_with_nodes(vec![control_plane, make_node(1, "worker-1")]),
        ))))
        .with_local_workloads_enabled(false);

        let capability = scheduler
            .scheduling_capability()
            .await
            .expect("mock query succeeds");

        assert_eq!(capability.active_worker_nodes, 1);
        assert!(capability.schedulable);
        assert!(!capability.local_workloads);
    }

    #[tokio::test]
    async fn capability_reports_a_control_plane_with_no_workers_as_unschedulable() {
        let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(
            mock_db_with_nodes(vec![]),
        ))))
        .with_local_workloads_enabled(false);

        let capability = scheduler
            .scheduling_capability()
            .await
            .expect("mock query succeeds");

        assert_eq!(capability.active_worker_nodes, 0);
        assert!(!capability.schedulable);
        assert_eq!(
            capability.reason.as_deref(),
            Some(SchedulingCapability::NO_TARGET_REASON)
        );
    }

    // ── Architecture-aware scheduling ────────────────────────────────────

    /// The core regression this work fixes: an arm64 worker must not receive
    /// an amd64-only image. Before, it did — and the container died with
    /// `exec format error`.
    #[tokio::test]
    async fn test_arm_node_excluded_when_image_is_amd64_only() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-arm", "linux/arm64")],
            "linux/amd64",
        );

        let assignments = scheduler
            .schedule_replicas_excluding(3, None, None, false, &[], &["linux/amd64".to_string()])
            .await
            .unwrap()
            .assignments;

        assert_eq!(assignments.len(), 3);
        assert!(
            assignments.iter().all(|a| a.is_local()),
            "every replica must stay on the amd64 control plane: {:?}",
            assignments
        );
    }

    /// The mirror case: an arm64-only image must not land on the amd64
    /// control plane, even though `Local` is normally always in the pool.
    #[tokio::test]
    async fn test_local_excluded_when_image_is_arm64_only() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-arm", "linux/arm64")],
            "linux/amd64",
        );

        let assignments = scheduler
            .schedule_replicas_excluding(2, None, None, false, &[], &["linux/arm64".to_string()])
            .await
            .unwrap()
            .assignments;

        assert_eq!(assignments.len(), 2);
        assert!(
            assignments.iter().all(|a| !a.is_local()),
            "arm64 image must go to the arm64 worker, not the amd64 CP: {:?}",
            assignments
        );
        for assignment in &assignments {
            assert_eq!(assignment.platform(), Some("linux/arm64"));
        }
    }

    /// Nowhere to run it: fail loudly instead of silently falling back to
    /// Local, which is what the old code path would have done.
    #[tokio::test]
    async fn test_no_compatible_node_is_an_error_not_a_local_fallback() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-amd", "linux/amd64")],
            "linux/amd64",
        );

        let result = scheduler
            .schedule_replicas_excluding(1, None, None, false, &[], &["linux/arm64".to_string()])
            .await;

        match result {
            Err(NodeError::NoCompatibleNode {
                image_platforms,
                local_platform,
            }) => {
                assert_eq!(image_platforms, "linux/arm64");
                assert_eq!(local_platform, "linux/amd64");
            }
            other => panic!(
                "expected NoCompatibleNode, got {:?}",
                other.map(|o| o.assignments.len())
            ),
        }
    }

    // ── Local workloads disabled (control-plane serve profile) ───────────

    fn control_plane_scheduler(nodes_list: Vec<nodes::Model>) -> NodeScheduler {
        scheduler_with_nodes(nodes_list, "linux/amd64").with_local_workloads_enabled(false)
    }

    /// With no worker nodes at all, the historical behaviour is "everything is
    /// Local". A control plane that cannot run containers must not pretend it
    /// can: a `Local` assignment here produces a deployment marked successful
    /// whose container never exists.
    #[tokio::test]
    async fn no_local_fallback_when_local_workloads_are_disabled() {
        let scheduler = control_plane_scheduler(vec![]);

        let result = scheduler
            .schedule_replicas_excluding(2, None, None, false, &[], &[])
            .await;

        match result {
            Err(NodeError::LocalWorkloadsDisabled { requested_replicas }) => {
                assert_eq!(requested_replicas, 2);
            }
            other => panic!(
                "expected LocalWorkloadsDisabled, got {:?}",
                other.map(|o| o.assignments)
            ),
        }
    }

    /// The error names the remedy an operator can act on.
    #[tokio::test]
    async fn local_workloads_disabled_error_points_at_temps_join() {
        let scheduler = control_plane_scheduler(vec![]);

        let message = scheduler
            .schedule_replicas_excluding(1, None, None, false, &[], &[])
            .await
            .expect_err("no node can take this deployment")
            .to_string();

        assert!(message.contains("temps join"), "{message}");
        assert!(message.contains("control-plane"), "{message}");
    }

    /// Disabling local workloads must not disable scheduling: remote workers
    /// are the entire point of this profile.
    #[tokio::test]
    async fn remote_nodes_are_still_scheduled_when_local_is_disabled() {
        let scheduler = control_plane_scheduler(vec![
            make_node_with_arch(1, "worker-a", "linux/amd64"),
            make_node_with_arch(2, "worker-b", "linux/amd64"),
        ]);

        let assignments = scheduler
            .schedule_replicas_excluding(2, None, None, true, &[], &["linux/amd64".to_string()])
            .await
            .expect("two compatible workers can take two replicas")
            .assignments;

        assert_eq!(assignments.len(), 2);
        assert!(
            assignments.iter().all(|a| !a.is_local()),
            "no replica may be placed locally: {assignments:?}"
        );
    }

    /// Explicitly targeting the control plane (synthetic node ID 0) gets the
    /// specific error rather than a generic "no node matched your constraints".
    #[tokio::test]
    async fn explicit_control_plane_target_is_refused_with_the_specific_error() {
        let scheduler =
            control_plane_scheduler(vec![make_node_with_arch(1, "worker-a", "linux/amd64")]);

        let result = scheduler
            .schedule_replicas_excluding(1, None, Some(&[0]), false, &[], &[])
            .await;

        assert!(
            matches!(result, Err(NodeError::LocalWorkloadsDisabled { .. })),
            "expected LocalWorkloadsDisabled for an explicit control-plane target"
        );
    }

    /// A mixed target list — the control plane (synthetic ID 0) plus a real
    /// worker — is a legitimate request, and in this profile the control-plane
    /// half of it cannot be honoured. The behaviour change (it used to fall
    /// through to the worker) is deliberate and must stay pinned: silently
    /// dropping half an explicit placement request would put replicas
    /// somewhere the user did not ask for.
    #[tokio::test]
    async fn mixed_control_plane_and_worker_targets_are_refused() {
        let scheduler =
            control_plane_scheduler(vec![make_node_with_arch(5, "worker-e", "linux/amd64")]);

        let result = scheduler
            .schedule_replicas_excluding(2, None, Some(&[0, 5]), false, &[], &[])
            .await;

        match result {
            Err(NodeError::LocalWorkloadsDisabled { requested_replicas }) => {
                assert_eq!(requested_replicas, 2);
            }
            other => panic!(
                "a target list naming the control plane must be refused explicitly, got {:?}",
                other.map(|o| o.assignments)
            ),
        }
    }

    /// The same list in the `full` profile still schedules, so the refusal
    /// above is the profile talking and not a regression in target handling.
    #[tokio::test]
    async fn mixed_control_plane_and_worker_targets_still_work_in_the_full_profile() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(5, "worker-e", "linux/amd64")],
            "linux/amd64",
        );

        let assignments = scheduler
            .schedule_replicas_excluding(2, None, Some(&[0, 5]), false, &[], &[])
            .await
            .expect("control plane + worker is a valid target list in the full profile")
            .assignments;

        assert_eq!(assignments.len(), 2);
        assert!(
            assignments.iter().any(|a| a.is_local()),
            "the control plane was named explicitly: {assignments:?}"
        );
        assert!(
            assignments.iter().any(|a| !a.is_local()),
            "the worker was named explicitly: {assignments:?}"
        );
    }

    // ── required_build_platforms with local workloads disabled ───────────

    /// The regression this guards: with no local daemon the control plane has
    /// no discovered platform, so the old early-return produced an empty vec
    /// and the build silently ran for the builder's architecture — the one
    /// architecture no replica ever runs on.
    #[tokio::test]
    async fn build_platforms_come_from_target_nodes_when_local_is_disabled() {
        let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(
            mock_db_with_nodes(vec![make_node_with_arch(1, "worker-a", "linux/arm64")]),
        ))))
        .with_local_workloads_enabled(false);

        let platforms = scheduler
            .required_build_platforms(None, None)
            .await
            .expect("an active node reported an architecture");

        assert_eq!(
            platforms,
            vec!["linux/arm64".to_string()],
            "the build must target the node that will run the image"
        );
    }

    /// Several worker architectures, none of them local: every one is built
    /// for, and the control plane's own architecture is never prepended
    /// because no replica lands there.
    #[tokio::test]
    async fn build_platforms_cover_every_target_architecture_when_local_is_disabled() {
        let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(
            mock_db_with_nodes(vec![
                make_node_with_arch(1, "worker-a", "linux/arm64"),
                make_node_with_arch(2, "worker-b", "linux/amd64"),
            ]),
        ))))
        .with_local_workloads_enabled(false);

        let mut platforms = scheduler
            .required_build_platforms(None, None)
            .await
            .expect("both nodes reported an architecture");
        platforms.sort();

        assert_eq!(
            platforms,
            vec!["linux/amd64".to_string(), "linux/arm64".to_string()]
        );
    }

    /// No node has reported an architecture yet. Empty is the honest answer
    /// (there is nothing to derive from), and the caller falls back to a
    /// native build — but it must not be silent, so the code warns.
    #[tokio::test]
    async fn build_platforms_are_empty_when_no_node_reports_an_architecture() {
        let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(
            mock_db_with_nodes(vec![make_node(1, "worker-a")]),
        ))))
        .with_local_workloads_enabled(false);

        let platforms = scheduler
            .required_build_platforms(None, None)
            .await
            .expect("listing nodes succeeds even when none reported an architecture");

        assert!(platforms.is_empty(), "{platforms:?}");
    }

    /// The default is unchanged: an install with no workers still deploys
    /// locally, exactly as before this flag existed.
    #[tokio::test]
    async fn local_workloads_are_enabled_by_default() {
        let scheduler = scheduler_with_nodes(vec![], "linux/amd64");
        assert!(scheduler.local_workloads_enabled());

        let assignments = scheduler
            .schedule_replicas_excluding(2, None, None, false, &[], &[])
            .await
            .expect("single-node installs keep deploying locally")
            .assignments;

        assert!(assignments.iter().all(|a| a.is_local()));
    }

    // ── Placement targets that are not active nodes (#1390) ──────────────

    /// `list_active` answers `active`; the follow-up `list_all`, which tells
    /// a removed target from an offline one, answers `all`.
    fn scheduler_with_active_and_all(
        active: Vec<nodes::Model>,
        all: Vec<nodes::Model>,
    ) -> NodeScheduler {
        NodeScheduler::new(Arc::new(NodeService::new(Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![active, all])
                .into_connection(),
        ))))
        .with_local_platform("linux/amd64")
    }

    /// The reported deploy: targets `[0, 1, 2]` after node 2 was removed and
    /// its machine rejoined as node 3. It used to stack two replicas on
    /// worker-1 despite anti-affinity and report success.
    #[tokio::test]
    async fn a_removed_target_node_fails_an_anti_affinity_placement_by_name() {
        let workers = vec![make_node(1, "worker-1"), make_node(3, "worker-2")];
        let scheduler = scheduler_with_active_and_all(workers.clone(), workers);

        let error = scheduler
            .schedule_replicas_excluding(3, None, Some(&[0, 1, 2]), true, &[], &[])
            .await
            .unwrap_err();

        match error {
            NodeError::InsufficientCompatibleNodes {
                replicas,
                available,
                ref cause,
                ref excluded,
            } => {
                assert_eq!(replicas, 3);
                assert_eq!(available, 2, "the control plane and worker-1");
                assert!(cause.contains("no longer exist"), "{cause}");
                assert!(excluded.contains("'node 2'"), "{excluded}");
                assert!(excluded.contains("does not exist"), "{excluded}");
            }
            other => panic!("expected InsufficientCompatibleNodes, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_removed_target_node_is_named_in_the_deploy_log_without_anti_affinity() {
        let workers = vec![make_node(1, "worker-1"), make_node(3, "worker-2")];
        let scheduler = scheduler_with_active_and_all(workers.clone(), workers);

        let outcome = scheduler
            .schedule_replicas_excluding(2, None, Some(&[0, 1, 2]), false, &[], &[])
            .await
            .expect("without anti-affinity the remaining targets take the replicas");

        assert_eq!(outcome.assignments.len(), 2);
        assert!(outcome
            .assignments
            .iter()
            .all(|a| a.is_local() || a.node_id() == Some(1)));
        assert_eq!(
            outcome
                .exclusions
                .iter()
                .map(|e| (e.node_id, e.reason.clone()))
                .collect::<Vec<_>>(),
            vec![(2, ExclusionReason::TargetNodeMissing)]
        );
    }

    /// An offline target is transient: the failover redeploy that moves its
    /// replicas must still run, so it is reported rather than fatal, and the
    /// stacking it causes is warned about.
    #[tokio::test]
    async fn an_offline_target_node_is_reported_and_the_stacking_warned_about() {
        let mut offline = make_node(2, "worker-2");
        offline.status = "offline".to_string();
        let scheduler = scheduler_with_active_and_all(
            vec![make_node(1, "worker-1")],
            vec![make_node(1, "worker-1"), offline],
        );

        let outcome = scheduler
            .schedule_replicas_excluding(3, None, Some(&[0, 1, 2]), true, &[], &[])
            .await
            .expect("an offline target does not fail the placement");

        assert_eq!(outcome.assignments.len(), 3);
        let excluded = &outcome.exclusions;
        assert_eq!(excluded.len(), 1, "{excluded:?}");
        assert_eq!(excluded[0].node_name, "worker-2");
        assert_eq!(
            excluded[0].reason,
            ExclusionReason::TargetNodeUnavailable {
                state: "offline".to_string()
            }
        );
        assert!(excluded[0].to_string().contains("is offline"));
        assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
        assert!(
            outcome.warnings[0].contains("3 replicas share 2 node(s)"),
            "{}",
            outcome.warnings[0]
        );
    }

    #[test]
    fn anti_affinity_warns_only_when_replicas_share_a_node() {
        let remote = |id: i32| NodeAssignment::Remote {
            node_id: id,
            node_name: format!("worker-{id}"),
            address: String::new(),
            private_address: String::new(),
            platform: None,
        };
        let spread = vec![NodeAssignment::Local, remote(1), remote(2)];
        assert!(anti_affinity_warnings(true, &spread).is_empty());
        let stacked = vec![NodeAssignment::Local, remote(1), remote(1)];
        assert_eq!(anti_affinity_warnings(true, &stacked).len(), 1);
        assert!(anti_affinity_warnings(false, &stacked).is_empty());
        assert!(anti_affinity_warnings(true, &[NodeAssignment::Local]).is_empty());
    }

    // ── Replica shortfall and exclusion reporting ────────────────────────

    /// Anti-affinity asks for one replica per node. When an architecture
    /// exclusion is what makes that impossible, fail with the number to set
    /// instead of silently stacking two replicas on one node and reporting
    /// "3 replicas deployed" — which is the opposite of what was asked for.
    #[tokio::test]
    async fn test_anti_affinity_shortfall_from_exclusion_is_an_error() {
        // Local (amd64) + worker-amd can take 2 replicas; worker-arm is
        // dropped because the image is amd64-only. 3 were requested.
        let scheduler = scheduler_with_nodes(
            vec![
                make_node_with_arch(1, "worker-amd", "linux/amd64"),
                make_node_with_arch(2, "worker-arm", "linux/arm64"),
            ],
            "linux/amd64",
        );

        let err = scheduler
            .schedule_replicas_excluding(3, None, None, true, &[], &["linux/amd64".to_string()])
            .await
            .unwrap_err();

        match err {
            NodeError::InsufficientCompatibleNodes {
                replicas,
                available,
                ref cause,
                ref excluded,
            } => {
                assert_eq!(replicas, 3);
                assert_eq!(available, 2, "Local + worker-amd");
                // The message has to name the node and both platforms, or the
                // operator can't tell why their replica count is unreachable.
                assert!(excluded.contains("worker-arm"), "got: {excluded}");
                assert!(excluded.contains("linux/arm64"), "got: {excluded}");
                // …and it must blame the architecture, since that is what
                // actually happened here.
                assert!(cause.contains("architecture"), "got: {cause}");
            }
            other => panic!("expected InsufficientCompatibleNodes, got {other:?}"),
        }
    }

    /// The case that escaped the first implementation and was caught on a real
    /// mixed cluster: when the filter removes *every* remote node, the
    /// "no eligible nodes, fall back to Local" path returned `replica_count`
    /// Local assignments before the shortfall check was ever reached. Three
    /// replicas silently stacked on the control plane and the deploy reported
    /// success.
    #[tokio::test]
    async fn test_shortfall_errors_when_every_remote_node_is_excluded() {
        // The only worker is arm64; the image is amd64-only. After filtering,
        // `eligible_nodes` is empty and Local is the sole compatible slot.
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-arm", "linux/arm64")],
            "linux/amd64",
        );

        let err = scheduler
            .schedule_replicas_excluding(3, None, None, true, &[], &["linux/amd64".to_string()])
            .await
            .unwrap_err();

        match err {
            NodeError::InsufficientCompatibleNodes {
                replicas,
                available,
                ref excluded,
                ..
            } => {
                assert_eq!(replicas, 3);
                assert_eq!(available, 1, "only the control plane can run it");
                assert!(excluded.contains("worker-arm"), "got: {excluded}");
            }
            other => panic!("expected InsufficientCompatibleNodes, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_target_node_excluded_by_architecture_does_not_fallback_to_local() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-arm", "linux/arm64")],
            "linux/amd64",
        );

        let err = scheduler
            .schedule_replicas_excluding(
                1,
                None,
                Some(&[1]),
                false,
                &[],
                &["linux/amd64".to_string()],
            )
            .await
            .unwrap_err();

        match err {
            NodeError::PlacementConstraintsUnsatisfied { ref excluded } => {
                assert!(excluded.contains("worker-arm"), "got: {excluded}");
                assert!(excluded.contains("linux/arm64"), "got: {excluded}");
                assert!(excluded.contains("linux/amd64"), "got: {excluded}");
            }
            other => panic!("expected PlacementConstraintsUnsatisfied, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_target_label_excluded_by_architecture_does_not_fallback_to_local() {
        let mut arm = make_node_with_arch(1, "worker-arm", "linux/arm64");
        arm.labels = serde_json::json!({"tier": "isolated"});
        let scheduler = scheduler_with_nodes(vec![arm], "linux/amd64");
        let selector = serde_json::json!({"tier": "isolated"});

        let err = scheduler
            .schedule_replicas_excluding(
                1,
                Some(&selector),
                None,
                false,
                &[],
                &["linux/amd64".to_string()],
            )
            .await
            .unwrap_err();

        assert!(matches!(
            err,
            NodeError::PlacementConstraintsUnsatisfied { .. }
        ));
    }

    /// An empty `target_nodes` list names no node, so it constrains nothing —
    /// the same reading an empty `target_labels` object already gets. Treating
    /// it as "pin to nothing" made the environment unschedulable and reported a
    /// placement failure listing no nodes.
    #[tokio::test]
    async fn test_empty_target_nodes_is_not_a_placement_constraint() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-amd", "linux/amd64")],
            "linux/amd64",
        );

        let assignments = scheduler
            .schedule_replicas_excluding(
                1,
                None,
                Some(&[]),
                false,
                &[],
                &["linux/amd64".to_string()],
            )
            .await
            .expect("an empty pin must schedule like an absent one, not fail");

        assert_eq!(assignments.assignments.len(), 1);
    }

    /// The drain deadlock: an environment is unpinned (empty list) so its
    /// workload can move, then the only worker goes `draining` and drops out of
    /// the active pool. The redeploy must land on the control plane. Failing
    /// here leaves the old container on the node forever, so `drain_complete`
    /// never arrives and the node can never be removed.
    #[tokio::test]
    async fn test_empty_target_nodes_falls_back_to_local_when_pool_is_empty() {
        let scheduler = scheduler_with_nodes(vec![], "linux/amd64");

        let assignments = scheduler
            .schedule_replicas_excluding(
                1,
                None,
                Some(&[]),
                false,
                &[],
                &["linux/amd64".to_string()],
            )
            .await
            .expect("unpinned workload must be placeable on the control plane");

        assert_eq!(assignments.assignments.len(), 1);
        assert!(
            assignments.assignments.iter().all(NodeAssignment::is_local),
            "the control plane is the only place left to run it"
        );
    }

    /// The hardening itself is untouched: a list that actually names nodes is
    /// still enforced strictly, with no control-plane fallback.
    #[tokio::test]
    async fn test_non_empty_target_nodes_still_refuses_local_fallback() {
        let scheduler = scheduler_with_active_and_all(vec![], vec![]);

        let err = scheduler
            .schedule_replicas_excluding(
                1,
                None,
                Some(&[1]),
                false,
                &[],
                &["linux/amd64".to_string()],
            )
            .await
            .unwrap_err();

        assert!(matches!(
            err,
            NodeError::PlacementConstraintsUnsatisfied { .. }
        ));
    }

    /// The node API exposes the control plane as synthetic node ID 0. Selecting
    /// it in the environment placement UI must produce a Local assignment,
    /// even while worker nodes are registered in the cluster.
    #[tokio::test]
    async fn test_control_plane_target_id_schedules_locally() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-amd", "linux/amd64")],
            "linux/amd64",
        );

        let outcome = scheduler
            .schedule_replicas_excluding(
                2,
                None,
                Some(&[CONTROL_PLANE_NODE_ID]),
                false,
                &[],
                &["linux/amd64".to_string()],
            )
            .await
            .expect("explicitly selecting the control plane must be supported");

        assert_eq!(outcome.assignments.len(), 2);
        assert!(outcome.assignments.iter().all(NodeAssignment::is_local));
    }

    /// A mixed explicit selection may include both the synthetic control plane
    /// and persisted worker IDs. Both are valid scheduling slots.
    #[tokio::test]
    async fn test_control_plane_and_worker_targets_share_the_pool() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-amd", "linux/amd64")],
            "linux/amd64",
        );

        let outcome = scheduler
            .schedule_replicas_excluding(
                2,
                None,
                Some(&[CONTROL_PLANE_NODE_ID, 1]),
                false,
                &[],
                &["linux/amd64".to_string()],
            )
            .await
            .expect("both explicitly selected targets are eligible");

        assert_eq!(outcome.assignments.len(), 2);
        assert!(outcome.assignments.iter().any(NodeAssignment::is_local));
        assert!(outcome
            .assignments
            .iter()
            .any(|assignment| { matches!(assignment, NodeAssignment::Remote { node_id: 1, .. }) }));
    }

    /// A cluster that simply has fewer nodes than replicas keeps the
    /// long-standing wrap-around. Anti-affinity defaults to ON, so failing
    /// here would break every multi-replica deployment on a single-node
    /// install — the exact regression the exclusion gate exists to avoid.
    #[tokio::test]
    async fn test_anti_affinity_without_exclusions_still_wraps_around() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-amd", "linux/amd64")],
            "linux/amd64",
        );

        let outcome = scheduler
            .schedule_replicas_excluding(3, None, None, true, &[], &["linux/amd64".to_string()])
            .await
            .expect("nothing was excluded, so this must not fail");

        assert_eq!(outcome.assignments.len(), 3);
        assert!(outcome.exclusions.is_empty());
    }

    /// Stacking stays legal with anti-affinity off, even when an exclusion
    /// shrinks the pool — that's the documented default and what every
    /// single-node install relies on.
    #[tokio::test]
    async fn test_exclusion_shortfall_without_anti_affinity_still_stacks() {
        let scheduler = scheduler_with_nodes(
            vec![
                make_node_with_arch(1, "worker-amd", "linux/amd64"),
                make_node_with_arch(2, "worker-arm", "linux/arm64"),
            ],
            "linux/amd64",
        );

        let outcome = scheduler
            .schedule_replicas_excluding(3, None, None, false, &[], &["linux/amd64".to_string()])
            .await
            .expect("anti-affinity is off, so stacking is fine");

        assert_eq!(outcome.assignments.len(), 3);
    }

    /// The caller has to be able to say a node was passed over. These were
    /// `tracing` lines only, which the person running the deploy never sees —
    /// their node silently went unused with nothing to explain it.
    #[tokio::test]
    async fn test_excluded_nodes_are_reported_to_the_caller() {
        let scheduler = scheduler_with_nodes(
            vec![
                make_node_with_arch(1, "worker-amd", "linux/amd64"),
                make_node_with_arch(2, "worker-arm", "linux/arm64"),
            ],
            "linux/amd64",
        );

        let outcome = scheduler
            .schedule_replicas_excluding(1, None, None, false, &[], &["linux/amd64".to_string()])
            .await
            .unwrap();

        assert_eq!(outcome.exclusions.len(), 1);
        let excluded = &outcome.exclusions[0];
        assert_eq!(excluded.node_name, "worker-arm");
        assert!(excluded.excluded);

        // Rendered straight into the deploy log, so it must name the node and
        // both sides of the mismatch.
        let rendered = excluded.to_string();
        assert!(rendered.contains("worker-arm"), "got: {rendered}");
        assert!(rendered.contains("linux/arm64"), "got: {rendered}");
        assert!(rendered.contains("linux/amd64"), "got: {rendered}");
    }

    /// A node that never reported an architecture stays schedulable, but the
    /// caller is told — otherwise "kept but unverified" is indistinguishable
    /// from "verified compatible".
    #[tokio::test]
    async fn test_unverified_node_is_flagged_but_not_excluded() {
        let scheduler = scheduler_with_nodes(vec![make_node(1, "legacy-worker")], "linux/amd64");

        let outcome = scheduler
            .schedule_replicas_excluding(1, None, None, false, &[], &["linux/amd64".to_string()])
            .await
            .unwrap();

        assert_eq!(outcome.exclusions.len(), 1);
        assert!(
            !outcome.exclusions[0].excluded,
            "an unverified node must stay in the pool"
        );
        assert_eq!(
            outcome.exclusions[0].reason,
            ExclusionReason::UnverifiedArchitecture
        );
    }

    /// A node upgraded from a pre-multi-arch agent reports nothing. Excluding
    /// it would drain a cluster mid-upgrade, so it stays eligible.
    #[tokio::test]
    async fn test_node_with_unknown_architecture_stays_eligible() {
        let scheduler = scheduler_with_nodes(vec![make_node(1, "legacy-worker")], "linux/amd64");

        let assignments = scheduler
            .schedule_replicas_excluding(4, None, None, false, &[], &["linux/amd64".to_string()])
            .await
            .unwrap()
            .assignments;

        assert!(
            assignments.iter().any(|a| !a.is_local()),
            "unknown architecture must not be treated as incompatible: {:?}",
            assignments
        );
    }

    /// Equivalent spellings must compare equal — `docker info` says
    /// `aarch64` where an image manifest says `arm64`.
    #[tokio::test]
    async fn test_architecture_matching_is_spelling_insensitive() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-arm", "linux/aarch64")],
            "linux/x86_64",
        );

        let assignments = scheduler
            .schedule_replicas_excluding(2, None, None, false, &[], &["linux/arm64".to_string()])
            .await
            .unwrap()
            .assignments;

        assert!(assignments.iter().all(|a| !a.is_local()));
    }

    /// No platform constraint (empty slice) must behave exactly as before
    /// this feature existed.
    #[tokio::test]
    async fn test_empty_image_platforms_disables_filtering() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-arm", "linux/arm64")],
            "linux/amd64",
        );

        let assignments = scheduler
            .schedule_replicas_excluding(4, None, None, false, &[], &[])
            .await
            .unwrap()
            .assignments;

        assert_eq!(assignments.len(), 4);
        assert!(assignments.iter().any(|a| a.is_local()));
        assert!(assignments.iter().any(|a| !a.is_local()));
    }

    #[tokio::test]
    async fn test_assignment_carries_node_platform() {
        let scheduler = scheduler_with_nodes(
            vec![make_node_with_arch(1, "worker-arm", "linux/arm64")],
            "linux/arm64",
        );

        let assignments = scheduler
            .schedule_replicas(2, None, None, true)
            .await
            .unwrap();

        let remote = assignments
            .iter()
            .find(|a| !a.is_local())
            .expect("one replica should be remote");
        assert_eq!(remote.platform(), Some("linux/arm64"));
    }

    /// The control plane's platform must come from the daemon, read live and
    /// only once confirmed. `get_native_platform` falls back to this process's
    /// architecture, which differs from the daemon's on a cross-architecture
    /// `DOCKER_HOST` — and that value decides both the `Local` filter and
    /// which architecture owns the primary tag.
    #[tokio::test]
    async fn test_local_platform_uses_only_a_confirmed_daemon_platform() {
        use std::sync::Mutex;

        /// Stands in for `DockerRuntime`, whose platform starts out unknown
        /// (falling back to the binary's) and becomes the daemon's once
        /// discovery succeeds.
        struct LateDiscoveryBuilder {
            /// What `get_native_platform` answers — the compiled-in fallback
            /// until the daemon is reached.
            platform: Mutex<String>,
            /// What the daemon actually confirmed, if anything.
            discovered: Mutex<Option<String>>,
        }

        #[async_trait::async_trait]
        impl temps_deployer::ImageBuilder for LateDiscoveryBuilder {
            async fn build_image(
                &self,
                _request: temps_deployer::BuildRequest,
            ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
                unimplemented!("not used")
            }

            async fn build_image_with_callback(
                &self,
                _request: temps_deployer::BuildRequestWithCallback,
            ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
                unimplemented!("not used")
            }

            async fn import_image(
                &self,
                _image_path: std::path::PathBuf,
                _tag: &str,
            ) -> Result<String, temps_deployer::BuilderError> {
                unimplemented!("not used")
            }

            async fn save_image(
                &self,
                _image_name: &str,
                _output_path: &std::path::Path,
            ) -> Result<(), temps_deployer::BuilderError> {
                unimplemented!("not used")
            }

            async fn extract_from_image(
                &self,
                _image_name: &str,
                _source_path: &str,
                _destination_path: &std::path::Path,
            ) -> Result<(), temps_deployer::BuilderError> {
                unimplemented!("not used")
            }

            async fn list_images(&self) -> Result<Vec<String>, temps_deployer::BuilderError> {
                unimplemented!("not used")
            }

            async fn remove_image(
                &self,
                _image_name: &str,
            ) -> Result<(), temps_deployer::BuilderError> {
                unimplemented!("not used")
            }

            async fn inspect_image(
                &self,
                _image_name: &str,
            ) -> Result<temps_deployer::ImageInfo, temps_deployer::BuilderError> {
                unimplemented!("not used")
            }

            fn get_native_platform(&self) -> String {
                self.platform.lock().unwrap().clone()
            }

            fn discovered_platform(&self) -> Option<String> {
                self.discovered.lock().unwrap().clone()
            }
        }

        let builder = Arc::new(LateDiscoveryBuilder {
            // The binary is amd64; the daemon (via DOCKER_HOST) hasn't
            // answered yet.
            platform: Mutex::new("linux/amd64".to_string()),
            discovered: Mutex::new(None),
        });

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                vec![make_node_with_arch(1, "worker-arm", "linux/arm64")],
                vec![make_node_with_arch(1, "worker-arm", "linux/arm64")],
                vec![make_node_with_arch(1, "worker-arm", "linux/arm64")],
            ])
            .into_connection();
        let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
            .with_platform_source(builder.clone());

        // Undiscovered: no cross-build decided on a guess. Acting on the
        // binary's amd64 would hand the primary (unsuffixed) tag to the wrong
        // architecture, and `NodeAssignment::Local` — which carries no
        // platform — would then deploy exactly that tag.
        assert!(
            scheduler
                .required_build_platforms(None, None)
                .await
                .unwrap()
                .is_empty(),
            "an unconfirmed platform must not drive cross-builds"
        );

        // The daemon answers, and it is arm64 like the worker: homogeneous
        // cluster, nothing to cross-build.
        *builder.discovered.lock().unwrap() = Some("linux/arm64".to_string());
        assert!(scheduler
            .required_build_platforms(None, None)
            .await
            .unwrap()
            .is_empty());

        // Had it confirmed amd64, the arm64 worker would need its own image.
        *builder.discovered.lock().unwrap() = Some("linux/amd64".to_string());
        assert_eq!(
            scheduler
                .required_build_platforms(None, None)
                .await
                .unwrap(),
            vec!["linux/amd64", "linux/arm64"]
        );
    }

    // ── required_build_platforms ─────────────────────────────────────────

    /// Homogeneous cluster: no cross-build, no extra image, no behaviour
    /// change for the overwhelming majority of installs.
    #[tokio::test]
    async fn test_required_build_platforms_empty_for_homogeneous_cluster() {
        let scheduler = scheduler_with_nodes(
            vec![
                make_node_with_arch(1, "worker-a", "linux/amd64"),
                make_node_with_arch(2, "worker-b", "linux/x86_64"),
            ],
            "linux/amd64",
        );

        assert!(scheduler
            .required_build_platforms(None, None)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn test_required_build_platforms_lists_local_first() {
        let scheduler = scheduler_with_nodes(
            vec![
                make_node_with_arch(1, "worker-arm", "linux/arm64"),
                make_node_with_arch(2, "worker-amd", "linux/amd64"),
            ],
            "linux/amd64",
        );

        let platforms = scheduler
            .required_build_platforms(None, None)
            .await
            .unwrap();

        // Local first: it keeps the unsuffixed tag.
        assert_eq!(platforms, vec!["linux/amd64", "linux/arm64"]);
    }

    /// A node's reported architecture becomes a `docker build --platform`
    /// argument for every deployment it is eligible for. One node reporting
    /// something Docker can't build for must not fail all of those builds.
    #[tokio::test]
    async fn test_required_build_platforms_ignores_unbuildable_architectures() {
        let scheduler = scheduler_with_nodes(
            vec![
                make_node_with_arch(1, "weird", "linux/foo"),
                make_node_with_arch(2, "windows", "windows/amd64"),
            ],
            "linux/amd64",
        );

        assert!(
            scheduler
                .required_build_platforms(None, None)
                .await
                .unwrap()
                .is_empty(),
            "unbuildable platforms must not become build targets"
        );
    }

    /// The buildable ones still get through when mixed with junk.
    #[tokio::test]
    async fn test_required_build_platforms_keeps_valid_platforms_alongside_junk() {
        let scheduler = scheduler_with_nodes(
            vec![
                make_node_with_arch(1, "weird", "linux/foo"),
                make_node_with_arch(2, "worker-arm", "linux/arm64"),
            ],
            "linux/amd64",
        );

        assert_eq!(
            scheduler
                .required_build_platforms(None, None)
                .await
                .unwrap(),
            vec!["linux/amd64", "linux/arm64"]
        );
    }

    /// Each extra platform is a full emulated build on the control plane, so
    /// one deployment's fan-out has to be bounded no matter how many distinct
    /// architectures the fleet reports.
    #[tokio::test]
    async fn test_required_build_platforms_is_bounded() {
        let scheduler = scheduler_with_nodes(
            vec![
                make_node_with_arch(1, "a", "linux/arm64"),
                make_node_with_arch(2, "b", "linux/386"),
                make_node_with_arch(3, "c", "linux/ppc64le"),
                make_node_with_arch(4, "d", "linux/s390x"),
                make_node_with_arch(5, "e", "linux/riscv64"),
                make_node_with_arch(6, "f", "linux/arm/v7"),
            ],
            "linux/amd64",
        );

        let platforms = scheduler
            .required_build_platforms(None, None)
            .await
            .unwrap();
        assert!(
            platforms.len() <= 4,
            "cross-build fan-out must stay bounded, got {:?}",
            platforms
        );
        // The control plane's own platform is never dropped: it owns the
        // primary tag.
        assert_eq!(platforms.first().unwrap(), "linux/amd64");
    }

    #[tokio::test]
    async fn test_required_build_platforms_deduplicates() {
        let scheduler = scheduler_with_nodes(
            vec![
                make_node_with_arch(1, "arm-a", "linux/arm64"),
                make_node_with_arch(2, "arm-b", "linux/aarch64"),
            ],
            "linux/amd64",
        );

        let platforms = scheduler
            .required_build_platforms(None, None)
            .await
            .unwrap();
        assert_eq!(platforms, vec!["linux/amd64", "linux/arm64"]);
    }

    /// Don't pay for an emulated build targeting a node this deployment is
    /// not allowed to land on.
    #[tokio::test]
    async fn test_required_build_platforms_respects_target_nodes() {
        let scheduler = scheduler_with_nodes(
            vec![
                make_node_with_arch(1, "worker-arm", "linux/arm64"),
                make_node_with_arch(2, "worker-amd", "linux/amd64"),
            ],
            "linux/amd64",
        );

        let platforms = scheduler
            .required_build_platforms(None, Some(&[2]))
            .await
            .unwrap();
        assert!(platforms.is_empty());
    }

    #[tokio::test]
    async fn test_required_build_platforms_respects_labels() {
        let mut arm = make_node_with_arch(1, "worker-arm", "linux/arm64");
        arm.labels = serde_json::json!({"region": "eu"});
        let mut amd = make_node_with_arch(2, "worker-amd", "linux/amd64");
        amd.labels = serde_json::json!({"region": "us"});
        let scheduler = scheduler_with_nodes(vec![arm, amd], "linux/amd64");

        let selector = serde_json::json!({"region": "us"});
        let platforms = scheduler
            .required_build_platforms(Some(&selector), None)
            .await
            .unwrap();
        assert!(platforms.is_empty());
    }

    /// A node that never reported its architecture can't be built for —
    /// guessing would mean paying for an emulated build on a hunch.
    #[tokio::test]
    async fn test_required_build_platforms_ignores_unknown_architecture() {
        let scheduler = scheduler_with_nodes(vec![make_node(1, "legacy")], "linux/amd64");

        assert!(scheduler
            .required_build_platforms(None, None)
            .await
            .unwrap()
            .is_empty());
    }

    /// Without a declared control-plane platform we have no baseline to
    /// compare against, so we must not invent a cross-build.
    #[tokio::test]
    async fn test_required_build_platforms_empty_without_local_platform() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_node_with_arch(1, "arm", "linux/arm64")]])
            .into_connection();
        let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))));

        assert!(scheduler
            .required_build_platforms(None, None)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn test_schedule_no_nodes_returns_local() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let assignments = scheduler
            .schedule_replicas(3, None, None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 3);
        for a in &assignments {
            assert!(a.is_local());
        }
    }

    #[tokio::test]
    async fn test_schedule_round_robin_with_no_capacity_data() {
        // Nodes without capacity data → falls back to round-robin even with LeastLoaded
        let node_a = make_node(1, "worker-a");
        let node_b = make_node(2, "worker-b");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a, node_b]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let assignments = scheduler
            .schedule_replicas(6, None, None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 6);

        // Pool is [Local, worker-a, worker-b] → round-robin: Local, A, B, Local, A, B
        assert!(assignments[0].is_local(), "First replica should be Local");
        match &assignments[1] {
            NodeAssignment::Remote { node_id, .. } => assert_eq!(*node_id, 1),
            _ => panic!("Expected Remote assignment for worker-a"),
        }
        match &assignments[2] {
            NodeAssignment::Remote { node_id, .. } => assert_eq!(*node_id, 2),
            _ => panic!("Expected Remote assignment for worker-b"),
        }
        assert!(assignments[3].is_local(), "Fourth replica should be Local");
    }

    #[tokio::test]
    async fn test_schedule_explicit_round_robin() {
        let node_a = make_node(1, "worker-a");
        let node_b = make_node(2, "worker-b");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a, node_b]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler =
            NodeScheduler::new(node_service).with_strategy(SchedulingStrategy::RoundRobin);

        let assignments = scheduler
            .schedule_replicas(6, None, None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 6);
        assert!(assignments[0].is_local());
        assert_eq!(assignments[1].node_id(), Some(1));
        assert_eq!(assignments[2].node_id(), Some(2));
        assert!(assignments[3].is_local());
        assert_eq!(assignments[4].node_id(), Some(1));
        assert_eq!(assignments[5].node_id(), Some(2));
    }

    #[tokio::test]
    async fn test_schedule_two_replicas_one_worker_splits_local_and_remote() {
        let node_a = make_node(1, "worker-a");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let assignments = scheduler
            .schedule_replicas(2, None, None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 2);

        // No capacity data → round-robin fallback: Local, worker-a
        assert!(assignments[0].is_local(), "First replica should be Local");
        match &assignments[1] {
            NodeAssignment::Remote { node_id, .. } => assert_eq!(*node_id, 1),
            _ => panic!("Expected Remote assignment for worker-a"),
        }
    }

    #[tokio::test]
    async fn test_schedule_single() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let assignment = scheduler.schedule_single(None).await.unwrap();
        assert!(assignment.is_local());
    }

    #[tokio::test]
    async fn test_schedule_with_target_nodes_filters() {
        let node_a = make_node(1, "worker-a");
        let node_b = make_node(2, "worker-b");
        let node_c = make_node(3, "worker-c");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a, node_b, node_c]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let target_ids = vec![1, 3];
        let assignments = scheduler
            .schedule_replicas(6, None, Some(&target_ids), false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 6);

        for assignment in &assignments {
            match assignment {
                NodeAssignment::Remote { node_id, .. } => {
                    assert!(
                        *node_id == 1 || *node_id == 3,
                        "Expected node 1 or 3, got {}",
                        node_id
                    );
                }
                NodeAssignment::Local => {
                    panic!("explicit target IDs must never schedule on the control plane")
                }
            }
        }
    }

    #[tokio::test]
    async fn test_schedule_with_target_nodes_none_active_fails_closed() {
        let node_a = make_node(1, "worker-a");

        // `list_active`, then `list_all` to say why node 99 is not usable.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a.clone()], vec![node_a]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let target_ids = vec![99];
        let error = scheduler
            .schedule_replicas(2, None, Some(&target_ids), false)
            .await
            .expect_err("explicit node constraints must never fall back to local");
        assert!(matches!(
            error,
            NodeError::PlacementConstraintsUnsatisfied { .. }
        ));
    }

    #[test]
    fn test_node_assignment_accessors() {
        let local = NodeAssignment::Local;
        assert!(local.is_local());
        assert!(local.node_id().is_none());
        assert!(local.private_address().is_none());

        let remote = NodeAssignment::Remote {
            platform: None,
            node_id: 5,
            node_name: "worker-5".to_string(),
            address: "https://10.100.0.5:3100".to_string(),
            private_address: "10.100.0.5".to_string(),
        };
        assert!(!remote.is_local());
        assert_eq!(remote.node_id(), Some(5));
        assert_eq!(remote.private_address(), Some("10.100.0.5"));
    }

    // --- Load score unit tests ---

    #[test]
    fn test_compute_load_score_cpu_and_memory() {
        let capacity = serde_json::json!({
            "cpu_percent": 40.0,
            "memory_used_bytes": 500_000_000.0,
            "memory_total_bytes": 1_000_000_000.0,
        });
        let score = compute_load_score(&capacity).unwrap();
        // CPU: 40%, Memory: 50% → (40*0.6 + 50*0.4) / 100 = (24+20)/100 = 0.44
        assert!((score - 0.44).abs() < 0.01, "Expected ~0.44, got {}", score);
    }

    #[test]
    fn test_compute_load_score_cpu_only() {
        let capacity = serde_json::json!({"cpu_percent": 80.0});
        let score = compute_load_score(&capacity).unwrap();
        assert!((score - 0.80).abs() < 0.01);
    }

    #[test]
    fn test_compute_load_score_memory_only() {
        let capacity = serde_json::json!({
            "memory_used_bytes": 750_000_000.0,
            "memory_total_bytes": 1_000_000_000.0,
        });
        let score = compute_load_score(&capacity).unwrap();
        assert!((score - 0.75).abs() < 0.01);
    }

    #[test]
    fn test_compute_load_score_empty_capacity() {
        let capacity = serde_json::json!({});
        assert!(compute_load_score(&capacity).is_none());
    }

    #[test]
    fn test_compute_load_score_null_capacity() {
        let capacity = serde_json::Value::Null;
        assert!(compute_load_score(&capacity).is_none());
    }

    // --- Least-loaded scheduling tests ---

    /// An idle worker: a few percent of CPU and memory, `noise` apart.
    fn idle_worker(id: i32, noise: f64) -> nodes::Model {
        make_node_with_capacity(
            id,
            &format!("worker-{id}"),
            serde_json::json!({
                "cpu_percent": 2.0 + noise,
                "memory_used_bytes": 100_000_000.0,
                "memory_total_bytes": 4_000_000_000.0,
            }),
        )
    }

    /// A scheduler over `workers` (no control plane in the pool) whose
    /// database reports `running` replicas per node id.
    fn scheduler_with_running(workers: Vec<nodes::Model>, running: &[(i32, i64)]) -> NodeScheduler {
        let rows: Vec<std::collections::BTreeMap<&str, sea_orm::Value>> = running
            .iter()
            .map(|(node_id, replicas)| {
                std::collections::BTreeMap::from([
                    ("node_id", sea_orm::Value::from(*node_id)),
                    ("replicas", sea_orm::Value::from(*replicas)),
                ])
            })
            .collect();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![workers])
            .append_query_results(vec![rows])
            .into_connection();
        NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
            .with_local_workloads_enabled(false)
    }

    /// Regression: six single-replica deployments, one after another, on
    /// three idle workers piled up on whichever read least loaded (the app
    /// just placed shows in no heartbeat yet). Each placement now sees the
    /// replicas earlier ones left, so they spread 2/2/2.
    #[tokio::test]
    async fn consecutive_single_replica_deployments_spread_over_idle_workers() {
        let mut running: std::collections::BTreeMap<i32, i64> =
            [(1, 0), (2, 0), (3, 0)].into_iter().collect();
        for _ in 0..6 {
            let scheduler = scheduler_with_running(
                vec![
                    idle_worker(1, 1.0),
                    idle_worker(2, 0.0),
                    idle_worker(3, 3.0),
                ],
                &running.iter().map(|(id, n)| (*id, *n)).collect::<Vec<_>>(),
            );
            let placed = scheduler
                .schedule_replicas(1, None, None, false)
                .await
                .unwrap();
            let node = placed[0].node_id().expect("placed on a worker");
            *running.get_mut(&node).unwrap() += 1;
        }
        assert_eq!(
            running.values().copied().collect::<Vec<_>>(),
            vec![2, 2, 2],
            "{running:?}"
        );
    }

    /// Two deployments placed before either one's container is registered
    /// read the same (zero) replica counts. The first placement must count
    /// for the second, or both land on the worker that reads least loaded.
    #[tokio::test]
    async fn overlapping_placements_do_not_pick_the_same_worker() {
        let workers = || vec![idle_worker(1, 1.0), idle_worker(2, 0.0)];
        let none_registered: Vec<std::collections::BTreeMap<&str, sea_orm::Value>> = Vec::new();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![workers()])
            .append_query_results(vec![none_registered.clone()])
            .append_query_results(vec![workers()])
            .append_query_results(vec![none_registered])
            .into_connection();
        // Placements share the process's node service, as every scheduler does.
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let first = NodeScheduler::new(node_service.clone()).with_local_workloads_enabled(false);
        let second = NodeScheduler::new(node_service).with_local_workloads_enabled(false);

        let a = first.schedule_replicas(1, None, None, false).await.unwrap();
        first.record_placed(&a);
        let b = second
            .schedule_replicas(1, None, None, false)
            .await
            .unwrap();
        assert_eq!(a[0].node_id(), Some(2), "the first goes to the lowest load");
        assert_eq!(
            b[0].node_id(),
            Some(1),
            "the second sees the first placement although no container row exists yet"
        );
    }

    #[test]
    fn recent_placements_expire_and_stay_bounded() {
        use crate::services::node_service::{RecentPlacements, PLACEMENT_RESERVATION_TTL};
        let placements = RecentPlacements::default();
        let start = std::time::Instant::now();
        placements.record([1, 1, 2], start);
        assert_eq!(placements.counts(start).get(&1), Some(&2));
        assert_eq!(placements.counts(start).get(&2), Some(&1));
        assert!(placements
            .counts(start + PLACEMENT_RESERVATION_TTL)
            .is_empty());
    }

    /// Regression: a worker that has just joined has sent no capacity report
    /// yet; it scored a neutral 0.5 and lost every placement to idle
    /// workers. It now ranks with the least-loaded worker, and runs nothing.
    #[tokio::test]
    async fn a_worker_without_a_capacity_report_yet_takes_new_replicas() {
        let scheduler = scheduler_with_running(
            vec![
                idle_worker(1, 0.0),
                idle_worker(2, 1.0),
                make_node(3, "worker-3"),
            ],
            &[(1, 1), (2, 1)],
        );
        let placed = scheduler
            .schedule_replicas(1, None, None, false)
            .await
            .unwrap();
        assert_eq!(placed[0].node_id(), Some(3));
    }

    /// Replica counts only break ties: a clearly busier worker still loses
    /// to an idle one that runs more replicas.
    #[tokio::test]
    async fn running_replicas_never_outweigh_a_real_load_difference() {
        let busy = make_node_with_capacity(
            1,
            "worker-1",
            serde_json::json!({
                "cpu_percent": 60.0,
                "memory_used_bytes": 2_000_000_000.0,
                "memory_total_bytes": 4_000_000_000.0,
            }),
        );
        let scheduler = scheduler_with_running(vec![busy, idle_worker(2, 0.0)], &[(2, 5)]);
        let placed = scheduler
            .schedule_replicas(1, None, None, false)
            .await
            .unwrap();
        assert_eq!(placed[0].node_id(), Some(2));
    }

    #[tokio::test]
    async fn test_least_loaded_prefers_idle_node() {
        // worker-a: 80% CPU, worker-b: 20% CPU → should prefer worker-b
        let node_a = make_node_with_capacity(
            1,
            "worker-a",
            serde_json::json!({"cpu_percent": 80.0, "memory_used_bytes": 800_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );
        let node_b = make_node_with_capacity(
            2,
            "worker-b",
            serde_json::json!({"cpu_percent": 20.0, "memory_used_bytes": 200_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a, node_b]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let assignments = scheduler
            .schedule_replicas(1, None, None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 1);
        // worker-b (id=2) has score ~0.20, Local has score 0.5 (no data),
        // worker-a has score ~0.80 → first pick should be worker-b
        assert_eq!(
            assignments[0].node_id(),
            Some(2),
            "Should pick the least loaded node (worker-b)"
        );
    }

    #[tokio::test]
    async fn test_least_loaded_spreads_replicas() {
        // Two nodes with similar load — replicas should spread across both
        let node_a = make_node_with_capacity(
            1,
            "worker-a",
            serde_json::json!({"cpu_percent": 30.0, "memory_used_bytes": 300_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );
        let node_b = make_node_with_capacity(
            2,
            "worker-b",
            serde_json::json!({"cpu_percent": 30.0, "memory_used_bytes": 300_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a, node_b]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let assignments = scheduler
            .schedule_replicas(3, None, None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 3);

        // Both workers have score ~0.30, Local has score 0.5
        // First two picks should be the two workers, third should be something else
        let remote_count = assignments.iter().filter(|a| !a.is_local()).count();
        let local_count = assignments.iter().filter(|a| a.is_local()).count();
        assert!(
            remote_count >= 2,
            "Should assign at least 2 replicas to workers"
        );
        assert!(local_count >= 1 || remote_count == 3, "Spread across pool");
    }

    #[tokio::test]
    async fn test_least_loaded_avoids_overloaded_node() {
        // One node at 95% → should avoid it
        let node_heavy = make_node_with_capacity(
            1,
            "worker-heavy",
            serde_json::json!({"cpu_percent": 95.0, "memory_used_bytes": 950_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );
        let node_light = make_node_with_capacity(
            2,
            "worker-light",
            serde_json::json!({"cpu_percent": 10.0, "memory_used_bytes": 100_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_heavy, node_light]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let assignments = scheduler
            .schedule_replicas(2, None, None, false)
            .await
            .unwrap();

        // First pick: worker-light (0.10), second pick: Local (0.5) or worker-light bumped
        // worker-heavy (0.95) should not be first or second pick
        assert_eq!(
            assignments[0].node_id(),
            Some(2),
            "First pick should be the light node"
        );
        assert_ne!(
            assignments[1].node_id(),
            Some(1),
            "Second pick should not be the heavy node"
        );
    }

    // --- Label matching unit tests ---

    #[test]
    fn test_label_match_single_key_exact() {
        let node_labels = serde_json::json!({"region": "us", "gpu": "true"});
        let selector = serde_json::json!({"region": "us"});
        assert!(node_matches_labels(&node_labels, &selector));
    }

    #[test]
    fn test_label_match_single_key_no_match() {
        let node_labels = serde_json::json!({"region": "eu"});
        let selector = serde_json::json!({"region": "us"});
        assert!(!node_matches_labels(&node_labels, &selector));
    }

    #[test]
    fn test_label_match_or_within_same_key() {
        let node_labels = serde_json::json!({"region": "asia"});
        let selector = serde_json::json!({"region": ["us", "asia"]});
        assert!(node_matches_labels(&node_labels, &selector));
    }

    #[test]
    fn test_label_match_or_within_same_key_no_match() {
        let node_labels = serde_json::json!({"region": "eu"});
        let selector = serde_json::json!({"region": ["us", "asia"]});
        assert!(!node_matches_labels(&node_labels, &selector));
    }

    #[test]
    fn test_label_match_and_across_keys() {
        let node_labels = serde_json::json!({"region": "us", "gpu": "true"});
        let selector = serde_json::json!({"region": "us", "gpu": "true"});
        assert!(node_matches_labels(&node_labels, &selector));
    }

    #[test]
    fn test_label_match_and_across_keys_partial_fail() {
        let node_labels = serde_json::json!({"region": "us", "gpu": "false"});
        let selector = serde_json::json!({"region": "us", "gpu": "true"});
        assert!(!node_matches_labels(&node_labels, &selector));
    }

    #[test]
    fn test_label_match_or_and_combined() {
        let selector = serde_json::json!({"region": ["us", "asia"], "gpu": "true"});

        let node1 = serde_json::json!({"region": "asia", "gpu": "true"});
        assert!(node_matches_labels(&node1, &selector));

        let node2 = serde_json::json!({"region": "us", "gpu": "true"});
        assert!(node_matches_labels(&node2, &selector));

        let node3 = serde_json::json!({"region": "eu", "gpu": "true"});
        assert!(!node_matches_labels(&node3, &selector));

        let node4 = serde_json::json!({"region": "us", "gpu": "false"});
        assert!(!node_matches_labels(&node4, &selector));
    }

    #[test]
    fn test_label_match_missing_key_on_node() {
        let node_labels = serde_json::json!({"region": "us"});
        let selector = serde_json::json!({"region": "us", "gpu": "true"});
        assert!(!node_matches_labels(&node_labels, &selector));
    }

    #[test]
    fn test_label_match_empty_selector_matches_all() {
        let node_labels = serde_json::json!({"region": "us"});
        let selector = serde_json::json!({});
        assert!(node_matches_labels(&node_labels, &selector));
    }

    #[test]
    fn test_label_match_empty_node_labels_no_match() {
        let node_labels = serde_json::json!({});
        let selector = serde_json::json!({"region": "us"});
        assert!(!node_matches_labels(&node_labels, &selector));
    }

    #[test]
    fn test_label_match_null_node_labels_empty_selector() {
        let node_labels = serde_json::Value::Null;
        let selector = serde_json::json!({});
        assert!(node_matches_labels(&node_labels, &selector));
    }

    #[tokio::test]
    async fn test_schedule_with_labels_filters_nodes() {
        let node_us = make_node_with_labels(1, "us-worker", serde_json::json!({"region": "us"}));
        let node_eu = make_node_with_labels(2, "eu-worker", serde_json::json!({"region": "eu"}));
        let node_asia =
            make_node_with_labels(3, "asia-worker", serde_json::json!({"region": "asia"}));

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_us, node_eu, node_asia]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let labels = serde_json::json!({"region": ["us", "asia"]});
        let assignments = scheduler
            .schedule_replicas(4, Some(&labels), None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 4);

        for assignment in &assignments {
            match assignment {
                NodeAssignment::Remote { node_id, .. } => assert!(
                    *node_id == 1 || *node_id == 3,
                    "Expected node 1 (us) or 3 (asia), got {}",
                    node_id
                ),
                NodeAssignment::Local => {
                    panic!("explicit labels must never schedule on the control plane")
                }
            }
        }
    }

    #[tokio::test]
    async fn test_schedule_with_labels_no_match_fails_closed() {
        let node_eu = make_node_with_labels(1, "eu-worker", serde_json::json!({"region": "eu"}));

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_eu]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let labels = serde_json::json!({"region": "us"});
        let error = scheduler
            .schedule_replicas(2, Some(&labels), None, false)
            .await
            .expect_err("label constraints must never fall back to local");
        assert!(matches!(
            error,
            NodeError::PlacementConstraintsUnsatisfied { .. }
        ));
    }

    #[tokio::test]
    async fn test_malformed_label_selector_fails_closed() {
        let node = make_node_with_labels(1, "worker", serde_json::json!({"region": "us"}));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node]])
            .into_connection();
        let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))));
        let malformed = serde_json::json!(["region", "us"]);

        let error = scheduler
            .schedule_replicas(1, Some(&malformed), None, false)
            .await
            .expect_err("a malformed selector must never become unconstrained");
        assert!(matches!(error, NodeError::Validation { .. }));
    }

    // --- Anti-affinity tests ---

    #[tokio::test]
    async fn test_anti_affinity_spreads_replicas_across_nodes() {
        // 3 nodes + local = 4 slots. 4 replicas should each land on a different slot.
        let node_a = make_node(1, "worker-a");
        let node_b = make_node(2, "worker-b");
        let node_c = make_node(3, "worker-c");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a, node_b, node_c]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler =
            NodeScheduler::new(node_service).with_strategy(SchedulingStrategy::RoundRobin);

        let assignments = scheduler
            .schedule_replicas(4, None, None, true)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 4);

        // With anti-affinity and 4 slots, each replica should be on a unique node
        let mut seen_node_ids: Vec<Option<i32>> = assignments.iter().map(|a| a.node_id()).collect();
        // Local has node_id() = None, remote has Some(id)
        seen_node_ids.sort();
        seen_node_ids.dedup();
        assert_eq!(
            seen_node_ids.len(),
            4,
            "All 4 replicas should be on different nodes, got {:?}",
            assignments.iter().map(|a| a.node_id()).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn test_anti_affinity_wraps_around_when_more_replicas_than_nodes() {
        // 2 nodes + local = 3 slots. 5 replicas: first 3 spread, then wraps.
        let node_a = make_node(1, "worker-a");
        let node_b = make_node(2, "worker-b");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a, node_b]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler =
            NodeScheduler::new(node_service).with_strategy(SchedulingStrategy::RoundRobin);

        let assignments = scheduler
            .schedule_replicas(5, None, None, true)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 5);

        // First 3 should be unique (Local, node-1, node-2)
        let first_three: Vec<Option<i32>> = assignments[..3].iter().map(|a| a.node_id()).collect();
        let mut unique = first_three.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            unique.len(),
            3,
            "First 3 replicas should each be on different nodes"
        );

        // All 3 slots should be used at least once
        let all_ids: Vec<Option<i32>> = assignments.iter().map(|a| a.node_id()).collect();
        assert!(all_ids.contains(&None), "Local should be used");
        assert!(all_ids.contains(&Some(1)), "Node 1 should be used");
        assert!(all_ids.contains(&Some(2)), "Node 2 should be used");
    }

    #[tokio::test]
    async fn test_anti_affinity_with_least_loaded_spreads() {
        // Two nodes with different load: anti-affinity should still spread across all.
        let node_light = make_node_with_capacity(
            1,
            "worker-light",
            serde_json::json!({"cpu_percent": 10.0, "memory_used_bytes": 100_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );
        let node_heavy = make_node_with_capacity(
            2,
            "worker-heavy",
            serde_json::json!({"cpu_percent": 80.0, "memory_used_bytes": 800_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_light, node_heavy]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service); // LeastLoaded default

        let assignments = scheduler
            .schedule_replicas(3, None, None, true)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 3);

        // With anti-affinity, all 3 slots should be used even though worker-heavy is loaded
        let ids: Vec<Option<i32>> = assignments.iter().map(|a| a.node_id()).collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            unique.len(),
            3,
            "Anti-affinity should spread across all 3 nodes, got {:?}",
            ids
        );
    }

    #[tokio::test]
    async fn test_anti_affinity_disabled_allows_stacking() {
        // Without anti-affinity, least-loaded can stack replicas on the same node
        let node_light = make_node_with_capacity(
            1,
            "worker-light",
            serde_json::json!({"cpu_percent": 5.0, "memory_used_bytes": 50_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );
        let node_heavy = make_node_with_capacity(
            2,
            "worker-heavy",
            serde_json::json!({"cpu_percent": 95.0, "memory_used_bytes": 950_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_light, node_heavy]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service); // LeastLoaded

        let assignments = scheduler
            .schedule_replicas(3, None, None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 3);

        // Without anti-affinity, all 3 may end up on worker-light (lightest node)
        // At minimum, first two should pick worker-light before bump pushes elsewhere
        assert_eq!(
            assignments[0].node_id(),
            Some(1),
            "First replica should go to lightest node"
        );
    }

    #[tokio::test]
    async fn test_anti_affinity_single_node_no_effect() {
        // Only 1 remote node + local = 2 slots. 4 replicas.
        let node = make_node(1, "worker-a");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler =
            NodeScheduler::new(node_service).with_strategy(SchedulingStrategy::RoundRobin);

        let assignments = scheduler
            .schedule_replicas(4, None, None, true)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 4);

        // Both slots should be used
        let local_count = assignments.iter().filter(|a| a.is_local()).count();
        let remote_count = assignments.iter().filter(|a| !a.is_local()).count();
        assert_eq!(local_count, 2, "Should have 2 local replicas");
        assert_eq!(remote_count, 2, "Should have 2 remote replicas");
    }

    #[tokio::test]
    async fn test_anti_affinity_no_nodes_returns_all_local() {
        // No remote nodes → all local regardless of anti-affinity
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let assignments = scheduler
            .schedule_replicas(3, None, None, true)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 3);
        for a in &assignments {
            assert!(a.is_local());
        }
    }

    // --- Resource hard limit tests ---

    #[tokio::test]
    async fn test_max_load_threshold_excludes_overloaded_node() {
        // worker-heavy at 95% should be excluded (default threshold 90%)
        let node_heavy = make_node_with_capacity(
            1,
            "worker-heavy",
            serde_json::json!({"cpu_percent": 95.0, "memory_used_bytes": 950_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );
        let node_light = make_node_with_capacity(
            2,
            "worker-light",
            serde_json::json!({"cpu_percent": 20.0, "memory_used_bytes": 200_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_heavy, node_light]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service); // default threshold 0.90

        let assignments = scheduler
            .schedule_replicas(3, None, None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 3);

        // worker-heavy (score ~0.95) should never be picked
        for a in &assignments {
            assert_ne!(
                a.node_id(),
                Some(1),
                "Overloaded node should be excluded from scheduling"
            );
        }
    }

    #[tokio::test]
    async fn test_max_load_threshold_all_overloaded_falls_back() {
        // Both nodes at >90% → should still schedule (best-effort fallback)
        let node_a = make_node_with_capacity(
            1,
            "worker-a",
            serde_json::json!({"cpu_percent": 92.0, "memory_used_bytes": 920_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );
        let node_b = make_node_with_capacity(
            2,
            "worker-b",
            serde_json::json!({"cpu_percent": 95.0, "memory_used_bytes": 950_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a, node_b]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let assignments = scheduler
            .schedule_replicas(2, None, None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 2);

        // All nodes exceed the threshold so the limit is relaxed (best-effort).
        // Pool is [Local(0.5), worker-a(~0.92), worker-b(~0.95)].
        // LeastLoaded picks Local first (0.5), bumps to 0.83. Next pick:
        // Local(0.83) < worker-a(0.92) < worker-b(0.95) → Local again.
        // Key assertion: scheduling still proceeds even when all nodes are
        // overloaded (the overloaded heavy node is not scheduled for 2 replicas).
        assert_ne!(
            assignments[0].node_id(),
            Some(2),
            "Should not pick the most overloaded node (worker-b)"
        );
        assert_ne!(
            assignments[1].node_id(),
            Some(2),
            "Should not pick the most overloaded node (worker-b)"
        );
    }

    #[tokio::test]
    async fn test_max_load_threshold_custom_value() {
        // Custom threshold at 50% — only the light node should pass
        let node_moderate = make_node_with_capacity(
            1,
            "worker-moderate",
            serde_json::json!({"cpu_percent": 60.0, "memory_used_bytes": 600_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );
        let node_light = make_node_with_capacity(
            2,
            "worker-light",
            serde_json::json!({"cpu_percent": 30.0, "memory_used_bytes": 300_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_moderate, node_light]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service).with_max_load_threshold(0.50);

        let assignments = scheduler
            .schedule_replicas(2, None, None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 2);

        // worker-moderate (score ~0.60) should be excluded with 50% threshold
        // Only Local (no data → eligible) and worker-light (~0.30) remain
        for a in &assignments {
            assert_ne!(
                a.node_id(),
                Some(1),
                "Moderate node should be excluded at 50% threshold"
            );
        }
    }

    #[tokio::test]
    async fn test_max_load_threshold_no_capacity_data_always_eligible() {
        // Nodes without capacity data should always be eligible
        let node_no_data = make_node(1, "worker-no-data"); // no capacity
        let node_heavy = make_node_with_capacity(
            2,
            "worker-heavy",
            serde_json::json!({"cpu_percent": 95.0, "memory_used_bytes": 950_000_000.0, "memory_total_bytes": 1_000_000_000.0}),
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_no_data, node_heavy]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler = NodeScheduler::new(node_service);

        let assignments = scheduler
            .schedule_replicas(2, None, None, false)
            .await
            .unwrap();
        assert_eq!(assignments.len(), 2);

        // worker-heavy should be excluded, but worker-no-data and Local should be eligible
        for a in &assignments {
            assert_ne!(
                a.node_id(),
                Some(2),
                "Heavy node should be excluded even when no-data node exists"
            );
        }
    }

    // --- Rolling update exclusion tests ---

    #[tokio::test]
    async fn test_exclude_nodes_during_rolling_update() {
        // 3 worker nodes. Node 1 and 2 have existing containers → should be excluded.
        let node_a = make_node(1, "worker-a");
        let node_b = make_node(2, "worker-b");
        let node_c = make_node(3, "worker-c");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a, node_b, node_c]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler =
            NodeScheduler::new(node_service).with_strategy(SchedulingStrategy::RoundRobin);

        let exclude = vec![1, 2]; // nodes with outgoing containers
        let assignments = scheduler
            .schedule_replicas_excluding(2, None, None, true, &exclude, &[])
            .await
            .unwrap()
            .assignments;
        assert_eq!(assignments.len(), 2);

        // Should only use Local and worker-c (node 3)
        for a in &assignments {
            assert!(
                a.is_local() || a.node_id() == Some(3),
                "Expected Local or node 3, got node {:?}",
                a.node_id()
            );
        }
    }

    #[tokio::test]
    async fn test_exclude_nodes_relaxed_when_all_excluded() {
        // 2 worker nodes, both excluded → should relax and still schedule
        let node_a = make_node(1, "worker-a");
        let node_b = make_node(2, "worker-b");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a, node_b]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler =
            NodeScheduler::new(node_service).with_strategy(SchedulingStrategy::RoundRobin);

        let exclude = vec![1, 2]; // exclude all remote nodes
        let assignments = scheduler
            .schedule_replicas_excluding(3, None, None, true, &exclude, &[])
            .await
            .unwrap()
            .assignments;
        assert_eq!(assignments.len(), 3);

        // Local is never excluded, so even with all remote excluded, we still
        // get Local. Since exclusion was relaxed, remote nodes also become available.
        assert!(!assignments.is_empty());
    }

    #[tokio::test]
    async fn test_exclude_nodes_ignored_without_anti_affinity() {
        // When anti-affinity is disabled, exclude_node_ids should have no effect
        let node_a = make_node(1, "worker-a");
        let node_b = make_node(2, "worker-b");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_a, node_b]])
            .into_connection();
        let node_service = Arc::new(NodeService::new(Arc::new(db)));
        let scheduler =
            NodeScheduler::new(node_service).with_strategy(SchedulingStrategy::RoundRobin);

        let exclude = vec![1, 2];
        let assignments = scheduler
            .schedule_replicas_excluding(6, None, None, false, &exclude, &[])
            .await
            .unwrap()
            .assignments;
        assert_eq!(assignments.len(), 6);

        // With anti-affinity disabled, excluded nodes should still be used
        let node_ids: Vec<Option<i32>> = assignments.iter().map(|a| a.node_id()).collect();
        assert!(
            node_ids.contains(&Some(1)) || node_ids.contains(&Some(2)),
            "Excluded nodes should still be used without anti-affinity"
        );
    }

    // ── Build-only nodes (worker-side image builds) ──────────────────────

    fn builder_node(id: i32, name: &str, architecture: &str) -> nodes::Model {
        let mut node = make_node_with_arch(id, name, architecture);
        node.labels = serde_json::json!({ NODE_ROLE_LABEL: BUILDER_NODE_ROLE });
        node
    }

    #[test]
    fn build_only_node_is_recognised_by_its_role_label() {
        assert!(is_build_only_node(&builder_node(1, "b", "linux/amd64")));
        assert!(!is_build_only_node(&make_node(2, "w")));
        let mut other_role = make_node(3, "x");
        other_role.labels = serde_json::json!({ NODE_ROLE_LABEL: "worker" });
        assert!(!is_build_only_node(&other_role));
    }

    #[tokio::test]
    async fn build_only_nodes_never_receive_replicas() {
        let scheduler = control_plane_scheduler(vec![
            builder_node(1, "builder", "linux/amd64"),
            make_node_with_arch(2, "worker", "linux/amd64"),
        ]);

        let outcome = scheduler
            .schedule_replicas_excluding(1, None, None, true, &[], &["linux/amd64".to_string()])
            .await
            .expect("the worker can take the replica");

        assert_eq!(outcome.assignments.len(), 1);
        assert_eq!(outcome.assignments[0].node_id(), Some(2));
        assert!(outcome
            .exclusions
            .iter()
            .any(|exclusion| exclusion.node_id == 1
                && exclusion.reason == ExclusionReason::BuildOnlyNode));
    }

    #[tokio::test]
    async fn explicitly_targeting_only_a_build_only_node_fails_placement() {
        let scheduler = control_plane_scheduler(vec![builder_node(1, "builder", "linux/amd64")]);

        let result = scheduler
            .schedule_replicas_excluding(1, None, Some(&[1]), true, &[], &[])
            .await;

        assert!(result.is_err(), "a build-only node must not host replicas");
    }

    // ── Edge nodes (temps.sh/role=edge, ADR-119 D1) ──────────────────────

    fn edge_node(id: i32, name: &str) -> nodes::Model {
        let mut node = make_node_with_arch(id, name, "linux/amd64");
        node.labels = serde_json::json!({ NODE_ROLE_LABEL: EDGE_NODE_ROLE, "region": "us-east" });
        node
    }

    /// A node the old `temps edge` command registered: the role is in the
    /// `nodes.role` column and its labels carry a plain `role`.
    fn legacy_edge_node(id: i32, name: &str) -> nodes::Model {
        let mut node = make_node_with_arch(id, name, "linux/amd64");
        node.role = "edge".to_string();
        node.labels = serde_json::json!({ "role": "edge" });
        node
    }

    #[test]
    fn edge_node_is_recognised_by_its_label_or_legacy_role() {
        assert!(is_edge_node(&edge_node(1, "e")));
        assert!(is_edge_node(&legacy_edge_node(2, "old")));
        assert!(!is_edge_node(&make_node(3, "w")));
        assert!(!is_edge_node(&builder_node(4, "b", "linux/amd64")));
        let mut lookalike = make_node(5, "x");
        lookalike.labels = serde_json::json!({ "role": "edge" });
        assert!(!is_edge_node(&lookalike));
    }

    #[tokio::test]
    async fn edge_nodes_never_receive_replicas() {
        for edge in [edge_node(1, "edge"), legacy_edge_node(1, "edge")] {
            let scheduler = control_plane_scheduler(vec![
                edge,
                make_node_with_arch(2, "worker", "linux/amd64"),
            ]);

            let outcome = scheduler
                .schedule_replicas_excluding(
                    3,
                    None,
                    None,
                    false,
                    &[],
                    &["linux/amd64".to_string()],
                )
                .await
                .expect("the worker can take every replica");

            assert_eq!(outcome.assignments.len(), 3);
            assert!(
                outcome
                    .assignments
                    .iter()
                    .all(|assignment| assignment.node_id() == Some(2)),
                "{:?}",
                outcome.assignments
            );
            assert!(outcome
                .exclusions
                .iter()
                .any(|exclusion| exclusion.node_id == 1
                    && exclusion.reason == ExclusionReason::EdgeNode));
        }
    }

    /// Unlike a dedicated node, naming an edge in `target_nodes` does not
    /// make it a placement target, and the error says why.
    #[tokio::test]
    async fn explicitly_targeting_only_an_edge_node_fails_placement() {
        let scheduler = control_plane_scheduler(vec![edge_node(1, "edge-far")]);

        let error = scheduler
            .schedule_replicas_excluding(1, None, Some(&[1]), true, &[], &[])
            .await
            .expect_err("an edge node must not host replicas");
        let message = error.to_string();
        assert!(message.contains("edge-far"), "{message}");
        assert!(message.contains("temps.sh/role=edge"), "{message}");
    }

    /// A cluster whose only worker is an edge cannot run anything, and the
    /// capability the console reads must say so rather than count the edge.
    #[tokio::test]
    async fn an_edge_does_not_count_as_a_worker_that_can_run_workloads() {
        let only_edge = control_plane_scheduler(vec![edge_node(1, "edge")])
            .scheduling_capability()
            .await
            .unwrap();
        let with_worker = control_plane_scheduler(vec![
            edge_node(1, "edge"),
            make_node_with_arch(2, "worker", "linux/amd64"),
        ])
        .scheduling_capability()
        .await
        .unwrap();
        assert_ne!(
            only_edge, with_worker,
            "an edge alone must not make the cluster schedulable"
        );
        assert_eq!(
            only_edge,
            control_plane_scheduler(vec![])
                .scheduling_capability()
                .await
                .unwrap()
        );
    }

    #[test]
    fn edges_are_never_build_or_plugin_build_nodes() {
        // An edge that also carries a stray builder architecture is still
        // not a builder: its role label says edge.
        assert!(pick_builder_node(vec![edge_node(1, "edge")], "linux/amd64").is_none());
        assert!(pick_builder_node_for(vec![legacy_edge_node(1, "edge")], None).is_none());
        let ordered: Vec<i32> = plugin_build_candidates(vec![
            edge_node(1, "edge"),
            legacy_edge_node(2, "edge-old"),
            make_node(3, "worker"),
        ])
        .into_iter()
        .map(|node| node.id)
        .collect();
        assert_eq!(ordered, vec![3]);
    }

    #[tokio::test]
    async fn an_edge_architecture_is_not_a_platform_to_build_for() {
        let mut arm_edge = edge_node(1, "edge-arm");
        arm_edge.architecture = Some("linux/arm64".to_string());
        let scheduler = scheduler_with_nodes(
            vec![arm_edge, make_node_with_arch(2, "worker", "linux/amd64")],
            "linux/amd64",
        );
        let platforms = scheduler
            .required_build_platforms(None, None)
            .await
            .unwrap();
        assert!(
            !platforms.iter().any(|platform| platform.contains("arm64")),
            "{platforms:?}"
        );
    }

    #[test]
    fn builder_pick_matches_platform_and_prefers_lowest_id() {
        let nodes_list = vec![
            builder_node(7, "builder-arm", "linux/arm64"),
            builder_node(5, "builder-amd-b", "linux/amd64"),
            builder_node(3, "builder-amd-a", "linux/amd64"),
            make_node_with_arch(2, "worker", "linux/amd64"),
        ];

        let picked = pick_builder_node(nodes_list.clone(), "linux/amd64").expect("amd64 builder");
        assert_eq!(picked.id, 3);
        let picked = pick_builder_node(nodes_list.clone(), "linux/arm64").expect("arm64 builder");
        assert_eq!(picked.id, 7);
        assert!(pick_builder_node(nodes_list, "linux/riscv64").is_none());
    }

    #[test]
    fn builder_pick_ignores_nodes_without_a_reported_architecture() {
        let mut unknown = builder_node(1, "builder", "linux/amd64");
        unknown.architecture = None;
        assert!(pick_builder_node(vec![unknown], "linux/amd64").is_none());
    }

    /// A static site may use a dedicated builder of any architecture; one
    /// that has not reported an architecture is still never chosen.
    #[test]
    fn any_architecture_builder_is_picked_for_platform_independent_builds() {
        let arm = builder_node(4, "builder-arm", "linux/arm64");
        let amd = builder_node(3, "builder-amd", "linux/amd64");
        let worker = make_node(1, "worker");
        let mut unknown = builder_node(2, "builder-unknown", "linux/amd64");
        unknown.architecture = None;

        let picked = pick_builder_node_for(vec![arm, amd, worker.clone(), unknown.clone()], None)
            .expect("a builder of either architecture qualifies");
        assert_eq!(picked.id, 3);
        assert!(pick_builder_node_for(vec![worker, unknown], None).is_none());
    }

    fn build_offload_placement(exclude_control_plane: bool) -> ReplicaPlacementRequest<'static> {
        ReplicaPlacementRequest {
            replica_count: 1,
            labels: None,
            target_node_ids: None,
            anti_affinity: true,
            exclude_node_ids: &[],
            image_platforms: &[],
            project_slug: None,
            exclude_control_plane,
        }
    }

    /// Without capacity data the control plane comes first in the pool, so
    /// an ordinary single-replica placement lands on it. That is right for a
    /// replica and wrong for a build being moved off the control plane.
    #[tokio::test]
    async fn build_offload_placement_never_picks_the_control_plane() {
        let ordinary = scheduler_with_nodes(vec![make_node(1, "worker-1")], "linux/amd64")
            .schedule_placement(build_offload_placement(false))
            .await
            .unwrap();
        assert!(ordinary.assignments[0].is_local());

        let offload = scheduler_with_nodes(vec![make_node(1, "worker-1")], "linux/amd64")
            .schedule_placement(build_offload_placement(true))
            .await
            .unwrap();
        assert!(
            matches!(
                offload.assignments[0],
                NodeAssignment::Remote { node_id: 1, .. }
            ),
            "{:?}",
            offload.assignments
        );
    }

    /// With no worker at all, excluding the control plane is an error the
    /// caller turns into "build on the control plane, and say why" -- never a
    /// silent `Local`.
    #[tokio::test]
    async fn build_offload_placement_without_workers_is_an_error() {
        let error = scheduler_with_nodes(Vec::new(), "linux/amd64")
            .schedule_placement(build_offload_placement(true))
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodeError::NoCompatibleNode { .. }),
            "{error:?}"
        );
    }

    // ── Dedicated nodes (temps.sh/role=dedicated) ────────────────────────

    fn dedicated_node(id: i32, name: &str, architecture: &str) -> nodes::Model {
        let mut node = make_node_with_arch(id, name, architecture);
        node.labels = serde_json::json!({ NODE_ROLE_LABEL: DEDICATED_NODE_ROLE, "gpu": "true" });
        node
    }

    fn placement<'a>(
        replica_count: u32,
        labels: Option<&'a serde_json::Value>,
        target_node_ids: Option<&'a [i32]>,
    ) -> ReplicaPlacementRequest<'a> {
        ReplicaPlacementRequest {
            replica_count,
            labels,
            target_node_ids,
            anti_affinity: true,
            exclude_node_ids: &[],
            image_platforms: &[],
            project_slug: None,
            exclude_control_plane: false,
        }
    }

    #[test]
    fn dedicated_node_is_recognised_by_its_role_label() {
        let dedicated = dedicated_node(7, "gpu-1", "linux/amd64");
        assert!(is_dedicated_node(&dedicated));
        assert!(!is_build_only_node(&dedicated));
        assert!(!is_dedicated_node(&make_node(2, "w")));
        assert!(!is_dedicated_node(&builder_node(3, "b", "linux/amd64")));
        // A different label key that happens to say "dedicated" is not the role.
        let mut lookalike = make_node(4, "x");
        lookalike.labels = serde_json::json!({ "temps.dedicated": "true", "role": "dedicated" });
        assert!(!is_dedicated_node(&lookalike));
    }

    #[tokio::test]
    async fn pinned_dedicated_node_is_eligible() {
        let scheduler = control_plane_scheduler(vec![
            dedicated_node(7, "gpu-1", "linux/amd64"),
            make_node_with_arch(2, "worker", "linux/amd64"),
        ]);

        let outcome = scheduler
            .schedule_placement(placement(1, None, Some(&[7])))
            .await
            .expect("a pinned dedicated node takes the replica");

        assert_eq!(outcome.assignments[0].node_id(), Some(7));
        assert!(outcome.exclusions.is_empty(), "{:?}", outcome.exclusions);
    }

    #[tokio::test]
    async fn pinned_dedicated_node_shares_the_pool_with_other_pinned_nodes() {
        let scheduler = control_plane_scheduler(vec![
            dedicated_node(7, "gpu-1", "linux/amd64"),
            make_node_with_arch(2, "worker", "linux/amd64"),
        ]);

        let outcome = scheduler
            .schedule_placement(placement(2, None, Some(&[2, 7])))
            .await
            .expect("both pinned nodes are eligible");

        let mut ids: Vec<_> = outcome
            .assignments
            .iter()
            .filter_map(NodeAssignment::node_id)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![2, 7]);
    }

    #[tokio::test]
    async fn unpinned_placement_excludes_a_dedicated_node() {
        let scheduler = control_plane_scheduler(vec![
            dedicated_node(7, "gpu-1", "linux/amd64"),
            make_node_with_arch(2, "worker", "linux/amd64"),
        ]);

        let outcome = scheduler
            .schedule_placement(placement(3, None, None))
            .await
            .expect("the normal worker takes every replica");

        assert!(outcome
            .assignments
            .iter()
            .all(|assignment| assignment.node_id() == Some(2)));
        assert_eq!(
            outcome.exclusions,
            vec![NodeExclusion {
                node_id: 7,
                node_name: "gpu-1".to_string(),
                reason: ExclusionReason::DedicatedNode,
                excluded: true,
            }]
        );
    }

    /// The deploy log line for a skipped dedicated node names the label and
    /// the way to use the node.
    #[test]
    fn dedicated_exclusion_explains_how_to_use_the_node() {
        let line = NodeExclusion {
            node_id: 7,
            node_name: "gpu-1".to_string(),
            reason: ExclusionReason::DedicatedNode,
            excluded: true,
        }
        .to_string();
        assert_eq!(
            line,
            "'gpu-1' is dedicated (temps.sh/role=dedicated) and only runs environments that \
             pin it in target_nodes"
        );
    }

    #[tokio::test]
    async fn label_selector_alone_never_selects_a_dedicated_node() {
        let mut gpu_worker = make_node_with_arch(2, "gpu-shared", "linux/amd64");
        gpu_worker.labels = serde_json::json!({ "gpu": "true" });
        let scheduler =
            control_plane_scheduler(vec![dedicated_node(7, "gpu-1", "linux/amd64"), gpu_worker]);
        let selector = serde_json::json!({ "gpu": "true" });

        let outcome = scheduler
            .schedule_placement(placement(1, Some(&selector), None))
            .await
            .expect("the non-dedicated GPU worker matches the selector");

        assert_eq!(outcome.assignments[0].node_id(), Some(2));
        assert!(outcome
            .exclusions
            .iter()
            .any(|e| e.node_id == 7 && e.reason == ExclusionReason::DedicatedNode));
    }

    /// Even a selector on the role label itself does not pin the node: a
    /// pin is an explicit ID, never a label match.
    #[tokio::test]
    async fn selector_matching_only_dedicated_nodes_is_a_typed_error_naming_them() {
        let scheduler = scheduler_with_nodes(
            vec![dedicated_node(7, "gpu-1", "linux/amd64")],
            "linux/amd64",
        );
        let selector = serde_json::json!({ NODE_ROLE_LABEL: DEDICATED_NODE_ROLE });

        let error = scheduler
            .schedule_placement(placement(1, Some(&selector), None))
            .await
            .expect_err("a label selector does not pin a dedicated node");

        match error {
            NodeError::DedicatedNodesNotPinned { ref excluded } => assert_eq!(
                excluded,
                "node 7 (gpu-1) is dedicated (temps.sh/role=dedicated) and only runs \
                 environments that pin it in target_nodes"
            ),
            other => panic!("expected DedicatedNodesNotPinned, got {other:?}"),
        }
        assert!(error.to_string().contains("pin the environment to it"));
    }

    #[tokio::test]
    async fn only_dedicated_pool_unpinned_is_a_typed_error_naming_every_node() {
        let scheduler = control_plane_scheduler(vec![
            dedicated_node(7, "gpu-1", "linux/amd64"),
            dedicated_node(9, "kvm-1", "linux/amd64"),
        ]);

        let error = scheduler
            .schedule_placement(placement(1, None, None))
            .await
            .expect_err("no node may take an unpinned deployment");

        let NodeError::DedicatedNodesNotPinned { excluded } = error else {
            panic!("expected DedicatedNodesNotPinned, got {error:?}");
        };
        assert!(
            excluded.contains("node 7 (gpu-1) is dedicated"),
            "{excluded}"
        );
        assert!(
            excluded.contains("node 9 (kvm-1) is dedicated"),
            "{excluded}"
        );
    }

    /// With local workloads allowed the control plane is still a valid,
    /// unpinned placement, so the dedicated node is skipped, not an error.
    #[tokio::test]
    async fn only_dedicated_workers_fall_back_to_the_control_plane_when_it_runs_workloads() {
        let scheduler = scheduler_with_nodes(
            vec![dedicated_node(7, "gpu-1", "linux/amd64")],
            "linux/amd64",
        );

        let outcome = scheduler
            .schedule_placement(placement(2, None, None))
            .await
            .expect("the control plane takes the replicas");

        assert!(outcome.assignments.iter().all(NodeAssignment::is_local));
        assert!(outcome
            .exclusions
            .iter()
            .any(|e| e.node_id == 7 && e.reason == ExclusionReason::DedicatedNode));
    }

    const DISK: u64 = 40 * 1024 * 1024 * 1024;

    fn full_disk_node(id: i32, name: &str) -> nodes::Model {
        let mut node = make_node_with_arch(id, name, "linux/amd64");
        node.capacity = serde_json::json!({
            "cpu_percent": 1.0, "disk_used_bytes": DISK, "disk_total_bytes": DISK,
        });
        node
    }

    fn public_address_node(id: i32, name: &str) -> nodes::Model {
        let mut node = make_node_with_arch(id, name, "linux/amd64");
        node.private_address = "203.0.113.10".to_string();
        node
    }

    /// The rest of the cluster takes every replica, and the deploy log gets
    /// the reason the worker was passed over.
    #[tokio::test]
    async fn a_worker_with_a_full_disk_gets_no_replica_and_is_reported() {
        let scheduler = control_plane_scheduler(vec![
            full_disk_node(1, "worker-full"),
            make_node_with_arch(2, "worker-ok", "linux/amd64"),
        ]);
        let outcome = scheduler
            .schedule_placement(placement(3, None, None))
            .await
            .expect("the other worker takes the replicas");
        assert!(outcome
            .assignments
            .iter()
            .all(|assignment| assignment.node_id() == Some(2)));
        let reported: Vec<String> = outcome.exclusions.iter().map(ToString::to_string).collect();
        assert_eq!(reported.len(), 1, "{reported:?}");
        assert!(
            reported[0].starts_with("'worker-full' has almost no free disk (0 MiB free of 40.0"),
            "{reported:?}"
        );
    }

    /// `0` of `0` is what an agent that cannot read its disks sends, and an
    /// older one sends nothing: neither may take a worker out of service.
    #[tokio::test]
    async fn a_worker_that_reports_no_disk_data_stays_eligible() {
        for capacity in [
            serde_json::json!({}),
            serde_json::json!({ "disk_used_bytes": 0, "disk_total_bytes": 0 }),
            serde_json::json!({ "disk_used_bytes": DISK / 2, "disk_total_bytes": DISK }),
        ] {
            let mut node = make_node_with_arch(1, "worker-1", "linux/amd64");
            node.capacity = capacity.clone();
            let outcome = control_plane_scheduler(vec![node])
                .schedule_placement(placement(1, None, None))
                .await
                .unwrap_or_else(|error| panic!("{capacity}: {error}"));
            assert_eq!(outcome.assignments[0].node_id(), Some(1));
            assert!(outcome.exclusions.is_empty(), "{:?}", outcome.exclusions);
        }
    }

    #[tokio::test]
    async fn a_worker_at_a_public_address_is_skipped_until_the_mesh_gives_it_a_private_one() {
        // The control plane can run it: the deployment no longer fails there.
        let outcome =
            scheduler_with_nodes(vec![public_address_node(1, "worker-public")], "linux/amd64")
                .schedule_placement(placement(2, None, None))
                .await
                .expect("the control plane takes the replicas");
        assert!(outcome.assignments.iter().all(NodeAssignment::is_local));
        assert!(
            outcome.exclusions[0]
                .to_string()
                .contains("'203.0.113.10', which is not a private address"),
            "{:?}",
            outcome.exclusions
        );

        let mut on_mesh = public_address_node(1, "worker-public");
        on_mesh.mesh_wg_address = Some("10.201.0.2".to_string());
        let outcome = control_plane_scheduler(vec![on_mesh])
            .schedule_placement(placement(1, None, None))
            .await
            .expect("its mesh address is private");
        assert_eq!(outcome.assignments[0].node_id(), Some(1));
    }

    #[tokio::test]
    async fn only_blocked_workers_is_a_typed_error_that_names_each_one() {
        for target in [None, Some(&[1, 2][..])] {
            let error = control_plane_scheduler(vec![
                full_disk_node(1, "worker-full"),
                public_address_node(2, "worker-public"),
            ])
            .schedule_placement(placement(1, None, target))
            .await
            .expect_err("no worker can take it");
            let NodeError::WorkersBlocked { excluded } = &error else {
                panic!("expected WorkersBlocked, got {error:?}");
            };
            assert!(excluded.contains("'worker-full' has almost"), "{excluded}");
            assert!(
                excluded.contains("'worker-public' is reached"),
                "{excluded}"
            );
        }
    }

    /// No replica lands there, so building for its architecture is wasted.
    #[tokio::test]
    async fn build_platforms_skip_a_blocked_worker() {
        let mut arm = full_disk_node(1, "worker-arm");
        arm.architecture = Some("linux/arm64".to_string());
        let platforms = scheduler_with_nodes(
            vec![arm, make_node_with_arch(2, "worker", "linux/amd64")],
            "linux/amd64",
        )
        .required_build_platforms(None, None)
        .await
        .expect("platforms");
        assert!(platforms.is_empty(), "{platforms:?}");
    }

    #[tokio::test]
    async fn capability_does_not_count_a_blocked_worker() {
        let capability = control_plane_scheduler(vec![public_address_node(1, "worker-public")])
            .scheduling_capability()
            .await
            .expect("mock query succeeds");
        assert_eq!(capability.active_worker_nodes, 0);
        assert!(!capability.schedulable);
        let reason = capability.reason.expect("a reason");
        assert!(reason.contains("'worker-public' is reached at"), "{reason}");
    }

    /// A dedicated node is not part of an unpinned deployment's pool, so it
    /// must not turn the documented anti-affinity wrap-around into a
    /// shortfall error.
    #[tokio::test]
    async fn dedicated_exclusion_does_not_trigger_the_anti_affinity_shortfall() {
        let scheduler = scheduler_with_nodes(
            vec![
                dedicated_node(7, "gpu-1", "linux/amd64"),
                make_node_with_arch(2, "worker", "linux/amd64"),
            ],
            "linux/amd64",
        );

        let outcome = scheduler
            .schedule_placement(placement(3, None, None))
            .await
            .expect("three replicas wrap around the control plane and the worker");

        assert_eq!(outcome.assignments.len(), 3);
        assert!(outcome
            .assignments
            .iter()
            .all(|assignment| assignment.node_id() != Some(7)));
    }

    #[tokio::test]
    async fn pinning_another_node_still_excludes_the_dedicated_node() {
        let scheduler = control_plane_scheduler(vec![
            dedicated_node(7, "gpu-1", "linux/amd64"),
            make_node_with_arch(2, "worker", "linux/amd64"),
        ]);

        let outcome = scheduler
            .schedule_placement(placement(2, None, Some(&[2])))
            .await
            .expect("the pinned worker takes the replicas");

        assert!(outcome
            .assignments
            .iter()
            .all(|assignment| assignment.node_id() == Some(2)));
    }

    /// The builder role is unaffected: a builder never hosts a replica, and
    /// the shortfall message still blames the builder role, not the
    /// dedicated one.
    #[tokio::test]
    async fn builder_semantics_are_unchanged_next_to_dedicated_nodes() {
        let scheduler = control_plane_scheduler(vec![
            builder_node(1, "builder", "linux/amd64"),
            dedicated_node(7, "gpu-1", "linux/amd64"),
            make_node_with_arch(2, "worker", "linux/amd64"),
        ]);

        let outcome = scheduler
            .schedule_placement(placement(1, None, None))
            .await
            .expect("the worker takes the replica");
        assert_eq!(outcome.assignments[0].node_id(), Some(2));
        assert!(outcome
            .exclusions
            .iter()
            .any(|e| e.node_id == 1 && e.reason == ExclusionReason::BuildOnlyNode));

        // Pinning a builder is still refused, even alongside a dedicated pin.
        let scheduler = control_plane_scheduler(vec![
            builder_node(1, "builder", "linux/amd64"),
            dedicated_node(7, "gpu-1", "linux/amd64"),
        ]);
        let outcome = scheduler
            .schedule_placement(placement(1, None, Some(&[1, 7])))
            .await
            .expect("the pinned dedicated node is eligible; the builder is not");
        assert_eq!(outcome.assignments[0].node_id(), Some(7));

        // The builder pick never returns a dedicated node.
        assert!(pick_builder_node(
            vec![dedicated_node(7, "gpu-1", "linux/amd64")],
            "linux/amd64"
        )
        .is_none());
        assert!(
            pick_builder_node_for(vec![dedicated_node(7, "gpu-1", "linux/amd64")], None).is_none()
        );
    }

    /// The build-location fallback (#1321) asks for a worker with the
    /// control plane excluded. An unpinned environment never gets a dedicated
    /// node, so the build stays on the control plane with the reason logged.
    #[tokio::test]
    async fn build_offload_never_picks_an_unpinned_dedicated_node() {
        let mixed = scheduler_with_nodes(
            vec![
                dedicated_node(1, "gpu-1", "linux/amd64"),
                make_node_with_arch(2, "worker", "linux/amd64"),
            ],
            "linux/amd64",
        )
        .schedule_placement(build_offload_placement(true))
        .await
        .expect("the normal worker builds");
        assert_eq!(mixed.assignments[0].node_id(), Some(2));

        let error = scheduler_with_nodes(
            vec![dedicated_node(1, "gpu-1", "linux/amd64")],
            "linux/amd64",
        )
        .schedule_placement(build_offload_placement(true))
        .await
        .expect_err("no worker may build for an unpinned environment");
        assert!(
            matches!(error, NodeError::DedicatedNodesNotPinned { ref excluded }
                if excluded.contains("node 1 (gpu-1)")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn build_offload_uses_a_dedicated_node_its_environment_pins() {
        let outcome = scheduler_with_nodes(
            vec![
                dedicated_node(1, "gpu-1", "linux/amd64"),
                make_node_with_arch(2, "worker", "linux/amd64"),
            ],
            "linux/amd64",
        )
        .schedule_placement(ReplicaPlacementRequest {
            target_node_ids: Some(&[1]),
            ..build_offload_placement(true)
        })
        .await
        .expect("the pinned dedicated node builds");
        assert_eq!(outcome.assignments[0].node_id(), Some(1));
    }

    /// Cross-build discovery only builds for architectures a replica can land
    /// on; an unpinned dedicated node's architecture is not one of them.
    #[tokio::test]
    async fn build_platforms_skip_an_unpinned_dedicated_node() {
        let nodes_list = vec![
            dedicated_node(7, "gpu-arm", "linux/arm64"),
            make_node_with_arch(2, "worker", "linux/amd64"),
        ];

        let unpinned = scheduler_with_nodes(nodes_list.clone(), "linux/amd64")
            .required_build_platforms(None, None)
            .await
            .expect("platforms");
        assert!(unpinned.is_empty(), "{unpinned:?}");

        let selector = serde_json::json!({ "gpu": "true" });
        let selector_only = scheduler_with_nodes(nodes_list.clone(), "linux/amd64")
            .required_build_platforms(Some(&selector), None)
            .await
            .expect("platforms");
        assert!(selector_only.is_empty(), "{selector_only:?}");

        let pinned = scheduler_with_nodes(nodes_list, "linux/amd64")
            .required_build_platforms(None, Some(&[7]))
            .await
            .expect("platforms");
        assert_eq!(pinned, vec!["linux/amd64", "linux/arm64"]);
    }

    /// The no-daemon control plane builds on a worker chosen by the same
    /// discovery + placement pair; an unpinned environment must not land
    /// that build on a dedicated node.
    #[tokio::test]
    async fn worker_build_platforms_without_local_workloads_skip_unpinned_dedicated_nodes() {
        let nodes_list = vec![
            dedicated_node(7, "gpu-arm", "linux/arm64"),
            make_node_with_arch(2, "worker", "linux/amd64"),
        ];
        let unpinned = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(
            mock_db_with_nodes(nodes_list.clone()),
        ))))
        .with_local_workloads_enabled(false)
        .required_build_platforms(None, None)
        .await
        .expect("platforms");
        assert_eq!(unpinned, vec!["linux/amd64"]);

        let pinned = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(mock_db_with_nodes(
            nodes_list,
        )))))
        .with_local_workloads_enabled(false)
        .required_build_platforms(None, Some(&[7]))
        .await
        .expect("platforms");
        assert_eq!(pinned, vec!["linux/arm64"]);
    }
}
