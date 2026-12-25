// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The node enforcement loop (ADR-055 §9, ADR-052 phase 3).
//!
//! The mode governs the packet filter and nothing else. Every node, in
//! every mode, knows which container is which workload, reports that to
//! the control plane and publishes the egress-proxy table ([`EgressTable`]),
//! so the per-node proxy can identify a caller by source address.
//!
//! Each pass:
//!
//! 1. reads the node's `network_policy_mode`;
//! 2. observes the instances on this node and identifies each one
//!    ([`identify`]) from the labels Temps sets and the name the control
//!    plane knows it by, and publishes the egress-proxy table. In `off` that is all: one
//!    container list, **no nftables call, no eBPF change, no host-port
//!    ruleset, no helper container**, and the DNS view stays open. (With
//!    no snapshot, from a control plane that predates this, not even
//!    that: nothing is observed, as before.)
//! 3. outside `off`, compiles the policies of the local workloads
//!    ([`crate::compile`]) and the anti-spoofing binding of every local
//!    bridge port ([`crate::compile_bindings`]) into one `nft -f`
//!    transaction;
//! 4. `shadow`: logs what it would enforce, applies nothing, and keeps the
//!    DNS view open. `enforce`: applies the transaction **only when it
//!    changed**, then publishes the DNS view ([`DnsPolicy`]).
//!
//! An address no pass has seen yet has no rules. In `enforce` with nftables
//! it is held until the next pass, which a container start wakes, and the
//! connections it managed to open before (its network was new, or the node
//! did not enforce yet) are forgotten when its rules first apply; see
//! [`crate::hold`] and [`crate::conntrack`].
//!
//! Leaving `enforce` (to `shadow` or `off`) removes both tables in the
//! next pass, so rolling back is one mode change.
//!
//! Control plane, not hot path: a pass is O(local instances) in memory
//! and the Docker inspect calls are O(new endpoints), cached by endpoint
//! id, so a steady node costs one container list per pass.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use temps_workload::{labels, WorkloadKind, WorkloadRef};
use tracing::{debug, info, warn};

use crate::binding::{compile_bindings, node_removal_ruleset, BindingError, PortBinding};
use crate::dns::{Alias, DnsPolicy, NamedWorkload};
use crate::ebpf::{
    cgroup_target, compile_datapath, describe_identity, CgroupDatapath, CgroupHost, CgroupTarget,
    DatapathCompileError, DatapathConfig, DatapathError, DatapathInput, DatapathOpener,
    LocalCgroupHost, CGROUP_ROOT,
};
use crate::egress::{EgressPolicy, EgressTable};
use crate::executor::{NftError, NftExecutor};
use crate::hold::{hold_ruleset, Hold, ObservedNetwork};
use crate::identity::IdentityMap;
use crate::nft::{
    compile, declared_tables, host_port_ruleset, host_port_table, removal_ruleset, CompileError,
    PublishedPort, PublishedPorts, TableName,
};
use crate::ports::{PortQuery, PortResolver};
use crate::rule::{
    Action, Cidr, Direction, L4Protocol, Origin, Peer, PortRange, Profile, Rule, WorkloadPolicy,
};

mod new_containers;

use new_containers::{published_ports, Enforced, Holder};

/// The legacy label deployment containers carry: the environment id.
pub const ENVIRONMENT_LABEL: &str = labels::ENVIRONMENT;

/// `nodes.network_policy_mode`: what the node's packet filter does. It
/// governs the filter only; every node knows its workloads in every mode.
///
/// `off` was called `legacy`, and `legacy` is still read everywhere: in the
/// API, on the wire and in the database (see [`NodeMode::stored_str`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeMode {
    /// Nothing is filtered: no rules, no programs, an open DNS view.
    #[default]
    #[serde(alias = "legacy")]
    Off,
    /// Computed and logged, never applied.
    Shadow,
    /// Applied.
    Enforce,
}

impl NodeMode {
    pub const ALL: [NodeMode; 3] = [NodeMode::Off, NodeMode::Shadow, NodeMode::Enforce];

    /// The name shown and sent: `off`, `shadow`, `enforce`.
    pub fn as_str(self) -> &'static str {
        match self {
            NodeMode::Off => "off",
            NodeMode::Shadow => "shadow",
            NodeMode::Enforce => "enforce",
        }
    }

    /// The value written to the database. `off` is still stored as
    /// `off`: a binary rolled back after an upgrade (a supported
    /// recovery path) reads only `legacy`, and would fail on a node whose
    /// mode was written as `off`. Both are read; a later release, once no
    /// supported binary predates `off`, rewrites the rows.
    pub fn stored_str(self) -> &'static str {
        match self {
            NodeMode::Off => LEGACY_NAME,
            mode => mode.as_str(),
        }
    }

    /// The name an agent of `protocol` understands: `legacy` for `off`
    /// before [`PROTOCOL_OFF_MODE`].
    pub fn wire_str(self, protocol: u32) -> &'static str {
        match self {
            NodeMode::Off if protocol < PROTOCOL_OFF_MODE => LEGACY_NAME,
            mode => mode.as_str(),
        }
    }
}

/// The former name of [`NodeMode::Off`], still accepted everywhere.
pub const LEGACY_NAME: &str = "legacy";

impl std::fmt::Display for NodeMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown network policy mode '{value}'; expected off, shadow or enforce")]
pub struct UnknownNodeMode {
    pub value: String,
}

impl FromStr for NodeMode {
    type Err = UnknownNodeMode;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == LEGACY_NAME {
            return Ok(NodeMode::Off);
        }
        NodeMode::ALL
            .into_iter()
            .find(|m| m.as_str() == value)
            .ok_or_else(|| UnknownNodeMode {
                value: value.to_string(),
            })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EnforcerError {
    #[error("node {node}: reading the network policy failed: {reason}")]
    Source { node: String, reason: String },
    #[error("node {node}: Docker {operation} failed: {reason}")]
    Docker {
        node: String,
        operation: String,
        reason: String,
    },
    #[error("node {node}: compiling the ruleset failed: {source}")]
    Compile {
        node: String,
        #[source]
        source: CompileError,
    },
    #[error("node {node}: compiling the address bindings failed: {source}")]
    Binding {
        node: String,
        #[source]
        source: BindingError,
    },
    #[error("node {node}: applying the ruleset failed: {source}")]
    Apply {
        node: String,
        #[source]
        source: NftError,
    },
    #[error("node {node}: compiling the eBPF datapath plan failed: {source}")]
    DatapathCompile {
        node: String,
        #[source]
        source: DatapathCompileError,
    },
    #[error("node {node}: the eBPF datapath failed: {source}")]
    Datapath {
        node: String,
        #[source]
        source: DatapathError,
    },
}

/// One network endpoint of a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub network: String,
    pub endpoint_id: String,
    pub mac: Option<String>,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
}

/// A running container as the node sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedContainer {
    pub id: String,
    /// Without Docker's leading `/`.
    pub name: String,
    pub labels: HashMap<String, String>,
    pub endpoints: Vec<Endpoint>,
    /// It runs in the host's network namespace (`network_mode: host`): it
    /// has no address of its own, so no rule can name its traffic.
    pub host_network: bool,
    /// Ports it publishes on the host.
    pub published: Vec<PublishedPort>,
}

#[async_trait]
pub trait InstanceSource: Send + Sync {
    /// The running containers on this node.
    async fn observe(&self) -> Result<Vec<ObservedContainer>, EnforcerError>;
    /// The init PID of a container, for port resolution. `None` when it
    /// is gone.
    async fn pid(&self, container_id: &str) -> Result<Option<i64>, EnforcerError>;
    /// The networks whose unknown addresses may be held (see
    /// [`crate::hold`]). None: nothing is held.
    async fn networks(&self) -> Result<Vec<ObservedNetwork>, EnforcerError> {
        Ok(Vec::new())
    }
}

/// An address every restricted workload may reach regardless of its
/// rules: the node resolver and the egress proxy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPeer {
    pub cidr: Cidr,
    pub ports: Option<PortRange>,
    pub protocol: L4Protocol,
}

/// Containers every restricted workload may reach on the given ports,
/// recognised by name prefix: the per-sandbox egress proxy sidecars that
/// stay in place until the shared proxy replaces them. Their addresses are
/// taken from the same observation as everything else, so a restarted
/// sidecar is followed on the next pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemContainer {
    pub name_prefix: String,
    pub ports: Option<PortRange>,
    pub protocol: L4Protocol,
}

/// What the control plane says this node enforces. Workers receive it
/// as JSON ([`NodePolicy`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PolicySnapshot {
    /// Policies of workloads with something to enforce. Workloads not on
    /// this node are ignored.
    pub policies: Vec<WorkloadPolicy>,
    /// Hostname/CIDR rules for the egress proxy.
    pub egress: Vec<EgressPolicy>,
    /// Addresses of peers that run on other nodes.
    pub remote: IdentityMap,
    pub names: Vec<NamedWorkload>,
    pub aliases: Vec<Alias>,
    /// Container name → workload, for instances that predate the plane's
    /// labels (managed services, sandboxes).
    pub container_names: HashMap<String, WorkloadRef>,
    pub system_peers: Vec<SystemPeer>,
    pub system_containers: Vec<SystemContainer>,
    /// Sources every workload accepts whatever its ingress rules: the
    /// proxies and health checkers of other nodes. The node's own addresses
    /// are added by the node.
    pub system_ingress: Vec<Cidr>,
    /// Host addresses of every other node (private, underlay, mesh). This
    /// node's workloads may not open their published ports through them;
    /// see [`crate::nft::host_port_ruleset`]. Empty from an older control
    /// plane.
    pub node_hosts: Vec<Cidr>,
}

impl PolicySnapshot {
    /// Which of Temps's own containers `container` is, if any.
    fn system_container(&self, container: &ObservedContainer) -> Option<&SystemContainer> {
        self.system_containers
            .iter()
            .find(|system| container.name.starts_with(&system.name_prefix))
    }
}

/// The report protocol an agent speaks, sent in
/// [`NodePolicyReport::protocol`] so the control plane never answers in a
/// way an older agent cannot handle.
///
/// - `0` (absent): an agent that expects no snapshot in `off`.
/// - `2`: takes a snapshot in every mode, and a [`NodePolicy::unchanged`]
///   answer to the digest it holds.
/// - `3`: reads the mode `off`. Older agents are sent `legacy`, the only
///   name their mode enum has.
pub const POLICY_PROTOCOL: u32 = 3;

/// The first protocol that reads the mode `off`.
pub const PROTOCOL_OFF_MODE: u32 = 3;

/// The first protocol that takes a snapshot in `off`.
pub const PROTOCOL_SNAPSHOT_IN_EVERY_MODE: u32 = 2;

/// A node's mode and its snapshot: the answer to
/// `POST /internal/nodes/{node_id}/network-policy`.
///
/// Outside `off` the snapshot is always sent, freshly built. In `off`
/// it is sent only to an agent of [`PROTOCOL_SNAPSHOT_IN_EVERY_MODE`] or
/// later, and not at all when the agent already holds it: then
/// `unchanged` is set, `snapshot` is `None` and the agent keeps what it has.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct NodePolicy {
    /// Serialized by [`NodeMode::wire_str`] for `protocol`, so an agent
    /// older than [`PROTOCOL_OFF_MODE`] reads `legacy`.
    pub mode: NodeMode,
    /// The protocol of the agent this answer is for. Not sent.
    #[serde(skip)]
    pub protocol: u32,
    #[serde(default)]
    pub snapshot: Option<PolicySnapshot>,
    /// The digest of the snapshot sent (or, with `unchanged`, held), for
    /// the agent to send back as [`NodePolicyReport::held_snapshot`].
    #[serde(default)]
    pub snapshot_digest: Option<String>,
    /// The snapshot the agent holds is current; `snapshot` is `None`.
    #[serde(default)]
    pub unchanged: bool,
    /// The policy revision this answer was built from, read before the
    /// snapshot so the snapshot holds at least every change up to it. The
    /// agent sends it back as [`NodePolicyReport::applied_revision`] once a
    /// pass put it in force. `None` from a control plane that predates it.
    #[serde(default)]
    pub revision: Option<i64>,
}

impl Serialize for NodePolicy {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        fn absent<T>(value: &&Option<T>) -> bool {
            value.is_none()
        }
        fn not(value: &bool) -> bool {
            !*value
        }
        #[derive(Serialize)]
        struct Wire<'a> {
            mode: &'static str,
            #[serde(skip_serializing_if = "absent")]
            snapshot: &'a Option<PolicySnapshot>,
            #[serde(skip_serializing_if = "absent")]
            snapshot_digest: &'a Option<String>,
            #[serde(skip_serializing_if = "not")]
            unchanged: bool,
            #[serde(skip_serializing_if = "absent")]
            revision: &'a Option<i64>,
        }
        Wire {
            mode: self.mode.wire_str(self.protocol),
            snapshot: &self.snapshot,
            snapshot_digest: &self.snapshot_digest,
            unchanged: self.unchanged,
            revision: &self.revision,
        }
        .serialize(serializer)
    }
}

/// The digest the control plane sends with a snapshot. Only the control
/// plane computes it; agents echo it back, so it need not be stable across
/// builds (a control plane upgrade costs one full resend per node).
pub fn snapshot_digest(snapshot: &PolicySnapshot) -> String {
    let mut hasher = DefaultHasher::new();
    // Serialized with sorted maps, so equal snapshots hash equal.
    match serde_json::to_value(snapshot) {
        Ok(value) => value.to_string().hash(&mut hasher),
        Err(_) => format!("{snapshot:?}").hash(&mut hasher),
    }
    format!("{:016x}", hasher.finish())
}

