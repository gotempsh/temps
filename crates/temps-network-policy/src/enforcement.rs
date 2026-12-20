// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What is actually enforced for a workload.
//!
//! A profile and its rules are data: they filter traffic only on a node
//! whose mode is `enforce` and whose enforcer is running. A node in `off` or
//! `shadow` filters nothing, so a restricted environment placed on one is as
//! open as before. This module answers, for one workload, "do the nodes it
//! runs on enforce?", so the place where a profile is set can say so instead
//! of implying protection that is not there.
//!
//! The answer is about the nodes, not about the profile: it reads the same
//! for an open workload, so an operator sees it *before* restricting one.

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
    /// The mode is `enforce` and the node's enforcer is running.
    pub enforcing: bool,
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
    pub nodes: Vec<EnforcementNode>,
}

impl EnforcementNode {
    fn from_entry(entry: &NodeModeEntry) -> Self {
        Self {
            node_id: entry.node_id,
            name: entry.name.clone(),
            mode: entry.mode,
            enforcing: entry.mode == NodeMode::Enforce && entry.supports_enforcement,
        }
    }

    /// `worker-2 (off)`, or `worker-2 (enforce, no enforcer running)` for a
    /// stored `enforce` on a node whose agent reports none.
    fn describe(&self) -> String {
        if self.mode == NodeMode::Enforce && !self.enforcing {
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

    let open: Vec<String> = listed
        .iter()
        .filter(|n| !n.enforcing)
        .map(EnforcementNode::describe)
        .collect();
    if open.is_empty() && !listed.is_empty() {
        return Enforcement {
            configured: true,
            reason: None,
            setup_path: None,
            placed,
            nodes: listed,
        };
    }
    let reason = if listed.is_empty() {
        format!("No node is available to enforce this {noun}'s network policy.")
    } else if placed {
        format!(
            "This {noun} runs on {}, where network policy is not enforced: its profile and \
             rules are stored but filter nothing there. Set the node's mode to Enforce.",
            open.join(", ")
        )
    } else {
        format!(
            "This {noun} is not running yet, and {} of {} nodes do not enforce network policy \
             ({}). Placed on one of them, its profile and rules filter nothing. Set every node's \
             mode to Enforce.",
            open.len(),
            listed.len(),
            open.join(", ")
        )
    };
    Enforcement {
        configured: false,
        reason: Some(reason),
        setup_path: Some(NODE_MODE_SETUP_PATH.to_string()),
        placed,
        nodes: listed,
    }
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
    let open: Vec<String> = landing
        .iter()
        .filter(|n| !n.enforcing)
        .map(EnforcementNode::describe)
        .collect();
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
    Enforcement {
        configured: false,
        reason: Some(format!(
            "A deployment of this {} is in progress and can start its new containers on {}, \
             where network policy is not enforced: until it finishes, its profile and rules \
             filter nothing there. Set every node's mode to Enforce.",
            subject_noun(subject.kind),
            open.join(", ")
        )),
        setup_path: Some(NODE_MODE_SETUP_PATH.to_string()),
        placed: false,
        nodes,
    }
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
    let open: Vec<String> = listed
        .iter()
        .filter(|n| !n.enforcing)
        .map(EnforcementNode::describe)
        .collect();
    if open.is_empty() && !listed.is_empty() {
        return Enforcement {
            configured: true,
            reason: None,
            setup_path: None,
            placed: false,
            nodes: listed,
        };
    }
    Enforcement {
        configured: false,
        reason: Some(format!(
            "{} of {} nodes do not enforce network policy ({}). A restricted environment \
             placed on one of them reaches everything an open one does. Set every node's mode \
             to Enforce.",
            open.len(),
            listed.len(),
            open.join(", ")
        )),
        setup_path: Some(NODE_MODE_SETUP_PATH.to_string()),
        placed: false,
        nodes: listed,
    }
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
    /// Where it lands next (see [`next_home`]), when that matters: it runs
    /// nowhere yet, or a deployment is in progress.
    pub pinned: Option<Vec<i32>>,
    /// A deployment of this environment is in progress.
    pub deploying: bool,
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
        let nodes = self.node_modes().await?;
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
        let deploying = !placed_on.is_empty() && self.deployment_in_flight(subject).await?;
        // Where a deployment in progress lands is where an unplaced one would.
        let pinned = self
            .pinned_nodes(subject, if deploying { &[] } else { &placed_on })
            .await?;
        Ok(PlacementInputs {
            placed_on,
            pinned,
            deploying,
        })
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
    /// placed.
    pub async fn instance_enforcement(&self) -> Result<Enforcement, NetworkPolicyError> {
        let nodes = self.node_modes().await?;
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
            supports_enforcement: supports,
            enforcement_unavailable_reason: None,
            backend: None,
        }
    }

    fn environment(id: i64) -> WorkloadRef {
        WorkloadRef::new(WorkloadKind::Deployment, id)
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

        // Pinned to nodes that enforce, it cannot land on worker-1.
        let pinned = PlacementInputs {
            pinned: Some(vec![5]),
            ..deploying.clone()
        };
        assert!(
            service
                .assess_placement(environment(1), &pinned, &nodes)
                .configured
        );

        // Where it runs already does not enforce: that is the answer.
        let on_off = PlacementInputs {
            placed_on: vec![4],
            deploying: true,
            pinned: Some(vec![5]),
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
