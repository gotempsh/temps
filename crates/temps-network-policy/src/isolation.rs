// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Project isolation on the control plane (ADR-020 WS-3.2): what each node
//! is told, and what each node confirmed.
//!
//! The setting is `network_policy_settings.project_isolation`. A node does
//! as much of it as its own `network_policy_mode` allows
//! ([`SegmentationMode::on_node`]), so isolation is switched on per node with
//! the same control as everything else the node filters. Which workloads
//! belong together is read from what already says so: an environment's and a
//! sandbox's project, and the projects a service is linked to. Allow rules
//! between workloads open the pairs they name.
//!
//! A node counts as enforcing only while its last report says that it found
//! the rules in its kernel. The report has to match what the node was
//! answered in the same exchange: a node told to stop, or to start again, is
//! no longer taken at a word it gave before.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use sea_orm::{ColumnTrait, QueryFilter};
use sea_orm::{ConnectionTrait, DatabaseBackend, EntityTrait, FromQueryResult, Statement};
use temps_entities::network_policy_rules;
use temps_workload::{WorkloadKind, WorkloadRef};
use temps_workload_netpol::segmentation::MAX_FLOWS;
use temps_workload_netpol::{
    Action, Cidr, CrossProjectFlow, Direction, IdentityMap, NodeMode, OverlaySubnet,
    PolicySnapshot, SegmentAllow, SegmentMember, Segmentation, SegmentationMode,
    SegmentationReport,
};

use crate::enforcement::NODE_MODE_SETUP_PATH;
use crate::error::NetworkPolicyError;
use crate::model::{ParsedRule, PeerSpec};
use crate::service::{
    NetworkPolicyService, NodeModeEntry, CONTROL_PLANE_NODE_ID, ENFORCER_REPORT_TTL,
    MAX_REPORTED_ADDRESSES,
};

/// Longest problem text kept from a node.
const MAX_PROBLEM: usize = 500;

/// A node's last word on project isolation.
#[derive(Debug, Clone)]
pub(crate) struct IsolationReport {
    /// `None` from an agent that predates project isolation.
    report: Option<SegmentationReport>,
    /// What the node found in its kernel, when it is also what it was last
    /// told to have there.
    confirmed: Option<SegmentationMode>,
    seen: Instant,
}

pub(crate) type IsolationReports = std::sync::Mutex<HashMap<i32, IsolationReport>>;

/// Where one node stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeIsolationState {
    /// Nothing is asked of it, by the setting or by its own mode.
    Off,
    /// Asked, not confirmed yet.
    Pending,
    /// Confirmed: traffic between projects is listed and passes.
    Observing,
    /// Confirmed: traffic between projects is refused.
    Enforcing,
    /// It tried and could not.
    Failed,
    /// It never will as it is: a macOS worker, an older agent.
    Unsupported,
    /// Its agent has not reported lately.
    Unreachable,
}

