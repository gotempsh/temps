// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Postgres cluster role reconciler (ADR-011, Phase 4).
//!
//! Runs as a per-cluster Tokio task on the control plane. Every
//! [`TICK_INTERVAL`], it:
//!
//! 1. Looks up the cluster's monitor in `service_members` by
//!    `(service_id, role='monitor')`.
//! 2. Connects to the monitor as `autoctl_node` (SCRAM, with the cluster's
//!    generated password; clusters not yet upgraded still accept no password).
//! 3. Queries `pgautofailover.node` to discover the current primary,
//!    secondaries, and their reported states.
//! 4. Writes a single batch of [`EndpointDraft`]s for `owner_kind = service_role`
//!    via `DnsRegistry::replace_endpoints_for_owner`:
//!    - `primary.<svc>.temps.local` → A, TTL 5 (so failover propagates fast)
//!    - `replica.<svc>.temps.local` → multi-A, TTL 30
//!    - `<svc>.temps.local` → multi-A across all healthy data members,
//!      TTL 30
//!
//! ## Why one batch
//!
//! `replace_endpoints_for_owner` is atomic — apps never see "primary
//! removed but new primary not yet inserted". Doing one call per record
//! type would let resolvers observe transient bad states.
//!
//! ## Why this lives in `temps-providers` not `temps-dns`
//!
//! The reconciler reads from the Postgres monitor (a `pg_auto_failover`
//! detail) and writes to `DnsRegistry`. Putting it in `temps-providers`
//! keeps the engine-specific knowledge co-located with the rest of the
//! cluster code, while `temps-dns` stays engine-agnostic.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use temps_dns::{DnsRegistry, EndpointDraft, InternalOwnerKind, InternalRecordType};
use temps_entities::{service_endpoints, service_members};
use temps_network::primary_endpoint::{ClusterPrimary, PrimaryEndpointTable, Upstream};
use thiserror::Error;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

mod write_guard;
pub use write_guard::{
    guard_writes, GuardMemory, MemberFence, SwitchoverEpoch, WriteGuard, GUARD_COMMAND_TIMEOUT,
    REFENCE_INTERVAL,
};

/// Cancellation handle for a running reconciler task.
///
/// A bare `tokio::sync::Notify` is not enough here: `notify_waiters()` only
/// wakes tasks that are *already* parked in a `.notified()` call at the
/// exact instant it's called — it has no buffering, unlike `notify_one()`'s
/// single-permit behavior. `run()`'s loop only awaits `.notified()` while
/// it's inside the tick `select!`; the rest of the time (running
/// `reconcile_once`, which does real network I/O against the monitor and
/// can take up to `PROBE_TIMEOUT`) it isn't waiting on anything. Calling
/// `stop_role_reconciler` during that window used to silently lose the
/// shutdown signal forever — the task had no way to learn it should stop,
/// and looped every `TICK_INTERVAL` until the whole `temps serve` process
/// restarted. Confirmed live: deleting a cluster left its reconciler
/// logging "Monitor not found for cluster service {id}" every 5s for the
/// rest of the process's life, one leaked task per deleted cluster,
/// competing for the same DB connection pool every real deploy/reconcile
/// path also depends on.
///
/// The fix pairs the `Notify` with a plain `AtomicBool` flag `signal()`
/// sets *before* calling `notify_waiters()`. `run()`'s loop checks the flag
/// on every iteration (not just inside the `select!`), so even a signal
/// that arrives mid-`reconcile_once` and is never "seen" by `.notified()`
/// still stops the loop on its very next check — worst case one extra tick
/// after `stop_role_reconciler` is called, never forever.
#[derive(Debug)]
pub struct ReconcilerShutdown {
    notify: Notify,
    stopped: AtomicBool,
}

impl ReconcilerShutdown {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            notify: Notify::new(),
            stopped: AtomicBool::new(false),
        })
    }

    /// Request shutdown. Safe to call any number of times; safe to call
    /// whether or not the reconciler task is currently parked.
    pub fn signal(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Park until `signal()` fires. Only meaningful combined with an
    /// `is_stopped()` check on wake (including on the "the sibling branch
    /// of a `select!` won instead" path) — `notify_waiters()` only wakes
    /// tasks that are already parked at the instant it's called, so this
    /// alone can still miss a signal that arrives outside the `select!`.
    pub(crate) async fn wait(&self) {
        self.notify.notified().await
    }
}

/// How often the reconciler queries the monitor. 5 s strikes a balance:
/// short enough that primary promotion → DNS flip is bounded under
/// 6 s end-to-end (add the ~1 s sync long-poll on each agent), long
/// enough not to hammer the monitor or churn `service_endpoints`
/// when nothing's changed.
pub const TICK_INTERVAL: Duration = Duration::from_secs(5);

/// TTLs (seconds). Primary is short so apps recover fast; replicas and
/// VIPs can be longer because their members change less often.
const PRIMARY_TTL: i32 = 5;
const REPLICA_TTL: i32 = 30;
const VIP_TTL: i32 = 30;

/// One row out of `pgautofailover.node`. We only carry the fields we need.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MonitorNode {
    pub nodeid: i64,
    pub nodename: String,
    pub nodehost: String,
    pub nodeport: i32,
    /// pg_auto_failover reported state — one of:
    /// `primary`, `single`, `secondary`, `wait_primary`, `catchingup`,
    /// `apply_settings`, `draining`, `demoted`, …
    pub reported_state: String,
    /// What the monitor wants the node to become. A node that stopped keeps
    /// its last `reported_state` forever; the goal is where the monitor's
    /// decision to demote it shows.
    pub goal_state: String,
    /// The monitor's health check: -1 not checked yet, 0 failing, 1 ok.
    pub health: i32,
    /// The pg_auto_failover formation the node belongs to (`default`).
    pub formation: String,
    /// 0 means the monitor never promotes the node.
    pub candidate_priority: i32,
    /// Whether the node counts in the synchronous replication quorum.
    pub replication_quorum: bool,
    /// `reportedrepstate`: on a primary, the best `sync_state` among its
    /// standbys (`sync`, `quorum`, `potential`, `async`), empty without one.
    pub replication_state: String,
    /// `reportedlsn` as a byte position: a primary's flush position, a
    /// standby's receive position. `None` before the node reported one.
    pub reported_lsn: Option<u64>,
    /// Seconds since the node last reported to the monitor.
    pub seconds_since_report: i64,
}

impl MonitorNode {
    /// Parsed view of `reported_state`. Always succeeds — unknown values
    /// land in [`PgAutoFailoverState::Other`] and are correctly treated as
    /// non-primary, non-secondary.
    pub fn state(&self) -> super::PgAutoFailoverState {
        let Ok(state) = self.reported_state.parse::<super::PgAutoFailoverState>();
        state
    }

    /// Parsed view of `goal_state`.
    pub fn goal(&self) -> super::PgAutoFailoverState {
        let Ok(state) = self.goal_state.parse::<super::PgAutoFailoverState>();
        state
    }

    /// A failing health check: -1 (not checked yet) is not a failure.
    fn unhealthy(&self) -> bool {
        self.health == 0
    }

    /// Writable now: it says it is primary, the monitor still wants it to
    /// be, and it answers. A primary that crashed keeps reporting `primary`
    /// after the monitor promoted another node and set its goal to
    /// `demoted`; judging by the report alone, the lower node id would keep
    /// `primary.<svc>` on a node that is gone.
    fn is_primary(&self) -> bool {
        self.state().is_primary() && self.goal().is_primary() && !self.unhealthy()
    }

