// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the enforcer remembers between passes to leave a starting container
//! no gap: who holds each address it lets through, which addresses it
//! restricts for the first time, and the policy to go on with while no newer
//! one can be read.

use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;
use std::sync::Arc;

use temps_workload::WorkloadRef;
use tracing::{debug, warn};

use super::{container_addresses, EnforcerError, NodeEnforcer, NodePlan, Observed, PolicySnapshot};
use crate::conntrack::Forget;
use crate::hold::{known_in_listing, ObservedNetwork};
use crate::nft::{restricts_ingress, PublishedPort, PublishedPorts};
use crate::rule::{Cidr, WorkloadPolicy};
use crate::standing::Standing;

/// The container holding an address, and the workload it was taken for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Holder {
    container: String,
    workload: Option<WorkloadRef>,
}

/// What the last pass that enforced left behind, for the next one.
#[derive(Default)]
pub(super) struct Enforced {
    /// The policy it applied, for passes that cannot read a newer one.
    snapshot: Option<Arc<PolicySnapshot>>,
    /// The workloads running here when that policy was read.
    local: BTreeSet<WorkloadRef>,
    holders: HashMap<IpAddr, Holder>,
    /// Those of `holders` the rules restricted.
    restricted: BTreeSet<IpAddr>,
    /// Addresses a previous process had already let through.
    inherited: BTreeSet<IpAddr>,
    /// Newly restricted addresses whose connections are still tracked.
    to_forget: BTreeSet<IpAddr>,
    /// A failure to forget them was reported; it is retried quietly.
    forget_failed: bool,
}

impl Enforced {
    /// The rules were gone for a while: every address counts as newly
    /// restricted again once they are back. Who was let through is kept: a
    /// pass without a newer policy lets the same containers through.
    pub(super) fn rules_lost(&mut self) {
        self.restricted.clear();
    }

    /// The node was told to stop enforcing: no later pass may go on with the
    /// policy it had, even if removing its rules takes several.
    pub(super) fn forget_snapshot(&mut self) {
        self.snapshot = None;
    }
}

impl NodeEnforcer {
    /// The networks whose addresses belong to workloads: named to this
    /// enforcer, labelled by Temps, or holding an identified workload.
    pub(super) async fn workload_networks(
        &self,
        observed: &Observed,
    ) -> Result<Vec<ObservedNetwork>, EnforcerError> {
        let used: BTreeSet<&str> = observed
            .owned
            .iter()
            .flat_map(|(_, index)| &observed.containers[*index].endpoints)
            .map(|endpoint| endpoint.network.as_str())
            .collect();
        let mut networks = self.instances.networks().await?;
        networks.retain(|network| {
            network.temps_owned
                || self.workload_networks.contains(&network.name)
                || used.contains(network.name.as_str())
        });
        Ok(networks)
    }

    /// Every address to let through, with its container. All of them under a
    /// `current` policy. Under an older one only what it can judge: workloads
    /// that ran here when it was read or that it restricts, the containers of
    /// Temps's own it names, and those already let through.
    pub(super) fn holders(
        &self,
        observed: &Observed,
        snapshot: &PolicySnapshot,
        current: bool,
    ) -> HashMap<IpAddr, Holder> {
        let workloads: HashMap<usize, WorkloadRef> = observed
            .owned
            .iter()
            .map(|(w, index)| (*index, *w))
            .collect();
        let judged = |workload: &WorkloadRef| {
            self.enforced.local.contains(workload)
                || snapshot.policies.iter().any(|p| p.subject == *workload)
        };
        let mut holders = HashMap::new();
        for (index, container) in observed.containers.iter().enumerate() {
            let workload = workloads.get(&index).copied();
            for addr in container_addresses(container) {
                let holder = Holder {
                    container: container.id.clone(),
                    workload,
                };
                if current
                    || snapshot.system_container(container).is_some()
                    || workload.as_ref().is_some_and(judged)
                    || self.enforced.holders.get(&addr) == Some(&holder)
                {
                    holders.insert(addr, holder);
                }
            }
        }
        holders
    }

    /// The last policy put in force here, when passes may follow it unread.
    /// Its rules may be gone from the kernel: that pass, and every one after
    /// it until it works, puts them back.
    pub(super) fn held_snapshot(&self) -> Option<Arc<PolicySnapshot>> {
        if self.datapath.is_some() {
            return None;
        }
        self.enforced.snapshot.clone()
    }

