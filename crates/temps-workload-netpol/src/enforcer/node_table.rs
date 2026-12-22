// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The node's second nftables table: the host-port rules
//! ([`crate::nft::host_port_body`]) and project isolation
//! ([`crate::segmentation`]), replaced together in one transaction.
//!
//! While isolation is on, every pass reads the table back and looks for the
//! marker of the ruleset it just compiled. That one check answers three
//! questions: a restarted agent finds its rules still in force and touches
//! nothing, a reboot or a flush by someone else is repaired on the next
//! pass, and the node only ever reports what the kernel really holds.

use std::collections::BTreeMap;
use std::time::Instant;

use super::*;
use crate::nft::{host_port_body, node_table_ruleset};
use crate::segmentation::{
    compile as compile_segments, mark, parse_flows, CrossProjectFlow, SegmentInput, Segmentation,
    SegmentationMode, SegmentationReport, Tenants, MAX_FLOWS,
};

/// How long a flow stays listed after it was last seen, like in the kernel.
const FLOW_TTL: Duration = Duration::from_secs(3600);

/// Longest problem text a node reports.
const MAX_PROBLEM: usize = 500;

/// What the enforcer remembers about isolation between passes.
#[derive(Default)]
pub(super) struct SegmentState {
    /// What the last pass worked from, to keep identifying containers while
    /// the control plane cannot be reached.
    held: Option<(NodeMode, Arc<PolicySnapshot>)>,
    /// Who held each address in the rules in force.
    owners: HashMap<IpAddr, WorkloadRef>,
    flows: BTreeMap<CrossProjectFlow, Instant>,
    /// This process has looked for a table a previous one left.
    leftovers_cleared: bool,
    last_problem: Option<String>,
}

impl SegmentState {
    /// Takes note of the flows in `listing`, and forgets the ones not seen
    /// for [`FLOW_TTL`]. Bounded by [`MAX_FLOWS`].
    fn remember_flows(&mut self, listing: &str) {
        let now = Instant::now();
        self.flows
            .retain(|_, seen| now.duration_since(*seen) < FLOW_TTL);
        for flow in parse_flows(listing, &self.owners) {
            if self.flows.len() < MAX_FLOWS || self.flows.contains_key(&flow) {
                self.flows.insert(flow, now);
            }
        }
    }
}

impl NodeEnforcer {
    /// Brings the node table in step with this pass: the host-port rules
    /// when `host_ports` (a node that enforces), and project isolation as
    /// far as the node's mode allows it.
    ///
    /// A failure of the isolation rules never fails the pass: the policies
    /// of the node's workloads still apply, and the node reports the
    /// problem instead of the mode.
    pub(super) async fn sync_node_table(
        &mut self,
        mode: NodeMode,
        snapshot: &PolicySnapshot,
        tenants: &Tenants,
        local_addresses: &BTreeSet<IpAddr>,
    ) -> Result<(), EnforcerError> {
        let host_ports = if mode == NodeMode::Enforce {
            host_port_body(local_addresses, &snapshot.node_hosts)
        } else {
            String::new()
        };
        let mut report = SegmentationReport {
            workloads: tenants.workloads.clone(),
            platform: tenants.platform.iter().copied().collect(),
            platform_containers: tenants.platform_containers,
            ..self.segments_support()
        };
        let wanted = snapshot
            .segmentation
            .as_ref()
            .map(|s| (s, s.mode.on_node(mode)))
            .filter(|(_, wanted)| *wanted != SegmentationMode::Off && !report.unsupported);
        let Some((segmentation, wanted)) = wanted else {
            self.forget_segments();
            self.policies.segmented(&report);
            return self.sync_host_ports_alone(mode, host_ports).await;
        };
        self.segments.held = Some((
            mode,
            Arc::new(PolicySnapshot {
                segmentation: Some(segmentation.clone()),
                container_names: snapshot.container_names.clone(),
                system_ingress: snapshot.system_ingress.clone(),
                node_hosts: snapshot.node_hosts.clone(),
                ..Default::default()
            }),
        ));
        let applied = self
            .apply_segments(wanted, segmentation, snapshot, tenants, &host_ports)
            .await;
        let result = match applied {
            Ok(()) => {
                if self.segments.last_problem.take().is_some() {
                    info!(node = %self.node, mode = %wanted, "project isolation recovered");
                }
                report.applied = wanted;
                Ok(())
            }
            Err(failure) => {
                let problem: String = failure.problem.chars().take(MAX_PROBLEM).collect();
                if self.segments.last_problem.as_ref() != Some(&problem) {
                    warn!(
                        node = %self.node,
                        mode = %wanted,
                        %problem,
                        "project isolation is not in force on this node"
                    );
                }
                self.segments.last_problem = Some(problem.clone());
                report.problem = Some(problem);
                if failure.keep {
                    Ok(())
                } else {
                    self.sync_host_ports_alone(mode, host_ports).await
                }
            }
        };
        report.flows = self.segments.flows.keys().cloned().collect();
        self.policies.segmented(&report);
        result
    }