    /// Readable now, and not being taken out by the monitor.
    fn is_secondary(&self) -> bool {
        self.state().is_secondary()
            && !self.unhealthy()
            && !matches!(
                self.goal(),
                super::PgAutoFailoverState::Draining
                    | super::PgAutoFailoverState::Demoted
                    | super::PgAutoFailoverState::DemoteTimeout
                    | super::PgAutoFailoverState::DropNode
            )
    }

    fn is_data_member(&self) -> bool {
        self.is_primary() || self.is_secondary()
    }
}

#[derive(Error, Debug)]
pub enum ReconcilerError {
    #[error("Monitor not found for cluster service {service_id}")]
    MonitorMissing { service_id: i32 },

    #[error("The address of the monitor of cluster service {service_id} is not known yet")]
    MonitorNotReady { service_id: i32 },

    #[error("Failed to connect to monitor at {host}:{port} for service {service_id}: {reason}")]
    MonitorConnect {
        service_id: i32,
        host: String,
        port: i32,
        reason: String,
    },

    #[error("Monitor query failed for service {service_id}: {reason}")]
    MonitorQuery { service_id: i32, reason: String },

    #[error(
        "The monitor at {host}:{port} for service {service_id} did not answer within {seconds}s"
    )]
    MonitorTimeout {
        service_id: i32,
        host: String,
        port: i32,
        seconds: u64,
    },

    #[error("Failed to load monitor credentials for cluster service {service_id}: {reason}")]
    ClusterAuth { service_id: i32, reason: String },

    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),

    #[error("DNS registry error: {0}")]
    Registry(#[from] temps_dns::DnsRegistryError),
}

/// Build the desired set of role/VIP endpoint drafts from a cluster
/// snapshot. Pure function — no IO — so unit tests can drive it directly.
///
/// Returns drafts that should be passed to
/// `DnsRegistry::replace_endpoints_for_owner(ServiceRole, service_id, …)`.
pub fn drafts_for_snapshot(
    service_id: i32,
    service_name: &str,
    monitor_nodes: &[MonitorNode],
    member_ip_by_hostname: &HashMap<String, String>,
) -> Vec<EndpointDraft> {
    let mut drafts: Vec<EndpointDraft> = Vec::new();

    let primary_fqdn = format!("primary.{}.temps.local", service_name);
    let replica_fqdn = format!("replica.{}.temps.local", service_name);
    let vip_fqdn = format!("{}.temps.local", service_name);

    let owner_id = service_id as i64;

    // Primary — singleton record. We pick the first node reporting a
    // primary state; in a healthy cluster there's exactly one. If two
    // appear (mid-failover edge case), we take the first by nodeid for
    // determinism — apps will just retry against whichever still accepts
    // `target_session_attrs=read-write`.
    if let Some(p) = writable_primary(monitor_nodes) {
        if let Some(ip) = lookup_ip(p, member_ip_by_hostname) {
            drafts.push(EndpointDraft {
                fqdn: primary_fqdn.clone(),
                record_type: InternalRecordType::A,
                target_ip: Some(ip.clone()),
                target_port: Some(p.nodeport),
                ttl: PRIMARY_TTL,
                owner_kind: InternalOwnerKind::ServiceRole,
                owner_id,
                node_id: None,
            });
        }
    }

    // Replicas — multi-A, one record per healthy secondary.
    for sec in monitor_nodes.iter().filter(|n| n.is_secondary()) {
        if let Some(ip) = lookup_ip(sec, member_ip_by_hostname) {
            drafts.push(EndpointDraft {
                fqdn: replica_fqdn.clone(),
                record_type: InternalRecordType::A,
                target_ip: Some(ip),
                target_port: Some(sec.nodeport),
                ttl: REPLICA_TTL,
                owner_kind: InternalOwnerKind::ServiceRole,
                owner_id,
                node_id: None,
            });
        }
    }

    // VIP — multi-A across every data member. libpq's
    // `target_session_attrs=read-write` lands writes on the primary;
    // simple read connections fan out across the set.
    for n in monitor_nodes.iter().filter(|n| n.is_data_member()) {
        if let Some(ip) = lookup_ip(n, member_ip_by_hostname) {
            drafts.push(EndpointDraft {
                fqdn: vip_fqdn.clone(),
                record_type: InternalRecordType::A,
                target_ip: Some(ip),
                target_port: Some(n.nodeport),
                ttl: VIP_TTL,
                owner_kind: InternalOwnerKind::ServiceRole,
                owner_id,
                node_id: None,
            });
        }
    }

    drafts
}

/// The member writes go to: the first node, by node id, that reports a
/// primary state the monitor still wants and that passes its health check.
/// In a healthy cluster there is exactly one; mid-failover the lowest id
/// keeps the choice deterministic. The DNS record and the stable primary
/// endpoint both follow it.
fn writable_primary(monitor_nodes: &[MonitorNode]) -> Option<&MonitorNode> {
    monitor_nodes
        .iter()
        .filter(|n| n.is_primary())
        .min_by_key(|n| n.nodeid)
}

/// The `service_members` row of the data member the monitor reports as
/// `node`.
///
/// Every member of a cluster listens on a port of its own, which is also
/// what the monitor records, so the port decides. If several rows share it
/// (clusters whose members all listen on 5432 on one host), or none has it
/// and some have no port recorded, the host the member registered under
/// decides: its hostname, container name, or its worker's data address
/// (`data_address_by_node`).
fn member_for_monitor_node<'a>(
    node: &MonitorNode,
    members: &'a [service_members::Model],
    data_address_by_node: &HashMap<i32, String>,
) -> Option<&'a service_members::Model> {
    let data_members: Vec<&service_members::Model> = members
        .iter()
        .filter(|m| super::ClusterRole::from_str(&m.role).ok() != Some(super::ClusterRole::Monitor))
        .collect();
    let by_port: Vec<&service_members::Model> = data_members
        .iter()
        .copied()
        .filter(|m| m.port == Some(node.nodeport))
        .collect();
    if let [only] = by_port.as_slice() {
        return Some(only);
    }
    let named = |m: &service_members::Model| {
        m.hostname.as_deref() == Some(node.nodehost.as_str())
            || m.container_name == node.nodehost
            || m.node_id
                .and_then(|id| data_address_by_node.get(&id))
                .is_some_and(|address| *address == node.nodehost)
    };
    // No row has the port: only a member whose port is not recorded may be
    // the node. One recorded on another port is another node (the monitor
    // can list a member this tick's member read did not see yet).
    let candidates = if by_port.is_empty() {
        data_members
            .into_iter()
            .filter(|m| m.port.is_none())
            .collect()
    } else {
        by_port
    };
    let mut matching = candidates.into_iter().filter(|m| named(m));
    let member = matching.next()?;
    // Two members on one host with one port cannot both be the node.
    matching.next().is_none().then_some(member)
}

/// The fixed port of a cluster's primary endpoint, from its members'
/// `(role, port)`: the monitor's, the base of the port block the cluster was
/// given, so no other cluster has it. `None` for a cluster whose monitor has
/// no recorded port. The apps' variables and every node's endpoint use this
/// one definition.
pub(crate) fn primary_endpoint_port<'a>(
    members: impl IntoIterator<Item = (&'a str, Option<i32>)>,
) -> Option<u16> {
    members
        .into_iter()
        .find(|(role, _)| {
            super::ClusterRole::from_str(role).ok() == Some(super::ClusterRole::Monitor)
        })
        .and_then(|(_, port)| port)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
}

