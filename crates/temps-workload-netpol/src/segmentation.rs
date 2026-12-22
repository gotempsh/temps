// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Project isolation (ADR-020 WS-3.2): workloads of different projects do
//! not reach each other unless something allows it.
//!
//! It is a second condition next to a workload's own policy, never a
//! replacement: a packet passes when the policy lets it through *and* the
//! two ends may talk. Two workloads may talk when they are the same workload,
//! when they share a project (an environment's own, a managed service's
//! linked ones), or when an allow rule of `network_policy_rules` names the
//! pair.
//!
//! One nftables ruleset serves both datapaths. The eBPF programs decide per
//! container and direction from a compiled plan, and a node may run either
//! backend; the question here is only about pairs of addresses crossing the
//! node, which the `forward` hook sees the same way on both.
//!
//! The rules, for a node that hosts `deployment/1` and `service/9` of
//! project 1 and `deployment/2` of project 2:
//!
//! ```text
//! chain segments {
//!   type filter hook forward priority -190; policy accept;
//!   counter comment "temps-segments enforce 5f0c…"       # proof it is ours
//!   ip saddr @seg_system_v4 return                        # proxies, health checks
//!   ip saddr @seg_local_v4 ip saddr != @seg_seen_v4 ip daddr @seg_inside_v4 goto seg_held
//!   ip daddr @seg_local_v4 ip daddr != @seg_seen_v4 ip saddr @seg_inside_v4 goto seg_held
//!   ip saddr vmap @seg_from_v4                            # goto seg_from_0 …
//!   ip daddr vmap @seg_to_v4
//! }
//! chain seg_from_0 {
//!   ip daddr @seg_peers_0_v4 return
//!   ip daddr @seg_workloads_v4 goto seg_blocked
//!   …
//! }
//! ```
//!
//! - **Stateless**: every packet is judged, not only the first, so a
//!   connection that was open when isolation is turned on is cut too.
//! - **Two lookups per packet**, whatever the number of projects: the maps
//!   send a source or destination to the one chain of its group.
//! - **Held**: a container this node has not identified yet is not let
//!   through on the guess that it is harmless. Its packets are dropped (not
//!   rejected, so a connecting client simply retries) until the next pass
//!   names it, which a container event triggers at once.
//! - **What the host sends** (its proxy, its health checks) passes `output`
//!   and what it receives (DNS, the internal proxy) passes `input`: neither
//!   is seen here.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::{self, Write as _};
use std::net::IpAddr;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use temps_workload::{WorkloadKind, WorkloadRef};

use crate::enforcer::{identify, NodeMode, ObservedContainer, ENVIRONMENT_LABEL};
use crate::identity::IdentityMap;
use crate::nft::{l4_match, HOOK_PRIORITY};
use crate::rule::{Cidr, L4Protocol, PortRange};

/// What the instance asks its nodes to do about traffic between projects.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SegmentationMode {
    /// Nothing: workloads of different projects reach each other.
    #[default]
    Off,
    /// Traffic between projects is counted and listed, and passes.
    Observe,
    /// Traffic between projects is refused.
    Enforce,
}

impl SegmentationMode {
    pub const ALL: [SegmentationMode; 3] = [
        SegmentationMode::Off,
        SegmentationMode::Observe,
        SegmentationMode::Enforce,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            SegmentationMode::Off => "off",
            SegmentationMode::Observe => "observe",
            SegmentationMode::Enforce => "enforce",
        }
    }

    /// What a node in `node` mode does when the instance asks for `self`.
    /// The node's mode is the ceiling: an operator who has not let a node
    /// filter anything has not let this filter either, and a node that only
    /// shadows only observes.
    pub fn on_node(self, node: NodeMode) -> SegmentationMode {
        match node {
            NodeMode::Off => SegmentationMode::Off,
            NodeMode::Shadow => self.min(SegmentationMode::Observe),
            NodeMode::Enforce => self,
        }
    }
}

impl fmt::Display for SegmentationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown project isolation mode '{value}'; expected off, observe or enforce")]
pub struct UnknownSegmentationMode {
    pub value: String,
}

impl FromStr for SegmentationMode {
    type Err = UnknownSegmentationMode;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        SegmentationMode::ALL
            .into_iter()
            .find(|mode| mode.as_str() == value)
            .ok_or_else(|| UnknownSegmentationMode {
                value: value.to_string(),
            })
    }
}

