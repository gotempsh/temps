// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The database as a node enforcer's [`PolicySource`], and the node-0
//! enforcer task.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use temps_workload::WorkloadRef;
use temps_workload_netpol::{
    choose_executor, choose_port_resolver, spawn_container_wake, with_best_datapath, DnsPolicy,
    DockerInstanceSource, EgressTable, EnforcerError, IdentityMap, NodeEnforcer, NodeMode,
    PassOutcome, PolicySnapshot, PolicySource, TableName,
};
use tracing::info;

use crate::service::{NetworkPolicyService, CONTROL_PLANE_NODE_ID};

/// How often node 0 re-checks its mode and, outside `off`, its policy.
pub const PASS_INTERVAL: Duration = Duration::from_secs(15);

/// Reads one node's mode every pass and, outside `off`, rebuilds the
/// snapshot every pass too.
///
/// It is not cached by `network_policy_state.revision`: that revision only
/// moves with rules and profiles, while the snapshot also depends on live
/// sandboxes, service members, name records and worker-hosted addresses. A
/// revision-keyed cache kept serving a removed member's address, and never
/// saw a new one. The enforcer compares the compiled ruleset and touches the
/// kernel only when it changed, so a rebuild costs a few bounded queries
/// every [`PASS_INTERVAL`] on node 0.
pub struct DbPolicySource {
    service: Arc<NetworkPolicyService>,
    node_id: i32,
    /// What this pass read, for `observed` and `applied`.
    pass: std::sync::Mutex<PassRead>,
    /// Whether the previous pass succeeded: a pass that starts without it
    /// takes back what an earlier one confirmed.
    pass_succeeded: std::sync::atomic::AtomicBool,
    /// The workloads the current pass found on the host's network.
    unenforceable: std::sync::Mutex<BTreeSet<WorkloadRef>>,
}

/// The policy revisions a pass moves through. Only `in_force` is confirmed: a
/// pass that cannot read a policy goes on with the last one that was applied,
/// which is not the last one read when applying that one failed.
#[derive(Debug, Clone, Copy, Default)]
struct PassRead {
    mode: NodeMode,
    /// Read with the mode, before the snapshot.
    announced: i64,
    /// `announced`, once the policy of that revision was read in this pass.
    read: Option<i64>,
    /// The revision the last pass that succeeded applied.
    in_force: i64,
}

impl DbPolicySource {
    pub fn new(service: Arc<NetworkPolicyService>, node_id: i32) -> Self {
        Self {
            service,
            node_id,
            pass: std::sync::Mutex::default(),
            pass_succeeded: std::sync::atomic::AtomicBool::new(false),
            unenforceable: std::sync::Mutex::default(),
        }
    }

    fn pass(&self) -> std::sync::MutexGuard<'_, PassRead> {
        self.pass.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn node(&self) -> String {
        format!("node-{}", self.node_id)
    }
}

#[async_trait]
impl PolicySource for DbPolicySource {
    /// One query: the mode and the policy revision.
    async fn mode(&self) -> Result<NodeMode, EnforcerError> {
        self.pass().read = None;
        if !self
            .pass_succeeded
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            self.service
                .record_applied(self.node_id, None, 0, BTreeSet::new());
        }
        let (mode, revision) = self
            .service
            .mode_and_revision(self.node_id)
            .await
            .map_err(|e| EnforcerError::Source {
                node: self.node(),
                reason: e.to_string(),
            })?;
        {
            let mut pass = self.pass();
            pass.mode = mode;
            pass.announced = revision;
            // No snapshot is read in `off`.
            pass.read = (mode == NodeMode::Off).then_some(revision);
        }
        if mode == NodeMode::Off {
            // In `off` nothing is observed (`off_snapshot` is None), so what
            // this node advertised in another mode is dropped now, however
            // the mode changed, rather than left to its TTL.
            self.service.forget_observed(self.node_id);
        }
        Ok(mode)
    }

    /// None: in `off` nothing on the control plane reads what this
    /// enforcer would observe. Its egress table is its own, and the control
    /// plane's own workloads are recorded by the local recorder, which keeps
    /// a table of its own; other nodes never take an `off` node's workloads
    /// as peers. So an idle pass lists no containers and clones no snapshot.
    async fn off_snapshot(&self) -> Result<Option<PolicySnapshot>, EnforcerError> {
        Ok(None)
    }

    async fn snapshot(&self) -> Result<PolicySnapshot, EnforcerError> {
        let snapshot = self
            .service
            .snapshot()
            .await
            .map_err(|e| EnforcerError::Source {
                node: self.node(),
                reason: e.to_string(),
            })?;
        let mut pass = self.pass();
        pass.read = Some(pass.announced);
        drop(pass);
        Ok(snapshot)
    }

    /// Node 0's workloads, for the workers: the same record a worker's
    /// report makes.
    fn observed(&self, local: &IdentityMap) {
        let mode = self.pass().mode;
        self.service
            .record_observed(self.node_id, local.clone(), mode);
    }

    fn unenforceable(&self, workloads: &BTreeSet<WorkloadRef>) {
        *self.unenforceable.lock().unwrap_or_else(|e| e.into_inner()) = workloads.clone();
    }

    /// Node 0's confirmation: the same one a worker's next report makes. The
    /// revision was read before the snapshot the pass applied.
    async fn applied(&self, outcome: &PassOutcome) {
        let revision = {
            let mut pass = self.pass();
            pass.in_force = pass.read.unwrap_or(pass.in_force);
            pass.in_force
        };
        self.service.record_applied(
            self.node_id,
            outcome.enforces().then_some(revision),
            revision,
            self.unenforceable
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        );
        self.pass_succeeded
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The nftables table node 0 owns.
pub fn control_plane_table() -> Result<TableName, EnforcerError> {
    TableName::new("temps_netpol_node0").map_err(|source| EnforcerError::Compile {
        node: format!("node-{CONTROL_PLANE_NODE_ID}"),
        source,
    })
}

/// Starts node 0's enforcer. In `off` (the default) each pass reads the
/// mode and does nothing else: no Docker call, no nftables.
///
/// `dns` is the slot node 0's resolver answers restricted workloads from;
/// each pass stores its snapshot there.
pub fn spawn_control_plane_enforcer(
    service: Arc<NetworkPolicyService>,
    docker: bollard::Docker,
    daemon_is_local: bool,
    dns: Arc<ArcSwap<DnsPolicy>>,
) -> Result<tokio::task::JoinHandle<()>, EnforcerError> {
    let node = format!("node-{CONTROL_PLANE_NODE_ID}");
    let table = control_plane_table()?;
    let enforcer = NodeEnforcer::new(
        node.clone(),
        table,
        Arc::from(choose_executor(docker.clone(), daemon_is_local)),
        Arc::from(choose_port_resolver(docker.clone(), daemon_is_local)),
        Arc::new(DockerInstanceSource::new(node.clone(), docker.clone())),
        Arc::new(DbPolicySource::new(service, CONTROL_PLANE_NODE_ID)),
        dns,
        Arc::new(ArcSwap::from_pointee(EgressTable::default())),
    );
    // Whatever the backend, a container start is a pass: with nftables a new
    // container is held until one identifies it.
    let enforcer = with_best_datapath(enforcer, daemon_is_local)
        .with_workload_network(temps_core::NETWORK_NAME.as_str())
        .with_wake(spawn_container_wake(node.clone(), docker));
    info!(
        node = %node,
        interval_secs = PASS_INTERVAL.as_secs(),
        "network policy enforcer started (mode is read from the database every pass)"
    );
    Ok(tokio::spawn(enforcer.run(PASS_INTERVAL)))
}