/// The address each kind of node dials to reach a member's published port.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MemberDialHosts {
    /// From the control plane: the worker's data address, or loopback for a
    /// member on the control plane.
    control_plane: String,
    /// From a worker: the worker's data address, or the address a
    /// control-plane member is published on beyond loopback. `None` when it
    /// is published on loopback only, so no worker can reach it.
    workers: Option<String>,
}

/// The address a control-plane member's port is published on beyond
/// loopback, if any. A member of a cluster whose members address each other
/// by host address advertises that address (an IP) as its hostname and is
/// published there; one addressed by overlay name (a `*.temps.local` name)
/// or on a single host is published on loopback only, and its overlay
/// address routes only between workloads, never from a host.
fn control_plane_member_published_address(hostname: Option<&str>) -> Option<&str> {
    hostname.filter(|host| host.parse::<std::net::IpAddr>().is_ok())
}

/// Whether workers can reach every data member the control plane runs, by
/// each member's `(role, node_id, hostname)`. Apps on workers can use the
/// cluster's primary endpoint only then: a worker's endpoint dials the
/// member from the host.
pub(crate) fn workers_reach_control_plane_members<'a>(
    members: impl IntoIterator<Item = (&'a str, Option<i32>, Option<&'a str>)>,
) -> bool {
    members.into_iter().all(|(role, node_id, hostname)| {
        super::ClusterRole::from_str(role).ok() == Some(super::ClusterRole::Monitor)
            || node_id.filter(|id| *id != 0).is_some()
            || control_plane_member_published_address(hostname).is_some()
    })
}

fn member_dial_hosts(
    member: &service_members::Model,
    data_address_by_node: &HashMap<i32, String>,
) -> Option<MemberDialHosts> {
    match member.node_id.filter(|id| *id != 0) {
        Some(node_id) => {
            let address = data_address_by_node.get(&node_id)?;
            Some(MemberDialHosts {
                control_plane: address.clone(),
                workers: Some(address.clone()),
            })
        }
        None => Some(MemberDialHosts {
            control_plane: crate::services::LOCAL_CLUSTER_HOST.to_string(),
            workers: control_plane_member_published_address(member.hostname.as_deref())
                .map(str::to_string),
        }),
    }
}

/// What every node's primary endpoint for this cluster should forward to,
/// from what the monitor just reported. Pure.
///
/// No upstream when no member is writable (a switchover or failover in
/// progress): the endpoints then close their connections to the old
/// primary, and new connections wait for the next one.
fn cluster_primary(
    listen_port: u16,
    monitor_nodes: &[MonitorNode],
    members: &[service_members::Model],
    data_address_by_node: &HashMap<i32, String>,
) -> ClusterPrimary {
    let primary = writable_primary(monitor_nodes)
        .and_then(|node| member_for_monitor_node(node, members, data_address_by_node))
        .and_then(|member| {
            let port = member.port.and_then(|p| u16::try_from(p).ok())?;
            let hosts = member_dial_hosts(member, data_address_by_node)?;
            Some((member, port, hosts))
        });
    let upstream = |host: String, member: &service_members::Model, port: u16| Upstream {
        member: member.container_name.clone(),
        host,
        port,
    };
    match primary {
        Some((member, port, hosts)) => ClusterPrimary {
            listen_port,
            control_plane: Some(upstream(hosts.control_plane, member, port)),
            workers: hosts.workers.map(|host| upstream(host, member, port)),
        },
        None => ClusterPrimary {
            listen_port,
            control_plane: None,
            workers: None,
        },
    }
}

/// Record the cluster's primary for the nodes' endpoints. A database error
/// keeps the previous record: an endpoint that forwards to the last known
/// primary is better than one that drops every connection.
async fn publish_primary_endpoint(
    db: &DatabaseConnection,
    endpoints: &PrimaryEndpointTable,
    service_id: i32,
    members: &[service_members::Model],
    monitor_nodes: &[MonitorNode],
) {
    let Some(listen_port) =
        primary_endpoint_port(members.iter().map(|m| (m.role.as_str(), m.port)))
    else {
        debug!(
            service_id,
            "Cluster monitor has no port; no primary endpoint"
        );
        return;
    };
    let node_ids: Vec<i32> = members.iter().filter_map(|m| m.node_id).collect();
    let data_address_by_node: HashMap<i32, String> = if node_ids.is_empty() {
        HashMap::new()
    } else {
        match temps_entities::nodes::Entity::find()
            .filter(temps_entities::nodes::Column::Id.is_in(node_ids))
            .all(db)
            .await
        {
            Ok(nodes) => nodes
                .into_iter()
                .map(|n| (n.id, n.data_address().to_string()))
                .collect(),
            Err(error) => {
                warn!(service_id, error = %error, "Could not load the cluster's nodes; primary endpoints keep their last target");
                return;
            }
        }
    };
    endpoints.set(
        service_id,
        cluster_primary(listen_port, monitor_nodes, members, &data_address_by_node),
    );
}

/// Look up the overlay IP for a monitor-node by either its `nodehost`
/// (if it was registered under an FQDN) or by container name. Returns
/// `None` if no service_member matches — that member is then skipped
/// for this tick, which is acceptable: the next tick re-runs and will
/// pick it up once the lifecycle hook has populated `compute_ip`.
fn lookup_ip(
    node: &MonitorNode,
    member_ip_by_hostname: &HashMap<String, String>,
) -> Option<String> {
    // Try the hostname pg_auto_failover knows for the node first.
    if let Some(ip) = member_ip_by_hostname.get(&node.nodehost) {
        return Some(ip.clone());
    }
    // Fall back to nodename — pg_auto_failover assigns names like
    // "node-1", "node-2"; in practice we don't index by these, so this
    // returns None and the caller drops the record.
    member_ip_by_hostname.get(&node.nodename).cloned()
}

