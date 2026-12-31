// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What is actually enforced for a workload.
//!
//! A profile and its rules are data: they filter traffic only on a node
//! whose mode is `enforce`, whose enforcer is running, and which has said it
//! put the latest rules and profiles in force. A node in `off` or `shadow`
//! filters nothing, so a restricted environment placed on one is as open as
//! before; one whose passes fail keeps the policy it had, so a restriction
//! made since is not in force there. This module answers, for one workload, "do the nodes it
//! runs on enforce?", so the place where a profile is set can say so instead
//! of implying protection that is not there.
//!
//! The answer is about the nodes, not about the profile: it reads the same
//! for an open workload, so an operator sees it *before* restricting one.
//!
//! A node filters a container from the first pass after it started; what a
//! node confirmed covers the policy, not a container younger than that pass.
//! One on the host's network (`network_mode: host`) is never filtered
//! completely: nftables has no address to match it by, and the eBPF programs
//! let the host's loopback through. A node that finds one says so with its
//! confirmation, and the workload then never reads as enforced.
//!
//! An enforcer sees containers only. A deployment replica in a microVM and a
//! sandbox on another backend than Docker have a network device of their own
//! that no node filters, so they never read as enforced either, whatever
//! their node confirmed. The database says which those are.

use sea_orm::{ConnectionTrait, DatabaseBackend, FromQueryResult, Statement};
use temps_workload::{WorkloadKind, WorkloadRef};
use temps_workload_netpol::NodeMode;

use crate::error::NetworkPolicyError;
use crate::service::{NetworkPolicyService, NodeModeEntry, CONTROL_PLANE_NODE_ID};
use sea_orm::EntityTrait;
use temps_entities::deployment_config::DeploymentConfig;
use temps_entities::preset::Preset;
use temps_entities::{compose_placements, environments, projects};

/// Where an operator sets a node's mode.
pub const NODE_MODE_SETUP_PATH: &str = "/settings/network-policy";

/// One node a workload runs on (or, when it runs nowhere, could run on).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnforcementNode {
    /// 0 is the control plane.
    pub node_id: i32,
    pub name: String,
    /// The stored mode.
    pub mode: NodeMode,
    /// The mode is `enforce`, the node's enforcer is running, and the node
    /// confirmed putting the latest rules and profiles in force.
    pub enforcing: bool,
    /// The mode is `enforce` and the enforcer is running, but the node has
    /// not confirmed the latest rules and profiles: it is about to, or its
    /// passes fail.
    pub applying: bool,
}

/// Whether a workload's network policy is in force where it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enforcement {
    /// Every node in `nodes` enforces.
    pub configured: bool,
    /// Why not, worded for an operator; `None` when `configured`.
    pub reason: Option<String>,
    /// Where to fix it; `None` when `configured`.
    pub setup_path: Option<String>,
    /// Whether `nodes` is where the workload runs (`true`) or every node it
    /// could be on (`false`): because it runs nowhere yet, or because a
    /// deployment in progress can start it on nodes that do not enforce
    /// (see [`assess_deploying`]).
    pub placed: bool,
    /// Nothing is misconfigured: every node in `nodes` that does not enforce
    /// yet is only [`EnforcementNode::applying`]. False when `configured`.
    pub applying: bool,
    pub nodes: Vec<EnforcementNode>,
    /// `reason` without a node's name or a node count, for a caller who may
    /// not read the instance's nodes (see [`Self::without_nodes`]).
    pub public_reason: Option<String>,
    /// `nodes` was emptied by [`Self::without_nodes`].
    pub nodes_withheld: bool,
}

/// How long after a change a node normally confirms it: a pass every 15 s
/// applies it, and a worker says so on its next one.
const CONFIRMS_WITHIN: &str = "about 30 seconds";

/// What to tell when nothing but a confirmation is missing.
fn applying_reason(who: &str) -> String {
    format!(
        "{who} not confirmed applying the latest rules and profiles yet. A node confirms a \
         change within {CONFIRMS_WITHIN}. If this stays, the node's agent fails to apply the \
         policy (its log says why) or is older than this confirmation: upgrade it."
    )
}

impl Enforcement {
    /// Every node enforces.
    fn in_force(placed: bool, nodes: Vec<EnforcementNode>) -> Self {
        Self {
            configured: true,
            reason: None,
            setup_path: None,
            placed,
            applying: false,
            nodes,
            public_reason: None,
            nodes_withheld: false,
        }
    }

    /// Every node enforces, but part of the workload runs on the host's
    /// network, where no rule can name its traffic. Changing a node's mode
    /// does not help, so there is no link to where that is done.
    fn on_host_network(noun: &str, placed: bool, nodes: Vec<EnforcementNode>) -> Self {
        let reason = format!(
            "This {noun} runs at least one container on the host's network (network_mode: \
             host), where its network policy does not hold: that container can open and accept \
             connections the policy refuses, such as to ports published on the host. Remove \
             network_mode: host and deploy again."
        );
        Self {
            configured: false,
            reason: Some(reason.clone()),
            setup_path: None,
            placed,
            applying: false,
            nodes,
            public_reason: Some(reason),
            nodes_withheld: false,
        }
    }

    /// Some of `nodes` do not enforce. `reason` and `public_reason` say what
    /// to do about their modes; they are replaced when only a confirmation
    /// is missing, which changing a mode would not fix.
    fn gap(
        placed: bool,
        nodes: Vec<EnforcementNode>,
        open: &[EnforcementNode],
        reason: String,
        public_reason: String,
    ) -> Self {
        let applying = !open.is_empty() && open.iter().all(|n| n.applying);
        let (reason, public_reason) = if applying {
            let names: Vec<&str> = open.iter().map(|n| n.name.as_str()).collect();
            let verb = if names.len() == 1 { "has" } else { "have" };
            (
                applying_reason(&format!("{} {verb}", names.join(", "))),
                applying_reason("At least one node has"),
            )
        } else {
            (reason, public_reason)
        };
        Self {
            configured: false,
            reason: Some(reason),
            setup_path: Some(NODE_MODE_SETUP_PATH.to_string()),
            placed,
            applying,
            nodes,
            public_reason: Some(public_reason),
            nodes_withheld: false,
        }
    }