impl NodeIsolationState {
    pub fn as_str(self) -> &'static str {
        match self {
            NodeIsolationState::Off => "off",
            NodeIsolationState::Pending => "pending",
            NodeIsolationState::Observing => "observing",
            NodeIsolationState::Enforcing => "enforcing",
            NodeIsolationState::Failed => "failed",
            NodeIsolationState::Unsupported => "unsupported",
            NodeIsolationState::Unreachable => "unreachable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeIsolation {
    pub node_id: i32,
    pub name: String,
    /// The node's network policy mode.
    pub mode: NodeMode,
    pub state: NodeIsolationState,
    /// Why the node does less than the setting asks for.
    pub reason: Option<String>,
    /// Containers next to this node's workloads that belong to no project
    /// and keep reaching them.
    pub unattributed_containers: u32,
}

/// Traffic between projects, with the names an operator knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedFlow {
    pub flow: CrossProjectFlow,
    pub from_name: String,
    pub to_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIsolation {
    pub mode: SegmentationMode,
    /// Every node confirmed that it refuses traffic between projects.
    pub isolated: bool,
    /// Why not; `None` when `isolated`.
    pub reason: Option<String>,
    pub setup_path: Option<String>,
    pub nodes: Vec<NodeIsolation>,
    /// Traffic between projects in the last hour, on every node.
    pub flows: Vec<NamedFlow>,
}

#[derive(Debug, FromQueryResult)]
struct MembershipRow {
    kind: String,
    id: i64,
    project_id: i32,
}

/// Every workload's projects. A workload not listed belongs to none.
const MEMBERSHIP_SQL: &str = "\
    SELECT 'deployment' AS kind, id::bigint AS id, project_id FROM environments \
    UNION ALL \
    SELECT 'service' AS kind, service_id::bigint AS id, project_id FROM project_services \
    UNION ALL \
    SELECT 'sandbox' AS kind, id::bigint AS id, project_id FROM sandboxes \
    WHERE status <> 'destroyed' AND project_id IS NOT NULL";

#[derive(Debug, FromQueryResult)]
struct NameRow {
    kind: String,
    id: i64,
    name: String,
}

const NAMES_SQL: &str = "\
    SELECT 'deployment' AS kind, e.id::bigint AS id, p.name || ' / ' || e.name AS name \
    FROM environments e JOIN projects p ON p.id = e.project_id \
    WHERE e.id::bigint = ANY($1) \
    UNION ALL \
    SELECT 'service' AS kind, s.id::bigint AS id, s.name AS name \
    FROM external_services s WHERE s.id::bigint = ANY($2) \
    UNION ALL \
    SELECT 'sandbox' AS kind, b.id::bigint AS id, b.name AS name \
    FROM sandboxes b WHERE b.id::bigint = ANY($3)";

fn members(rows: Vec<MembershipRow>) -> Vec<SegmentMember> {
    let mut members: BTreeMap<WorkloadRef, BTreeSet<i32>> = BTreeMap::new();
    for row in rows {
        let Ok(kind) = row.kind.parse::<WorkloadKind>() else {
            continue;
        };
        members
            .entry(WorkloadRef::new(kind, row.id))
            .or_default()
            .insert(row.project_id);
    }
    members
        .into_iter()
        .map(|(workload, projects)| SegmentMember { workload, projects })
        .collect()
}

/// The pairs that allow rules open. Either side's rule is enough: an egress
/// rule on one, or an ingress rule on the other. A CIDR or host rule names
/// no workload, so it opens nothing between projects.
fn allows(rules: &[ParsedRule]) -> Vec<SegmentAllow> {
    rules
        .iter()
        .filter(|rule| rule.action == Action::Allow)
        .filter_map(|rule| {
            let peer = match &rule.peer {
                PeerSpec::Service(id) => WorkloadRef::new(WorkloadKind::Service, *id),
                PeerSpec::Workload(workload) => *workload,
                PeerSpec::Cidr(_) | PeerSpec::Host(_) => return None,
            };
            let (from, to) = match rule.direction {
                Direction::Egress => (rule.subject, peer),
                Direction::Ingress => (peer, rule.subject),
            };
            Some(SegmentAllow {
                from,
                to,
                ports: rule.ports,
                protocol: rule.protocol,
            })
        })
        .collect()
}

/// What another node shares about its containers.
struct Elsewhere {
    node_id: i32,
    workloads: IdentityMap,
    platform: Vec<std::net::IpAddr>,
    attributed: bool,
}

/// Fills in the other nodes: their subnets, and whose addresses are in them.
/// A node may only name addresses of its own subnet, like in
/// `merge_observed`, so it can neither claim another node's workloads nor
/// declare them free to reach.
fn place(
    segmentation: &mut Segmentation,
    node_id: i32,
    subnets: &HashMap<i32, Cidr>,
    elsewhere: Vec<Elsewhere>,
) {
    segmentation.subnet = subnets.get(&node_id).copied();
    let mut attributed = BTreeSet::new();
    for mut node in elsewhere {
        let Some(subnet) = subnets.get(&node.node_id) else {
            continue;
        };
        if node.attributed {
            attributed.insert(node.node_id);
        }
        node.workloads
            .retain_addresses(|addr| subnet.contains(addr));
        segmentation.remote.extend(&node.workloads);
        segmentation
            .remote_platform
            .extend(node.platform.into_iter().filter(|a| subnet.contains(*a)));
    }
    segmentation.overlay = subnets
        .iter()
        .filter(|(id, _)| **id != node_id)
        .map(|(id, cidr)| OverlaySubnet {
            cidr: *cidr,
            attributed: attributed.contains(id),
        })
        .collect();
    segmentation.overlay.sort_by_key(|subnet| subnet.cidr);
    segmentation.remote_platform.sort_unstable();
    segmentation.remote_platform.dedup();
}

impl NetworkPolicyService {
    /// Records what a node said about project isolation, `asked` being what
    /// it is told to do in the same exchange. `report` is `None` for an
    /// agent that predates it.
    pub fn record_isolation(
        &self,
        node_id: i32,
        report: Option<SegmentationReport>,
        asked: SegmentationMode,
    ) {
        let report = report.map(|mut report| {
            let addresses = report.workloads.address_count() + report.platform.len();
            if addresses > MAX_REPORTED_ADDRESSES {
                tracing::warn!(
                    node_id,
                    addresses,
                    limit = MAX_REPORTED_ADDRESSES,
                    "node reported more container addresses than any node can hold; ignored"
                );
                report = SegmentationReport {
                    problem: Some(format!(
                        "The node reported {addresses} container addresses, more than the \
                         {MAX_REPORTED_ADDRESSES} the control plane accepts from one node"
                    )),
                    ..Default::default()
                };
            }
            report.flows.truncate(MAX_FLOWS);
            report.problem = report
                .problem
                .map(|problem| problem.chars().take(MAX_PROBLEM).collect());
            report
        });
        let confirmed = report
            .as_ref()
            .filter(|report| report.problem.is_none() && report.applied == asked)
            .map(|report| report.applied);
        let mut reports = self.isolation.lock().unwrap_or_else(|e| e.into_inner());
        if self.swept.isolation.due(!reports.contains_key(&node_id)) {
            reports.retain(|_, report| report.seen.elapsed() <= ENFORCER_REPORT_TTL);
        }
        reports.insert(
            node_id,
            IsolationReport {
                report,
                confirmed,
                seen: Instant::now(),
            },
        );
    }