/// Single reconciliation pass. Public for tests; production callers use
/// [`run`].
#[allow(
    clippy::too_many_arguments,
    reason = "each is a separate dependency of one pass; a struct would only rename them"
)]
pub async fn reconcile_once(
    db: &DatabaseConnection,
    encryption: &temps_core::EncryptionService,
    registry: &DnsRegistry,
    endpoints: &PrimaryEndpointTable,
    guard: &WriteGuard,
    service_id: i32,
    service_name: &str,
) -> Result<(), ReconcilerError> {
    // ---- 1. Discover monitor + members ----
    let members = service_members::Entity::find()
        .filter(service_members::Column::ServiceId.eq(service_id))
        .all(db)
        .await?;

    let monitor = members
        .iter()
        .find(|m| super::ClusterRole::from_str(&m.role).ok() == Some(super::ClusterRole::Monitor))
        .ok_or(ReconcilerError::MonitorMissing { service_id })?;

    // The monitor must be reachable from the control plane: the worker's data
    // address (or loopback for a control-plane monitor) plus its published
    // port. Not `compute_ip`, which only routes on the workload overlay, and
    // not `member.hostname` (the FQDN), which only resolves on hosts running
    // the per-node resolver.
    let monitor_host = crate::services::control_plane_member_dial_host(
        db,
        monitor.node_id,
        &monitor.container_name,
    )
    .await
    .map_err(|reason| {
        warn!(service_id, reason = %reason, "Cluster monitor address is not known yet");
        ReconcilerError::MonitorNotReady { service_id }
    })?;
    let monitor_port = crate::services::cluster_monitor_port(&monitor.container_name, monitor.port)
        .map_err(|reason| {
            warn!(service_id, reason = %reason, "Cluster monitor port is not known yet");
            ReconcilerError::MonitorNotReady { service_id }
        })?;

    // Build {nodehost → compute_ip} for the role-record DNS targets.
    // pg_auto_failover's `nodehost` is the worker's underlay IP
    // (e.g. `10.42.0.21`), NOT the FQDN — confirmed by inspecting
    // `pg_stat_replication.client_addr`. So we index by `node.private_address`,
    // not `member.hostname` (which IS the FQDN). Without this the
    // monitor-row → compute_ip join misses every member and the role
    // records never get IPs.
    //
    // We also index by the FQDN as a backup, in case a future setup
    // does report nodehost as FQDN.
    let mut ip_by_hostname: HashMap<String, String> = HashMap::new();
    for m in &members {
        if super::ClusterRole::from_str(&m.role).ok() == Some(super::ClusterRole::Monitor) {
            continue;
        }
        let Some(ip) = &m.compute_ip else { continue };
        // Primary lookup: node.private_address (matches pg_auto_failover's nodehost)
        if let Some(node_id) = m.node_id {
            if let Ok(Some(n)) = temps_entities::nodes::Entity::find_by_id(node_id)
                .one(db)
                .await
            {
                ip_by_hostname.insert(n.data_address().to_string(), ip.clone());
            }
        }
        // Backup lookup: FQDN (covers single-host clusters and any future
        // setup where pg_auto_failover is configured with FQDN nodehost).
        if let Some(host) = &m.hostname {
            ip_by_hostname.insert(host.clone(), ip.clone());
        }
    }

    // ---- 2. Query monitor ----
    // Re-read per tick: an in-place SCRAM upgrade may add the secret while
    // this reconciler is running.
    let auth = super::postgres_cluster::load_cluster_auth_secrets(db, encryption, service_id)
        .await
        .map_err(|e| ReconcilerError::ClusterAuth {
            service_id,
            reason: e.to_string(),
        })?;
    // Before the monitor read: the write guard's restore must refuse if a
    // switchover began after it (see `guard_writes`).
    let switchover_epoch = guard.switchover_epoch(service_id);
    let monitor_nodes =
        match query_monitor(service_id, &monitor_host, monitor_port, auth.as_ref()).await {
            Ok(rows) => rows,
            Err(e) => return Err(e),
        };

    debug!(
        service_id,
        service_name,
        monitor_host,
        monitor_port,
        nodes = monitor_nodes.len(),
        "reconciler observed monitor state"
    );

    // ---- 2a. Sync service_members.role to match the monitor ----
    //
    // `service_members.role` is what the UI reads, but until now we
    // only wrote it at create time. After a failover, pg_auto_failover
    // updates its own state but our table stays stale. Sync each row
    // here so the Cluster Members table reflects reality on the next
    // tick (≤5s after a failover).
    //
    // We map monitor nodes → service_members rows by `nodehost` (which
    // is the worker's underlay IP) → `node.private_address`. Same join
    // we already do for the IP map below.
    sync_member_roles(db, service_id, &members, &monitor_nodes).await;

    // ---- 2a'. Point every node's stable primary endpoint at the primary ----
    //
    // First, so routing never waits on a member: the write guard below runs
    // commands in members, each bounded but slow when a host stops
    // answering. Before the DNS records, which return early when no IP is
    // known: the endpoints dial host addresses, not overlay IPs.
    publish_primary_endpoint(db, endpoints, service_id, &members, &monitor_nodes).await;

    // ---- 2b. No member the monitor is demoting may take writes ----
    //
    // The endpoint and DNS only stop routing new connections to it, while a
    // fence also stops its open sessions and the apps that reach it
    // directly (F-ha-21). The guard runs its member commands in its own
    // task: routing below never waits on a member.
    guard.start_pass(service_id, monitor_nodes.clone(), switchover_epoch);

    // ---- 3. Compute desired records + apply ----
    let drafts = drafts_for_snapshot(service_id, service_name, &monitor_nodes, &ip_by_hostname);

    if drafts.is_empty() {
        // Nothing to advertise yet (no IPs known). delete_by_owner so any
        // stale role records from a previous tick get cleared.
        let _ = registry
            .delete_by_owner(InternalOwnerKind::ServiceRole, service_id as i64)
            .await;
        return Ok(());
    }

    // Every write bumps the zone generation, which wakes every node's
    // resolver sync. A steady cluster must not do that every tick.
    let current = registry
        .list_by_owner(InternalOwnerKind::ServiceRole, service_id as i64)
        .await?;
    if already_published(&current, &drafts) {
        return Ok(());
    }

    registry
        .replace_endpoints_for_owner(InternalOwnerKind::ServiceRole, service_id as i64, &drafts)
        .await?;

    info!(
        service_id,
        service_name,
        records = drafts.len(),
        "reconciled cluster role/VIP DNS records"
    );

    Ok(())
}

/// Bring `service_members.role` in line with what the monitor reports.
/// pg_auto_failover is the source of truth for who's primary; this
/// function keeps our row labels consistent so the UI's Cluster Members
/// table doesn't go stale after a failover.
///
/// Legacy cleanup pass: demote any row that still has
/// `role = 'primary'` to `replica`.
///
/// `service_members.role` is now config state — `monitor` for the
/// orchestrator, `replica` for every data node. Runtime "is this the
/// primary?" comes from the monitor via `ServiceMemberInfo.live_state`.
/// Rows from clusters created before that change carry stale `primary`
/// values; this function writes them back to `replica` once and is
/// otherwise a no-op.
///
/// `monitor_nodes` is unused now and kept only so the reconciler call
/// site doesn't need to be reshuffled.
async fn sync_member_roles(
    db: &DatabaseConnection,
    service_id: i32,
    members: &[temps_entities::service_members::Model],
    _monitor_nodes: &[MonitorNode],
) {
    use sea_orm::ActiveModelTrait;
    use sea_orm::ActiveValue::Set;

    for m in members {
        // Only touch rows that still carry the legacy `primary` value.
        // Anything else is left alone — `replica`, `monitor`, and any
        // unknown future role are valid stored states.
        if m.role != "primary" {
            continue;
        }

        info!(
            service_id,
            member_id = m.id,
            container = %m.container_name,
            "Demoting legacy 'primary' role to 'replica' — runtime role now lives in live_state"
        );

        let mut active: temps_entities::service_members::ActiveModel = m.clone().into();
        active.role = Set("replica".to_string());
        active.updated_at = Set(chrono::Utc::now());
        if let Err(e) = active.update(db).await {
            warn!(
                service_id,
                member_id = m.id,
                error = %e,
                "Failed to demote legacy primary; will retry next tick"
            );
        }
    }
}

/// Walk an error's `source()` chain and concatenate. `tokio_postgres::Error`
/// hides its real cause behind a brief `db error` tag — without this,
/// reconciler error logs say only `Failed to connect ...: db error`.
fn format_pg_error<E: std::error::Error>(err: &E) -> String {
    let mut out = err.to_string();
    let mut cause: Option<&dyn std::error::Error> = err.source();
    while let Some(c) = cause {
        let s = c.to_string();
        if !s.is_empty() {
            out.push_str(": ");
            out.push_str(&s);
        }
        cause = c.source();
    }
    out
}

/// Open a fresh tokio-postgres connection per tick and read the monitor.
/// Per-tick connections (no pool) are intentional: `tokio_postgres` keeps
/// the spawned `Connection` alive only as long as the handle is held, and
/// monitor traffic is minuscule (one SELECT every 5 s per cluster). The
/// alternative — a long-lived connection — would need separate liveness
/// management for failures we already handle by simply retrying next tick.
/// How long one read of the failover monitor (connect and query) may take.
/// A monitor that stops answering must not hold up the tick that publishes
/// the cluster's routes, nor a switchover step or a write-guard pass.
pub(crate) const MONITOR_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// The failover monitor's rows, within [`MONITOR_QUERY_TIMEOUT`].
pub(crate) async fn query_monitor(
    service_id: i32,
    host: &str,
    port: i32,
    auth: Option<&super::postgres_cluster::ClusterAuthSecrets>,
) -> Result<Vec<MonitorNode>, ReconcilerError> {
    query_monitor_within(MONITOR_QUERY_TIMEOUT, service_id, host, port, auth).await
}