/// The projects a workload belongs to. A managed service linked to two
/// projects belongs to both, which does not connect those projects to each
/// other. A workload with none (an unlinked service, a sandbox without a
/// project) reaches only itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentMember {
    pub workload: WorkloadRef,
    pub projects: BTreeSet<i32>,
}

/// An allow rule that crosses projects: `from` may open connections to `to`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SegmentAllow {
    pub from: WorkloadRef,
    pub to: WorkloadRef,
    pub ports: Option<PortRange>,
    pub protocol: L4Protocol,
}

/// Another node's workload subnet on the overlay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlaySubnet {
    pub cidr: Cidr,
    /// That node names every container it runs, so an address in here that
    /// nobody has named belongs to a container that just started.
    pub attributed: bool,
}

/// What the control plane tells a node about project isolation. Sent only
/// to nodes outside `off`, and only while the setting is not `off`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Segmentation {
    /// The instance's setting; see [`SegmentationMode::on_node`].
    pub mode: SegmentationMode,
    pub members: Vec<SegmentMember>,
    pub allows: Vec<SegmentAllow>,
    /// This node's own subnet on the overlay.
    pub subnet: Option<Cidr>,
    /// Every other node's.
    pub overlay: Vec<OverlaySubnet>,
    /// Workloads on other nodes, by the workload they act for ([`tenant`]).
    pub remote: IdentityMap,
    /// Containers on other nodes that act for no workload.
    pub remote_platform: Vec<IpAddr>,
}

/// A Docker network this node's workloads are attached to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadNetwork {
    pub name: String,
    /// The bridge interface, when known.
    pub bridge: Option<String>,
    pub subnets: Vec<Cidr>,
}

/// Traffic between projects, as the kernel counted it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CrossProjectFlow {
    pub from: WorkloadRef,
    pub to: WorkloadRef,
    pub protocol: String,
    pub port: u16,
}

/// Most distinct flows a node keeps and reports.
pub const MAX_FLOWS: usize = 100;

/// Where a node stands on project isolation: part of every
/// [`crate::enforcer::NodePolicyReport`]. Absent from an agent that predates
/// it, which is how the control plane tells one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SegmentationReport {
    /// What is in the kernel, read back from it on the node's last pass.
    /// Never what was asked for: `off` until the rules were found in place.
    pub applied: SegmentationMode,
    /// Why `applied` is less than what was asked for, when it is.
    pub problem: Option<String>,
    /// The node can never apply it, as opposed to not yet.
    pub unsupported: bool,
    /// This node's containers by the workload they act for ([`tenant`]).
    pub workloads: IdentityMap,
    /// Addresses of containers that act for no workload: helpers, backups,
    /// whatever else runs on the node. They keep today's reach.
    pub platform: Vec<IpAddr>,
    /// How many such containers share a network with this node's workloads.
    pub platform_containers: u32,
    /// Traffic between projects seen in the last hour.
    pub flows: Vec<CrossProjectFlow>,
}

/// The workload a container acts for as far as projects go. A project's
/// scheduled job is an instance of `job/<id>`, whose id says nothing about
/// a project, but it runs that project's code and carries its environment:
/// it belongs where the environment does. A job without one (a backup or a
/// restore, which must reach the service it works on) acts for no project.
pub fn tenant(
    container: &ObservedContainer,
    container_names: &HashMap<String, WorkloadRef>,
) -> Option<WorkloadRef> {
    let workload = identify(container, container_names)?;
    if workload.kind != WorkloadKind::Job {
        return Some(workload);
    }
    container
        .labels
        .get(ENVIRONMENT_LABEL)
        .and_then(|id| id.parse::<i64>().ok())
        .map(|id| WorkloadRef::new(WorkloadKind::Deployment, id))
}

/// This node's containers, split by [`tenant`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tenants {
    pub workloads: IdentityMap,
    pub platform: BTreeSet<IpAddr>,
    pub platform_containers: u32,
    /// Names of the networks a workload is attached to.
    pub networks: BTreeSet<String>,
}