    fn live_isolation(&self) -> HashMap<i32, IsolationReport> {
        let reports = self.isolation.lock().unwrap_or_else(|e| e.into_inner());
        reports
            .iter()
            .filter(|(_, report)| report.seen.elapsed() <= ENFORCER_REPORT_TTL)
            .map(|(id, report)| (*id, report.clone()))
            .collect()
    }

    /// A node's snapshot outside `off`: its policies, and project isolation
    /// while the setting asks for it.
    pub async fn enforced_snapshot(
        &self,
        node_id: i32,
    ) -> Result<PolicySnapshot, NetworkPolicyError> {
        let mut snapshot = self.node_snapshot(node_id).await?;
        let mode = self.instance_settings().await?.project_isolation;
        if mode != SegmentationMode::Off {
            snapshot.segmentation = Some(self.segmentation(node_id, mode, &snapshot).await?);
        }
        Ok(snapshot)
    }

    async fn segmentation(
        &self,
        node_id: i32,
        mode: SegmentationMode,
        snapshot: &PolicySnapshot,
    ) -> Result<Segmentation, NetworkPolicyError> {
        let rows: Vec<MembershipRow> = self
            .query("list the projects of every workload", MEMBERSHIP_SQL)
            .await?;
        let rules = network_policy_rules::Entity::find()
            .filter(network_policy_rules::Column::Action.eq("allow"))
            .filter(network_policy_rules::Column::PeerKind.is_in(["service", "workload"]))
            .all(self.db.as_ref())
            .await
            .map_err(NetworkPolicyError::db(
                "read the allow rules between workloads",
            ))?
            .iter()
            .map(ParsedRule::from_row)
            .collect::<Result<Vec<_>, _>>()?;
        let subnets = self.compute_subnets().await?;

        // Start from what the policies know of other nodes. A job there is
        // known by an id that says nothing about its project; the node's own
        // isolation report names whom it acts for.
        let mut remote = IdentityMap::new();
        for workload in snapshot.remote.workloads() {
            if workload.kind != WorkloadKind::Job {
                for addr in snapshot.remote.addresses(workload) {
                    remote.insert(*workload, addr);
                }
            }
        }
        let mut segmentation = Segmentation {
            mode,
            members: members(rows),
            allows: allows(&rules),
            remote,
            ..Default::default()
        };
        let elsewhere = self
            .live_isolation()
            .into_iter()
            .filter(|(id, _)| *id != node_id)
            .filter_map(|(node_id, live)| {
                let report = live.report?;
                Some(Elsewhere {
                    node_id,
                    // Only a node that keeps its own rules in step names
                    // every container within a pass of its start.
                    attributed: report.applied != SegmentationMode::Off,
                    workloads: report.workloads,
                    platform: report.platform,
                })
            })
            .collect();
        place(&mut segmentation, node_id, &subnets, elsewhere);
        Ok(segmentation)
    }