async fn query_monitor_within(
    limit: Duration,
    service_id: i32,
    host: &str,
    port: i32,
    auth: Option<&super::postgres_cluster::ClusterAuthSecrets>,
) -> Result<Vec<MonitorNode>, ReconcilerError> {
    tokio::time::timeout(limit, query_monitor_unbounded(service_id, host, port, auth))
        .await
        .map_err(|_| ReconcilerError::MonitorTimeout {
            service_id,
            host: host.to_string(),
            port,
            seconds: limit.as_secs(),
        })?
}

async fn query_monitor_unbounded(
    service_id: i32,
    host: &str,
    port: i32,
    auth: Option<&super::postgres_cluster::ClusterAuthSecrets>,
) -> Result<Vec<MonitorNode>, ReconcilerError> {
    // SECURITY: `sslmode=require` prevents the self-signed connector from
    // silently accepting cleartext, and SCRAM never sends the password
    // itself. See `monitor_connection_string`.
    let conn_str = super::postgres_cluster::monitor_connection_string(host, port, auth);
    let client = temps_providers_postgres::query::connect_with_self_signed_tls(&conn_str)
        .await
        .map_err(|e| ReconcilerError::MonitorConnect {
            service_id,
            host: host.to_string(),
            port,
            reason: format_pg_error(&e),
        })?;

    let rows = client
        .query(
            // Cast the states to text — pg_auto_failover stores them as
            // a typed enum (`pgautofailover.replication_state`) that
            // tokio-postgres can't auto-deserialize to String, leading to
            // "error retrieving column reportedstate: error deserializing
            // column 4". The cast forces wire-format text.
            "SELECT nodeid::bigint, nodename, nodehost, \
                    nodeport::int, reportedstate::text, goalstate::text, health::int, \
                    formationid::text, candidatepriority::int, replicationquorum, \
                    coalesce(reportedrepstate::text, '') AS reportedrepstate, \
                    reportedlsn::text AS reportedlsn, \
                    coalesce(EXTRACT(EPOCH FROM (now() - reporttime))::int8, 0) AS sec_since_report \
             FROM pgautofailover.node",
            &[],
        )
        .await;

    // Drop the client to close the connection cleanly. The driver task
    // is owned by `connect_with_self_signed_tls` and exits on drop.
    drop(client);

    let rows = rows.map_err(|e| ReconcilerError::MonitorQuery {
        service_id,
        reason: format_pg_error(&e),
    })?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        // pg_auto_failover stores reportedstate as a typed enum
        // `pgautofailover.replication_state`. tokio-postgres receives it
        // as text by default — so we do the read as TEXT.
        let nodeid: i64 = row.get("nodeid");
        let nodename: String = row.get("nodename");
        let nodehost: String = row.get("nodehost");
        let nodeport: i32 = row.get("nodeport");
        let reported_state: String = row.get("reportedstate");
        let goal_state: String = row.get("goalstate");
        let health: i32 = row.get("health");
        let reported_lsn: Option<String> = row.get("reportedlsn");
        out.push(MonitorNode {
            nodeid,
            nodename,
            nodehost,
            nodeport,
            reported_state,
            goal_state,
            health,
            formation: row.get("formationid"),
            candidate_priority: row.get("candidatepriority"),
            replication_quorum: row.get("replicationquorum"),
            replication_state: row.get("reportedrepstate"),
            reported_lsn: reported_lsn
                .as_deref()
                .and_then(super::postgres_switchover::parse_lsn),
            seconds_since_report: row.get("sec_since_report"),
        });
    }
    Ok(out)
}

/// What every cluster's role reconciler works with: one clone per
/// reconciler task.
#[derive(Clone)]
pub struct ReconcilerDeps {
    pub db: Arc<DatabaseConnection>,
    pub encryption: Arc<temps_core::EncryptionService>,
    pub registry: Arc<DnsRegistry>,
    pub endpoints: Arc<PrimaryEndpointTable>,
    /// Makes a member read-only (the write guard).
    pub fence: Arc<dyn MemberFence>,
}

/// Long-running reconciler loop. Exits once `shutdown.signal()` has been
/// called — checked at the top of every iteration (not just inside the
/// tick `select!`) so a signal that arrives while `reconcile_once` is
/// in-flight (real network I/O against the monitor, up to `PROBE_TIMEOUT`)
/// still stops the loop on the very next check instead of being lost. See
/// [`ReconcilerShutdown`]'s doc comment for why a bare `Notify` isn't
/// enough on its own.
///
/// Thin wrapper over [`run_loop`], which owns the actual shutdown-aware
/// loop shape and is generic over the tick body so it can be exercised
/// directly in tests without a real monitor connection.
pub async fn run(
    deps: ReconcilerDeps,
    service_id: i32,
    service_name: String,
    shutdown: Arc<ReconcilerShutdown>,
) {
    let guard = WriteGuard::new(deps.fence.clone());
    run_loop(&shutdown, service_id, &service_name, || async {
        if let Err(e) = reconcile_once(
            &deps.db,
            &deps.encryption,
            &deps.registry,
            &deps.endpoints,
            &guard,
            service_id,
            &service_name,
        )
        .await
        {
            // All errors are transient retries. Log at WARN, sleep, try
            // again. The only thing that stops the loop is shutdown.
            warn!(
                service_id,
                service_name = %service_name,
                error = %e,
                "reconciler tick failed; will retry"
            );
        }
    })
    .await;
}

/// Shutdown-aware tick loop shared by `run()` and its tests. Runs `tick`
/// once per iteration, checking `shutdown.is_stopped()` both before and
/// after `tick` completes — not just inside the sleep `select!` — so a
/// signal that arrives while `tick` is in flight still stops the loop the
/// moment `tick` returns, rather than after an additional `TICK_INTERVAL`
/// sleep or a whole extra tick. This exact double-check is the race fix
/// [`ReconcilerShutdown`]'s doc comment describes.
async fn run_loop<F, Fut>(
    shutdown: &Arc<ReconcilerShutdown>,
    service_id: i32,
    service_name: &str,
    mut tick: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    info!(service_id, service_name, "starting role reconciler");
    loop {
        if shutdown.is_stopped() {
            info!(service_id, service_name, "role reconciler shutting down");
            return;
        }
        tick().await;
        if shutdown.is_stopped() {
            info!(service_id, service_name, "role reconciler shutting down");
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(TICK_INTERVAL) => {}
            _ = shutdown.wait() => {
                info!(service_id, service_name, "role reconciler shutting down");
                return;
            }
        }
    }
}

/// Whether `current` holds exactly the records `drafts` would write.
fn already_published(current: &[service_endpoints::Model], drafts: &[EndpointDraft]) -> bool {
    type Key = (
        String,
        String,
        Option<String>,
        Option<i32>,
        i32,
        Option<i32>,
    );
    let fqdn = |name: &str| name.trim().trim_end_matches('.').to_ascii_lowercase();
    let mut have: Vec<Key> = current
        .iter()
        .map(|row| {
            (
                fqdn(&row.fqdn),
                row.record_type.clone(),
                row.target_ip.clone(),
                row.target_port,
                row.ttl,
                row.node_id,
            )
        })
        .collect();
    let mut want: Vec<Key> = drafts
        .iter()
        .map(|draft| {
            (
                fqdn(&draft.fqdn),
                draft.record_type.as_str().to_string(),
                draft.target_ip.clone(),
                draft.target_port,
                draft.ttl,
                draft.node_id,
            )
        })
        .collect();
    have.sort();
    want.sort();
    have == want
}