impl Tenants {
    pub fn observe(
        containers: &[ObservedContainer],
        container_names: &HashMap<String, WorkloadRef>,
    ) -> Self {
        let mut out = Tenants::default();
        let owners: Vec<Option<WorkloadRef>> = containers
            .iter()
            .map(|container| tenant(container, container_names))
            .collect();
        for (container, owner) in containers.iter().zip(&owners) {
            let Some(owner) = owner else { continue };
            for endpoint in &container.endpoints {
                let addresses = endpoint_addresses(endpoint);
                if !addresses.is_empty() {
                    out.networks.insert(endpoint.network.clone());
                }
                for addr in addresses {
                    out.workloads.insert(*owner, addr);
                }
            }
        }
        for (container, owner) in containers.iter().zip(&owners) {
            if owner.is_some() {
                continue;
            }
            // Every address, wherever it is: one left out would look like a
            // container that just started, and be held.
            out.platform
                .extend(container.endpoints.iter().flat_map(endpoint_addresses));
            if container
                .endpoints
                .iter()
                .any(|endpoint| out.networks.contains(&endpoint.network))
            {
                out.platform_containers += 1;
            }
        }
        out
    }
}

fn endpoint_addresses(endpoint: &crate::enforcer::Endpoint) -> Vec<IpAddr> {
    endpoint
        .ipv4
        .map(IpAddr::V4)
        .into_iter()
        .chain(endpoint.ipv6.map(IpAddr::V6))
        .collect()
}

/// Everything the rules of one node are compiled from.
#[derive(Debug, Clone, Copy)]
pub struct SegmentInput<'a> {
    pub mode: SegmentationMode,
    pub segmentation: &'a Segmentation,
    pub tenants: &'a Tenants,
    pub networks: &'a [WorkloadNetwork],
    /// Host addresses of other nodes and whatever else dials workloads on
    /// the platform's behalf.
    pub system: &'a [Cidr],
}

/// One node's compiled rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SegmentRules {
    /// Sets, maps and chains, to put in the node table.
    pub body: String,
    /// Who holds each address, to name the flows the kernel lists.
    pub owners: HashMap<IpAddr, WorkloadRef>,
    /// Whether a workload network has IPv6.
    pub ipv6: bool,
}

/// The names of one address family in the generated rules.
struct Family {
    ip: &'static str,
    kind: &'static str,
    suffix: &'static str,
    v4: bool,
    /// Where one packet reaches every container on a bridge.
    group: &'static str,
}

const FAMILIES: [Family; 2] = [
    Family {
        ip: "ip",
        kind: "ipv4_addr",
        suffix: "v4",
        v4: true,
        group: "{ 224.0.0.0/4, 255.255.255.255 }",
    },
    Family {
        ip: "ip6",
        kind: "ipv6_addr",
        suffix: "v6",
        v4: false,
        group: "ff00::/8",
    },
];

const FLOW_SET: &str = "seg_flows";