    /// [`Self::held_snapshot`] after `error` kept a newer policy from being
    /// read, or `error` when there is none to go on with.
    pub(super) fn held_after(
        &self,
        error: EnforcerError,
    ) -> Result<Arc<PolicySnapshot>, EnforcerError> {
        let Some(snapshot) = self.held_snapshot() else {
            return Err(error);
        };
        warn!(
            node = %self.node,
            %error,
            "network policy could not be read; following containers with the policy already in \
             force"
        );
        Ok(snapshot)
    }

    /// Reads which addresses the rules a previous process left already let
    /// through, so a restart of this one cuts no connection of theirs. Only
    /// until this process has enforced: rules it lost since judged nothing.
    pub(super) async fn inherit_known(&mut self) {
        if self.enforced.snapshot.is_some() {
            return;
        }
        match self.executor.list(&self.table).await {
            Ok(listing) => {
                self.enforced.inherited =
                    listing.as_deref().map(known_in_listing).unwrap_or_default();
            }
            Err(error) => {
                debug!(node = %self.node, table = %self.table, %error, "could not read the network policy a previous process left");
            }
        }
    }

    /// Records what the rules now in force let through, and forgets the
    /// connections of every address they restrict for the first time, unless
    /// they allow them.
    pub(super) async fn settle(
        &mut self,
        plan: &NodePlan,
        snapshot: &Arc<PolicySnapshot>,
        current: bool,
    ) {
        let restricted: BTreeSet<WorkloadRef> = plan
            .policies
            .iter()
            .filter(|p| !p.is_noop())
            .map(|p| p.subject)
            .collect();
        let state = &mut self.enforced;
        let mut now_restricted = BTreeSet::new();
        for (addr, holder) in &plan.holders {
            let same = |before: &Holder| before.workload == holder.workload;
            // Held by the same workload is not enough: a workload may get its
            // first rules while it runs.
            let settled = (state.restricted.contains(addr)
                && state.holders.get(addr).is_some_and(same))
                || state.inherited.contains(addr);
            if holder.workload.is_some_and(|w| restricted.contains(&w)) {
                now_restricted.insert(*addr);
                if !settled {
                    state.to_forget.insert(*addr);
                }
            }
        }
        state.to_forget.retain(|addr| now_restricted.contains(addr));
        state.inherited.clear();
        state.restricted = now_restricted;
        state.holders = plan.holders.clone();
        if current {
            state.snapshot = Some(snapshot.clone());
            state.local = plan.local.clone();
        }
        if state.to_forget.is_empty() {
            return;
        }
        // The host's proxy and health checks are let in whatever the policy.
        let host: BTreeSet<IpAddr> = crate::ebpf::host_addresses().into_iter().collect();
        let keep: Vec<Cidr> = host
            .iter()
            .copied()
            .map(Cidr::host)
            .chain(snapshot.system_ingress.iter().copied())
            .collect();
        match self
            .executor
            .forget_connections(Forget {
                addresses: state.to_forget.clone(),
                keep,
                rules: Standing::new(
                    &plan.policies,
                    &plan.identities,
                    &plan.local_addresses,
                    &snapshot.node_hosts,
                )
                .with_published_ports(&plan.published, host),
            })
            .await
        {
            Ok(connections) => {
                debug!(node = %self.node, addresses = ?state.to_forget, connections, "connections opened before the network policy applied were forgotten");
                state.to_forget.clear();
                state.forget_failed = false;
            }
            Err(error) => {
                if !std::mem::replace(&mut state.forget_failed, true) {
                    warn!(
                        node = %self.node,
                        addresses = ?state.to_forget,
                        %error,
                        "connections these workloads opened before their network policy applied \
                         may keep running until they close; retried every pass"
                    );
                }
            }
        }
    }
}

/// The ports published here by local workloads whose ingress is restricted,
/// closed to every address of `networks` and of this node's workloads.
pub(super) fn published_ports(
    observed: &Observed,
    policies: &[WorkloadPolicy],
    networks: &[ObservedNetwork],
) -> PublishedPorts {
    let restricted: BTreeSet<WorkloadRef> = policies
        .iter()
        .filter(|p| restricts_ingress(p))
        .map(|p| p.subject)
        .collect();
    let ports: BTreeSet<PublishedPort> = observed
        .owned
        .iter()
        .filter(|(workload, _)| restricted.contains(workload))
        .flat_map(|(_, index)| observed.containers[*index].published.iter().copied())
        .collect();
    PublishedPorts {
        sources: networks
            .iter()
            .flat_map(|network| network.subnets.iter().copied())
            .chain(observed.local_addresses.iter().copied().map(Cidr::host))
            .collect(),
        ports,
    }
}