// Two attributes rather than `cfg(all(test, ..))`: clippy only applies
// `allow-unwrap-in-tests` when it sees a top-level `cfg(test)`.
#[cfg(test)]
#[cfg(feature = "docker-tests")]
mod switchover_docker_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// A monitor that accepts the connection and never answers must not
    /// hold the tick that publishes routes: the read gives up within its
    /// bound with an error naming the monitor.
    #[tokio::test]
    async fn a_monitor_that_never_answers_does_not_hold_the_tick() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = i32::from(listener.local_addr().expect("addr").port());
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let started = std::time::Instant::now();
        let error = query_monitor_within(Duration::from_millis(300), 7, "127.0.0.1", port, None)
            .await
            .expect_err("no answer");
        silent.abort();
        assert!(
            matches!(&error, ReconcilerError::MonitorTimeout { service_id: 7, port: p, .. } if *p == port),
            "{error:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    fn published(draft: &EndpointDraft) -> service_endpoints::Model {
        let now = chrono::Utc::now();
        service_endpoints::Model {
            id: 1,
            fqdn: format!("{}.", draft.fqdn.to_uppercase()),
            record_type: draft.record_type.as_str().to_string(),
            target_ip: draft.target_ip.clone(),
            target_port: draft.target_port,
            ttl: draft.ttl,
            owner_kind: draft.owner_kind.as_str().to_string(),
            owner_id: draft.owner_id,
            node_id: draft.node_id,
            generation: 9,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn unchanged_records_are_not_written_again() {
        let drafts = drafts_for_snapshot(
            7,
            "orders",
            &[
                node(1, "10.0.0.1", 6061, "primary"),
                node(2, "10.0.0.2", 6062, "secondary"),
            ],
            &ip_map(&[("10.0.0.1", "172.20.5.10"), ("10.0.0.2", "172.20.5.11")]),
        );
        let mut current: Vec<_> = drafts.iter().map(published).collect();
        current.reverse();
        assert!(
            already_published(&current, &drafts),
            "same records, any order or case"
        );

        current[0].target_ip = Some("172.20.5.99".into());
        assert!(
            !already_published(&current, &drafts),
            "a moved address is written"
        );
        assert!(
            !already_published(&current[1..], &drafts),
            "a missing record is written"
        );
        assert!(!already_published(&[], &drafts));
    }

    fn node(id: i64, host: &str, port: i32, state: &str) -> MonitorNode {
        MonitorNode {
            nodeid: id,
            nodename: format!("node-{}", id),
            nodehost: host.to_string(),
            nodeport: port,
            reported_state: state.to_string(),
            goal_state: state.to_string(),
            health: 1,
            ..Default::default()
        }
    }

    /// The state the monitor shows after the primary's container stopped:
    /// the old primary still reports `primary` but its goal is `demoted`,
    /// and the standby it promoted is `wait_primary`.
    #[test]
    fn a_crashed_primary_loses_the_primary_record_to_the_promoted_node() {
        let mut crashed = node(1, "10.0.0.1", 6061, "primary");
        crashed.goal_state = "demoted".into();
        let promoted = node(2, "10.0.0.2", 6062, "wait_primary");
        assert!(!crashed.is_primary());
        assert!(!crashed.is_data_member());
        assert!(promoted.is_primary());

        let drafts = drafts_for_snapshot(
            7,
            "orders",
            &[crashed, promoted],
            &ip_map(&[("10.0.0.1", "172.20.5.10"), ("10.0.0.2", "172.20.5.11")]),
        );
        let primary: Vec<_> = drafts
            .iter()
            .filter(|d| d.fqdn == "primary.orders.temps.local")
            .map(|d| (d.target_ip.as_deref(), d.target_port))
            .collect();
        assert_eq!(primary, vec![(Some("172.20.5.11"), Some(6062))]);
        let vip: Vec<_> = drafts
            .iter()
            .filter(|d| d.fqdn == "orders.temps.local")
            .filter_map(|d| d.target_ip.as_deref())
            .collect();
        assert_eq!(
            vip,
            vec!["172.20.5.11"],
            "the stopped node leaves the VIP too"
        );
    }

    #[test]
    fn a_failing_health_check_disqualifies_a_node() {
        let mut primary = node(1, "h", 1, "primary");
        primary.health = 0;
        assert!(
            !primary.is_primary(),
            "every node died: no writable primary"
        );
        let mut replica = node(2, "h", 2, "secondary");
        replica.health = 0;
        assert!(!replica.is_secondary());
        let mut unchecked = node(3, "h", 3, "secondary");
        unchecked.health = -1;
        assert!(unchecked.is_secondary(), "not checked yet is not failing");
    }

    #[test]
    fn a_draining_replica_is_not_offered_for_reads() {
        let mut draining = node(2, "h", 2, "secondary");
        draining.goal_state = "drop_node".into();
        assert!(!draining.is_secondary());
    }

    fn ip_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn drafts_emit_primary_replica_and_vip() {
        let monitor = vec![
            node(1, "orders-1.orders.temps.local", 6001, "primary"),
            node(2, "orders-2.orders.temps.local", 6001, "secondary"),
            node(3, "orders-3.orders.temps.local", 6001, "secondary"),
        ];
        let ips = ip_map(&[
            ("orders-1.orders.temps.local", "172.20.5.10"),
            ("orders-2.orders.temps.local", "172.20.5.11"),
            ("orders-3.orders.temps.local", "172.20.5.12"),
        ]);

        let drafts = drafts_for_snapshot(42, "orders", &monitor, &ips);

        // 1 primary + 2 replicas + 3 VIP A records
        assert_eq!(drafts.len(), 6, "expected 6 records, got: {:#?}", drafts);

        let primary = drafts
            .iter()
            .find(|d| d.fqdn == "primary.orders.temps.local")
            .expect("primary record");
        assert_eq!(primary.target_ip.as_deref(), Some("172.20.5.10"));
        assert_eq!(primary.ttl, PRIMARY_TTL);

        let replicas: Vec<_> = drafts
            .iter()
            .filter(|d| d.fqdn == "replica.orders.temps.local")
            .collect();
        assert_eq!(replicas.len(), 2);
        for r in &replicas {
            assert_eq!(r.ttl, REPLICA_TTL);
        }

        let vip: Vec<_> = drafts
            .iter()
            .filter(|d| d.fqdn == "orders.temps.local")
            .collect();
        assert_eq!(vip.len(), 3);
    }

    #[test]
    fn drafts_skip_nodes_without_known_ip() {
        let monitor = vec![
            node(1, "orders-1.orders.temps.local", 6001, "primary"),
            node(2, "orders-2.orders.temps.local", 6001, "secondary"),
        ];
        // Replica's IP isn't known yet (lifecycle hook hasn't populated it).
        let ips = ip_map(&[("orders-1.orders.temps.local", "172.20.5.10")]);

        let drafts = drafts_for_snapshot(1, "orders", &monitor, &ips);
        // Only the primary + VIP-of-the-primary survive.
        assert_eq!(drafts.len(), 2);
        assert!(drafts
            .iter()
            .any(|d| d.fqdn == "primary.orders.temps.local"));
        assert!(drafts.iter().any(|d| d.fqdn == "orders.temps.local"));
        assert!(!drafts
            .iter()
            .any(|d| d.fqdn == "replica.orders.temps.local"));
    }

    #[test]
    fn drafts_treat_single_state_as_primary() {
        // 1-node clusters report 'single' from pg_auto_failover.
        let monitor = vec![node(1, "solo.solo.temps.local", 6001, "single")];
        let ips = ip_map(&[("solo.solo.temps.local", "172.20.5.99")]);

        let drafts = drafts_for_snapshot(7, "solo", &monitor, &ips);
        // primary + VIP, no replicas.
        assert_eq!(drafts.len(), 2);
        assert!(drafts.iter().any(|d| d.fqdn == "primary.solo.temps.local"));
        assert!(!drafts.iter().any(|d| d.fqdn == "replica.solo.temps.local"));
    }

    #[test]
    fn drafts_pick_lowest_nodeid_when_two_primaries_visible() {
        // Mid-failover edge case: monitor briefly reports two primaries.
        // We pick the lower nodeid for determinism.
        let monitor = vec![
            node(2, "b.svc.temps.local", 6001, "primary"),
            node(1, "a.svc.temps.local", 6001, "primary"),
        ];
        let ips = ip_map(&[
            ("a.svc.temps.local", "172.20.5.1"),
            ("b.svc.temps.local", "172.20.5.2"),
        ]);
        let drafts = drafts_for_snapshot(1, "svc", &monitor, &ips);
        let primary = drafts
            .iter()
            .find(|d| d.fqdn == "primary.svc.temps.local")
            .expect("primary record");
        assert_eq!(primary.target_ip.as_deref(), Some("172.20.5.1"));
    }

    #[test]
    fn drafts_empty_when_no_data_members() {
        // All members are draining/demoted/etc. — VIP set is empty.
        let monitor = vec![
            node(1, "x.svc.temps.local", 6001, "draining"),
            node(2, "y.svc.temps.local", 6001, "demoted"),
        ];
        let ips = ip_map(&[
            ("x.svc.temps.local", "1.1.1.1"),
            ("y.svc.temps.local", "2.2.2.2"),
        ]);
        let drafts = drafts_for_snapshot(1, "svc", &monitor, &ips);
        assert!(drafts.is_empty());
    }

    #[test]
    fn failover_flips_primary_record_to_promoted_replica() {
        // Initial state: node-1 is primary, node-2 is replica.
        let before = vec![
            node(1, "orders-1.orders.temps.local", 6001, "primary"),
            node(2, "orders-2.orders.temps.local", 6001, "secondary"),
        ];
        // After failover: node-1 demoted (draining), node-2 promoted.
        let after = vec![
            node(1, "orders-1.orders.temps.local", 6001, "draining"),
            node(2, "orders-2.orders.temps.local", 6001, "primary"),
        ];
        let ips = ip_map(&[
            ("orders-1.orders.temps.local", "172.20.5.10"),
            ("orders-2.orders.temps.local", "172.20.5.11"),
        ]);

        let drafts_before = drafts_for_snapshot(1, "orders", &before, &ips);
        let drafts_after = drafts_for_snapshot(1, "orders", &after, &ips);

        let primary_before = drafts_before
            .iter()
            .find(|d| d.fqdn == "primary.orders.temps.local")
            .unwrap();
        let primary_after = drafts_after
            .iter()
            .find(|d| d.fqdn == "primary.orders.temps.local")
            .unwrap();

        assert_eq!(primary_before.target_ip.as_deref(), Some("172.20.5.10"));
        assert_eq!(primary_after.target_ip.as_deref(), Some("172.20.5.11"));
        assert_ne!(
            primary_before.target_ip, primary_after.target_ip,
            "primary record must flip to promoted replica's IP"
        );

        // VIP should also drop the draining node from the multi-A set.
        let vip_after_ips: Vec<_> = drafts_after
            .iter()
            .filter(|d| d.fqdn == "orders.temps.local")
            .filter_map(|d| d.target_ip.as_deref())
            .collect();
        assert_eq!(vip_after_ips, vec!["172.20.5.11"]);
    }

    #[test]
    fn monitor_node_is_primary_handles_known_states() {
        assert!(node(1, "h", 1, "primary").is_primary());
        assert!(node(1, "h", 1, "single").is_primary());
        assert!(!node(1, "h", 1, "secondary").is_primary());
        // `wait_primary` IS writable (promotion already completed, just no
        // standby attached yet) -- see the doc comment on
        // `PgAutoFailoverState::is_primary`.
        assert!(node(1, "h", 1, "wait_primary").is_primary());
    }

    #[test]
    fn monitor_node_is_secondary_handles_known_states() {
        assert!(node(1, "h", 1, "secondary").is_secondary());
        assert!(node(1, "h", 1, "catchingup").is_secondary());
        assert!(node(1, "h", 1, "apply_settings").is_secondary());
        assert!(!node(1, "h", 1, "primary").is_secondary());
    }

    /// Exercises the actual race `ReconcilerShutdown`'s AtomicBool + Notify
    /// pair exists to close: a shutdown signal arriving *while a tick is
    /// in flight* (real network I/O in production; simulated here with a
    /// sleep standing in for that I/O). A bare `Notify` alone would lose
    /// this signal (`notify_waiters()` only wakes tasks already parked in
    /// `.notified()`, and the loop isn't parked there while a tick runs) —
    /// the task would then fall through to the post-tick `select!`, see no
    /// buffered wakeup, and sleep the *entire* next `TICK_INTERVAL` before
    /// running a second full tick and only then noticing shutdown.
    ///
    /// Asserts both halves of "still observes it and exits promptly rather
    /// than running one more full tick cycle first": (1) the loop returns
    /// well under `TICK_INTERVAL` after the in-flight tick finishes, and
    /// (2) the tick body is never invoked a second time.
    #[tokio::test(start_paused = true)]
    async fn shutdown_signalled_mid_tick_stops_promptly_not_after_a_full_next_tick() {
        let shutdown = ReconcilerShutdown::new();
        let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let start = tokio::time::Instant::now();
        {
            let call_count = call_count.clone();
            let shutdown_for_tick = shutdown.clone();
            run_loop(&shutdown, 1, "race-test-svc", move || {
                let call_count = call_count.clone();
                let shutdown = shutdown_for_tick.clone();
                async move {
                    let n = call_count.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // Stand in for reconcile_once's real monitor I/O:
                        // the signal arrives partway through this "tick",
                        // well before it returns.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        shutdown.signal();
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            })
            .await;
        }
        let elapsed = start.elapsed();

        assert_eq!(
            call_count.load(Ordering::SeqCst),
            1,
            "the loop must not start a second tick after shutdown was \
             signalled mid-first-tick"
        );
        assert!(
            elapsed < TICK_INTERVAL,
            "loop must exit promptly once the in-flight tick completes, \
             not after sleeping a full TICK_INTERVAL first: elapsed={:?}",
            elapsed
        );
    }

    fn member_row(
        ordinal: i32,
        role: &str,
        node_id: Option<i32>,
        hostname: Option<&str>,
        port: Option<i32>,
    ) -> service_members::Model {
        let now = chrono::Utc::now();
        service_members::Model {
            id: 100 + ordinal,
            service_id: 7,
            node_id,
            role: role.to_string(),
            container_id: None,
            container_name: format!("postgres-orders-node-{ordinal}"),
            hostname: hostname.map(str::to_string),
            port,
            compute_ip: None,
            status: "running".to_string(),
            ordinal,
            config: None,
            provisioning_step: None,
            provisioning_error: None,
            monitor_dropped_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// A cluster spanning the control plane (monitor, member 1) and two
    /// workers (members 2 and 3), each member on its own port.
    fn spanning_cluster() -> (Vec<service_members::Model>, HashMap<i32, String>) {
        let members = vec![
            member_row(0, "monitor", None, Some("10.0.0.1"), Some(6040)),
            member_row(1, "replica", None, Some("10.0.0.1"), Some(6041)),
            member_row(2, "replica", Some(2), Some("10.0.0.2"), Some(6042)),
            member_row(3, "replica", Some(3), Some("10.0.0.3"), Some(6043)),
        ];
        let addresses = HashMap::from([(2, "10.0.0.2".to_string()), (3, "10.0.0.3".to_string())]);
        (members, addresses)
    }

    fn upstream(member: i32, host: &str, port: u16) -> Option<Upstream> {
        Some(Upstream {
            member: format!("postgres-orders-node-{member}"),
            host: host.to_string(),
            port,
        })
    }

    #[test]
    fn the_endpoint_port_is_the_monitors_block_base() {
        let (members, _) = spanning_cluster();
        assert_eq!(
            primary_endpoint_port(members.iter().map(|m| (m.role.as_str(), m.port))),
            Some(6040)
        );
        assert_eq!(
            primary_endpoint_port([("replica", Some(6041)), ("monitor", None)]),
            None,
            "a monitor without a port gives no endpoint"
        );
        assert_eq!(primary_endpoint_port([("monitor", Some(0))]), None);
        assert_eq!(primary_endpoint_port([("monitor", Some(70_000))]), None);
        assert_eq!(primary_endpoint_port([("replica", Some(6041))]), None);
    }

    /// F-ha-7: after a switchover every node's endpoint points at the new
    /// primary, each dialing it the way that node can: the control plane on
    /// the worker's data address, workers too.
    #[test]
    fn the_endpoint_follows_a_switchover_to_a_worker_member() {
        let (members, addresses) = spanning_cluster();
        let before = [
            node(1, "10.0.0.1", 6041, "primary"),
            node(2, "10.0.0.2", 6042, "secondary"),
            node(3, "10.0.0.3", 6043, "secondary"),
        ];
        assert_eq!(
            cluster_primary(6040, &before, &members, &addresses),
            ClusterPrimary {
                listen_port: 6040,
                control_plane: upstream(1, "127.0.0.1", 6041),
                workers: upstream(1, "10.0.0.1", 6041),
            },
            "a control-plane primary: loopback from the control plane, its \
             cross-host address from workers"
        );

        let after = [
            node(1, "10.0.0.1", 6041, "secondary"),
            node(2, "10.0.0.2", 6042, "primary"),
            node(3, "10.0.0.3", 6043, "secondary"),
        ];
        assert_eq!(
            cluster_primary(6040, &after, &members, &addresses),
            ClusterPrimary {
                listen_port: 6040,
                control_plane: upstream(2, "10.0.0.2", 6042),
                workers: upstream(2, "10.0.0.2", 6042),
            }
        );
    }

    /// Mid-switchover the old primary is draining and the new one not yet
    /// promoted: no member is writable, so the endpoints drop their
    /// connections to the old one instead of letting them hit SQLSTATE 25006.
    #[test]
    fn no_upstream_while_no_member_is_writable() {
        let (members, addresses) = spanning_cluster();
        let mut draining = node(1, "10.0.0.1", 6041, "primary");
        draining.goal_state = "draining".to_string();
        let mut promoting = node(2, "10.0.0.2", 6042, "secondary");
        promoting.goal_state = "prepare_promotion".to_string();
        let primary = cluster_primary(6040, &[draining, promoting], &members, &addresses);
        assert_eq!(primary.control_plane, None);
        assert_eq!(primary.workers, None);
        assert_eq!(primary.listen_port, 6040);
    }

    /// A cluster whose members address each other by overlay name publishes
    /// its control-plane members on loopback only, and their overlay
    /// addresses route only between workloads: no worker can dial them.
    #[test]
    fn workers_get_no_upstream_for_a_control_plane_member_they_cannot_reach() {
        let (mut members, addresses) = spanning_cluster();
        members[1].hostname = Some("orders-1.orders.temps.local".to_string());
        members[1].compute_ip = Some("10.201.1.5".to_string());
        let primary = cluster_primary(
            6040,
            &[node(1, "orders-1.orders.temps.local", 6041, "primary")],
            &members,
            &addresses,
        );
        assert_eq!(primary.control_plane, upstream(1, "127.0.0.1", 6041));
        assert_eq!(primary.workers, None);
        assert!(!workers_reach_control_plane_members(
            members
                .iter()
                .map(|m| (m.role.as_str(), m.node_id, m.hostname.as_deref()))
        ));
    }

    #[test]
    fn workers_reach_control_plane_members_published_on_a_host_address() {
        let (members, _) = spanning_cluster();
        assert!(workers_reach_control_plane_members(
            members
                .iter()
                .map(|m| (m.role.as_str(), m.node_id, m.hostname.as_deref()))
        ));
        assert!(
            workers_reach_control_plane_members([("monitor", None, Some("orders-monitor"))]),
            "the monitor is never dialed by an endpoint"
        );
        assert!(!workers_reach_control_plane_members([(
            "replica",
            None,
            Some("postgres-orders-node-1")
        )]));
        assert!(!workers_reach_control_plane_members([(
            "replica",
            Some(0),
            None
        )]));
    }

    /// Members that all listen on 5432 (one host, container names): the
    /// host the member registered under picks the row.
    #[test]
    fn members_sharing_a_port_are_told_apart_by_their_registered_host() {
        let members = vec![
            member_row(
                0,
                "monitor",
                None,
                Some("postgres-orders-monitor"),
                Some(5432),
            ),
            member_row(
                1,
                "replica",
                None,
                Some("postgres-orders-node-1"),
                Some(5432),
            ),
            member_row(
                2,
                "replica",
                None,
                Some("postgres-orders-node-2"),
                Some(5432),
            ),
        ];
        let primary = cluster_primary(
            5432,
            &[
                node(1, "postgres-orders-node-1", 5432, "secondary"),
                node(2, "postgres-orders-node-2", 5432, "primary"),
            ],
            &members,
            &HashMap::new(),
        );
        assert_eq!(primary.control_plane, upstream(2, "127.0.0.1", 5432));
    }

    /// The monitor lists a new member the member read of this tick did not
    /// see yet, on the host of an older one: the older one, recorded on
    /// another port, is not taken for it.
    #[test]
    fn a_new_member_on_an_older_ones_host_is_not_taken_for_it() {
        let (members, addresses) = spanning_cluster();
        let primary = cluster_primary(
            6040,
            &[node(4, "10.0.0.2", 6044, "primary")],
            &members,
            &addresses,
        );
        assert_eq!(primary.control_plane, None);
        assert_eq!(primary.workers, None);
    }

    #[test]
    fn a_primary_the_members_table_does_not_hold_gives_no_upstream() {
        let (members, addresses) = spanning_cluster();
        let primary = cluster_primary(
            6040,
            &[node(9, "10.0.0.9", 6049, "primary")],
            &members,
            &addresses,
        );
        assert_eq!(primary.control_plane, None);
        let unknown_worker = cluster_primary(
            6040,
            &[node(2, "10.0.0.2", 6042, "primary")],
            &members,
            &HashMap::new(),
        );
        assert_eq!(
            unknown_worker.control_plane, None,
            "a worker whose address is unknown cannot be dialed"
        );
    }
}