/// Compiles the isolation rules of one node.
pub fn compile(input: SegmentInput<'_>) -> SegmentRules {
    let SegmentInput {
        mode,
        segmentation,
        tenants,
        networks,
        system,
    } = input;
    if mode == SegmentationMode::Off {
        return SegmentRules::default();
    }

    let mut local_nets: BTreeSet<Cidr> = networks
        .iter()
        .flat_map(|network| network.subnets.iter().copied())
        .collect();
    local_nets.extend(segmentation.subnet);
    let is_system = |addr: IpAddr| system.iter().any(|cidr| cidr.contains(addr));
    // What this node sees is authoritative for its own subnets: a remote
    // record of an address in one of them is stale.
    let is_remote =
        |addr: IpAddr| !is_system(addr) && !local_nets.iter().any(|cidr| cidr.contains(addr));

    let mut holders: BTreeMap<WorkloadRef, BTreeSet<IpAddr>> = BTreeMap::new();
    for workload in tenants.workloads.workloads() {
        holders
            .entry(*workload)
            .or_default()
            .extend(tenants.workloads.addresses(workload));
    }
    let local: BTreeSet<WorkloadRef> = holders.keys().copied().collect();
    for workload in segmentation.remote.workloads() {
        let addresses: Vec<IpAddr> = segmentation
            .remote
            .addresses(workload)
            .filter(|addr| is_remote(*addr))
            .collect();
        if !addresses.is_empty() {
            holders.entry(*workload).or_default().extend(addresses);
        }
    }
    let known_elsewhere: BTreeSet<IpAddr> = segmentation
        .remote_platform
        .iter()
        .copied()
        .filter(|addr| is_remote(*addr))
        .collect();

    let projects: HashMap<WorkloadRef, &BTreeSet<i32>> = segmentation
        .members
        .iter()
        .map(|member| (member.workload, &member.projects))
        .collect();
    let none = BTreeSet::new();
    let projects_of = |workload: &WorkloadRef| projects.get(workload).copied().unwrap_or(&none);
    let share =
        |a: &WorkloadRef, b: &WorkloadRef| a == b || !projects_of(a).is_disjoint(projects_of(b));

    // Workloads of the same projects reach the same peers: one group each.
    let mut groups: BTreeMap<(BTreeSet<i32>, Option<WorkloadRef>), Vec<WorkloadRef>> =
        BTreeMap::new();
    for workload in &local {
        let of = projects_of(workload).clone();
        let alone = of.is_empty().then_some(*workload);
        groups.entry((of, alone)).or_default().push(*workload);
    }

    let mut sets = String::new();
    let mut base = String::new();
    let mut chains = String::new();
    let owners: HashMap<IpAddr, WorkloadRef> = holders
        .iter()
        .flat_map(|(workload, addrs)| addrs.iter().map(|addr| (*addr, *workload)))
        .collect();

    for family in &FAMILIES {
        let Family { ip, suffix, .. } = family;
        let seen = tenants
            .platform
            .iter()
            .copied()
            .chain(
                local
                    .iter()
                    .flat_map(|w| tenants.workloads.addresses(w).collect::<Vec<_>>()),
            )
            .collect::<BTreeSet<_>>();
        write_addresses(&mut sets, family, "seg_seen", &seen);
        write_addresses(
            &mut sets,
            family,
            "seg_workloads",
            &owners.keys().copied().collect(),
        );
        write_addresses(&mut sets, family, "seg_elsewhere", &known_elsewhere);
        write_networks(
            &mut sets,
            family,
            "seg_system",
            &system.iter().copied().collect(),
        );
        write_networks(&mut sets, family, "seg_local", &local_nets);
        write_networks(
            &mut sets,
            family,
            "seg_inside",
            &local_nets
                .iter()
                .copied()
                .chain(segmentation.overlay.iter().map(|subnet| subnet.cidr))
                .collect(),
        );
        write_networks(
            &mut sets,
            family,
            "seg_attributed",
            &segmentation
                .overlay
                .iter()
                .filter(|subnet| subnet.attributed)
                .map(|subnet| subnet.cidr)
                .collect(),
        );
        let _ = writeln!(
            sets,
            "\tset {FLOW_SET}_{suffix} {{ type {0} . {0} . inet_proto . inet_service; size 4096; flags dynamic,timeout; timeout 1h; }}",
            family.kind
        );
        for direction in ["from", "to"] {
            let elements: Vec<String> = groups
                .values()
                .enumerate()
                .flat_map(|(index, workloads)| {
                    workloads
                        .iter()
                        .flat_map(|w| tenants.workloads.addresses(w).collect::<Vec<_>>())
                        .filter(|addr| addr.is_ipv4() == family.v4)
                        .map(move |addr| format!("{addr} : goto seg_{direction}_{index}"))
                        .collect::<Vec<_>>()
                })
                .collect();
            let _ = writeln!(
                sets,
                "\tmap seg_{direction}_{suffix} {{ type {} : verdict;{} }}",
                family.kind,
                elements_clause(&elements)
            );
        }

        let _ = writeln!(base, "\t\t{ip} saddr @seg_system_{suffix} return");
        let _ = writeln!(
            base,
            "\t\t{ip} saddr @seg_local_{suffix} {ip} saddr != @seg_seen_{suffix} {ip} daddr @seg_inside_{suffix} goto seg_held"
        );
        let _ = writeln!(
            base,
            "\t\t{ip} daddr @seg_local_{suffix} {ip} daddr != @seg_seen_{suffix} {ip} saddr @seg_inside_{suffix} goto seg_held"
        );
        let mut written = BTreeSet::new();
        for allow in &segmentation.allows {
            if share(&allow.from, &allow.to)
                || !(local.contains(&allow.from) || local.contains(&allow.to))
            {
                continue;
            }
            for rule in allow_rules(family, allow, &holders) {
                if written.insert(rule.clone()) {
                    let _ = writeln!(base, "\t\t{rule}");
                }
            }
        }
    }

    // Every IPv6 container has a link-local address nobody assigned it, so
    // nothing can say whose it is. Neighbour discovery keeps working.
    let ipv6 = local_nets.iter().any(|cidr| !cidr.is_ipv4());
    let bridges: BTreeSet<&str> = networks
        .iter()
        .filter(|network| network.subnets.iter().any(|cidr| !cidr.is_ipv4()))
        .filter_map(|network| network.bridge.as_deref())
        .filter(|name| is_interface_name(name))
        .collect();
    if !bridges.is_empty() {
        let names: Vec<String> = bridges.iter().map(|name| format!("\"{name}\"")).collect();
        let _ = writeln!(
            base,
            "\t\tiifname {{ {} }} ip6 saddr fe80::/10 meta l4proto != ipv6-icmp goto seg_blocked",
            names.join(", ")
        );
    }
    for family in &FAMILIES {
        let Family { ip, suffix, .. } = family;
        let _ = writeln!(base, "\t\t{ip} saddr vmap @seg_from_{suffix}");
    }
    for family in &FAMILIES {
        let Family { ip, suffix, .. } = family;
        let _ = writeln!(base, "\t\t{ip} daddr vmap @seg_to_{suffix}");
    }

    for (index, ((of, alone), _)) in groups.iter().enumerate() {
        let peers: BTreeSet<IpAddr> = holders
            .iter()
            .filter(|(workload, _)| match alone {
                Some(only) => *workload == only,
                None => !of.is_disjoint(projects_of(workload)),
            })
            .flat_map(|(_, addrs)| addrs.iter().copied())
            .collect();
        let mut from = String::new();
        let mut to = String::new();
        for family in &FAMILIES {
            let Family {
                ip, suffix, group, ..
            } = family;
            write_addresses(&mut sets, family, &format!("seg_peers_{index}"), &peers);
            let _ = writeln!(from, "\t\t{ip} daddr @seg_peers_{index}_{suffix} return");
            let _ = writeln!(
                from,
                "\t\t{ip} daddr @seg_workloads_{suffix} goto seg_blocked"
            );
            let _ = writeln!(
                from,
                "\t\t{ip} daddr @seg_elsewhere_{suffix} return\n\t\t{ip} daddr @seg_system_{suffix} return"
            );
            let _ = writeln!(
                from,
                "\t\t{ip} daddr @seg_attributed_{suffix} goto seg_held"
            );
            let _ = writeln!(
                from,
                "\t\t{ip} daddr {group} meta l4proto udp goto seg_blocked"
            );
            let _ = writeln!(to, "\t\t{ip} saddr @seg_peers_{index}_{suffix} return");
            let _ = writeln!(
                to,
                "\t\t{ip} saddr @seg_workloads_{suffix} goto seg_blocked"
            );
        }
        let _ = write!(
            chains,
            "\tchain seg_from_{index} {{\n{from}\t}}\n\tchain seg_to_{index} {{\n{to}\t}}\n"
        );
    }

    let (refuse, hold) = match mode {
        SegmentationMode::Enforce => (
            "\t\tcounter reject with icmpx type admin-prohibited\n",
            "\t\tcounter drop\n",
        ),
        SegmentationMode::Off | SegmentationMode::Observe => ("\t\tcounter\n", "\t\tcounter\n"),
    };
    let mut blocked = String::new();
    for family in &FAMILIES {
        let Family { ip, suffix, .. } = family;
        // Its own rule: a full set must never decide what happens next.
        let _ = writeln!(
            blocked,
            "\t\tct direction original meta l4proto {{ tcp, udp }} update @{FLOW_SET}_{suffix} {{ {ip} saddr . {ip} daddr . meta l4proto . th dport }}"
        );
    }
    let mut body = sets;
    let _ = write!(
        body,
        "\tchain seg_held {{\n{hold}\t}}\n\tchain seg_blocked {{\n{blocked}{refuse}\t}}\n{chains}"
    );
    let _ = write!(
        body,
        "\tchain segments {{\n\t\ttype filter hook forward priority {HOOK_PRIORITY}; policy accept;\n\t\t{MARKER_LINE}\n{base}\t}}\n"
    );
    SegmentRules { body, owners, ipv6 }
}