    /// The part of a report that does not depend on the pass.
    fn segments_support(&self) -> SegmentationReport {
        let problem = self.executor.segmentation_unsupported();
        SegmentationReport {
            unsupported: problem.is_some(),
            problem,
            ..Default::default()
        }
    }

    fn forget_segments(&mut self) {
        self.segments = SegmentState {
            leftovers_cleared: self.segments.leftovers_cleared,
            ..Default::default()
        };
    }

    /// `off`: the table is removed, and the node says so first.
    pub(super) async fn leave_node_table(&mut self) -> Result<(), EnforcerError> {
        self.forget_segments();
        self.policies.segmented(&self.segments_support());
        self.sync_host_ports(None).await
    }

    /// After a pass that failed, typically because the control plane did not
    /// answer: keeps the isolation rules following this node's containers,
    /// with the last policy received. Otherwise a container restarted during
    /// an outage would stay held until the outage ends.
    pub(super) async fn keep_segments(&mut self) {
        let Some((mode, snapshot)) = self.segments.held.clone() else {
            return;
        };
        let kept = match self.observe(&snapshot).await {
            Ok(observed) => {
                self.sync_node_table(
                    mode,
                    &snapshot,
                    &observed.tenants,
                    &observed.local_addresses,
                )
                .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = kept {
            debug!(node = %self.node, %error, "could not refresh project isolation after a failed pass");
        }
    }

    async fn apply_segments(
        &mut self,
        wanted: SegmentationMode,
        segmentation: &Segmentation,
        snapshot: &PolicySnapshot,
        tenants: &Tenants,
        host_ports: &str,
    ) -> Result<(), SegmentFailure> {
        let table = host_port_table(&self.table);
        let listing = self
            .executor
            .list(&table)
            .await
            .map_err(|e| SegmentFailure::open(e.to_string()))?
            .unwrap_or_default();
        self.segments.remember_flows(&listing);
        // Rules of an earlier pass that cannot be replaced now stay: they
        // are stricter than nothing, and the node reports the problem.
        let keep = listing.contains("temps-segments ");
        let failed = |problem: String| SegmentFailure { problem, keep };

        let networks = self
            .instances
            .networks(&tenants.networks)
            .await
            .map_err(|e| failed(e.to_string()))?;
        let system: Vec<Cidr> = snapshot
            .node_hosts
            .iter()
            .chain(&snapshot.system_ingress)
            .copied()
            .collect();
        let rules = compile_segments(SegmentInput {
            mode: wanted,
            segmentation,
            tenants,
            networks: &networks,
            system: &system,
        });
        let (ruleset, marker) = mark(
            &node_table_ruleset(&self.table, &[host_ports.to_string(), rules.body]),
            wanted,
        );
        if !listing.contains(&marker) {
            self.executor
                .apply(&ruleset)
                .await
                .map_err(|e| failed(e.to_string()))?;
            info!(node = %self.node, %table, mode = %wanted, "project isolation applied");
            self.host_ports = Some(digest_of(&ruleset));
            self.segments.leftovers_cleared = true;
        } else if self.host_ports.is_none() {
            // Applied by a previous process: ours to remove from now on.
            self.host_ports = Some(digest_of(&ruleset));
        }
        self.segments.owners = rules.owners;
        if rules.ipv6 && !self.executor.filters_bridged_ipv6().await {
            return Err(SegmentFailure {
                problem: "IPv6 traffic between containers on one bridge does not reach the \
                          packet filter on this node, so it is not isolated. Set \
                          net.bridge.bridge-nf-call-ip6tables=1"
                    .to_string(),
                keep: true,
            });
        }
        Ok(())
    }

    /// The node table without isolation. A table left by a previous process
    /// is cleared once when there is nothing to replace it with.
    async fn sync_host_ports_alone(
        &mut self,
        mode: NodeMode,
        host_ports: String,
    ) -> Result<(), EnforcerError> {
        if mode == NodeMode::Enforce {
            return self
                .sync_host_ports(Some(node_table_ruleset(&self.table, &[host_ports])))
                .await;
        }
        if self.host_ports.is_none() && !self.segments.leftovers_cleared {
            self.segments.leftovers_cleared = true;
            self.clear_host_port_leftovers().await;
            return Ok(());
        }
        self.sync_host_ports(None).await
    }

    /// Keep the host-port table (see [`crate::nft::host_port_ruleset`]) at `ruleset`,
    /// or removed when `None`. Applied only when it changed; a fresh
    /// process applies once, since it may have inherited one.
    pub(super) async fn sync_host_ports(
        &mut self,
        ruleset: Option<String>,
    ) -> Result<(), EnforcerError> {
        let ruleset = match ruleset {
            Some(ruleset) => ruleset,
            // Nothing this process applied: a table a previous one left is
            // cleared with the other leftovers.
            None if self.host_ports.is_none() => return Ok(()),
            None => removal_ruleset(&host_port_table(&self.table)),
        };
        let removing = ruleset == removal_ruleset(&host_port_table(&self.table));
        let digest = digest_of(&ruleset);
        if self.host_ports == Some(digest) {
            return Ok(());
        }
        match self.executor.apply(&ruleset).await {
            Ok(()) => {
                debug!(node = %self.node, table = %host_port_table(&self.table), "network policy host-port rules applied");
            }
            // The eBPF datapath runs without nft. The policy still applies;
            // only reaching published ports through a node address stays
            // possible, which an operator must hear about.
            Err(NftError::Spawn { reason, .. })
                if reason.contains("No such file") || reason.contains("not found") =>
            {
                if !removing {
                    warn!(
                        node = %self.node,
                        %reason,
                        "nft is not installed: workloads on this node can still reach other \
                         workloads' published ports through a node address, past their ingress \
                         rules. Install nftables on the node."
                    );
                }
            }
            Err(source) => {
                return Err(EnforcerError::Apply {
                    node: self.node.clone(),
                    source,
                })
            }
        }
        self.host_ports = (!removing).then_some(digest);
        Ok(())
    }

    /// Clear a host-port table a previous process may have left. Tolerates
    /// a host without nft, where none can exist.
    pub(super) async fn clear_host_port_leftovers(&mut self) {
        let table = host_port_table(&self.table);
        if let Err(error) = self.executor.clear_leftover_tables(&table).await {
            debug!(node = %self.node, %table, %error, "no network policy host-port table to clear");
        }
        self.host_ports = None;
    }
}

/// Why the isolation rules are not in force.
struct SegmentFailure {
    problem: String,
    /// The kernel still holds isolation rules of an earlier pass.
    keep: bool,
}

impl SegmentFailure {
    fn open(problem: String) -> Self {
        Self {
            problem,
            keep: false,
        }
    }
}

fn digest_of(ruleset: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    ruleset.hash(&mut hasher);
    hasher.finish()
}

/// A Docker network as project isolation needs it. The bridge of a network
/// that names none is `br-` and the start of the network's id.
pub(super) fn workload_network(network: bollard::models::Network) -> Option<WorkloadNetwork> {
    let name = network.name?;
    let named = network
        .options
        .as_ref()
        .and_then(|options| options.get("com.docker.network.bridge.name"))
        .cloned();
    let derived = || {
        (network.driver.as_deref() == Some("bridge"))
            .then(|| network.id.as_ref()?.get(..12).map(|id| format!("br-{id}")))
            .flatten()
    };
    let bridge = named.or_else(derived);
    let subnets = network
        .ipam
        .and_then(|ipam| ipam.config)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|config| config.subnet?.trim().parse().ok())
        .collect();
    Some(WorkloadNetwork {
        name,
        bridge,
        subnets,
    })
}

#[cfg(test)]
mod tests;