    /// `here`, for a workload of which a part runs, or is about to, where no
    /// node's enforcer sees it. Said before anything about the nodes: no
    /// node mode fixes it, so there is no link to where that is done.
    fn outside_containers(subject: WorkloadRef, here: Self) -> Self {
        let noun = subject_noun(subject.kind);
        let (runs, fix) = match subject.kind {
            WorkloadKind::Sandbox => (
                "is not recorded as running in a Docker container",
                "Create it on the Docker backend to have them applied.",
            ),
            WorkloadKind::Deployment
            | WorkloadKind::Service
            | WorkloadKind::Function
            | WorkloadKind::Job => (
                "runs, or is set to run on its next deployment, in a microVM",
                "Set its isolation back to process and deploy again to have them applied.",
            ),
        };
        let reason = format!(
            "This {noun} {runs}, and nodes apply network policy to containers only: its profile \
             and rules are stored but not applied to it. {fix}"
        );
        Self {
            configured: false,
            reason: Some(reason.clone()),
            setup_path: None,
            applying: false,
            public_reason: Some(reason),
            ..here
        }
    }

    /// The same answer for a caller who may read the workload but not the
    /// instance's settings: whether it is protected, without which nodes the
    /// instance has, their names or their modes, and without a link to a
    /// page that caller cannot open.
    pub fn without_nodes(self) -> Self {
        Self {
            reason: self.public_reason.clone(),
            setup_path: None,
            nodes: Vec::new(),
            nodes_withheld: true,
            ..self
        }
    }
}

/// The nodes in `listed` that do not enforce, and how an operator reads them.
fn open_nodes(listed: &[EnforcementNode]) -> (Vec<EnforcementNode>, String) {
    let open: Vec<EnforcementNode> = listed.iter().filter(|n| !n.enforcing).cloned().collect();
    let described = open
        .iter()
        .map(EnforcementNode::describe)
        .collect::<Vec<_>>()
        .join(", ");
    (open, described)
}

impl EnforcementNode {
    pub(crate) fn from_entry(entry: &NodeModeEntry) -> Self {
        let running = entry.mode == NodeMode::Enforce && entry.supports_enforcement;
        Self {
            node_id: entry.node_id,
            name: entry.name.clone(),
            mode: entry.mode,
            enforcing: running && entry.policy_confirmed,
            applying: running && !entry.policy_confirmed,
        }
    }

    /// `worker-2 (off)`, or for a stored `enforce` that is not in force what
    /// is missing: `worker-2 (enforce, no enforcer running)`.
    fn describe(&self) -> String {
        if self.applying {
            format!("{} (enforce, latest policy not confirmed)", self.name)
        } else if self.mode == NodeMode::Enforce && !self.enforcing {
            format!("{} (enforce, no enforcer running)", self.name)
        } else {
            format!("{} ({})", self.name, self.mode.as_str())
        }
    }
}

/// The noun an operator knows the workload by.
fn subject_noun(kind: WorkloadKind) -> &'static str {
    match kind {
        WorkloadKind::Deployment => "environment",
        WorkloadKind::Sandbox => "sandbox",
        WorkloadKind::Service => "service",
        WorkloadKind::Function => "function",
        WorkloadKind::Job => "job",
    }
}

/// Nodes a workload can no longer be placed on.
fn retired(entry: &NodeModeEntry) -> bool {
    entry.status == "removed"
}

/// Assesses `subject` from the nodes it runs on (`placed_on`, node ids; 0 is
/// the control plane) and every node's mode. Pure, so every wording is
/// tested without a database.
pub fn assess(subject: WorkloadRef, placed_on: &[i32], nodes: &[NodeModeEntry]) -> Enforcement {
    let noun = subject_noun(subject.kind);
    let placed = !placed_on.is_empty();
    let mut listed: Vec<EnforcementNode> = if placed {
        let mut ids: Vec<i32> = placed_on.to_vec();
        ids.sort_unstable();
        ids.dedup();
        ids.into_iter()
            .map(|id| {
                nodes
                    .iter()
                    .find(|n| n.node_id == id)
                    .map(EnforcementNode::from_entry)
                    // A row that is gone cannot be enforcing: reported, not
                    // skipped, so a stale placement never reads as protected.
                    .unwrap_or_else(|| EnforcementNode {
                        node_id: id,
                        name: format!("node {id}"),
                        mode: NodeMode::Off,
                        enforcing: false,
                        applying: false,
                    })
            })
            .collect()
    } else {
        nodes
            .iter()
            .filter(|n| !retired(n))
            .map(EnforcementNode::from_entry)
            .collect()
    };
    listed.sort_by_key(|n| n.node_id);

    let (open, described) = open_nodes(&listed);
    if open.is_empty() && !listed.is_empty() {
        return if nodes.iter().any(|n| n.unenforceable.contains(&subject)) {
            Enforcement::on_host_network(noun, placed, listed)
        } else {
            Enforcement::in_force(placed, listed)
        };
    }
    let (reason, public_reason) = if listed.is_empty() {
        let none = format!("No node is available to enforce this {noun}'s network policy.");
        (none.clone(), none)
    } else if placed {
        (
            format!(
                "This {noun} runs on {described}, where network policy is not enforced: its \
                 profile and rules are stored but filter nothing there. Set the node's mode to \
                 Enforce."
            ),
            format!(
                "This {noun} runs on a node where network policy is not enforced: its profile \
                 and rules are stored but filter nothing there. An instance administrator can \
                 enforce it."
            ),
        )
    } else {
        (
            format!(
                "This {noun} is not running yet, and {} of {} nodes do not enforce network \
                 policy ({described}). Placed on one of them, its profile and rules filter \
                 nothing. Set every node's mode to Enforce.",
                open.len(),
                listed.len(),
            ),
            format!(
                "This {noun} is not running yet, and not every node it can run on enforces \
                 network policy. Placed on one that does not, its profile and rules filter \
                 nothing. An instance administrator can enforce it."
            ),
        )
    };
    Enforcement::gap(placed, listed, &open, reason, public_reason)
}