/// What a worker's enforcer tells the control plane on every pass: the
/// body of `POST /internal/nodes/{node_id}/network-policy`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodePolicyReport {
    /// The datapath it enforces with: `ebpf` or `nftables`.
    pub backend: String,
    /// The workloads it observed on its last pass, with their addresses,
    /// in every mode. The control plane keeps the ones inside the node's
    /// own compute subnet and, while the node is outside `off`, hands
    /// them to every other node as remote peers.
    #[serde(default)]
    pub identities: IdentityMap,
    /// [`POLICY_PROTOCOL`] of the agent; absent (0) from an older one.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub protocol: u32,
    /// The digest of the snapshot the agent holds, as last received in
    /// [`NodePolicy::snapshot_digest`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_snapshot: Option<String>,
    /// Whether this node can record outbound connections of sandboxes that
    /// opt in, and if not why. `None` from an agent that predates
    /// recording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_recording: Option<crate::egress::EgressRecordingCapability>,
    /// The [`NodePolicy::revision`] the agent's previous pass put in force:
    /// that pass succeeded in `enforce`. `None` when it failed, when the
    /// node was not enforcing, and from an agent that predates it. Fetching
    /// a policy says nothing about applying it, so this is what the control
    /// plane counts a node as enforcing by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_revision: Option<i64>,
    /// The workloads the previous pass found with an instance on the host's
    /// network, which this node cannot filter whatever it applied.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unenforceable: BTreeSet<WorkloadRef>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[async_trait]
pub trait PolicySource: Send + Sync {
    /// The node's mode. Called every pass, before anything else.
    async fn mode(&self) -> Result<NodeMode, EnforcerError>;
    /// Only called outside `off`.
    async fn snapshot(&self) -> Result<PolicySnapshot, EnforcerError>;
    /// In `off`: the snapshot, if the source has one. `None` (an older
    /// control plane sends none in `off`) means the pass observes
    /// nothing, as before.
    async fn off_snapshot(&self) -> Result<Option<PolicySnapshot>, EnforcerError> {
        self.snapshot().await.map(Some)
    }
    /// In `off`: [`Self::off_snapshot`], but only when a policy in it
    /// records, the one case an `off` pass has a use for it. A source that
    /// holds its snapshot can answer without copying it.
    async fn off_recording_snapshot(&self) -> Result<Option<PolicySnapshot>, EnforcerError> {
        Ok(self
            .off_snapshot()
            .await?
            .filter(|snapshot| snapshot.egress.iter().any(|policy| policy.record)))
    }
    /// The workloads this node observed on a pass, before remote peers are
    /// merged in: what other nodes need to know about this one. Called on
    /// every pass outside `off`.
    fn observed(&self, _local: &IdentityMap) {}
    /// The local workloads a pass found with an instance no node can filter
    /// completely: one on the host's network. Called next to
    /// [`Self::observed`].
    fn unenforceable(&self, _workloads: &BTreeSet<WorkloadRef>) {}
    /// A pass succeeded with `outcome`: whatever it decided is in force.
    async fn applied(&self, _outcome: &PassOutcome) {}
}

/// The workload a container is an instance of.
///
/// Docker copies an image's labels to its containers, so a label only counts
/// where Temps sets it itself. In order:
///
/// 1. the name of a sandbox, which Temps picks: its image is the user's;
/// 2. the environment label of a container marked as a replica, which Temps
///    marks every replica and Compose service as. A replica is named after
///    its project, so its name can be that of a service on another node and
///    must not decide;
/// 3. the name of a managed service or one of its members. A service
///    created before Temps set the environment label itself keeps running
///    with the one its image may carry, so that label alone does not decide
///    before the name;
/// 4. the environment label of any other container: a scheduled run, or a
///    replica created before Temps marked them. The kind and owner labels
///    cannot move it to another workload;
/// 5. the kind and owner labels the workload plane sets.
///
/// Every container Temps creates now sets all three labels (empty where it
/// has no value, see [`labels::pin_identity`]), so an image adds none.
pub fn identify(
    container: &ObservedContainer,
    container_names: &HashMap<String, WorkloadRef>,
) -> Option<WorkloadRef> {
    let label = |key: &str| container.labels.get(key).map(String::as_str);
    let named = container_names.get(&container.name).copied();
    if let Some(sandbox) = named.filter(|workload| workload.kind == WorkloadKind::Sandbox) {
        return Some(sandbox);
    }
    // Policy subjects `deployment/N` name environment N, while the plane
    // stamps a replica's owner with its *deployment* id.
    let environment = label(ENVIRONMENT_LABEL)
        .and_then(|id| id.parse::<i64>().ok())
        .map(|id| WorkloadRef::new(WorkloadKind::Deployment, id));
    let replica = label(labels::KIND) == Some(WorkloadKind::Deployment.as_str());
    let identity = if replica {
        environment.or(named)
    } else {
        named.or(environment)
    };
    if identity.is_some() {
        return identity;
    }
    if let (Some(kind), Some(owner)) = (label(labels::KIND), label(labels::OWNER_ID)) {
        if let (Ok(kind), Ok(id)) = (kind.parse::<WorkloadKind>(), owner.parse::<i64>()) {
            // Without an environment label the owner id must not be read as
            // an environment id (that would apply an unrelated environment's
            // rules), so the replica stays unidentified.
            if kind == WorkloadKind::Deployment {
                return None;
            }
            return Some(WorkloadRef::new(kind, id));
        }
    }
    // `sh.temps.kind` is also used by backup helpers with values that are
    // not workload kinds.
    None
}

/// What one pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassOutcome {
    /// `off`: observed and published, nothing filtered.
    Off,
    /// Left `enforce`: both tables removed.
    Removed { mode: NodeMode },
    /// Same transaction as last pass: nothing applied.
    Unchanged { mode: NodeMode, digest: u64 },
    /// `shadow`: computed and logged.
    Shadowed(PassSummary),
    /// `enforce`: applied.
    Applied(PassSummary),
}