    /// Where the instance stands: the setting, every node, and what crossed
    /// projects lately.
    pub async fn project_isolation(&self) -> Result<ProjectIsolation, NetworkPolicyError> {
        let mode = self.instance_settings().await?.project_isolation;
        let nodes = self.node_modes().await?;
        let reports = self.live_isolation();
        let flows: BTreeSet<CrossProjectFlow> = reports
            .values()
            .filter_map(|live| live.report.as_ref())
            .flat_map(|report| report.flows.iter().cloned())
            .take(MAX_FLOWS * 10)
            .collect();
        let flows = self
            .name_flows(flows.into_iter().take(MAX_FLOWS).collect())
            .await?;
        Ok(assess(
            mode,
            nodes.iter().filter(|node| {
                node.status != "removed"
                    && (self.control_plane_hosts_workloads || node.node_id != CONTROL_PLANE_NODE_ID)
            }),
            &reports,
            flows,
        ))
    }

    async fn name_flows(
        &self,
        flows: Vec<CrossProjectFlow>,
    ) -> Result<Vec<NamedFlow>, NetworkPolicyError> {
        if flows.is_empty() {
            return Ok(Vec::new());
        }
        let ids = |kind: WorkloadKind| -> Vec<i64> {
            flows
                .iter()
                .flat_map(|flow| [flow.from, flow.to])
                .filter(|workload| workload.kind == kind)
                .map(|workload| workload.id)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                NAMES_SQL,
                [
                    ids(WorkloadKind::Deployment).into(),
                    ids(WorkloadKind::Service).into(),
                    ids(WorkloadKind::Sandbox).into(),
                ],
            ))
            .await
            .and_then(|rows| {
                rows.iter()
                    .map(|row| NameRow::from_query_result(row, ""))
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(NetworkPolicyError::db(
                "name the workloads that crossed projects",
            ))?;
        let names: HashMap<WorkloadRef, String> = rows
            .into_iter()
            .filter_map(|row| Some((WorkloadRef::new(row.kind.parse().ok()?, row.id), row.name)))
            .collect();
        let name = |workload: &WorkloadRef| {
            names
                .get(workload)
                .cloned()
                .unwrap_or_else(|| workload.to_string())
        };
        Ok(flows
            .into_iter()
            .map(|flow| NamedFlow {
                from_name: name(&flow.from),
                to_name: name(&flow.to),
                flow,
            })
            .collect())
    }
}

/// Where one node stands. Pure, so every case is tested without a database.
fn assess_node(
    asked: SegmentationMode,
    node: &NodeModeEntry,
    live: Option<&IsolationReport>,
) -> NodeIsolation {
    let report = live.and_then(|live| live.report.as_ref());
    let wanted = asked.on_node(node.mode);
    let (state, reason) = if asked == SegmentationMode::Off {
        (NodeIsolationState::Off, None)
    } else if !node.supports_enforcement {
        (
            NodeIsolationState::Unreachable,
            node.enforcement_unavailable_reason.clone(),
        )
    } else if let Some(report) = report.filter(|report| report.unsupported) {
        (NodeIsolationState::Unsupported, report.problem.clone())
    } else if live.is_some() && report.is_none() {
        (
            NodeIsolationState::Unsupported,
            Some(
                "This node's agent predates project isolation. Upgrade and restart `temps agent` \
                 on the node."
                    .to_string(),
            ),
        )
    } else if wanted == SegmentationMode::Off {
        (
            NodeIsolationState::Off,
            Some(
                "The node's network policy mode is off, so it filters nothing. Set it to Shadow \
                 to observe, or Enforce to isolate."
                    .to_string(),
            ),
        )
    } else if let Some(problem) = report.and_then(|report| report.problem.clone()) {
        (NodeIsolationState::Failed, Some(problem))
    } else if live.and_then(|live| live.confirmed) != Some(wanted) {
        (
            NodeIsolationState::Pending,
            Some("The node has not confirmed that the rules are in its kernel yet.".to_string()),
        )
    } else if wanted == SegmentationMode::Enforce {
        (NodeIsolationState::Enforcing, None)
    } else {
        (
            NodeIsolationState::Observing,
            (asked == SegmentationMode::Enforce).then(|| {
                "The node's network policy mode is Shadow, so it only observes. Set it to \
                 Enforce to isolate."
                    .to_string()
            }),
        )
    };
    NodeIsolation {
        node_id: node.node_id,
        name: node.name.clone(),
        mode: node.mode,
        state,
        reason,
        unattributed_containers: report.map_or(0, |report| report.platform_containers),
    }
}

fn assess<'a>(
    mode: SegmentationMode,
    nodes: impl Iterator<Item = &'a NodeModeEntry>,
    reports: &HashMap<i32, IsolationReport>,
    flows: Vec<NamedFlow>,
) -> ProjectIsolation {
    let mut nodes: Vec<NodeIsolation> = nodes
        .map(|node| assess_node(mode, node, reports.get(&node.node_id)))
        .collect();
    nodes.sort_by_key(|node| node.node_id);
    let open: Vec<String> = nodes
        .iter()
        .filter(|node| node.state != NodeIsolationState::Enforcing)
        .map(|node| format!("{} ({})", node.name, node.state.as_str()))
        .collect();
    let reason = match mode {
        SegmentationMode::Off => Some(
            "Project isolation is off: workloads of different projects on the same node or \
             overlay network can open connections to each other."
                .to_string(),
        ),
        SegmentationMode::Observe => Some(
            "Project isolation is observing: traffic between projects is listed, and passes."
                .to_string(),
        ),
        SegmentationMode::Enforce if nodes.is_empty() => {
            Some("No node runs workloads, so there is nothing to isolate yet.".to_string())
        }
        SegmentationMode::Enforce if open.is_empty() => None,
        SegmentationMode::Enforce => Some(format!(
            "{} of {} nodes do not isolate projects: {}. Workloads there may still reach other \
             projects.",
            open.len(),
            nodes.len(),
            open.join(", ")
        )),
    };
    let isolated = reason.is_none();
    ProjectIsolation {
        mode,
        isolated,
        reason,
        setup_path: (!isolated).then(|| NODE_MODE_SETUP_PATH.to_string()),
        nodes,
        flows,
    }
}

#[cfg(test)]
mod tests;