/// Assesses an environment that runs on nodes that all enforce (`here`,
/// from [`assess`]) while one of its deployments is in progress. That
/// deployment's containers are recorded only when it completes, but they
/// start, and reach the network, before that, on any of `candidates` (see
/// [`placement_candidates`]). If one of those does not enforce, the
/// environment is not protected for as long as the deployment runs, so it
/// reads as not configured, listing where it runs and where it can land.
/// When every candidate enforces, or none can take it (the deployment then
/// fails), `here` stands.
pub fn assess_deploying(
    subject: WorkloadRef,
    here: Enforcement,
    candidates: &[NodeModeEntry],
) -> Enforcement {
    if !here.configured {
        return here;
    }
    let landing: Vec<EnforcementNode> = candidates
        .iter()
        .filter(|n| !retired(n))
        .map(EnforcementNode::from_entry)
        .collect();
    let (open, described) = open_nodes(&landing);
    if open.is_empty() {
        return here;
    }
    let mut nodes = here.nodes;
    for node in landing {
        if !nodes.iter().any(|n| n.node_id == node.node_id) {
            nodes.push(node);
        }
    }
    nodes.sort_by_key(|n| n.node_id);
    let noun = subject_noun(subject.kind);
    Enforcement::gap(
        false,
        nodes,
        &open,
        format!(
            "A deployment of this {noun} is in progress and can start its new containers on \
             {described}, where network policy is not enforced: until it finishes, its profile \
             and rules filter nothing there. Set every node's mode to Enforce."
        ),
        format!(
            "A deployment of this {noun} is in progress and can start its new containers on a \
             node where network policy is not enforced: until it finishes, its profile and \
             rules filter nothing there. An instance administrator can enforce it."
        ),
    )
}

/// The nodes a new workload can be placed on: every node, or with `pinned`
/// (see [`next_home`]) only those, and in both cases without the control
/// plane (node 0) when it runs no workloads (the control-plane serve
/// profile), where the scheduler refuses even an explicit target of node 0;
/// a pin that names node 0 there gets no candidates at all, since the
/// scheduler then refuses the deployment outright.
/// Telling the operator to enforce on a node the workload can never use
/// would be a false alarm, and counting an enforcing node it can never use
/// would be a false "protected". A workload actually placed somewhere is
/// still assessed there: [`assess`] reports every node it is placed on.
///
/// Label selectors are not applied: they can only narrow the set further,
/// so leaving them out can add a warning, never hide one.
pub fn placement_candidates(
    nodes: &[NodeModeEntry],
    control_plane_hosts_workloads: bool,
    pinned: Option<&[i32]>,
) -> Vec<NodeModeEntry> {
    // The scheduler refuses the whole deployment when its targets name the
    // control plane in this profile, even alongside workers: there is no
    // node it can land on.
    if !control_plane_hosts_workloads
        && pinned.is_some_and(|pinned| pinned.contains(&CONTROL_PLANE_NODE_ID))
    {
        return Vec::new();
    }
    nodes
        .iter()
        .filter(|n| control_plane_hosts_workloads || n.node_id != CONTROL_PLANE_NODE_ID)
        .filter(|n| pinned.is_none_or(|pinned| pinned.contains(&n.node_id)))
        .cloned()
        .collect()
}

/// Where an environment that runs nowhere yet starts on its next deployment.
///
/// A Compose stack with a stored home (`compose_placements`, read only while
/// the project's preset is Docker Compose; `Some(None)` being the control
/// plane) goes back to that home whatever Target Nodes
/// now say, because its volumes live there; a requested move has already
/// rewritten the home to the destination. Otherwise the environment's
/// non-empty `target_nodes`, else its project's, as the scheduler resolves
/// them; `None` when nothing pins it.
pub fn next_home(
    compose_home: Option<Option<i32>>,
    environment: Option<&DeploymentConfig>,
    project: Option<&DeploymentConfig>,
) -> Option<Vec<i32>> {
    if let Some(home) = compose_home {
        return Some(vec![home.unwrap_or(CONTROL_PLANE_NODE_ID)]);
    }
    let pinned = |config: Option<&DeploymentConfig>| {
        config
            .and_then(|c| c.target_nodes.clone())
            .filter(|nodes| !nodes.is_empty())
    };
    pinned(environment).or_else(|| pinned(project))
}

/// Assesses the whole instance: what a workload created now would get,
/// wherever it is placed. Used where an instance-wide default is set.
pub fn assess_instance(nodes: &[NodeModeEntry]) -> Enforcement {
    let listed: Vec<EnforcementNode> = nodes
        .iter()
        .filter(|n| !retired(n))
        .map(EnforcementNode::from_entry)
        .collect();
    let (open, described) = open_nodes(&listed);
    if open.is_empty() && !listed.is_empty() {
        return Enforcement::in_force(false, listed);
    }
    let reason = format!(
        "{} of {} nodes do not enforce network policy ({described}). A restricted environment \
         placed on one of them reaches everything an open one does. Set every node's mode to \
         Enforce.",
        open.len(),
        listed.len(),
    );
    Enforcement::gap(
        false,
        listed,
        &open,
        reason,
        "Not every node enforces network policy. A restricted environment placed on one that \
         does not reaches everything an open one does."
            .to_string(),
    )
}

#[derive(Debug, FromQueryResult)]
struct PlacementRow {
    node_id: i32,
}

/// The nodes a deployment's live containers are on; a `NULL` node is the
/// control plane. Live is what the route table serves: not removed, and a
/// status that is unset or `running`. A stopped, exited or retired container
/// is not where the environment runs, and counting its node would report a
/// gap (or a protection) that does not apply; when it runs again its status
/// is `running` and the next read includes it.
const ENVIRONMENT_PLACEMENT_SQL: &str = "\
    SELECT DISTINCT COALESCE(dc.node_id, 0) AS node_id \
    FROM deployment_containers dc \
    JOIN deployments d ON d.id = dc.deployment_id \
    WHERE d.environment_id = $1 AND dc.deleted_at IS NULL \
      AND (dc.status IS NULL OR dc.status = 'running')";

/// Whether an environment has a deployment that may have started containers
/// not recorded yet: they are recorded when it completes. The states are
/// `IN_FLIGHT_DEPLOYMENT_STATES` in temps-deployments.
const DEPLOYMENT_IN_FLIGHT_SQL: &str = "\
    SELECT 1 FROM deployments \
    WHERE environment_id = $1 \
      AND state IN ('pending', 'running', 'deploying', 'built', 'ready') \
    LIMIT 1";