impl PassOutcome {
    /// Whether the node filters traffic after a pass with this outcome
    /// succeeded: only then are its rules in force (or gone).
    pub fn enforces(&self) -> bool {
        match self {
            Self::Applied(_) => true,
            Self::Unchanged { mode, .. } => *mode == NodeMode::Enforce,
            Self::Off | Self::Removed { .. } | Self::Shadowed(_) => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassSummary {
    pub digest: u64,
    pub local_workloads: usize,
    pub enforced_policies: usize,
    pub bindings: usize,
    pub warnings: Vec<String>,
}

/// The transaction a pass computed, before it is applied.
#[derive(Debug, Clone)]
pub struct NodePlan {
    pub ruleset: String,
    pub digest: u64,
    pub policies: Vec<WorkloadPolicy>,
    pub identities: IdentityMap,
    pub bindings: Vec<PortBinding>,
    pub warnings: Vec<String>,
    pub local: BTreeSet<WorkloadRef>,
    /// Addresses of this node's own workloads.
    pub local_addresses: BTreeSet<IpAddr>,
    /// Who holds each address the plan lets through.
    holders: HashMap<IpAddr, Holder>,
    published: PublishedPorts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Installed {
    /// A fresh process: a previous one may have left tables in the kernel
    /// (rules outlive the process that applied them), so the first pass
    /// that does not enforce clears them.
    Unknown,
    Nothing,
    Shadow(u64),
    Enforced(u64),
}

pub struct NodeEnforcer {
    node: String,
    table: TableName,
    executor: Arc<dyn NftExecutor>,
    ports: Arc<dyn PortResolver>,
    instances: Arc<dyn InstanceSource>,
    policies: Arc<dyn PolicySource>,
    dns: Arc<ArcSwap<DnsPolicy>>,
    egress: Arc<ArcSwap<EgressTable>>,
    /// endpoint id → host port. Endpoint ids change when a container
    /// restarts, so a hit is always current.
    port_cache: HashMap<String, String>,
    installed: Installed,
    /// The tables of the applied policy ruleset, looked for on every pass
    /// (see [`Self::forget_missing_tables`]).
    tables: Vec<String>,
    /// Digest of the host-port ruleset in the kernel, and its tables (none
    /// when `nft` is missing and nothing could be applied); `None` in a
    /// fresh process, which may have inherited one.
    host_ports: Option<(u64, Vec<String>)>,
    enforced: Enforced,
    /// Networks workloads run on even while none does.
    workload_networks: BTreeSet<String>,
    datapath: Option<DatapathSlot>,
    wake: Option<Arc<tokio::sync::Notify>>,
}

/// The eBPF datapath, opened on the first pass that needs it.
struct DatapathSlot {
    opener: DatapathOpener,
    pin_dir: std::path::PathBuf,
    cgroup_root: std::path::PathBuf,
    host: Arc<dyn CgroupHost>,
    open: Option<Box<dyn CgroupDatapath>>,
    /// Container id → init PID, so a steady node reads `/proc` instead of
    /// inspecting every container each pass.
    pids: HashMap<String, i64>,
    /// Mode and digest last applied.
    applied: Option<(NodeMode, u64)>,
    /// nftables tables of an earlier version were cleared (once per
    /// process), so the two backends never both enforce.
    nft_cleared: bool,
}

/// What a pass observed on this node, before any backend compiles it.
struct Observed {
    containers: Vec<ObservedContainer>,
    /// Addresses of this node's own identified workloads, before remote
    /// peers are merged in.
    local_addresses: BTreeSet<IpAddr>,
    identities: IdentityMap,
    local: BTreeSet<WorkloadRef>,
    /// Indexes into `containers` of identified ones, with their workload.
    owned: Vec<(WorkloadRef, usize)>,
    system_peers: Vec<SystemPeer>,
}

impl NodeEnforcer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        node: impl Into<String>,
        table: TableName,
        executor: Arc<dyn NftExecutor>,
        ports: Arc<dyn PortResolver>,
        instances: Arc<dyn InstanceSource>,
        policies: Arc<dyn PolicySource>,
        dns: Arc<ArcSwap<DnsPolicy>>,
        egress: Arc<ArcSwap<EgressTable>>,
    ) -> Self {
        Self {
            node: node.into(),
            table,
            executor,
            ports,
            instances,
            policies,
            dns,
            egress,
            port_cache: HashMap::new(),
            installed: Installed::Unknown,
            tables: Vec::new(),
            host_ports: None,
            enforced: Enforced::default(),
            workload_networks: BTreeSet::new(),
            datapath: None,
            wake: None,
        }
    }

    /// Enforces through the eBPF datapath instead of nftables. `opener` is
    /// called by the first pass outside `off`, or by a `off` pass
    /// that finds pins under `pin_dir` (a previous process enforced).
    pub fn with_datapath(mut self, opener: DatapathOpener, config: &DatapathConfig) -> Self {
        self.datapath = Some(DatapathSlot {
            opener,
            pin_dir: config.pin_dir.clone(),
            cgroup_root: std::path::PathBuf::from(CGROUP_ROOT),
            host: Arc::new(LocalCgroupHost),
            open: None,
            pids: HashMap::new(),
            applied: None,
            nft_cleared: false,
        });
        self
    }

    /// Reads cgroups and host addresses through `host` instead of `/proc`.
    pub fn with_cgroup_host(mut self, host: Arc<dyn CgroupHost>) -> Self {
        if let Some(slot) = self.datapath.as_mut() {
            slot.host = host;
        }
        self
    }

    /// Runs a pass as soon as `wake` is notified (a container started or
    /// stopped), besides the regular interval.
    pub fn with_wake(mut self, wake: Arc<tokio::sync::Notify>) -> Self {
        self.wake = Some(wake);
        self
    }

    /// Names a network new workloads join, so its unknown addresses are held
    /// before the first one is identified there. Networks Temps labels and
    /// networks an identified workload is on need no naming.
    pub fn with_workload_network(mut self, name: impl Into<String>) -> Self {
        self.workload_networks.insert(name.into());
        self
    }

    /// Whether passes go through the eBPF datapath.
    pub fn uses_datapath(&self) -> bool {
        self.datapath.is_some()
    }

    pub fn table(&self) -> &TableName {
        &self.table
    }

    /// One pass. See the module documentation.
    ///
    /// While the policy cannot be read, a node that enforces with nftables
    /// passes over the one it holds, so a workload that restarts with another
    /// address is not held for as long as the control plane is away. A
    /// container that policy knows nothing about stays held.
    pub async fn reconcile(&mut self) -> Result<PassOutcome, EnforcerError> {
        let (mode, held) = match self.policies.mode().await {
            Ok(mode) => (mode, None),
            Err(error) => (NodeMode::Enforce, Some(self.held_after(error)?)),
        };
        if self.datapath.is_some() {
            return self.reconcile_datapath(mode).await;
        }
        if mode != NodeMode::Enforce {
            self.enforced.forget_snapshot();
        }
        if mode == NodeMode::Off {
            self.sync_host_ports(None).await?;
            let outcome = match self.installed {
                Installed::Enforced(_) => {
                    self.remove(mode).await?;
                    PassOutcome::Removed { mode }
                }
                Installed::Unknown => {
                    self.clear_leftovers(mode).await?;
                    PassOutcome::Off
                }
                Installed::Nothing | Installed::Shadow(_) => PassOutcome::Off,
            };
            self.installed = Installed::Nothing;
            self.enforced = Enforced::default();
            self.observe_only().await?;
            return Ok(outcome);
        }
        let mut current = held.is_none();
        let snapshot = match held {
            Some(snapshot) => snapshot,
            None => match self.policies.snapshot().await {
                Ok(snapshot) => Arc::new(snapshot),
                Err(error) if mode == NodeMode::Enforce => {
                    current = false;
                    self.held_after(error)?
                }
                Err(error) => return Err(error),
            },
        };
        let plan = self.plan_with(&snapshot, current).await?;
        let summary = PassSummary {
            digest: plan.digest,
            local_workloads: plan.local.len(),
            enforced_policies: plan.policies.iter().filter(|p| !p.is_noop()).count(),
            bindings: plan.bindings.len(),
            warnings: plan.warnings.clone(),
        };
        match mode {
            NodeMode::Off => Ok(PassOutcome::Off),
            NodeMode::Shadow => {
                self.sync_host_ports(None).await?;
                match self.installed {
                    Installed::Enforced(_) => self.remove(mode).await?,
                    Installed::Unknown => self.clear_leftovers(mode).await?,
                    Installed::Nothing | Installed::Shadow(_) => {}
                }
                // The proxy table is not part of the nft digest: refreshed
                // every pass, like in `enforce`. The DNS view stays open.
                self.publish_egress(&snapshot, &plan.local, &plan.identities);
                if self.installed == Installed::Shadow(plan.digest) {
                    return Ok(PassOutcome::Unchanged {
                        mode,
                        digest: plan.digest,
                    });
                }
                let dns = DnsPolicy::build(
                    &plan.policies,
                    &plan.identities,
                    &snapshot.names,
                    &snapshot.aliases,
                );
                info!(
                    node = %self.node,
                    table = %self.table,
                    digest = plan.digest,
                    local_workloads = summary.local_workloads,
                    enforced_policies = summary.enforced_policies,
                    bindings = summary.bindings,
                    dns_restricted_sources = dns.restricted_sources(),
                    warnings = ?summary.warnings,
                    "network policy shadow: computed, not applied"
                );
                debug!(node = %self.node, ruleset = %plan.ruleset, "network policy shadow ruleset");
                self.dns.store(Arc::new(DnsPolicy::open()));
                self.installed = Installed::Shadow(plan.digest);
                self.enforced = Enforced::default();
                Ok(PassOutcome::Shadowed(summary))
            }
            NodeMode::Enforce => {
                self.forget_missing_tables().await?;
                // Name and proxy rules are not part of the nft digest, so
                // the snapshots are refreshed every pass; storing an Arc
                // is all it costs.
                self.publish(&plan, &snapshot);
                self.sync_host_ports(Some(host_port_ruleset(
                    &self.table,
                    &plan.local_addresses,
                    &snapshot.node_hosts,
                    &plan.published,
                )))
                .await?;
                if self.installed == Installed::Unknown {
                    self.inherit_known().await;
                }
                if self.installed == Installed::Enforced(plan.digest) {
                    self.settle(&plan, &snapshot, current).await;
                    return Ok(PassOutcome::Unchanged {
                        mode,
                        digest: plan.digest,
                    });
                }
                self.executor.apply(&plan.ruleset).await.map_err(|source| {
                    EnforcerError::Apply {
                        node: self.node.clone(),
                        source,
                    }
                })?;
                info!(
                    node = %self.node,
                    table = %self.table,
                    digest = plan.digest,
                    local_workloads = summary.local_workloads,
                    enforced_policies = summary.enforced_policies,
                    bindings = summary.bindings,
                    "network policy applied"
                );
                for warning in &summary.warnings {
                    warn!(node = %self.node, %warning, "network policy rule has no effect");
                }
                self.installed = Installed::Enforced(plan.digest);
                self.tables = declared_tables(&plan.ruleset);
                self.settle(&plan, &snapshot, current).await;
                Ok(PassOutcome::Applied(summary))
            }
        }
    }

    /// One pass through the eBPF datapath.
    ///
    /// `off` opens nothing unless a previous process left pins, in which
    /// case the programs are switched to let everything through. Outside
    /// `off` the maps are made to hold the compiled plan and the mode is
    /// set, both only when something changed.
    async fn reconcile_datapath(&mut self, mode: NodeMode) -> Result<PassOutcome, EnforcerError> {
        let node = self.node.clone();
        let dp_err = |source: DatapathError| EnforcerError::Datapath {
            node: node.clone(),
            source,
        };
        if mode == NodeMode::Off {
            self.sync_host_ports(None).await?;
            let outcome = self.datapath_to_legacy().await.map_err(dp_err)?;
            self.observe_only().await?;
            return Ok(outcome);
        }

        self.clear_nft_once().await;
        let snapshot = self.policies.snapshot().await?;
        let observed = self.observe(&snapshot).await?;
        let (targets, mut warnings) = self.cgroup_targets(&observed).await?;
        let policies: Vec<WorkloadPolicy> = snapshot
            .policies
            .iter()
            .filter(|p| observed.local.contains(&p.subject))
            .cloned()
            .collect();
        let host = self
            .datapath
            .as_ref()
            .map(|s| s.host.addresses())
            .unwrap_or_default();
        let mut system_egress = observed.system_peers.clone();
        // The node itself (its resolver, its proxy) is reachable from every
        // workload whose egress profile is not `none`.
        system_egress.extend(host.iter().map(|addr| SystemPeer {
            cidr: Cidr::host(*addr),
            ports: None,
            protocol: L4Protocol::Any,
        }));
        let mut system_ingress: Vec<Cidr> = host.iter().map(|a| Cidr::host(*a)).collect();
        system_ingress.extend(snapshot.system_ingress.iter().copied());
        let none = BTreeSet::new();
        let plan = compile_datapath(DatapathInput {
            policies: &policies,
            identities: &observed.identities,
            local: &observed.local,
            internet: &none,
            trial: &none,
            system_egress: &system_egress,
            system_ingress: &system_ingress,
        })
        .map_err(|source| EnforcerError::DatapathCompile {
            node: self.node.clone(),
            source,
        })?;
        warnings.extend(plan.warnings.iter().cloned());
        let mut hasher = DefaultHasher::new();
        plan.digest().hash(&mut hasher);
        targets.hash(&mut hasher);
        let digest = hasher.finish();
        let summary = PassSummary {
            digest,
            local_workloads: observed.local.len(),
            enforced_policies: policies.iter().filter(|p| !p.is_noop()).count(),
            bindings: targets.len(),
            warnings,
        };
        let identities = observed.identities.clone();
        if mode == NodeMode::Enforce {
            self.forget_missing_tables().await?;
            let networks = self.workload_networks(&observed).await?;
            let published = published_ports(&observed, &policies, &networks);
            self.sync_host_ports(Some(host_port_ruleset(
                &self.table,
                &observed.local_addresses,
                &snapshot.node_hosts,
                &published,
            )))
            .await?;
            let local_egress: Vec<EgressPolicy> = snapshot
                .egress
                .iter()
                .filter(|p| observed.local.contains(&p.subject))
                .cloned()
                .collect();
            self.dns.store(Arc::new(DnsPolicy::build(
                &policies,
                &identities,
                &snapshot.names,
                &snapshot.aliases,
            )));
            self.egress
                .store(Arc::new(EgressTable::build(&local_egress, &identities)));
        } else {
            self.sync_host_ports(None).await?;
            self.dns.store(Arc::new(DnsPolicy::open()));
            self.publish_egress(&snapshot, &observed.local, &identities);
        }

        let Some(slot) = self.datapath.as_mut() else {
            return Ok(PassOutcome::Off);
        };
        if slot.applied == Some((mode, digest)) {
            log_samples(&self.node, slot);
            return Ok(PassOutcome::Unchanged { mode, digest });
        }
        let datapath = open_slot(slot).map_err(dp_err)?;
        let stats = datapath.apply(&plan, &targets).map_err(dp_err)?;
        datapath.set_mode(mode).map_err(dp_err)?;
        slot.applied = Some((mode, digest));
        info!(
            node = %self.node,
            %mode,
            digest,
            local_workloads = summary.local_workloads,
            enforced_policies = summary.enforced_policies,
            cgroups = targets.len(),
            endpoints_set = stats.endpoints_set,
            endpoints_removed = stats.endpoints_removed,
            addresses_set = stats.addresses_set,
            addresses_removed = stats.addresses_removed,
            policy_entries = stats.policy_entries,
            scopes_attached = stats.scopes_attached,
            scopes_released = stats.scopes_released,
            "network policy datapath applied"
        );
        if !stats.without_cgroup.is_empty() {
            debug!(node = %self.node, workloads = ?stats.without_cgroup, "local workloads without a running cgroup yet");
        }
        for warning in &summary.warnings {
            warn!(node = %self.node, %warning, "network policy rule has no full effect");
        }
        log_samples(&self.node, slot);
        Ok(match mode {
            NodeMode::Enforce => PassOutcome::Applied(summary),
            _ => PassOutcome::Shadowed(summary),
        })
    }

    /// The datapath side of a `off` pass: opens nothing unless a
    /// previous process left pins, in which case the programs are switched
    /// to let everything through.
    async fn datapath_to_legacy(&mut self) -> Result<PassOutcome, DatapathError> {
        let Some(slot) = self.datapath.as_mut() else {
            return Ok(PassOutcome::Off);
        };
        if slot.applied.map(|(m, _)| m) == Some(NodeMode::Off) {
            return Ok(PassOutcome::Off);
        }
        if slot.open.is_none() && !slot.pin_dir.exists() {
            slot.applied = Some((NodeMode::Off, 0));
            // Nothing to undo, but the DNS view is published like every
            // other first pass does: until then the slot holds whatever it
            // started with, which a node's standby resolver waits on.
            self.dns.store(Arc::new(DnsPolicy::open()));
            return Ok(PassOutcome::Off);
        }
        let datapath = open_slot(slot)?;
        datapath.set_mode(NodeMode::Off)?;
        info!(node = %self.node, "network policy datapath switched to off: nothing is filtered");
        slot.applied = Some((NodeMode::Off, 0));
        // A previous process enforced: drop its host-port rules too.
        self.clear_host_port_leftovers().await;
        self.dns.store(Arc::new(DnsPolicy::open()));
        Ok(PassOutcome::Removed {
            mode: NodeMode::Off,
        })
    }

    /// The `off` half of a pass: observe the local workloads, report
    /// them, and publish the egress-proxy table. Nothing that filters:
    /// no nft, no datapath, no host ports, no DNS view. Without a
    /// snapshot (an older control plane) nothing is observed, as before.
    /// A failed observation leaves the table empty and the pass succeeds:
    /// observing must never make a node that does not filter fail.
    ///
    /// In `off` the table serves only recording (nothing is filtered), and
    /// what is observed is reported to no one who reads it: with no policy
    /// that records, the containers are not listed at all, so an idle node
    /// costs nothing per pass whatever it runs.
    ///
    /// A pass that observes nothing also reports nothing: what the node last
    /// observed is cleared, so a node later switched back to `enforce` or
    /// `shadow` never sends an old map (whose addresses may have passed to
    /// other containers meanwhile) as if it were fresh.
    async fn observe_only(&mut self) -> Result<(), EnforcerError> {
        let Some(snapshot) = self.policies.off_recording_snapshot().await? else {
            self.observe_nothing();
            return Ok(());
        };
        match self.observe(&snapshot).await {
            Ok(observed) => {
                self.publish_egress(&snapshot, &observed.local, &observed.identities);
            }
            Err(error) => {
                warn!(
                    node = %self.node,
                    %error,
                    "could not observe this node's workloads; the egress-proxy table is empty \
                     until the next pass (nothing is filtered in off)"
                );
                self.observe_nothing();
            }
        }
        Ok(())
    }

    /// An `off` pass that observed nothing: an empty egress table, and an
    /// empty observation for the source to report.
    fn observe_nothing(&self) {
        self.egress.store(Arc::new(EgressTable::default()));
        self.policies.observed(&IdentityMap::new());
        self.policies.unenforceable(&BTreeSet::new());
    }

    /// Publishes the egress-proxy table of this node's workloads.
    fn publish_egress(
        &self,
        snapshot: &PolicySnapshot,
        local: &BTreeSet<WorkloadRef>,
        identities: &IdentityMap,
    ) {
        let local_egress: Vec<EgressPolicy> = snapshot
            .egress
            .iter()
            .filter(|p| local.contains(&p.subject))
            .cloned()
            .collect();
        self.egress
            .store(Arc::new(EgressTable::build(&local_egress, identities)));
    }

    /// Removes nftables tables an earlier version left, once per process.
    /// A host without `nft` has none, so a failure is only logged.
    async fn clear_nft_once(&mut self) {
        let Some(slot) = self.datapath.as_mut() else {
            return;
        };
        if slot.nft_cleared {
            return;
        }
        slot.nft_cleared = true;
        if let Err(e) = self.executor.clear_leftover_tables(&self.table).await {
            debug!(node = %self.node, error = %e, "no nftables network policy tables to clear");
        }
        self.clear_host_port_leftovers().await;
    }

    /// The cgroup of every identified container. A cgroup claimed by two
    /// different workloads identifies neither, so both stay unknown, which
    /// `enforce` refuses.
    async fn cgroup_targets(
        &mut self,
        observed: &Observed,
    ) -> Result<(Vec<CgroupTarget>, Vec<String>), EnforcerError> {
        let mut warnings = Vec::new();
        let Some((root, host)) = self
            .datapath
            .as_ref()
            .map(|s| (s.cgroup_root.clone(), s.host.clone()))
        else {
            return Ok((Vec::new(), warnings));
        };
        let live: BTreeSet<&str> = observed
            .owned
            .iter()
            .map(|(_, i)| observed.containers[*i].id.as_str())
            .collect();
        if let Some(slot) = self.datapath.as_mut() {
            slot.pids.retain(|id, _| live.contains(id.as_str()));
        }
        let mut by_id: HashMap<u64, (WorkloadRef, Option<std::path::PathBuf>)> = HashMap::new();
        let mut conflicted: BTreeSet<u64> = BTreeSet::new();
        for (workload, index) in &observed.owned {
            let container = &observed.containers[*index];
            let Some(cgroup) = self.container_cgroup(&container.id).await? else {
                continue;
            };
            let Some((dir, attach)) = cgroup_target(&root, &cgroup) else {
                continue;
            };
            let Some(id) = host.cgroup_id(&dir) else {
                continue;
            };
            match by_id.get(&id) {
                Some((other, _)) if other != workload => {
                    if conflicted.insert(id) {
                        warnings.push(format!(
                            "cgroup {} holds instances of both {other} and {workload}; neither is identified there",
                            dir.display()
                        ));
                    }
                }
                Some(_) => {}
                None => {
                    by_id.insert(id, (*workload, attach.then_some(dir)));
                }
            }
        }
        let mut targets: Vec<CgroupTarget> = by_id
            .into_iter()
            .filter(|(id, _)| !conflicted.contains(id))
            .map(|(id, (workload, attach))| CgroupTarget {
                id,
                workload,
                attach,
            })
            .collect();
        targets.sort();
        Ok((targets, warnings))
    }

    /// The unified cgroup path of a container's init process. The PID is
    /// cached; a stale one (the container restarted) is looked up again.
    async fn container_cgroup(
        &mut self,
        container_id: &str,
    ) -> Result<Option<String>, EnforcerError> {
        let Some(slot) = self.datapath.as_ref() else {
            return Ok(None);
        };
        let host = slot.host.clone();
        if let Some(pid) = slot.pids.get(container_id).copied() {
            if let Some(cgroup) = host.cgroup_of(pid) {
                return Ok(Some(cgroup));
            }
        }
        let Some(pid) = self.instances.pid(container_id).await? else {
            return Ok(None);
        };
        if let Some(slot) = self.datapath.as_mut() {
            slot.pids.insert(container_id.to_string(), pid);
        }
        Ok(host.cgroup_of(pid))
    }

    fn publish(&self, plan: &NodePlan, snapshot: &PolicySnapshot) {
        self.dns.store(Arc::new(DnsPolicy::build(
            &plan.policies,
            &plan.identities,
            &snapshot.names,
            &snapshot.aliases,
        )));
        self.publish_egress(snapshot, &plan.local, &plan.identities);
    }

    /// Keep the host-port table (see [`host_port_ruleset`]) at `ruleset`,
    /// or removed when `None`. Applied only when it changed; a fresh
    /// process applies once, since it may have inherited one.
    async fn sync_host_ports(&mut self, ruleset: Option<String>) -> Result<(), EnforcerError> {
        let ruleset = match ruleset {
            Some(ruleset) => ruleset,
            // Nothing this process applied: a table a previous one left is
            // cleared with the other leftovers.
            None if self.host_ports.is_none() => return Ok(()),
            None => removal_ruleset(&host_port_table(&self.table)),
        };
        let removing = ruleset == removal_ruleset(&host_port_table(&self.table));
        let mut hasher = DefaultHasher::new();
        ruleset.hash(&mut hasher);
        let digest = hasher.finish();
        if self.host_ports.as_ref().map(|(held, _)| *held) == Some(digest) {
            return Ok(());
        }
        let mut tables = Vec::new();
        match self.executor.apply(&ruleset).await {
            Ok(()) => {
                tables = declared_tables(&ruleset);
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
        self.host_ports = (!removing).then_some((digest, tables));
        Ok(())
    }

    /// Forgets what this process applied when a table of it is gone from the
    /// kernel (a ruleset flush, a firewall reload, another tool), so the pass
    /// applies it again. A pass that trusted its memory instead would report
    /// a node as enforcing that filters nothing. When the kernel cannot be
    /// asked the pass fails, and so confirms nothing.
    async fn forget_missing_tables(&mut self) -> Result<(), EnforcerError> {
        let mut expected = match self.installed {
            Installed::Enforced(_) => self.tables.clone(),
            Installed::Unknown | Installed::Nothing | Installed::Shadow(_) => Vec::new(),
        };
        if let Some((_, tables)) = &self.host_ports {
            expected.extend(tables.iter().cloned());
        }
        if expected.is_empty() {
            return Ok(());
        }
        let present = self
            .executor
            .tables_present(&expected)
            .await
            .map_err(|source| EnforcerError::Apply {
                node: self.node.clone(),
                source,
            })?;
        if !present {
            warn!(
                node = %self.node,
                tables = ?expected,
                "network policy tables were removed from the kernel by something else; \
                 traffic was not filtered since, applying them again"
            );
            if matches!(self.installed, Installed::Enforced(_)) {
                self.installed = Installed::Unknown;
                // Whatever was opened meanwhile was never judged.
                self.enforced.rules_lost();
            }
            self.host_ports = None;
        }
        Ok(())
    }

    /// Clear a host-port table a previous process may have left. Tolerates
    /// a host without nft, where none can exist.
    async fn clear_host_port_leftovers(&mut self) {
        let table = host_port_table(&self.table);
        if let Err(error) = self.executor.clear_leftover_tables(&table).await {
            debug!(node = %self.node, %table, %error, "no network policy host-port table to clear");
        }
        self.host_ports = None;
    }

    async fn remove(&mut self, mode: NodeMode) -> Result<(), EnforcerError> {
        self.executor
            .apply(&node_removal_ruleset(&self.table))
            .await
            .map_err(|source| EnforcerError::Apply {
                node: self.node.clone(),
                source,
            })?;
        self.clear_host_port_leftovers().await;
        self.dns.store(Arc::new(DnsPolicy::open()));
        self.egress.store(Arc::new(EgressTable::default()));
        info!(node = %self.node, table = %self.table, %mode, "network policy removed from the node");
        self.installed = Installed::Nothing;
        Ok(())
    }

    /// Clears tables a previous process may have left, once per process.
    /// On failure the state stays [`Installed::Unknown`] and the next pass
    /// retries, so a stale restriction is never silently kept.
    async fn clear_leftovers(&mut self, mode: NodeMode) -> Result<(), EnforcerError> {
        self.executor
            .clear_leftover_tables(&self.table)
            .await
            .map_err(|source| EnforcerError::Apply {
                node: self.node.clone(),
                source,
            })?;
        self.clear_host_port_leftovers().await;
        self.dns.store(Arc::new(DnsPolicy::open()));
        self.egress.store(Arc::new(EgressTable::default()));
        info!(node = %self.node, table = %self.table, %mode, "cleared any network policy tables left by a previous process");
        self.installed = Installed::Nothing;
        Ok(())
    }

    /// Observes this node's containers and identifies them.
    async fn observe(&self, snapshot: &PolicySnapshot) -> Result<Observed, EnforcerError> {
        let containers = self.instances.observe().await?;
        let mut identities = IdentityMap::new();
        let mut local = BTreeSet::new();
        let mut owned: Vec<(WorkloadRef, usize)> = Vec::new();
        let mut unenforceable = BTreeSet::new();
        // Every address a container on this node holds, with the workload
        // it is an instance of (`None` when unidentified).
        let mut local_holders: HashMap<IpAddr, Option<WorkloadRef>> = HashMap::new();
        for (index, container) in containers.iter().enumerate() {
            let workload = identify(container, &snapshot.container_names);
            for addr in container_addresses(container) {
                local_holders
                    .entry(addr)
                    .and_modify(|holder| {
                        if *holder != workload {
                            // Two different holders: owned by neither.
                            *holder = None;
                        }
                    })
                    .or_insert(workload);
            }
            let Some(workload) = workload else {
                continue;
            };
            local.insert(workload);
            // Whatever the datapath: nftables has no address to filter by,
            // and the eBPF programs let loopback through, which for such a
            // container is the host's, with every port published there.
            if container.host_network {
                unenforceable.insert(workload);
            }
            for addr in container_addresses(container) {
                identities.insert(workload, addr);
            }
            owned.push((workload, index));
        }
        self.policies.observed(&identities);
        self.policies.unenforceable(&unenforceable);
        let local_addresses: BTreeSet<IpAddr> = local
            .iter()
            .flat_map(|workload| identities.addresses(workload).collect::<Vec<_>>())
            .collect();
        merge_remote(
            &self.node,
            &mut identities,
            &snapshot.remote,
            &local_holders,
        );

        let mut system_peers = snapshot.system_peers.clone();
        for container in &containers {
            let Some(system) = snapshot.system_container(container) else {
                continue;
            };
            for addr in container_addresses(container) {
                system_peers.push(SystemPeer {
                    cidr: Cidr::host(addr),
                    ports: system.ports,
                    protocol: system.protocol,
                });
            }
        }
        Ok(Observed {
            containers,
            local_addresses,
            identities,
            local,
            owned,
            system_peers,
        })
    }

    /// Computes the transaction for the current instances and policies.
    pub async fn plan(&mut self, snapshot: &PolicySnapshot) -> Result<NodePlan, EnforcerError> {
        self.plan_with(snapshot, true).await
    }

    /// [`Self::plan`]; without `current`, `snapshot` is the policy last read
    /// and says nothing about workloads that appeared since.
    async fn plan_with(
        &mut self,
        snapshot: &PolicySnapshot,
        current: bool,
    ) -> Result<NodePlan, EnforcerError> {
        let observed = self.observe(snapshot).await?;
        let networks = self.workload_networks(&observed).await?;
        let published = published_ports(&observed, &snapshot.policies, &networks);
        let holders = self.holders(&observed, snapshot, current);
        let hold = Hold::new(&networks, holders.keys().copied());
        let Observed {
            containers,
            local_addresses,
            identities,
            local,
            owned,
            system_peers,
        } = observed;
        let owned: Vec<(WorkloadRef, &ObservedContainer)> = owned
            .into_iter()
            .map(|(workload, index)| (workload, &containers[index]))
            .collect();

        let mut policies: Vec<WorkloadPolicy> = snapshot
            .policies
            .iter()
            .filter(|p| local.contains(&p.subject))
            .cloned()
            .collect();
        for policy in &mut policies {
            if policy.egress == Profile::Restricted {
                for (index, peer) in system_peers.iter().enumerate() {
                    policy.rules.push(Rule {
                        id: -(index as i64) - 1,
                        direction: Direction::Egress,
                        peer: Peer::Cidr(peer.cidr),
                        ports: peer.ports,
                        protocol: peer.protocol,
                        action: Action::Allow,
                        origin: Origin::System,
                    });
                }
            }
        }

        let compiled = compile(&self.table, &policies, &identities).map_err(|source| {
            EnforcerError::Compile {
                node: self.node.clone(),
                source,
            }
        })?;
        let bindings = self.bindings(&owned).await?;
        let bridge =
            compile_bindings(&self.table, &bindings).map_err(|source| EnforcerError::Binding {
                node: self.node.clone(),
                source,
            })?;
        let mut ruleset = compiled.ruleset;
        ruleset.push_str(&bridge);
        ruleset.push_str(&hold_ruleset(&self.table, &hold));
        let mut hasher = DefaultHasher::new();
        ruleset.hash(&mut hasher);
        Ok(NodePlan {
            digest: hasher.finish(),
            ruleset,
            policies,
            identities,
            bindings,
            warnings: compiled.warnings,
            local,
            local_addresses,
            holders,
            published,
        })
    }

    async fn bindings(
        &mut self,
        owned: &[(WorkloadRef, &ObservedContainer)],
    ) -> Result<Vec<PortBinding>, EnforcerError> {
        let live: BTreeSet<&str> = owned
            .iter()
            .flat_map(|(_, c)| c.endpoints.iter().map(|e| e.endpoint_id.as_str()))
            .collect();
        self.port_cache.retain(|id, _| live.contains(id.as_str()));

        let mut queries: Vec<(PortQuery, String)> = Vec::new();
        let mut pids: HashMap<&str, Option<i64>> = HashMap::new();
        for (_, container) in owned {
            for endpoint in &container.endpoints {
                let Some(mac) = endpoint.mac.as_deref().filter(|m| !m.is_empty()) else {
                    continue;
                };
                if endpoint.endpoint_id.is_empty()
                    || self.port_cache.contains_key(&endpoint.endpoint_id)
                {
                    continue;
                }
                let pid = match pids.get(container.id.as_str()) {
                    Some(pid) => *pid,
                    None => {
                        let pid = self.instances.pid(&container.id).await?;
                        pids.insert(&container.id, pid);
                        pid
                    }
                };
                if let Some(pid) = pid.filter(|p| *p > 0) {
                    queries.push((
                        PortQuery {
                            pid,
                            mac: mac.to_ascii_lowercase(),
                        },
                        endpoint.endpoint_id.clone(),
                    ));
                }
            }
        }
        if !queries.is_empty() {
            let plain: Vec<PortQuery> = queries.iter().map(|(q, _)| q.clone()).collect();
            let found =
                self.ports
                    .resolve(&plain)
                    .await
                    .map_err(|source| EnforcerError::Apply {
                        node: self.node.clone(),
                        source,
                    })?;
            for (query, endpoint_id) in queries {
                if let Some(port) = found.get(&query) {
                    self.port_cache.insert(endpoint_id, port.clone());
                }
            }
        }

        let mut bindings = Vec::new();
        for (workload, container) in owned {
            for endpoint in &container.endpoints {
                let Some(port) = self.port_cache.get(&endpoint.endpoint_id) else {
                    continue;
                };
                let mut binding = PortBinding::new(*workload, port.clone());
                if let Some(v4) = endpoint.ipv4 {
                    binding = binding.with(IpAddr::V4(v4));
                }
                if let Some(v6) = endpoint.ipv6 {
                    binding = binding.with(IpAddr::V6(v6));
                }
                bindings.push(binding);
            }
        }
        Ok(bindings)
    }

    /// Runs passes until the task is dropped. A failed pass is logged and
    /// retried on the next tick; it never takes the node down.
    pub async fn run(mut self, interval: Duration) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let wake = self.wake.clone();
        loop {
            // With nftables a container start only matters while enforcing;
            // elsewhere the interval is enough and an idle node stays idle.
            let follows_containers =
                self.datapath.is_some() || matches!(self.installed, Installed::Enforced(_));
            match &wake {
                Some(wake) if follows_containers => {
                    tokio::select! {
                        _ = ticker.tick() => {}
                        _ = wake.notified() => {
                            // A burst of container events (a rollout) is
                            // one pass.
                            tokio::time::sleep(WAKE_DEBOUNCE).await;
                            ticker.reset();
                        }
                    }
                }
                _ => {
                    ticker.tick().await;
                }
            }
            match self.reconcile().await {
                Ok(outcome) => {
                    if !matches!(outcome, PassOutcome::Off | PassOutcome::Unchanged { .. }) {
                        debug!(node = %self.node, ?outcome, "network policy pass");
                    }
                    self.policies.applied(&outcome).await;
                }
                Err(e) => warn!(node = %self.node, error = %e, "network policy pass failed"),
            }
        }
    }
}

/// How long a pass waits after a wake-up, so a burst of events is one pass.
const WAKE_DEBOUNCE: Duration = Duration::from_millis(150);

/// Most blocked-flow samples logged per pass.
const SAMPLES_PER_PASS: usize = 32;

fn open_slot(slot: &mut DatapathSlot) -> Result<&mut Box<dyn CgroupDatapath>, DatapathError> {
    if slot.open.is_none() {
        slot.open = Some((slot.opener)()?);
    }
    slot.open.as_mut().ok_or(DatapathError::NotBuiltIn)
}

/// Logs the flows the programs refused (or would have) since the last pass.
fn log_samples(node: &str, slot: &mut DatapathSlot) {
    let Some(datapath) = slot.open.as_mut() else {
        return;
    };
    for sample in datapath.drain_samples(SAMPLES_PER_PASS) {
        let addr: IpAddr = if sample.family == temps_netpol_ebpf_common::AF_INET {
            IpAddr::V4(Ipv4Addr::new(
                sample.addr[0],
                sample.addr[1],
                sample.addr[2],
                sample.addr[3],
            ))
        } else {
            IpAddr::V6(Ipv6Addr::from(sample.addr))
        };
        let direction = if sample.dir == temps_netpol_ebpf_common::DIR_EGRESS {
            "egress"
        } else {
            "ingress"
        };
        info!(
            node = %node,
            subject = %describe_identity(sample.subject),
            peer = %describe_identity(sample.peer),
            %addr,
            port = sample.port,
            protocol = sample.proto,
            direction,
            rule = sample.rule,
            would_block = sample.would_block == 1,
            "network policy refused a flow"
        );
    }
}

/// The IPv4 and IPv6 addresses of every endpoint of a container.
fn container_addresses(container: &ObservedContainer) -> impl Iterator<Item = IpAddr> + '_ {
    container.endpoints.iter().flat_map(|endpoint| {
        endpoint
            .ipv4
            .map(IpAddr::V4)
            .into_iter()
            .chain(endpoint.ipv6.map(IpAddr::V6))
    })
}

/// Adds the worker-hosted addresses the control plane recorded to the
/// identities observed on this node.
///
/// A workload may run both here and elsewhere (a database cluster with a
/// local monitor and data members on workers), so every remote address is
/// kept whether or not the workload also has a local instance: a peer set
/// must hold all of a workload's instances, or an allow misses the remote
/// members and a deny lets them through.
///
/// What this node observes is authoritative for the addresses it holds,
/// though. A remote record naming an address that a local container of a
/// *different* workload (or an unidentified one) holds is stale or
/// colliding; merging it would hand that local container the remote
/// workload's identity, so it is skipped. A record repeating the address of
/// a local instance of the same workload is harmless (sets deduplicate).
fn merge_remote(
    node: &str,
    identities: &mut IdentityMap,
    remote: &IdentityMap,
    local_holders: &HashMap<IpAddr, Option<WorkloadRef>>,
) {
    for workload in remote.workloads() {
        for addr in remote.addresses(workload) {
            if let Some(holder) = local_holders.get(&addr) {
                if holder.as_ref() != Some(workload) {
                    debug!(
                        node = %node,
                        remote_workload = %workload,
                        local_holder = ?holder,
                        %addr,
                        "remote address is held by another container on this node; skipped"
                    );
                    continue;
                }
            }
            identities.insert(*workload, addr);
        }
    }
}

/// Picks the node's datapath: eBPF when this build embeds the programs, the
/// Docker daemon is on this host and the host meets the requirements;
/// nftables otherwise. The choice and the reason are logged once.
pub fn with_best_datapath(enforcer: NodeEnforcer, daemon_is_local: bool) -> NodeEnforcer {
    if !daemon_is_local {
        info!(
            node = %enforcer.node,
            "network policy backend: nftables (the Docker daemon is not on this host, so its containers' cgroups are not visible)"
        );
        return enforcer;
    }
    let config = DatapathConfig::default();
    match crate::ebpf::available_datapath(config.clone()) {
        Ok(opener) => {
            info!(
                node = %enforcer.node,
                pin_dir = %config.pin_dir.display(),
                "network policy backend: eBPF (loaded on the first pass outside off)"
            );
            enforcer.with_datapath(opener, &config)
        }
        Err(reason) => {
            info!(node = %enforcer.node, %reason, "network policy backend: nftables");
            enforcer
        }
    }
}

/// A fixed snapshot, for tests and for nodes whose policy is pushed
/// rather than read.
pub struct StaticPolicySource {
    mode: ArcSwap<NodeMode>,
    snapshot: ArcSwap<PolicySnapshot>,
    observed: ArcSwap<IdentityMap>,
    unenforceable: ArcSwap<BTreeSet<WorkloadRef>>,
}

impl StaticPolicySource {
    pub fn new(mode: NodeMode, snapshot: PolicySnapshot) -> Self {
        Self {
            mode: ArcSwap::from_pointee(mode),
            snapshot: ArcSwap::from_pointee(snapshot),
            observed: ArcSwap::from_pointee(IdentityMap::new()),
            unenforceable: ArcSwap::from_pointee(BTreeSet::new()),
        }
    }

    /// The local workloads the last pass observed.
    pub fn last_observed(&self) -> IdentityMap {
        (**self.observed.load()).clone()
    }

    /// The workloads the last pass could not enforce for.
    pub fn last_unenforceable(&self) -> BTreeSet<WorkloadRef> {
        (**self.unenforceable.load()).clone()
    }

    pub fn set_mode(&self, mode: NodeMode) {
        self.mode.store(Arc::new(mode));
    }

    pub fn set_snapshot(&self, snapshot: PolicySnapshot) {
        self.snapshot.store(Arc::new(snapshot));
    }
}

#[async_trait]
impl PolicySource for StaticPolicySource {
    async fn mode(&self) -> Result<NodeMode, EnforcerError> {
        Ok(**self.mode.load())
    }

    async fn snapshot(&self) -> Result<PolicySnapshot, EnforcerError> {
        Ok((**self.snapshot.load()).clone())
    }

    fn observed(&self, local: &IdentityMap) {
        self.observed.store(Arc::new(local.clone()));
    }

    fn unenforceable(&self, workloads: &BTreeSet<WorkloadRef>) {
        self.unenforceable.store(Arc::new(workloads.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    mod start_gap;

    use crate::conntrack::Forget;

    #[derive(Default)]
    struct RecordingExecutor {
        applied: Mutex<Vec<String>>,
        /// Host-port rulesets, kept apart so `applied` stays the policy's.
        host_ports: Mutex<Vec<String>>,
        /// Makes the next apply fail once, as a missing helper would.
        fail_next: std::sync::atomic::AtomicBool,
        /// The tables the applied rulesets leave in the kernel.
        kernel: Mutex<BTreeSet<String>>,
        /// Makes asking for the tables fail.
        blind: std::sync::atomic::AtomicBool,
        /// What `nft list` answers: the table a previous process left.
        listing: Mutex<Option<String>>,
        /// Addresses and kept sources of every request to forget connections.
        forgotten: Mutex<Vec<(BTreeSet<IpAddr>, Vec<Cidr>)>>,
        fail_forget: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl NftExecutor for RecordingExecutor {
        async fn apply(&self, ruleset: &str) -> Result<(), NftError> {
            if self.fail_next.swap(false, Ordering::Relaxed) {
                return Err(NftError::Timeout {
                    location: self.location(),
                    timeout_secs: 1,
                });
            }
            {
                let mut kernel = self.kernel.lock().await;
                for line in ruleset.lines() {
                    if let Some(table) = line.strip_prefix("delete table ") {
                        kernel.remove(table);
                    }
                }
                kernel.extend(declared_tables(ruleset));
            }
            if ruleset.contains("inet temps_netpol_t_hp") {
                self.host_ports.lock().await.push(ruleset.to_string());
            } else {
                self.applied.lock().await.push(ruleset.to_string());
            }
            Ok(())
        }
        async fn remove(&self, _table: &TableName) -> Result<(), NftError> {
            Ok(())
        }
        async fn list(&self, _table: &TableName) -> Result<Option<String>, NftError> {
            Ok(self.listing.lock().await.clone())
        }
        async fn forget_connections(&self, request: Forget) -> Result<usize, NftError> {
            self.forgotten
                .lock()
                .await
                .push((request.addresses, request.keep));
            if self.fail_forget.load(Ordering::Relaxed) {
                return Err(NftError::Connections {
                    location: self.location(),
                    reason: "refused".to_string(),
                });
            }
            Ok(1)
        }
        async fn tables_present(&self, tables: &[String]) -> Result<bool, NftError> {
            if self.blind.load(Ordering::Relaxed) {
                return Err(NftError::Timeout {
                    location: self.location(),
                    timeout_secs: 1,
                });
            }
            let kernel = self.kernel.lock().await;
            Ok(tables.iter().all(|table| kernel.contains(table)))
        }
        fn location(&self) -> String {
            "a test recorder".to_string()
        }
    }

    struct FixedInstances {
        containers: std::sync::Mutex<Vec<ObservedContainer>>,
        networks: std::sync::Mutex<Vec<ObservedNetwork>>,
        observed: AtomicUsize,
    }

    #[async_trait]
    impl InstanceSource for FixedInstances {
        async fn observe(&self) -> Result<Vec<ObservedContainer>, EnforcerError> {
            self.observed.fetch_add(1, Ordering::Relaxed);
            Ok(self
                .containers
                .lock()
                .map(|c| c.clone())
                .unwrap_or_default())
        }
        async fn pid(&self, container_id: &str) -> Result<Option<i64>, EnforcerError> {
            Ok(container_id.trim_start_matches('c').parse().ok())
        }
        async fn networks(&self) -> Result<Vec<ObservedNetwork>, EnforcerError> {
            Ok(self.networks.lock().map(|n| n.clone()).unwrap_or_default())
        }
    }

    struct CountingPorts {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl PortResolver for CountingPorts {
        async fn resolve(
            &self,
            queries: &[PortQuery],
        ) -> Result<HashMap<PortQuery, String>, NftError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(queries
                .iter()
                .map(|q| (q.clone(), format!("veth{}", q.pid)))
                .collect())
        }
    }

    fn container(id: u32, labels: &[(&str, &str)], ip: &str) -> ObservedContainer {
        ObservedContainer {
            id: format!("c{id}"),
            name: format!("app-{id}"),
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            endpoints: vec![Endpoint {
                network: "temps".into(),
                endpoint_id: format!("ep{id}"),
                mac: Some(format!("02:42:0a:00:00:{id:02x}")),
                ipv4: Some(ip.parse().unwrap()),
                ipv6: None,
            }],
            host_network: false,
            published: Vec::new(),
        }
    }

    fn sandbox(id: i64) -> WorkloadRef {
        WorkloadRef::new(WorkloadKind::Sandbox, id)
    }

    fn service(id: i64) -> WorkloadRef {
        WorkloadRef::new(WorkloadKind::Service, id)
    }

    struct Harness {
        enforcer: NodeEnforcer,
        executor: Arc<RecordingExecutor>,
        policies: Arc<StaticPolicySource>,
        instances: Arc<FixedInstances>,
        ports: Arc<CountingPorts>,
        dns: Arc<ArcSwap<DnsPolicy>>,
        egress: Arc<ArcSwap<EgressTable>>,
    }

    fn harness_snapshot() -> PolicySnapshot {
        PolicySnapshot {
            policies: vec![WorkloadPolicy {
                subject: sandbox(1),
                egress: Profile::Restricted,
                ingress: Profile::Open,
                rules: vec![Rule {
                    id: 1,
                    direction: Direction::Egress,
                    peer: Peer::Workload(service(5)),
                    ports: Some(PortRange::single(5432)),
                    protocol: L4Protocol::Tcp,
                    action: Action::Allow,
                    origin: Origin::Link,
                }],
            }],
            container_names: HashMap::from([("app-2".to_string(), service(5))]),
            system_peers: vec![SystemPeer {
                cidr: "10.237.1.53/32".parse().unwrap(),
                ports: Some(PortRange::single(53)),
                protocol: L4Protocol::Any,
            }],
            names: vec![NamedWorkload {
                fqdn: "db.shop.temps.local".into(),
                owner: service(5),
            }],
            egress: vec![EgressPolicy {
                subject: sandbox(1),
                rules: Vec::new(),
                record: true,
                public_only: false,
            }],
            ..Default::default()
        }
    }

    /// The published egress table resolves sandbox 1 by its address.
    fn egress_knows_sandbox_1(egress: &ArcSwap<EgressTable>) -> bool {
        egress
            .load()
            .lookup("10.237.1.2".parse().unwrap())
            .is_some_and(|rules| rules.workload == sandbox(1) && rules.record)
    }

    fn harness(mode: NodeMode) -> Harness {
        let executor = Arc::new(RecordingExecutor::default());
        let instances = Arc::new(FixedInstances {
            containers: std::sync::Mutex::new(vec![
                container(
                    1,
                    &[(labels::KIND, "sandbox"), (labels::OWNER_ID, "1")],
                    "10.237.1.2",
                ),
                container(2, &[], "10.237.1.3"),
                container(3, &[(ENVIRONMENT_LABEL, "7")], "10.237.1.4"),
            ]),
            networks: std::sync::Mutex::new(Vec::new()),
            observed: AtomicUsize::new(0),
        });
        let snapshot = harness_snapshot();
        let policies = Arc::new(StaticPolicySource::new(mode, snapshot));
        let ports = Arc::new(CountingPorts {
            calls: AtomicUsize::new(0),
        });
        let dns = Arc::new(ArcSwap::from_pointee(DnsPolicy::open()));
        let egress = Arc::new(ArcSwap::from_pointee(EgressTable::default()));
        let enforcer = NodeEnforcer::new(
            "node-a",
            TableName::new("temps_netpol_t").unwrap(),
            executor.clone(),
            ports.clone(),
            instances.clone(),
            policies.clone(),
            dns.clone(),
            egress.clone(),
        );
        Harness {
            enforcer,
            executor,
            policies,
            instances,
            ports,
            dns,
            egress,
        }
    }

    #[test]
    fn modes_parse_and_print() {
        for mode in NodeMode::ALL {
            assert_eq!(mode.as_str().parse::<NodeMode>(), Ok(mode));
        }
        assert_eq!(NodeMode::default(), NodeMode::Off);
        assert_eq!(
            "legacy".parse::<NodeMode>(),
            Ok(NodeMode::Off),
            "the former name"
        );
        assert!("Off".parse::<NodeMode>().is_err());
        assert_eq!(NodeMode::Off.stored_str(), "legacy", "stored as before");
        assert_eq!(NodeMode::Enforce.stored_str(), "enforce");
        for name in ["off", "legacy"] {
            let mode: NodeMode = serde_json::from_str(&format!("\"{name}\"")).unwrap();
            assert_eq!(mode, NodeMode::Off);
        }
        assert_eq!(serde_json::to_string(&NodeMode::Off).unwrap(), r#""off""#);
    }

    /// The mode on the wire is named for the agent: `off` to an agent
    /// older than protocol 3, whose enum has no `off`.
    #[test]
    fn the_mode_is_named_for_the_agents_protocol() {
        let answer = |protocol| {
            serde_json::to_value(NodePolicy {
                mode: NodeMode::Off,
                protocol,
                ..Default::default()
            })
            .unwrap()
        };
        assert_eq!(answer(0)["mode"], "legacy");
        assert_eq!(answer(2)["mode"], "legacy");
        assert_eq!(answer(PROTOCOL_OFF_MODE)["mode"], "off");
        assert_eq!(answer(POLICY_PROTOCOL)["mode"], "off");
        let enforce = NodePolicy {
            mode: NodeMode::Enforce,
            ..Default::default()
        };
        assert_eq!(serde_json::to_value(enforce).unwrap()["mode"], "enforce");
        assert!(
            answer(0).get("protocol").is_none(),
            "the recipient's protocol is not sent"
        );
    }

    /// An old agent sends no protocol and no digest; its report still
    /// parses, as a protocol-0 report.
    #[test]
    fn an_old_agents_report_reads_as_protocol_zero() {
        let report: NodePolicyReport =
            serde_json::from_str(r#"{"backend":"nftables","identities":[]}"#).unwrap();
        assert_eq!(report.protocol, 0);
        assert_eq!(report.held_snapshot, None);
        let new = NodePolicyReport {
            backend: "ebpf".into(),
            protocol: POLICY_PROTOCOL,
            held_snapshot: Some("00ff".into()),
            ..Default::default()
        };
        let json = serde_json::to_value(&new).unwrap();
        assert_eq!(json["protocol"], POLICY_PROTOCOL);
        assert_eq!(json["held_snapshot"], "00ff");
    }

    /// An old control plane answers `off` with the mode alone; a new
    /// agent reads it as no snapshot, not unchanged.
    #[test]
    fn an_old_control_planes_answer_has_no_snapshot_and_is_not_unchanged() {
        let policy: NodePolicy = serde_json::from_str(r#"{"mode":"legacy"}"#).unwrap();
        assert_eq!(policy.mode, NodeMode::Off);
        assert!(policy.snapshot.is_none());
        assert!(!policy.unchanged);
        assert_eq!(policy.snapshot_digest, None);
    }

    /// A new control plane's answers parse in an old agent: its
    /// `NodePolicy` had only `mode` and `snapshot`, its mode enum only
    /// `legacy`, `shadow` and `enforce` (strict), and it ignored the rest.
    #[test]
    fn a_new_control_planes_answers_parse_in_an_old_agent() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum OldNodeMode {
            Legacy,
            Shadow,
            Enforce,
        }
        #[derive(Deserialize)]
        struct OldNodePolicy {
            mode: OldNodeMode,
            #[serde(default)]
            snapshot: Option<PolicySnapshot>,
        }
        // What the control plane sends an old agent: protocol 0, `off`,
        // and no snapshot in `off` (see `node_policy`).
        let off = NodePolicy {
            mode: NodeMode::Off,
            protocol: 0,
            ..Default::default()
        };
        let old: OldNodePolicy =
            serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
        assert_eq!(old.mode, OldNodeMode::Legacy);
        assert!(old.snapshot.is_none());
        let enforce = NodePolicy {
            mode: NodeMode::Enforce,
            snapshot: Some(harness_snapshot()),
            protocol: 0,
            ..Default::default()
        };
        let old: OldNodePolicy =
            serde_json::from_str(&serde_json::to_string(&enforce).unwrap()).unwrap();
        assert_eq!(old.mode, OldNodeMode::Enforce);
        assert!(old.snapshot.is_some());
        // Even a protocol-2 answer with a digest parses in an old agent.
        let unchanged = NodePolicy {
            mode: NodeMode::Off,
            snapshot_digest: Some("00ff".into()),
            unchanged: true,
            protocol: 2,
            ..Default::default()
        };
        let old: OldNodePolicy =
            serde_json::from_str(&serde_json::to_string(&unchanged).unwrap()).unwrap();
        assert_eq!(old.mode, OldNodeMode::Legacy);
    }

    /// A new agent reads either name, from a control plane of any age.
    #[test]
    fn a_new_agent_reads_off_and_legacy() {
        for name in ["off", "legacy"] {
            let policy: NodePolicy =
                serde_json::from_str(&format!(r#"{{"mode":"{name}"}}"#)).unwrap();
            assert_eq!(policy.mode, NodeMode::Off);
        }
    }

    #[test]
    fn equal_snapshots_have_equal_digests() {
        let a = harness_snapshot();
        assert_eq!(snapshot_digest(&a), snapshot_digest(&a.clone()));
        let mut b = harness_snapshot();
        b.system_ingress.push("10.0.0.0/8".parse().unwrap());
        assert_ne!(snapshot_digest(&a), snapshot_digest(&b));
    }

    #[test]
    fn containers_are_identified_by_name_then_environment_then_plane_labels() {
        let names = HashMap::from([("app-2".to_string(), service(5))]);
        let plane = container(
            1,
            &[(labels::KIND, "job"), (labels::OWNER_ID, "4")],
            "10.0.0.1",
        );
        assert_eq!(
            identify(&plane, &names),
            Some(WorkloadRef::new(WorkloadKind::Job, 4))
        );
        assert_eq!(
            identify(&container(2, &[], "10.0.0.2"), &names),
            Some(service(5))
        );
        assert_eq!(
            identify(
                &container(3, &[(ENVIRONMENT_LABEL, "7")], "10.0.0.3"),
                &names
            ),
            Some(WorkloadRef::new(WorkloadKind::Deployment, 7))
        );
        let helper = container(9, &[(labels::KIND, "backup")], "10.0.0.9");
        assert_eq!(
            identify(&helper, &names),
            None,
            "backup helpers are not workloads"
        );
    }

    /// Docker copies an image's labels to its containers. A replica started
    /// before Temps set the kind and owner itself carries whatever its image
    /// says there; the environment label, which Temps always set, decides.
    #[test]
    fn an_image_label_cannot_move_a_workload_to_another_identity() {
        let environment = WorkloadRef::new(WorkloadKind::Deployment, 7);
        for kind in ["service", "sandbox", "job", "function", "deployment"] {
            let claimed = container(
                1,
                &[
                    (labels::KIND, kind),
                    (labels::OWNER_ID, "5"),
                    (ENVIRONMENT_LABEL, "7"),
                ],
                "10.0.0.1",
            );
            assert_eq!(
                identify(&claimed, &HashMap::new()),
                Some(environment),
                "{kind}"
            );
        }
        // A sandbox runs its user's image: none of its labels count.
        let names = HashMap::from([("app-2".to_string(), sandbox(3))]);
        let claimed = container(
            2,
            &[
                (labels::KIND, "service"),
                (labels::OWNER_ID, "5"),
                (ENVIRONMENT_LABEL, "7"),
            ],
            "10.0.0.2",
        );
        assert_eq!(identify(&claimed, &names), Some(sandbox(3)));
        // A managed service's image does not make it another service.
        let names = HashMap::from([("app-3".to_string(), service(9))]);
        let claimed = container(
            3,
            &[
                (labels::KIND, "service"),
                (labels::OWNER_ID, "5"),
                (ENVIRONMENT_LABEL, ""),
            ],
            "10.0.0.3",
        );
        assert_eq!(identify(&claimed, &names), Some(service(9)));
    }

    /// A service created before Temps set the environment label itself is
    /// kept while its image and ports match, with whatever its image says.
    #[test]
    fn an_existing_service_keeps_its_identity_over_its_images_environment_label() {
        let names = HashMap::from([("app-3".to_string(), service(9))]);
        for inherited in [
            &[(ENVIRONMENT_LABEL, "7")][..],
            &[
                (ENVIRONMENT_LABEL, "7"),
                (labels::KIND, "job"),
                (labels::OWNER_ID, "5"),
            ],
        ] {
            assert_eq!(
                identify(&container(3, inherited, "10.0.0.3"), &names),
                Some(service(9)),
                "{inherited:?}"
            );
        }
    }

    /// A replica is named after its project, so its name can equal that of
    /// a service on another node. It stays under its environment's policy.
    #[test]
    fn a_replica_named_like_a_service_stays_in_its_environment() {
        let names = HashMap::from([("app-3".to_string(), service(9))]);
        let replica = container(
            3,
            &[
                (labels::KIND, "deployment"),
                (labels::OWNER_ID, "42"),
                (ENVIRONMENT_LABEL, "7"),
            ],
            "10.0.0.3",
        );
        assert_eq!(
            identify(&replica, &names),
            Some(WorkloadRef::new(WorkloadKind::Deployment, 7))
        );
    }

    #[test]
    fn plane_deployment_replicas_are_identified_by_their_environment() {
        let names = HashMap::new();
        // Revision 42 of environment 7, as the plane labels it: the policy
        // subject is deployment/7, never deployment/42.
        let replica = container(
            1,
            &[
                (labels::KIND, "deployment"),
                (labels::OWNER_ID, "42"),
                (ENVIRONMENT_LABEL, "7"),
            ],
            "10.0.0.1",
        );
        assert_eq!(
            identify(&replica, &names),
            Some(WorkloadRef::new(WorkloadKind::Deployment, 7))
        );
        // Without an environment label the deployment id is not an
        // environment id: no identity rather than someone else's rules.
        let unlabelled = container(
            2,
            &[(labels::KIND, "deployment"), (labels::OWNER_ID, "42")],
            "10.0.0.2",
        );
        assert_eq!(identify(&unlabelled, &names), None);
        // A legacy deployment container carries only the environment label.
        let legacy = container(3, &[(ENVIRONMENT_LABEL, "7")], "10.0.0.3");
        assert_eq!(
            identify(&legacy, &names),
            Some(WorkloadRef::new(WorkloadKind::Deployment, 7))
        );
    }

    /// `off` knows its workloads but never filters: the safety property
    /// the early return used to give. One container list per pass, the
    /// egress table published and the observation reported, and nothing
    /// else: no nft apply (policy or host ports), no port resolution (no
    /// helper container), the DNS view open.
    #[tokio::test]
    async fn legacy_observes_and_publishes_but_never_filters() {
        let mut h = harness(NodeMode::Off);
        // The first pass of a process clears what a previous one may have
        // left (see a_restarted_legacy_node_clears_tables_a_previous_process_left).
        assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        h.executor.applied.lock().await.clear();
        h.executor.host_ports.lock().await.clear();
        assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        assert!(h.executor.applied.lock().await.is_empty(), "no nft policy");
        assert!(
            h.executor.host_ports.lock().await.is_empty(),
            "no host-port ruleset"
        );
        assert_eq!(
            h.ports.calls.load(Ordering::Relaxed),
            0,
            "no port resolution, so no helper container"
        );
        assert_eq!(h.dns.load().restricted_sources(), 0, "DNS stays open");
        assert_eq!(
            h.instances.observed.load(Ordering::Relaxed),
            2,
            "one container list per pass"
        );
        assert!(egress_knows_sandbox_1(&h.egress));
        assert!(
            h.policies
                .last_observed()
                .addresses(&sandbox(1))
                .any(|a| a == "10.237.1.2".parse::<IpAddr>().unwrap()),
            "the observation is reported in off too"
        );
    }

    /// In `off` with no policy that records, the egress table would serve
    /// nothing and the observation is read by no one: the containers are
    /// not listed at all, so an idle node costs nothing per pass.
    #[tokio::test]
    async fn off_without_recording_lists_no_containers() {
        let mut h = harness(NodeMode::Off);
        let mut snapshot = harness_snapshot();
        for policy in &mut snapshot.egress {
            policy.record = false;
        }
        assert!(!snapshot.egress.is_empty(), "rules, but none records");
        h.policies.set_snapshot(snapshot);
        assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        assert_eq!(
            h.instances.observed.load(Ordering::Relaxed),
            0,
            "no Docker call"
        );
        assert!(h.egress.load().is_empty());
    }

    /// A node switched to `off` without recording observes nothing, and
    /// reports nothing either: what it observed while enforcing is cleared,
    /// so switched back it never republishes addresses that may have
    /// passed to other containers meanwhile.
    #[tokio::test]
    async fn off_without_recording_forgets_what_it_observed() {
        let mut h = harness(NodeMode::Off);
        h.enforcer.reconcile().await.unwrap();
        assert!(
            h.policies.last_observed().address_count() > 0,
            "observed while its snapshot records"
        );
        let mut snapshot = harness_snapshot();
        for policy in &mut snapshot.egress {
            policy.record = false;
        }
        h.policies.set_snapshot(snapshot);
        h.enforcer.reconcile().await.unwrap();
        assert_eq!(
            h.policies.last_observed().address_count(),
            0,
            "nothing left to republish"
        );
    }

    /// A source with no snapshot in `off`: an older control plane.
    struct NoOffSnapshot(Arc<StaticPolicySource>);

    #[async_trait]
    impl PolicySource for NoOffSnapshot {
        async fn mode(&self) -> Result<NodeMode, EnforcerError> {
            self.0.mode().await
        }
        async fn snapshot(&self) -> Result<PolicySnapshot, EnforcerError> {
            self.0.snapshot().await
        }
        async fn off_snapshot(&self) -> Result<Option<PolicySnapshot>, EnforcerError> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn legacy_without_a_snapshot_observes_nothing_as_before() {
        let h = harness(NodeMode::Off);
        let mut enforcer = NodeEnforcer::new(
            "node-a",
            TableName::new("temps_netpol_t").unwrap(),
            h.executor.clone(),
            h.ports.clone(),
            h.instances.clone(),
            Arc::new(NoOffSnapshot(h.policies.clone())),
            h.dns.clone(),
            h.egress.clone(),
        );
        assert_eq!(enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        // The first pass cleared leftovers; the second touches nothing.
        h.executor.applied.lock().await.clear();
        assert_eq!(enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        assert_eq!(
            h.instances.observed.load(Ordering::Relaxed),
            0,
            "no Docker call"
        );
        assert!(h.egress.load().is_empty());
        assert!(h.executor.applied.lock().await.is_empty());
    }

    struct FailingInstances;

    #[async_trait]
    impl InstanceSource for FailingInstances {
        async fn observe(&self) -> Result<Vec<ObservedContainer>, EnforcerError> {
            Err(EnforcerError::Source {
                node: "node-a".into(),
                reason: "docker is not running".into(),
            })
        }
        async fn pid(&self, _container_id: &str) -> Result<Option<i64>, EnforcerError> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn a_failed_observation_never_fails_a_legacy_pass() {
        let h = harness(NodeMode::Off);
        let mut enforcer = NodeEnforcer::new(
            "node-a",
            TableName::new("temps_netpol_t").unwrap(),
            h.executor.clone(),
            h.ports.clone(),
            Arc::new(FailingInstances),
            h.policies.clone(),
            h.dns.clone(),
            h.egress.clone(),
        );
        assert_eq!(enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        h.executor.applied.lock().await.clear();
        assert_eq!(enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        assert!(
            h.egress.load().is_empty(),
            "the table is emptied, not kept stale"
        );
        assert!(h.executor.applied.lock().await.is_empty());
    }

    #[tokio::test]
    async fn shadow_computes_without_applying_or_restricting() {
        let mut h = harness(NodeMode::Shadow);
        let outcome = h.enforcer.reconcile().await.unwrap();
        let PassOutcome::Shadowed(summary) = outcome else {
            panic!("expected a shadow pass, got {outcome:?}");
        };
        assert_eq!(summary.local_workloads, 3);
        assert_eq!(summary.enforced_policies, 1);
        assert_eq!(summary.bindings, 3);
        assert_eq!(
            h.executor.applied.lock().await.as_slice(),
            [node_removal_ruleset(h.enforcer.table())].as_slice(),
            "shadow only ever removes (leftovers here), never applies policy"
        );
        assert_eq!(h.dns.load().restricted_sources(), 0);
        assert!(
            egress_knows_sandbox_1(&h.egress),
            "the proxy can identify callers in shadow too"
        );
    }

    #[tokio::test]
    async fn a_linked_service_on_another_node_is_allowed_by_its_remote_address() {
        let mut h = harness(NodeMode::Enforce);
        // service/5 runs only on a worker: no local container, one address
        // the control plane recorded for it.
        if let Ok(mut containers) = h.instances.containers.lock() {
            containers.retain(|c| c.name != "app-2");
        }
        let mut snapshot = h.policies.snapshot().await.unwrap();
        snapshot.container_names.clear();
        snapshot.remote = IdentityMap::new().with(service(5), "172.20.5.42".parse().unwrap());
        h.policies.set_snapshot(snapshot);
        assert!(matches!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Applied(_)
        ));
        let applied = h.executor.applied.lock().await;
        assert!(
            applied[0].contains("172.20.5.42"),
            "the remote service's address backs the link allow: {}",
            applied[0]
        );
    }

    /// The elements line of an nft set in a ruleset, e.g.
    /// `elements = { 10.0.0.1, 10.0.0.2 }`.
    fn set_elements(ruleset: &str, set: &str) -> String {
        let header = format!("set {set} {{");
        let start = ruleset
            .find(&header)
            .unwrap_or_else(|| panic!("set {set} missing:\n{ruleset}"));
        let rest = &ruleset[start..];
        let end = rest.find("\t}").unwrap_or(rest.len());
        rest[..end]
            .lines()
            .find(|l| l.contains("elements"))
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    #[tokio::test]
    async fn a_service_with_local_and_remote_members_is_matched_at_every_member() {
        // service/5 has a local member (app-2, 10.237.1.3) and a data member
        // on a worker the control plane recorded at 172.20.5.42.
        let mut h = harness(NodeMode::Enforce);
        let mut snapshot = h.policies.snapshot().await.unwrap();
        snapshot.remote = IdentityMap::new().with(service(5), "172.20.5.42".parse().unwrap());
        // A second local sandbox with an open egress profile denies service/5.
        snapshot.policies.push(WorkloadPolicy {
            subject: sandbox(2),
            egress: Profile::Open,
            ingress: Profile::Open,
            rules: vec![Rule {
                id: 2,
                direction: Direction::Egress,
                peer: Peer::Workload(service(5)),
                ports: None,
                protocol: L4Protocol::Any,
                action: Action::Deny,
                origin: Origin::Operator,
            }],
        });
        if let Ok(mut containers) = h.instances.containers.lock() {
            containers.push(container(
                4,
                &[(labels::KIND, "sandbox"), (labels::OWNER_ID, "2")],
                "10.237.1.5",
            ));
        }
        h.policies.set_snapshot(snapshot);
        assert!(matches!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Applied(_)
        ));
        let applied = h.executor.applied.lock().await;
        let ruleset = &applied[0];
        assert_eq!(
            set_elements(ruleset, "w_service_5_v4"),
            "elements = { 10.237.1.3, 172.20.5.42 }",
            "both the local and the remote member are in the peer set:\n{ruleset}"
        );
        // The restricted client's allow and the open profile's deny both
        // match through that set.
        assert!(
            ruleset.contains("ip daddr @w_service_5_v4 tcp dport 5432 return"),
            "{ruleset}"
        );
        assert!(
            ruleset.contains("ip daddr @w_service_5_v4 counter reject"),
            "{ruleset}"
        );
    }

    #[tokio::test]
    async fn a_remote_record_for_an_address_another_local_container_holds_is_ignored() {
        let mut h = harness(NodeMode::Enforce);
        let mut snapshot = h.policies.snapshot().await.unwrap();
        // 10.237.1.2 is sandbox/1 on this node: a record claiming it for
        // service/5 is stale and must not hand sandbox/1 that identity.
        // 10.237.1.3 repeats service/5's own local member and is kept.
        snapshot.remote = IdentityMap::new()
            .with(service(5), "10.237.1.2".parse().unwrap())
            .with(service(5), "10.237.1.3".parse().unwrap())
            .with(service(5), "172.20.5.42".parse().unwrap());
        let plan = h.enforcer.plan(&snapshot).await.unwrap();
        let addrs: Vec<String> = plan
            .identities
            .addresses(&service(5))
            .map(|a| a.to_string())
            .collect();
        assert_eq!(addrs, ["10.237.1.3", "172.20.5.42"]);
        assert_eq!(
            plan.identities.owner_of("10.237.1.2".parse().unwrap()),
            Some(sandbox(1))
        );
    }

    #[tokio::test]
    async fn enforce_applies_once_and_only_again_on_change() {
        let mut h = harness(NodeMode::Enforce);
        assert!(matches!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Applied(_)
        ));
        {
            let applied = h.executor.applied.lock().await;
            assert_eq!(applied.len(), 1);
            let ruleset = &applied[0];
            assert!(ruleset.contains("table inet temps_netpol_t {"), "{ruleset}");
            assert!(
                ruleset.contains("table bridge temps_netpol_t {"),
                "{ruleset}"
            );
            assert!(
                ruleset.contains("10.237.1.53"),
                "system peer allowed: {ruleset}"
            );
            assert!(ruleset.contains("iifname \"veth1\""), "{ruleset}");
        }
        assert_eq!(h.dns.load().restricted_sources(), 1);
        assert!(matches!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Unchanged {
                mode: NodeMode::Enforce,
                ..
            }
        ));
        assert_eq!(h.executor.applied.lock().await.len(), 1);
        assert_eq!(
            h.ports.calls.load(Ordering::Relaxed),
            1,
            "ports cached by endpoint"
        );

        // A new instance changes the transaction.
        if let Ok(mut containers) = h.instances.containers.lock() {
            containers.push(container(
                4,
                &[(labels::KIND, "sandbox"), (labels::OWNER_ID, "2")],
                "10.237.1.5",
            ));
        }
        assert!(matches!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Applied(_)
        ));
        assert_eq!(h.executor.applied.lock().await.len(), 2);
        assert_eq!(h.ports.calls.load(Ordering::Relaxed), 2);
    }

    /// The rules can leave the kernel behind this process's back. The next
    /// pass notices and applies them again instead of answering `Unchanged`,
    /// which would confirm a policy that filters nothing.
    #[tokio::test]
    async fn tables_removed_by_something_else_are_applied_again() {
        for gone in [
            "inet temps_netpol_t",
            "bridge temps_netpol_t",
            "inet temps_netpol_t_hp",
        ] {
            let mut h = harness(NodeMode::Enforce);
            h.policies.set_snapshot(PolicySnapshot {
                node_hosts: vec!["10.20.1.4/32".parse().unwrap()],
                ..harness_snapshot()
            });
            h.enforcer.reconcile().await.unwrap();
            assert!(
                h.executor.kernel.lock().await.remove(gone),
                "{gone} was applied"
            );
            assert!(
                matches!(
                    h.enforcer.reconcile().await.unwrap(),
                    PassOutcome::Applied(_)
                ),
                "{gone}"
            );
            assert!(h.executor.kernel.lock().await.contains(gone), "{gone}");
            assert_eq!(
                h.executor.forgotten.lock().await.len(),
                2,
                "{gone}: connections opened meanwhile are judged"
            );
            assert!(
                matches!(
                    h.enforcer.reconcile().await.unwrap(),
                    PassOutcome::Unchanged { .. }
                ),
                "{gone}: applied once"
            );
        }
    }

    /// A pass that cannot ask the kernel fails, so it confirms nothing; a
    /// re-apply that fails is tried again rather than taken as done.
    #[tokio::test]
    async fn a_pass_that_cannot_see_the_tables_confirms_nothing() {
        let mut h = harness(NodeMode::Enforce);
        h.enforcer.reconcile().await.unwrap();
        h.executor.blind.store(true, Ordering::Relaxed);
        assert!(h.enforcer.reconcile().await.is_err());
        h.executor.blind.store(false, Ordering::Relaxed);

        h.executor.kernel.lock().await.clear();
        h.executor.fail_next.store(true, Ordering::Relaxed);
        assert!(h.enforcer.reconcile().await.is_err());
        assert!(matches!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Applied(_)
        ));
    }

    /// A container on the host's network has no address to filter by. It is
    /// a local workload, and reported as one this node cannot enforce for.
    #[tokio::test]
    async fn a_host_network_instance_is_reported_as_unenforceable() {
        let mut h = harness(NodeMode::Enforce);
        h.enforcer.reconcile().await.unwrap();
        assert!(h.policies.last_unenforceable().is_empty());
        if let Ok(mut containers) = h.instances.containers.lock() {
            let mut on_host = container(4, &[(ENVIRONMENT_LABEL, "9")], "10.237.1.9");
            on_host.endpoints[0].ipv4 = None;
            on_host.host_network = true;
            containers.push(on_host);
        }
        h.enforcer.reconcile().await.unwrap();
        assert_eq!(
            h.policies.last_unenforceable(),
            BTreeSet::from([WorkloadRef::new(WorkloadKind::Deployment, 9)])
        );
        if let Ok(mut containers) = h.instances.containers.lock() {
            containers.pop();
        }
        h.enforcer.reconcile().await.unwrap();
        assert!(h.policies.last_unenforceable().is_empty());
    }

    /// The eBPF programs judge such a container's traffic by its cgroup, but
    /// never its loopback, which is the host's: it is reported all the same.
    #[tokio::test]
    async fn the_datapath_reports_a_host_network_instance_too() {
        let (mut h, _, _) = with_datapath(harness(NodeMode::Enforce), NO_PINS);
        for container in h.instances.containers.lock().unwrap().iter_mut() {
            container.host_network = true;
        }
        h.enforcer.reconcile().await.unwrap();
        assert!(h.policies.last_unenforceable().contains(&sandbox(1)));
    }

    /// In `enforce`, this node's workloads are kept from other nodes'
    /// published ports through host addresses; leaving `enforce` drops the
    /// rule, and an unchanged pass does not re-apply it.
    #[tokio::test]
    async fn enforce_closes_node_addresses_to_local_workloads_and_leaving_reopens_them() {
        let mut h = harness(NodeMode::Enforce);
        h.policies.set_snapshot(PolicySnapshot {
            node_hosts: vec!["10.20.1.4/32".parse().unwrap()],
            ..harness_snapshot()
        });
        h.enforcer.reconcile().await.unwrap();
        {
            let host_ports = h.executor.host_ports.lock().await;
            let applied = host_ports.last().expect("host-port rules applied");
            assert!(
                applied.contains("table inet temps_netpol_t_hp {"),
                "{applied}"
            );
            assert!(applied.contains("elements = { 10.20.1.4/32 }"), "{applied}");
            assert!(
                applied.contains("10.237.1.2"),
                "local workloads are the sources: {applied}"
            );
            assert!(applied.contains("ct status dnat"), "{applied}");
        }
        let count = h.executor.host_ports.lock().await.len();
        h.enforcer.reconcile().await.unwrap();
        assert_eq!(
            h.executor.host_ports.lock().await.len(),
            count,
            "an unchanged pass leaves the rules alone"
        );

        h.policies.set_mode(NodeMode::Off);
        h.enforcer.reconcile().await.unwrap();
        let host_ports = h.executor.host_ports.lock().await;
        let last = host_ports.last().map(String::as_str).unwrap_or_default();
        assert!(
            last.contains("delete table inet temps_netpol_t_hp") && !last.contains("{"),
            "leaving enforce removes the host-port table: {last}"
        );
    }

    #[tokio::test]
    async fn leaving_enforce_removes_both_tables() {
        let mut h = harness(NodeMode::Enforce);
        h.enforcer.reconcile().await.unwrap();
        h.policies.set_mode(NodeMode::Off);
        assert_eq!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Removed {
                mode: NodeMode::Off
            }
        );
        let applied = h.executor.applied.lock().await;
        assert_eq!(
            applied.last().map(String::as_str),
            Some(node_removal_ruleset(h.enforcer.table()).as_str())
        );
        assert_eq!(h.dns.load().restricted_sources(), 0);
        drop(applied);
        assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
    }

    #[tokio::test]
    async fn a_restarted_legacy_node_clears_tables_a_previous_process_left() {
        // The previous process enforced; this one starts with the node
        // already switched back to off and must not keep its rules.
        let mut h = harness(NodeMode::Off);
        assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        {
            let applied = h.executor.applied.lock().await;
            assert_eq!(
                applied.as_slice(),
                [node_removal_ruleset(h.enforcer.table())].as_slice(),
                "the first off pass clears both tables"
            );
        }
        // Later off passes do not touch the kernel again.
        assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        assert_eq!(h.executor.applied.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn a_failed_leftover_clear_is_retried_on_the_next_pass() {
        let mut h = harness(NodeMode::Off);
        h.executor.fail_next.store(true, Ordering::Relaxed);
        assert!(h.enforcer.reconcile().await.is_err());
        assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        assert_eq!(
            h.executor.applied.lock().await.as_slice(),
            [node_removal_ruleset(h.enforcer.table())].as_slice()
        );
    }

    #[tokio::test]
    async fn a_restarted_shadow_node_clears_leftover_tables_before_shadowing() {
        let mut h = harness(NodeMode::Shadow);
        assert!(matches!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Shadowed(_)
        ));
        let applied = h.executor.applied.lock().await;
        assert_eq!(
            applied.as_slice(),
            [node_removal_ruleset(h.enforcer.table())].as_slice()
        );
    }

    #[tokio::test]
    async fn enforce_to_shadow_removes_then_shadows() {
        let mut h = harness(NodeMode::Enforce);
        h.enforcer.reconcile().await.unwrap();
        h.policies.set_mode(NodeMode::Shadow);
        assert!(matches!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Shadowed(_)
        ));
        let applied = h.executor.applied.lock().await;
        assert_eq!(applied.len(), 2);
        assert!(applied[1].contains("delete table bridge temps_netpol_t"));
    }

    #[tokio::test]
    async fn restricted_workloads_may_reach_named_system_containers_only() {
        let h = harness(NodeMode::Enforce);
        let mut sidecar = container(4, &[], "10.237.1.9");
        sidecar.name = "temps-sandbox-egress-proxy-v2-abc".into();
        if let Ok(mut containers) = h.instances.containers.lock() {
            containers.push(sidecar);
        }
        let mut snapshot = h.policies.snapshot().await.unwrap();
        snapshot.system_containers = vec![SystemContainer {
            name_prefix: "temps-sandbox-egress-proxy-".into(),
            ports: Some(PortRange::single(3128)),
            protocol: L4Protocol::Tcp,
        }];
        let mut enforcer = h.enforcer;
        let plan = enforcer.plan(&snapshot).await.unwrap();
        assert!(
            plan.ruleset.contains("10.237.1.9") && plan.ruleset.contains("3128"),
            "the sidecar's observed address is allowed on its port:\n{}",
            plan.ruleset
        );
        snapshot.system_containers.clear();
        let plan = enforcer.plan(&snapshot).await.unwrap();
        assert!(
            !plan.ruleset.contains("10.237.1.9"),
            "and not without the entry"
        );
    }

    #[derive(Default)]
    struct DatapathRecord {
        opened: usize,
        applies: Vec<(crate::ebpf::DatapathPlan, Vec<CgroupTarget>)>,
        modes: Vec<NodeMode>,
    }

    struct RecordingDatapath(Arc<std::sync::Mutex<DatapathRecord>>);

    impl CgroupDatapath for RecordingDatapath {
        fn set_mode(&mut self, mode: NodeMode) -> Result<(), DatapathError> {
            self.0.lock().unwrap().modes.push(mode);
            Ok(())
        }
        fn apply(
            &mut self,
            plan: &crate::ebpf::DatapathPlan,
            targets: &[CgroupTarget],
        ) -> Result<crate::ebpf::ApplyStats, DatapathError> {
            self.0
                .lock()
                .unwrap()
                .applies
                .push((plan.clone(), targets.to_vec()));
            Ok(crate::ebpf::ApplyStats::default())
        }
        fn counters(&self) -> Result<crate::ebpf::Counters, DatapathError> {
            Ok(Default::default())
        }
        fn drain_samples(&mut self, _max: usize) -> Vec<temps_netpol_ebpf_common::Sample> {
            Vec::new()
        }
    }

    /// pid → cgroup path; a directory's id is a hash of its path.
    struct FakeHost {
        cgroups: std::sync::Mutex<HashMap<i64, String>>,
    }

    impl CgroupHost for FakeHost {
        fn cgroup_of(&self, pid: i64) -> Option<String> {
            self.cgroups.lock().unwrap().get(&pid).cloned()
        }
        fn cgroup_id(&self, dir: &std::path::Path) -> Option<u64> {
            let mut hasher = DefaultHasher::new();
            dir.hash(&mut hasher);
            Some(hasher.finish())
        }
        fn addresses(&self) -> Vec<IpAddr> {
            vec!["10.20.30.10".parse().unwrap()]
        }
    }

    const SERVICE_SLICE: &str = "/temps.slice/temps-service.slice/temps-service-5.slice";

    fn with_datapath(
        h: Harness,
        pin_dir: &str,
    ) -> (
        Harness,
        Arc<std::sync::Mutex<DatapathRecord>>,
        Arc<FakeHost>,
    ) {
        let record = Arc::new(std::sync::Mutex::new(DatapathRecord::default()));
        let host = Arc::new(FakeHost {
            cgroups: std::sync::Mutex::new(HashMap::from([
                (1, "/system.slice/docker-c1.scope".to_string()),
                (2, format!("{SERVICE_SLICE}/docker-c2.scope")),
                (3, "/system.slice/docker-c3.scope".to_string()),
            ])),
        });
        let opener_record = record.clone();
        let opener: DatapathOpener = Box::new(move || {
            opener_record.lock().unwrap().opened += 1;
            Ok(Box::new(RecordingDatapath(opener_record.clone())) as Box<dyn CgroupDatapath>)
        });
        let config = DatapathConfig {
            pin_dir: pin_dir.into(),
            ..Default::default()
        };
        let Harness {
            enforcer,
            executor,
            policies,
            instances,
            ports,
            dns,
            egress,
        } = h;
        let enforcer = enforcer
            .with_datapath(opener, &config)
            .with_cgroup_host(host.clone());
        (
            Harness {
                enforcer,
                executor,
                policies,
                instances,
                ports,
                dns,
                egress,
            },
            record,
            host,
        )
    }

    const NO_PINS: &str = "/nonexistent/temps-netpol-test-pins";

    #[tokio::test]
    async fn a_pass_reports_only_the_workloads_it_observed_locally() {
        let mut h = harness(NodeMode::Shadow);
        let remote = WorkloadRef::new(WorkloadKind::Deployment, 40);
        let mut snapshot = harness_snapshot();
        snapshot.remote = IdentityMap::new().with(remote, "10.202.9.2".parse().unwrap());
        h.policies.set_snapshot(snapshot);
        h.enforcer.reconcile().await.unwrap();
        let observed = h.policies.last_observed();
        let mut workloads: Vec<WorkloadRef> = observed.workloads().copied().collect();
        workloads.sort();
        let mut expected = vec![
            sandbox(1),
            service(5),
            WorkloadRef::new(WorkloadKind::Deployment, 7),
        ];
        expected.sort();
        assert_eq!(workloads, expected, "remote peers are never reported back");
        assert_eq!(
            observed.addresses(&sandbox(1)).collect::<Vec<_>>(),
            ["10.237.1.2".parse::<IpAddr>().unwrap()]
        );
    }

    #[tokio::test]
    async fn the_datapath_identifies_scopes_and_slices_and_skips_an_unchanged_pass() {
        let (mut h, record, _) = with_datapath(harness(NodeMode::Enforce), NO_PINS);
        assert!(h.enforcer.uses_datapath());
        let outcome = h.enforcer.reconcile().await.unwrap();
        assert!(matches!(outcome, PassOutcome::Applied(_)), "{outcome:?}");
        {
            let record = record.lock().unwrap();
            assert_eq!(record.opened, 1);
            assert_eq!(record.modes, vec![NodeMode::Enforce]);
            let (plan, targets) = &record.applies[0];
            let by_workload: HashMap<WorkloadRef, &CgroupTarget> =
                targets.iter().map(|t| (t.workload, t)).collect();
            assert_eq!(
                by_workload[&sandbox(1)].attach.as_deref(),
                Some(std::path::Path::new(
                    "/sys/fs/cgroup/system.slice/docker-c1.scope"
                )),
                "a container outside temps.slice gets the programs on its scope"
            );
            assert_eq!(
                by_workload[&service(5)].attach,
                None,
                "a workload slice is covered by the temps.slice attachment"
            );
            assert!(by_workload.contains_key(&WorkloadRef::new(WorkloadKind::Deployment, 7)));
            assert!(
                plan.ipcache
                    .contains_key(&Cidr::host("10.20.30.10".parse().unwrap())),
                "the node's own address is a system peer"
            );
        }
        {
            let applied = h.executor.applied.lock().await;
            assert_eq!(
                applied.as_slice(),
                [node_removal_ruleset(h.enforcer.table())],
                "nftables only gets the one-time removal of an earlier version's tables"
            );
        }
        assert!(
            h.dns.load().restricted_sources() > 0,
            "enforce publishes the DNS policy"
        );

        let outcome = h.enforcer.reconcile().await.unwrap();
        assert!(
            matches!(outcome, PassOutcome::Unchanged { .. }),
            "{outcome:?}"
        );
        assert_eq!(record.lock().unwrap().applies.len(), 1);
    }

    #[tokio::test]
    async fn legacy_never_opens_the_datapath_unless_a_previous_process_left_pins() {
        let (mut h, record, _) = with_datapath(harness(NodeMode::Off), NO_PINS);
        assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        assert_eq!(
            record.lock().unwrap().opened,
            0,
            "the datapath is never opened"
        );
        assert!(record.lock().unwrap().modes.is_empty());
        assert_eq!(
            h.instances.observed.load(Ordering::Relaxed),
            2,
            "observing is the only thing off does"
        );
        assert!(egress_knows_sandbox_1(&h.egress));
        assert_eq!(h.dns.load().restricted_sources(), 0);

        // Pins exist: a previous process enforced, so off is set once.
        let pins = std::env::temp_dir().join(format!("temps-netpol-pins-{}", std::process::id()));
        std::fs::create_dir_all(&pins).unwrap();
        let (mut h, record, _) = with_datapath(harness(NodeMode::Off), pins.to_str().unwrap());
        let outcome = h.enforcer.reconcile().await.unwrap();
        let _ = std::fs::remove_dir_all(&pins);
        assert_eq!(
            outcome,
            PassOutcome::Removed {
                mode: NodeMode::Off
            }
        );
        assert_eq!(record.lock().unwrap().modes, vec![NodeMode::Off]);
        assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
        assert_eq!(record.lock().unwrap().modes.len(), 1);
    }

    /// The first pass of a process publishes the DNS view in `off` too,
    /// with either backend: the slot it was given may hold a placeholder
    /// that a node's standby resolver waits on until a pass stores one.
    #[tokio::test]
    async fn a_first_off_pass_publishes_the_open_dns_view() {
        for datapath in [false, true] {
            let h = harness(NodeMode::Off);
            let mut h = if datapath {
                with_datapath(h, NO_PINS).0
            } else {
                h
            };
            let placeholder = Arc::new(DnsPolicy::open());
            h.dns.store(placeholder.clone());
            assert_eq!(h.enforcer.reconcile().await.unwrap(), PassOutcome::Off);
            let published = h.dns.load_full();
            assert!(
                !Arc::ptr_eq(&published, &placeholder),
                "datapath={datapath}: the first pass stores its own view"
            );
            assert_eq!(published.restricted_sources(), 0, "datapath={datapath}");
        }
    }

    #[tokio::test]
    async fn leaving_enforce_switches_the_datapath_to_legacy_and_shadow_reapplies() {
        let (mut h, record, _) = with_datapath(harness(NodeMode::Enforce), NO_PINS);
        h.enforcer.reconcile().await.unwrap();
        h.policies.set_mode(NodeMode::Shadow);
        let outcome = h.enforcer.reconcile().await.unwrap();
        assert!(matches!(outcome, PassOutcome::Shadowed(_)), "{outcome:?}");
        assert_eq!(
            h.dns.load().restricted_sources(),
            0,
            "shadow keeps DNS open"
        );
        h.policies.set_mode(NodeMode::Off);
        assert_eq!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Removed {
                mode: NodeMode::Off
            }
        );
        assert_eq!(
            record.lock().unwrap().modes,
            vec![NodeMode::Enforce, NodeMode::Shadow, NodeMode::Off]
        );
    }

    #[tokio::test]
    async fn a_cgroup_shared_by_two_workloads_identifies_neither() {
        let (mut h, record, host) = with_datapath(harness(NodeMode::Enforce), NO_PINS);
        host.cgroups
            .lock()
            .unwrap()
            .insert(3, format!("{SERVICE_SLICE}/docker-c3.scope"));
        let outcome = h.enforcer.reconcile().await.unwrap();
        let PassOutcome::Applied(summary) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(
            summary
                .warnings
                .iter()
                .any(|w| w.contains("neither is identified")),
            "{:?}",
            summary.warnings
        );
        let record = record.lock().unwrap();
        let (_, targets) = &record.applies[0];
        assert!(
            targets.iter().all(|t| t.workload == sandbox(1)),
            "{targets:?}"
        );
    }

    #[tokio::test]
    async fn a_restarted_container_is_found_again_through_a_new_pid() {
        let (mut h, record, host) = with_datapath(harness(NodeMode::Enforce), NO_PINS);
        h.enforcer.reconcile().await.unwrap();
        // The scope of c1 is recreated: the cached PID now reads nothing,
        // and the new one points at a new scope.
        {
            let mut cgroups = host.cgroups.lock().unwrap();
            cgroups.remove(&1);
            cgroups.insert(1, "/system.slice/docker-c1b.scope".to_string());
        }
        h.enforcer.reconcile().await.unwrap();
        let record = record.lock().unwrap();
        let (_, targets) = record.applies.last().unwrap();
        assert!(targets.iter().any(|t| t.attach.as_deref()
            == Some(std::path::Path::new(
                "/sys/fs/cgroup/system.slice/docker-c1b.scope"
            ))));
    }

    #[test]
    fn a_node_policy_survives_json() {
        let mut snapshot = harness_snapshot();
        snapshot
            .remote
            .insert(service(9), "10.202.3.4".parse().unwrap());
        snapshot
            .system_ingress
            .push("10.201.0.0/16".parse().unwrap());
        let policy = NodePolicy {
            mode: NodeMode::Enforce,
            snapshot: Some(snapshot.clone()),
            ..Default::default()
        };
        let json = serde_json::to_string(&policy).unwrap();
        let back: NodePolicy = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mode, NodeMode::Enforce);
        let back = back.snapshot.unwrap();
        assert_eq!(back.remote, snapshot.remote);
        assert_eq!(back.policies, snapshot.policies);
        assert_eq!(back.system_peers, snapshot.system_peers);
        assert_eq!(back.system_ingress, snapshot.system_ingress);
        assert_eq!(back.container_names, snapshot.container_names);
        // Fields a newer control plane adds are tolerated, missing ones
        // default.
        let minimal: NodePolicy =
            serde_json::from_str(r#"{"mode":"shadow","snapshot":{}}"#).unwrap();
        assert_eq!(minimal.mode, NodeMode::Shadow);
        assert!(minimal.snapshot.unwrap().policies.is_empty());
    }
}