/// Stands where the marker goes until the digest is known.
const MARKER_LINE: &str = "counter comment \"temps-segments\"";

/// `ruleset` with its own digest in the marker rule, and the text that
/// proves, in a listing of the table, that this very ruleset is in force.
/// Reading it back finds a flush by someone else, a table another version
/// wrote and a reboot, all the same way.
pub fn mark(ruleset: &str, mode: SegmentationMode) -> (String, String) {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ruleset.hash(&mut hasher);
    let marker = format!("temps-segments {mode} {:016x}", hasher.finish());
    let line = format!("counter comment \"{marker}\"");
    (ruleset.replacen(MARKER_LINE, &line, 1), marker)
}

fn elements_clause(elements: &[String]) -> String {
    if elements.is_empty() {
        String::new()
    } else {
        format!(" elements = {{ {} }};", elements.join(", "))
    }
}

fn write_addresses(out: &mut String, family: &Family, name: &str, addrs: &BTreeSet<IpAddr>) {
    let elements: Vec<String> = addrs
        .iter()
        .filter(|addr| addr.is_ipv4() == family.v4)
        .map(ToString::to_string)
        .collect();
    let _ = writeln!(
        out,
        "\tset {name}_{} {{ type {};{} }}",
        family.suffix,
        family.kind,
        elements_clause(&elements)
    );
}