/// What [`NetworkPolicyService::assess_placement`] judges a workload by.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PlacementInputs {
    /// Where it runs (see [`NetworkPolicyService::placement`]).
    pub placed_on: Vec<i32>,
    /// Where it lands next (see [`next_home`]) when it runs nowhere yet.
    /// Always `None` while a deployment is in progress: that deployment was
    /// planned with the settings read when it started, which may have been
    /// changed since, so the current ones must not narrow where it can land.
    pub pinned: Option<Vec<i32>>,
    /// A deployment of this environment is in progress.
    pub deploying: bool,
    /// Part of it runs, or is about to, where no enforcer sees it.
    pub outside_containers: bool,
}

/// Whether an environment has a replica in a microVM: `running` from the
/// workloads its deployments started (recorded before the container rows are,
/// and by what each asked for when it started, whatever the environment says
/// now), `next` from the setting its next deployment follows. That one only
/// counts in the `enforce` workload mode, as in temps-deployments, and never
/// for a Compose project, whose services always run as containers.
const ENVIRONMENT_MICRO_VM_SQL: &str = "\
    SELECT \
      EXISTS (SELECT 1 FROM workloads w \
              JOIN deployments d ON w.owner_kind = 'deployment' AND w.owner_id = d.id \
              WHERE d.environment_id = $1 AND w.deleted_at IS NULL \
                AND w.phase NOT IN ('succeeded', 'failed') \
                AND w.spec->>'isolation' = 'micro_vm') AS running, \
      EXISTS (SELECT 1 FROM environments e \
              JOIN projects p ON p.id = e.project_id \
              WHERE e.id = $1 AND e.workload_mode = 'enforce' \
                AND e.workload_isolation = 'micro_vm' \
                AND p.preset <> 'docker-compose') AS next";

/// Whether a sandbox runs on another backend than Docker, or may: the backend
/// is recorded only once the sandbox is created, so until then (and on a row
/// that predates the column) it is unknown on the control plane. Workers run
/// sandboxes in Docker only.
const SANDBOX_OUTSIDE_DOCKER_SQL: &str = "\
    SELECT EXISTS (SELECT 1 FROM sandboxes \
                   WHERE id = $1 AND status <> 'destroyed' \
                     AND (backend <> 'docker' \
                          OR (backend IS NULL AND node_id IS NULL))) AS running, \
           FALSE AS next";

#[derive(Debug, FromQueryResult)]
struct OutsideContainersRow {
    running: bool,
    next: bool,
}

const SANDBOX_PLACEMENT_SQL: &str = "\
    SELECT COALESCE(node_id, 0) AS node_id \
    FROM sandboxes WHERE id = $1 AND status <> 'destroyed'";

/// A clustered service runs where its members are; a standalone one where
/// its own row says.
const SERVICE_PLACEMENT_SQL: &str = "\
    SELECT DISTINCT COALESCE(sm.node_id, 0) AS node_id \
    FROM service_members sm \
    WHERE sm.service_id = $1 AND sm.status NOT IN ('stopped', 'failed') \
    UNION \
    SELECT COALESCE(es.node_id, 0) AS node_id \
    FROM external_services es \
    WHERE es.id = $1 \
      AND NOT EXISTS (SELECT 1 FROM service_members sm WHERE sm.service_id = es.id)";

impl NetworkPolicyService {
    /// The nodes `subject` runs on. Empty when it runs nowhere, and for a
    /// kind whose placement the database does not record (a function, a
    /// job): both are then assessed against every node.
    pub(crate) async fn placement(
        &self,
        subject: WorkloadRef,
    ) -> Result<Vec<i32>, NetworkPolicyError> {
        let sql = match subject.kind {
            WorkloadKind::Deployment => ENVIRONMENT_PLACEMENT_SQL,
            WorkloadKind::Sandbox => SANDBOX_PLACEMENT_SQL,
            WorkloadKind::Service => SERVICE_PLACEMENT_SQL,
            WorkloadKind::Function | WorkloadKind::Job => return Ok(Vec::new()),
        };
        // These tables key on INTEGER.
        let Ok(id) = i32::try_from(subject.id) else {
            return Ok(Vec::new());
        };
        let rows = PlacementRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            [id.into()],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(NetworkPolicyError::db("list the nodes a workload runs on"))?;
        Ok(rows.into_iter().map(|row| row.node_id).collect())
    }

    /// Whether `subject`'s network policy is in force where it runs.
    pub async fn enforcement(
        &self,
        subject: WorkloadRef,
    ) -> Result<Enforcement, NetworkPolicyError> {
        let inputs = self.placement_inputs(subject).await?;
        let nodes = self.node_modes_for(subject.kind).await?;
        Ok(self.assess_placement(subject, &inputs, &nodes))
    }

    /// Reads what [`Self::assess_placement`] needs. Callers read the node
    /// modes after this, so a node that joins in between is assessed with
    /// its current mode rather than missed.
    pub(crate) async fn placement_inputs(
        &self,
        subject: WorkloadRef,
    ) -> Result<PlacementInputs, NetworkPolicyError> {
        let placed_on = self.placement(subject).await?;
        let deploying = self.deployment_in_flight(subject).await?;
        // A deployment in progress keeps the targets (and Compose home) it
        // read when it started; settings changed since then do not bind it.
        let pinned = if deploying {
            None
        } else {
            self.pinned_nodes(subject, &placed_on).await?
        };
        let starting = deploying || placed_on.is_empty();
        let outside_containers = self.outside_containers(subject, starting).await?;
        Ok(PlacementInputs {
            placed_on,
            pinned,
            deploying,
            outside_containers,
        })
    }

    /// Whether part of `subject` runs where no node's enforcer sees it, or,
    /// when it is `starting`, is set to.
    async fn outside_containers(
        &self,
        subject: WorkloadRef,
        starting: bool,
    ) -> Result<bool, NetworkPolicyError> {
        let sql = match subject.kind {
            WorkloadKind::Deployment => ENVIRONMENT_MICRO_VM_SQL,
            WorkloadKind::Sandbox => SANDBOX_OUTSIDE_DOCKER_SQL,
            // Services and jobs run in containers. A function runs in one,
            // or in the node's WebAssembly runtime, which has no sockets.
            WorkloadKind::Service | WorkloadKind::Function | WorkloadKind::Job => return Ok(false),
        };
        let Ok(id) = i32::try_from(subject.id) else {
            return Ok(false);
        };
        let row = OutsideContainersRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            [id.into()],
        ))
        .one(self.db.as_ref())
        .await
        .map_err(NetworkPolicyError::db(
            "check whether a workload runs outside containers",
        ))?;
        Ok(row.is_some_and(|row| row.running || (starting && row.next)))
    }

    /// Whether `subject` is an environment with a deployment in progress.
    async fn deployment_in_flight(&self, subject: WorkloadRef) -> Result<bool, NetworkPolicyError> {
        if subject.kind != WorkloadKind::Deployment {
            return Ok(false);
        }
        let Ok(id) = i32::try_from(subject.id) else {
            return Ok(false);
        };
        Ok(self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                DEPLOYMENT_IN_FLIGHT_SQL,
                [id.into()],
            ))
            .await
            .map_err(NetworkPolicyError::db(
                "check whether an environment has a deployment in progress",
            ))?
            .is_some())
    }

    /// The nodes an environment that runs nowhere yet will run on next: see
    /// [`next_home`]. `None` when it is placed (its placement is what
    /// counts), for other kinds, or when nothing is pinned.
    pub(crate) async fn pinned_nodes(
        &self,
        subject: WorkloadRef,
        placed_on: &[i32],
    ) -> Result<Option<Vec<i32>>, NetworkPolicyError> {
        if !placed_on.is_empty() || subject.kind != WorkloadKind::Deployment {
            return Ok(None);
        }
        let Ok(id) = i32::try_from(subject.id) else {
            return Ok(None);
        };
        let Some((environment, project)) = environments::Entity::find_by_id(id)
            .find_also_related(projects::Entity)
            .one(self.db.as_ref())
            .await
            .map_err(NetworkPolicyError::db(
                "read the nodes an environment is pinned to",
            ))?
        else {
            return Ok(None);
        };
        // Only a Compose deployment goes back to its stored home. The row
        // outlives a switch to another preset (so switching back returns to
        // the volumes), but the other deploy paths place by Target Nodes.
        let is_compose = project
            .as_ref()
            .is_some_and(|p| p.preset == Preset::DockerCompose);
        let compose_home = if is_compose {
            compose_placements::Entity::find_by_id(id)
                .one(self.db.as_ref())
                .await
                .map_err(NetworkPolicyError::db(
                    "read the stored home of a Compose environment",
                ))?
                .map(|placement| placement.node_id)
        } else {
            None
        };
        Ok(next_home(
            compose_home,
            environment.deployment_config.as_ref(),
            project.as_ref().and_then(|p| p.deployment_config.as_ref()),
        ))
    }

    /// [`assess`] for a workload that runs nowhere yet against the nodes it
    /// could land on (see [`placement_candidates`]); a placed workload
    /// against where it runs, and while a deployment is in progress also
    /// where that deployment can land (see [`assess_deploying`]).
    pub(crate) fn assess_placement(
        &self,
        subject: WorkloadRef,
        inputs: &PlacementInputs,
        nodes: &[NodeModeEntry],
    ) -> Enforcement {
        let here = self.assess_containers(subject, inputs, nodes);
        if inputs.outside_containers {
            Enforcement::outside_containers(subject, here)
        } else {
            here
        }
    }

    /// [`Self::assess_placement`] as if all of the workload were containers.
    fn assess_containers(
        &self,
        subject: WorkloadRef,
        inputs: &PlacementInputs,
        nodes: &[NodeModeEntry],
    ) -> Enforcement {
        let candidates = || {
            placement_candidates(
                nodes,
                self.control_plane_hosts_workloads,
                inputs.pinned.as_deref(),
            )
        };
        if inputs.placed_on.is_empty() {
            return assess(subject, &[], &candidates());
        }
        let here = assess(subject, &inputs.placed_on, nodes);
        if inputs.deploying {
            assess_deploying(subject, here, &candidates())
        } else {
            here
        }
    }

    /// An environment's effective policy, for a caller authorized on
    /// `project_id` only: the environment must belong to that project, so a
    /// caller cannot read another project's environment by passing its id.
    pub async fn environment_policy(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<crate::service::EffectivePolicy, NetworkPolicyError> {
        let owned = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT 1 FROM environments \
                 WHERE id = $1 AND project_id = $2 AND deleted_at IS NULL",
                [environment_id.into(), project_id.into()],
            ))
            .await
            .map_err(NetworkPolicyError::db(
                "check that an environment belongs to a project",
            ))?
            .is_some();
        if !owned {
            return Err(NetworkPolicyError::EnvironmentNotFound {
                project_id,
                environment_id,
            });
        }
        self.effective(WorkloadRef::new(
            WorkloadKind::Deployment,
            i64::from(environment_id),
        ))
        .await
    }

    /// Whether every node enforces: what a new workload gets wherever it is
    /// placed. Judged by the policies of environments, the only kind an
    /// instance-wide default applies to.
    pub async fn instance_enforcement(&self) -> Result<Enforcement, NetworkPolicyError> {
        let nodes = self.node_modes_for(WorkloadKind::Deployment).await?;
        Ok(assess_instance(&placement_candidates(
            &nodes,
            self.control_plane_hosts_workloads,
            None,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(node_id: i32, name: &str, mode: NodeMode, supports: bool) -> NodeModeEntry {
        NodeModeEntry {
            node_id,
            name: name.to_string(),
            role: if node_id == 0 { "control" } else { "worker" }.to_string(),
            status: "active".to_string(),
            mode,
            policy_confirmed: true,
            unenforceable: Default::default(),
            supports_enforcement: supports,
            enforcement_unavailable_reason: None,
            backend: None,
        }
    }

    fn environment(id: i64) -> WorkloadRef {
        WorkloadRef::new(WorkloadKind::Deployment, id)
    }

    /// Every node enforces, but one runs a container of this environment on
    /// the host's network: it is not protected there, and only it is told so.
    #[test]
    fn a_workload_on_the_hosts_network_never_reads_as_enforced() {
        let mut nodes = [
            node(0, "control-plane", NodeMode::Enforce, true),
            node(3, "worker-a", NodeMode::Enforce, true),
        ];
        nodes[1].unenforceable.insert(environment(7));

        let answer = assess(environment(7), &[3], &nodes);
        assert!(!answer.configured);
        assert!(!answer.applying, "waiting does not fix it");
        let reason = answer.reason.clone().unwrap();
        assert!(reason.contains("network_mode: host"), "{reason}");
        assert!(
            !reason.contains("any connection"),
            "an eBPF node still refuses some of them: {reason}"
        );
        assert_eq!(answer.setup_path, None, "no node mode fixes it");
        let withheld = answer.without_nodes();
        assert!(!withheld.configured);
        assert_eq!(withheld.reason.as_deref(), Some(reason.as_str()));

        assert!(assess(environment(8), &[3], &nodes).configured);
        // A node that does not enforce is the first thing to fix.
        nodes[1].mode = NodeMode::Off;
        let reason = assess(environment(7), &[3], &nodes).reason.unwrap();
        assert!(reason.contains("worker-a (off)"), "{reason}");
    }

    #[test]
    fn a_workload_on_enforcing_nodes_is_configured() {
        let nodes = [
            node(0, "control-plane", NodeMode::Enforce, true),
            node(4, "worker-1", NodeMode::Off, true),
        ];
        let result = assess(environment(1), &[0], &nodes);
        assert!(result.configured);
        assert!(result.placed);
        assert_eq!(result.reason, None);
        assert_eq!(result.setup_path, None);
        assert_eq!(result.nodes.len(), 1, "only the node it runs on is listed");
        assert!(result.nodes[0].enforcing);
    }

    #[test]
    fn a_workload_on_an_off_node_says_which_node_and_where_to_fix_it() {
        let nodes = [
            node(0, "control-plane", NodeMode::Enforce, true),
            node(4, "worker-1", NodeMode::Off, true),
        ];
        let result = assess(environment(1), &[4, 0, 4], &nodes);
        assert!(!result.configured);
        assert_eq!(result.nodes.len(), 2, "a node is listed once");
        let reason = result.reason.expect("a reason");
        assert!(
            reason.contains("This environment runs on worker-1 (off)"),
            "{reason}"
        );
        assert!(
            !reason.contains("control-plane"),
            "an enforcing node is not blamed: {reason}"
        );
        assert_eq!(result.setup_path.as_deref(), Some(NODE_MODE_SETUP_PATH));
    }

    #[test]
    fn shadow_is_not_enforcing() {
        let nodes = [node(0, "control-plane", NodeMode::Shadow, true)];
        let result = assess(environment(1), &[0], &nodes);
        assert!(!result.configured);
        assert!(result
            .reason
            .is_some_and(|r| r.contains("control-plane (shadow)")));
    }

    #[test]
    fn a_stored_enforce_without_an_enforcer_is_not_enforcing() {
        let nodes = [node(4, "worker-1", NodeMode::Enforce, false)];
        let result = assess(WorkloadRef::new(WorkloadKind::Sandbox, 2), &[4], &nodes);
        assert!(!result.configured);
        let reason = result.reason.expect("a reason");
        assert!(
            reason.contains("This sandbox runs on worker-1 (enforce, no enforcer running)"),
            "{reason}"
        );
    }

    /// A mode and a running enforcer do not say the latest policy is in
    /// force: a node that has not confirmed it is not counted, and since
    /// its mode is right the answer does not send anyone to change it.
    #[test]
    fn a_node_that_has_not_confirmed_the_latest_policy_is_not_enforcing() {
        let mut behind = node(4, "worker-1", NodeMode::Enforce, true);
        behind.policy_confirmed = false;
        let ready = node(0, "control-plane", NodeMode::Enforce, true);
        let nodes = [ready.clone(), behind.clone()];

        let result = assess(environment(1), &[0, 4], &nodes);
        assert!(!result.configured && result.applying, "{result:?}");
        assert!(result.nodes[0].enforcing && !result.nodes[0].applying);
        assert!(!result.nodes[1].enforcing && result.nodes[1].applying);
        let reason = result.reason.unwrap_or_default();
        assert!(
            reason.starts_with("worker-1 has not confirmed applying"),
            "{reason}"
        );
        assert!(!reason.contains("Set "), "{reason}");

        for result in [
            assess(environment(1), &[], &nodes),
            assess_instance(&nodes),
            assess_deploying(environment(1), assess(environment(1), &[0], &nodes), &nodes),
        ] {
            assert!(!result.configured && result.applying, "{result:?}");
        }

        // Next to a node whose mode is wrong, that is what needs fixing.
        let mixed = [behind, node(5, "worker-2", NodeMode::Off, true)];
        let result = assess(environment(1), &[4, 5], &mixed);
        assert!(!result.configured && !result.applying);
        let reason = result.reason.unwrap_or_default();
        assert!(
            reason.contains("worker-1 (enforce, latest policy not confirmed), worker-2 (off)"),
            "{reason}"
        );

        // No enforcer, no confirmation: still "no enforcer running".
        let mut dead = node(6, "worker-3", NodeMode::Enforce, false);
        dead.policy_confirmed = false;
        let result = assess(environment(1), &[6], &[dead]);
        assert!(!result.applying);
        assert!(result
            .reason
            .is_some_and(|r| r.contains("no enforcer running")));
    }

    /// What a caller without instance settings gets never names a node, a
    /// mode or how many there are, whatever the gap.
    #[test]
    fn the_answer_without_nodes_names_none() {
        let mut behind = node(0, "control-plane", NodeMode::Enforce, true);
        behind.policy_confirmed = false;
        let nodes = [
            behind.clone(),
            node(4, "worker-1", NodeMode::Enforce, true),
            node(5, "worker-2", NodeMode::Shadow, true),
        ];
        let answers = [
            assess(environment(1), &[4], &nodes),
            assess(environment(1), &[5], &nodes),
            assess(environment(1), &[0], &nodes),
            assess(environment(1), &[9], &nodes),
            assess(environment(1), &[], &nodes),
            assess(environment(1), &[], &[]),
            assess_deploying(environment(1), assess(environment(1), &[4], &nodes), &nodes),
            assess_instance(&nodes),
        ];
        for full in answers {
            let answer = full.clone().without_nodes();
            assert_eq!(answer.configured, full.configured);
            assert_eq!(answer.placed, full.placed);
            assert_eq!(answer.applying, full.applying);
            assert_eq!(answer.reason.is_some(), full.reason.is_some());
            assert!(answer.nodes.is_empty() && answer.nodes_withheld);
            assert_eq!(answer.setup_path, None);
            let reason = answer.reason.unwrap_or_default();
            for private in ["control-plane", "worker", "node 9", "shadow", " of 3"] {
                assert!(!reason.contains(private), "{private} in: {reason}");
            }
        }
    }

    #[test]
    fn a_node_that_is_gone_never_reads_as_protected() {
        let nodes = [node(0, "control-plane", NodeMode::Enforce, true)];
        let result = assess(environment(1), &[9], &nodes);
        assert!(!result.configured);
        assert_eq!(result.nodes[0].name, "node 9");
        assert!(!result.nodes[0].enforcing);
    }

    #[test]
    fn a_workload_that_runs_nowhere_is_assessed_against_every_node() {
        let mut removed = node(7, "old", NodeMode::Off, false);
        removed.status = "removed".to_string();
        let nodes = [
            node(0, "control-plane", NodeMode::Enforce, true),
            node(4, "worker-1", NodeMode::Off, true),
            removed,
        ];
        let result = assess(environment(1), &[], &nodes);
        assert!(!result.configured);
        assert!(!result.placed);
        assert_eq!(result.nodes.len(), 2, "a removed node is not a placement");
        let reason = result.reason.expect("a reason");
        assert!(reason.contains("is not running yet"), "{reason}");
        assert!(reason.contains("1 of 2 nodes"), "{reason}");

        let all = [node(0, "control-plane", NodeMode::Enforce, true)];
        assert!(assess(environment(1), &[], &all).configured);
    }

    #[test]
    fn the_instance_is_configured_only_when_every_node_enforces() {
        let nodes = [
            node(0, "control-plane", NodeMode::Enforce, true),
            node(4, "worker-1", NodeMode::Shadow, true),
        ];
        let result = assess_instance(&nodes);
        assert!(!result.configured);
        assert!(result
            .reason
            .is_some_and(|r| r.contains("1 of 2 nodes") && r.contains("worker-1 (shadow)")));
        assert_eq!(result.setup_path.as_deref(), Some(NODE_MODE_SETUP_PATH));

        let enforcing = [node(0, "control-plane", NodeMode::Enforce, true)];
        let result = assess_instance(&enforcing);
        assert!(result.configured);
        assert_eq!((result.reason, result.setup_path), (None, None));
    }

    /// A control plane that runs no workloads (the control-plane serve
    /// profile) is not a placement: leaving it off is no gap, and the
    /// operator is not told to enforce on it.
    #[test]
    fn a_control_plane_without_workloads_is_not_a_placement() {
        let nodes = [
            node(0, "control-plane", NodeMode::Off, true),
            node(4, "worker-1", NodeMode::Enforce, true),
        ];
        let candidates = placement_candidates(&nodes, false, None);
        let instance = assess_instance(&candidates);
        assert!(instance.configured, "{instance:?}");
        assert_eq!(instance.nodes.len(), 1);
        assert!(assess(environment(1), &[], &candidates).configured);

        // When it does run workloads, it is one of the candidates.
        let instance = assess_instance(&placement_candidates(&nodes, true, None));
        assert!(!instance.configured);
        assert!(instance
            .reason
            .is_some_and(|r| r.contains("control-plane (off)")));

        // No worker at all: nothing can enforce, and it says so.
        let alone = placement_candidates(&nodes[..1], false, None);
        let instance = assess_instance(&alone);
        assert!(!instance.configured);
        assert!(instance.nodes.is_empty());
    }

    /// The service applies the profile to unplaced workloads only: one that
    /// is placed on node 0 anyway is still reported there.
    #[test]
    fn a_placement_on_the_control_plane_is_still_reported() {
        let service = NetworkPolicyService::new(std::sync::Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        ))
        .with_control_plane_hosts_workloads(false);
        let nodes = [
            node(0, "control-plane", NodeMode::Off, true),
            node(4, "worker-1", NodeMode::Enforce, true),
        ];
        assert!(
            service
                .assess_placement(environment(1), &PlacementInputs::default(), &nodes)
                .configured
        );
        let on_control_plane = PlacementInputs {
            placed_on: vec![0],
            ..Default::default()
        };
        let placed = service.assess_placement(environment(1), &on_control_plane, &nodes);
        assert!(!placed.configured);
        assert_eq!(placed.nodes[0].node_id, 0);
    }

    /// No node filters what is not a container, so its node's mode never
    /// makes it read as enforced, and changing one is not offered as the fix.
    #[test]
    fn a_workload_outside_containers_never_reads_as_enforced() {
        let service = NetworkPolicyService::new(std::sync::Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        ));
        for (subject, says) in [
            (environment(1), "microVM"),
            (WorkloadRef::new(WorkloadKind::Sandbox, 1), "Docker"),
        ] {
            for mode in [NodeMode::Enforce, NodeMode::Off] {
                let nodes = [node(0, "control-plane", mode, true)];
                let inputs = PlacementInputs {
                    placed_on: vec![0],
                    outside_containers: true,
                    ..Default::default()
                };
                let answer = service.assess_placement(subject, &inputs, &nodes);
                assert!(!answer.configured);
                assert!(!answer.applying);
                assert!(answer.placed);
                assert_eq!(answer.nodes.len(), 1);
                assert_eq!(answer.setup_path, None);
                let reason = answer.reason.clone().unwrap();
                assert!(reason.contains(says), "{reason}");
                assert_eq!(answer.without_nodes().reason, Some(reason));
            }
        }
    }

    /// A deployment in progress starts containers before they are recorded,
    /// on any node it can land on: one there that does not enforce is a gap
    /// for as long as it runs, even though where it runs now enforces.
    #[test]
    fn a_deployment_in_progress_is_judged_where_it_can_land() {
        let service = NetworkPolicyService::new(std::sync::Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        ));
        let nodes = [
            node(0, "control-plane", NodeMode::Enforce, true),
            node(4, "worker-1", NodeMode::Off, true),
            node(5, "worker-2", NodeMode::Enforce, true),
        ];
        let running = PlacementInputs {
            placed_on: vec![5],
            ..Default::default()
        };
        assert!(
            service
                .assess_placement(environment(1), &running, &nodes)
                .configured
        );

        let deploying = PlacementInputs {
            deploying: true,
            ..running.clone()
        };
        let result = service.assess_placement(environment(1), &deploying, &nodes);
        assert!(!result.configured, "{result:?}");
        assert!(!result.placed);
        assert_eq!(
            result.nodes.iter().map(|n| n.node_id).collect::<Vec<_>>(),
            vec![0, 4, 5]
        );
        let reason = result.reason.unwrap_or_default();
        assert!(
            reason.contains("deployment of this environment is in progress"),
            "{reason}"
        );
        assert!(
            reason.contains("worker-1 (off)") && !reason.contains("worker-2"),
            "{reason}"
        );

        // Where it runs already does not enforce: that is the answer.
        let on_off = PlacementInputs {
            placed_on: vec![4],
            deploying: true,
            pinned: Some(vec![5]),
            ..Default::default()
        };
        let result = service.assess_placement(environment(1), &on_off, &nodes);
        assert!(!result.configured);
        assert!(result.placed);
        assert!(result
            .reason
            .is_some_and(|r| r.contains("This environment runs on worker-1 (off)")));

        // Nowhere it can land: the deployment fails, and where it runs stands.
        let here = assess(environment(1), &[5], &nodes);
        assert_eq!(assess_deploying(environment(1), here.clone(), &[]), here);
    }

    /// An environment pinned to nodes is judged only against them: a node
    /// it can never use does not make it read as unprotected.
    #[test]
    fn an_unplaced_environment_is_judged_against_its_pinned_nodes() {
        let nodes = [
            node(0, "control-plane", NodeMode::Off, true),
            node(4, "worker-1", NodeMode::Enforce, true),
            node(5, "worker-2", NodeMode::Off, true),
        ];
        let pinned = placement_candidates(&nodes, true, Some(&[4]));
        assert_eq!(pinned.len(), 1);
        let result = assess(environment(1), &[], &pinned);
        assert!(result.configured, "{result:?}");

        // Pinned to a node that does not enforce: named, and still a gap.
        let result = assess(
            environment(1),
            &[],
            &placement_candidates(&nodes, false, Some(&[5])),
        );
        assert!(!result.configured);
        assert!(result.reason.is_some_and(|r| r.contains("worker-2 (off)")));

        // Pinned to the control plane in a profile where it runs no
        // workloads: the scheduler refuses that target, so its enforcing
        // does not protect this environment.
        let nodes_cp_enforces = [
            node(0, "control-plane", NodeMode::Enforce, true),
            node(5, "worker-2", NodeMode::Off, true),
        ];
        assert!(placement_candidates(&nodes_cp_enforces, false, Some(&[0])).is_empty());
        let result = assess(
            environment(1),
            &[],
            &placement_candidates(&nodes_cp_enforces, false, Some(&[0])),
        );
        assert!(!result.configured, "{result:?}");
        // Named alongside a worker that enforces, the deployment is still
        // refused outright, so that worker is no protection either.
        let mixed = [
            node(0, "control-plane", NodeMode::Enforce, true),
            node(4, "worker-1", NodeMode::Enforce, true),
        ];
        assert!(placement_candidates(&mixed, false, Some(&[0, 4])).is_empty());
        assert!(
            !assess(
                environment(1),
                &[],
                &placement_candidates(&mixed, false, Some(&[0, 4]))
            )
            .configured
        );
        // Without node 0 in the pin, the worker counts.
        assert_eq!(placement_candidates(&mixed, false, Some(&[4])).len(), 1);
        // When it does run workloads, the pin is honoured.
        let result = assess(
            environment(1),
            &[],
            &placement_candidates(&nodes_cp_enforces, true, Some(&[0])),
        );
        assert!(result.configured, "{result:?}");

        // Pinned to a node that no longer exists: nothing can enforce.
        let result = assess(
            environment(1),
            &[],
            &placement_candidates(&nodes, true, Some(&[9])),
        );
        assert!(!result.configured);
        assert!(result.nodes.is_empty());
    }

    fn targets(nodes: &[i32]) -> DeploymentConfig {
        DeploymentConfig {
            target_nodes: Some(nodes.to_vec()),
            ..Default::default()
        }
    }

    /// A Compose stack goes back to its stored home whatever Target Nodes
    /// now say, so that home is what it is judged against.
    #[test]
    fn a_stored_compose_home_wins_over_target_nodes() {
        let env_targets = targets(&[4]);
        let project = targets(&[5]);
        assert_eq!(
            next_home(Some(Some(7)), Some(&env_targets), Some(&project)),
            Some(vec![7])
        );
        // `None` as the home is the control plane.
        assert_eq!(
            next_home(Some(None), Some(&env_targets), None),
            Some(vec![CONTROL_PLANE_NODE_ID])
        );
        // Without a stored home: the environment's targets, else the
        // project's; an empty list pins nothing.
        assert_eq!(
            next_home(None, Some(&env_targets), Some(&project)),
            Some(vec![4])
        );
        assert_eq!(
            next_home(None, Some(&targets(&[])), Some(&project)),
            Some(vec![5])
        );
        assert_eq!(next_home(None, None, None), None);

        // Home on a node that is off, new targets that enforce: still a gap.
        let nodes = [
            node(4, "worker-1", NodeMode::Enforce, true),
            node(7, "worker-home", NodeMode::Off, true),
        ];
        let home = next_home(Some(Some(7)), Some(&env_targets), None);
        let result = assess(
            environment(1),
            &[],
            &placement_candidates(&nodes, true, home.as_deref()),
        );
        assert!(!result.configured, "{result:?}");
        assert!(result
            .reason
            .is_some_and(|r| r.contains("worker-home (off)")));
    }
}