fn write_networks(out: &mut String, family: &Family, name: &str, networks: &BTreeSet<Cidr>) {
    let elements: Vec<String> = networks
        .iter()
        .filter(|cidr| cidr.is_ipv4() == family.v4)
        .map(ToString::to_string)
        .collect();
    let _ = writeln!(
        out,
        "\tset {name}_{} {{ type {}; flags interval; auto-merge;{} }}",
        family.suffix,
        family.kind,
        elements_clause(&elements)
    );
}

/// The rules of one allow: what `from` opens, and the replies to it. A
/// reply is recognised by its connection, not by its port alone, so the
/// allowed side cannot use the port to open connections back.
fn allow_rules(
    family: &Family,
    allow: &SegmentAllow,
    holders: &BTreeMap<WorkloadRef, BTreeSet<IpAddr>>,
) -> Vec<String> {
    let addresses = |workload: &WorkloadRef| -> Option<String> {
        let list: Vec<String> = holders
            .get(workload)?
            .iter()
            .filter(|addr| addr.is_ipv4() == family.v4)
            .map(ToString::to_string)
            .collect();
        (!list.is_empty()).then(|| format!("{{ {} }}", list.join(", ")))
    };
    let (Some(from), Some(to)) = (addresses(&allow.from), addresses(&allow.to)) else {
        return Vec::new();
    };
    let ip = family.ip;
    let opens = l4_match(allow.protocol, allow.ports);
    let answers = opens.replace("dport", "sport");
    [
        format!("{ip} saddr {from} {ip} daddr {to} {opens} return"),
        format!("ct direction reply {ip} saddr {to} {ip} daddr {from} {answers} return"),
    ]
    .into_iter()
    .map(|rule| rule.replace("  ", " "))
    .collect()
}

/// What Linux accepts as an interface name, less anything that could end
/// the quoted string it is written in.
fn is_interface_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 15
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The flows in a listing of the node table, named by `owners`. A line this
/// does not understand is skipped: the list is information, not policy.
pub fn parse_flows(
    listing: &str,
    owners: &HashMap<IpAddr, WorkloadRef>,
) -> BTreeSet<CrossProjectFlow> {
    let mut flows = BTreeSet::new();
    for set in listing.split("set ").skip(1) {
        if !set.starts_with(FLOW_SET) {
            continue;
        }
        // Up to the end of this set, so an empty one reads as empty.
        let set = set.split("\n\t}").next().unwrap_or_default();
        let Some((_, rest)) = set.split_once("elements = {") else {
            continue;
        };
        let elements = rest.split('}').next().unwrap_or_default();
        for element in elements.split(',') {
            // `<source> . <destination> . <protocol> . <port> expires 59m3s`
            let mut fields = element.split_whitespace().filter(|field| *field != ".");
            let (Some(from), Some(to), Some(protocol), Some(port)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let owner = |addr: &str| addr.parse().ok().and_then(|ip: IpAddr| owners.get(&ip));
            let protocol = match protocol {
                "tcp" | "6" => "tcp",
                "udp" | "17" => "udp",
                _ => continue,
            };
            let (Some(from), Some(to), Ok(port)) = (owner(from), owner(to), port.parse()) else {
                continue;
            };
            flows.insert(CrossProjectFlow {
                from: *from,
                to: *to,
                protocol: protocol.to_string(),
                port,
            });
        }
    }
    flows
}

#[cfg(test)]
mod tests;
