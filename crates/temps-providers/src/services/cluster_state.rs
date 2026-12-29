// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pure helpers that interpret pg_auto_failover state, cluster lifecycle
//! ordering and claims, and cluster auth versions.

use super::*;
use crate::externalsvc::{HealthProbeStatus, PgAutoFailoverState};
use chrono::Utc;
use std::collections::HashMap;
use temps_entities::{external_services, service_members};

/// Whether a live pg_auto_failover state identifies a node that accepts writes.
///
/// Keep connection planning, backups, deletion guards, and DNS reconciliation
/// on the typed state model. In particular, `wait_primary` is writable: it is
/// the stable state of a promoted node that currently has no standby attached.
pub(super) fn live_state_is_writable_primary(state: Option<&str>) -> bool {
    state
        .and_then(|state| state.parse::<PgAutoFailoverState>().ok())
        .is_some_and(PgAutoFailoverState::is_primary)
}

/// Whether a member reporting `state` is the writer as the health probe
/// counts it ([`cluster_states::WRITABLE`]): [`live_state_is_writable_primary`]
/// plus `apply_settings`, the state a primary passes through while it
/// applies a new replication setting. Outage detection uses this one, so a
/// primary failing its check mid-`apply_settings` is still an outage; the
/// automatic failover keeps requiring a `primary`.
pub(crate) fn reports_writer_state(state: &str) -> bool {
    cluster_states::WRITABLE.contains(&state)
}

/// Return the monitor identity of the sole healthy, recently reporting writer.
///
/// pg_auto_failover retains a stopped node's last `reported_state`, so a stale
/// unhealthy `primary` can coexist with the promoted healthy `wait_primary`.
/// Selecting solely by state and member order can therefore route connections
/// or backups to the dead node. Ambiguous reports fail closed.
pub(super) fn healthy_writable_primary_nodename(health: &ClusterHealthReport) -> Option<&str> {
    if health.monitor_error.is_some() {
        return None;
    }
    let mut candidates = health.members.iter().filter(|member| {
        monitor_row_is_fresh(member) && live_state_is_writable_primary(Some(&member.reported_state))
    });
    let candidate = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    Some(&candidate.nodename)
}

/// The primary the monitor still lists as the writer while it takes no
/// writes (F-ha-20): every member in a writable state either fails the
/// monitor's health check or has stopped reporting, so no member serves
/// writes. With several such rows, the one that reported last.
///
/// A full disk is the usual cause: PostgreSQL crashes and sticks in
/// recovery, refusing connections, while its keeper keeps reporting
/// `primary`. pg_auto_failover then fails over only once the keeper
/// stops reporting, which may be never. A check not run yet (`health` -1)
/// is not a failing one; a monitor that could not be read says nothing.
pub(crate) fn unwritable_primary(health: &ClusterHealthReport) -> Option<&ClusterMemberHealth> {
    if health.monitor_error.is_some() {
        return None;
    }
    let writers: Vec<&ClusterMemberHealth> = health
        .members
        .iter()
        .filter(|m| reports_writer_state(&m.reported_state))
        .collect();
    if writers.iter().any(|m| monitor_hears(m)) {
        return None;
    }
    writers.into_iter().min_by_key(|m| m.seconds_since_report)
}

/// Whether the monitor still hears this member: its health check is not
/// failing (`-1`, not checked yet, is not failing) and its keeper reported
/// within [`STALE_MONITOR_REPORT_SECS`].
pub(crate) fn monitor_hears(member: &ClusterMemberHealth) -> bool {
    member.health != 0 && keeper_reports(member)
}

/// Whether this member's keeper reported within
/// [`STALE_MONITOR_REPORT_SECS`], whatever the monitor's health check of
/// its PostgreSQL says.
pub(crate) fn keeper_reports(member: &ClusterMemberHealth) -> bool {
    member.seconds_since_report < STALE_MONITOR_REPORT_SECS
}

/// Seconds without a report after which the monitor's row for a node is
/// stale: what it last reported no longer says what the node is now.
pub(crate) const STALE_MONITOR_REPORT_SECS: i64 = 30;

/// The monitor heard from this node recently and its health check passes.
pub(crate) fn monitor_row_is_fresh(member: &ClusterMemberHealth) -> bool {
    monitor_vouches(member.health, member.seconds_since_report)
}

/// Whether a monitor row with this `health` and report age vouches for its
/// member: its health check passes and its keeper reported within
/// [`STALE_MONITOR_REPORT_SECS`]. Such a member serves, primary or standby,
/// whatever its worker's agent heartbeat says.
pub(crate) fn monitor_vouches(health: i32, seconds_since_report: i64) -> bool {
    health == 1 && seconds_since_report < STALE_MONITOR_REPORT_SECS
}

/// The one rule for whether a data member is lost with its node, used by
/// the health verdict, the lost-member sweep, removal admission and the
/// member list: its node was failed over (`node_failed_over`, either judged
/// from the node now or by the node failover's `unreachable` mark) and the
/// monitor does not vouch for it (`vouched`, see [`monitor_vouches`]). The
/// mark lags a returning node, and a worker's agent may stop reporting
/// while its PostgreSQL keeps serving: a fresh, healthy row overrides both.
pub(crate) fn lost_with_its_node(node_failed_over: bool, vouched: bool) -> bool {
    node_failed_over && !vouched
}

/// Whether the monitor has moved the primary role away from `nodename`
/// although that node's own row still says `primary`.
///
/// pg_auto_failover keeps a lost node's last `reported_state`, so after a
/// failover the dead former primary still reads `primary` next to the
/// promoted node. It is superseded when its row is stale (health check
/// failing, or no report for 30s) and another node is the sole healthy,
/// recently reporting writer. A fresh row is never superseded, nor one with
/// no other trustworthy primary (a total outage, or an ambiguous report):
/// both fail closed and keep it treated as the primary.
pub(super) fn primary_superseded(health: &ClusterHealthReport, nodename: &str) -> bool {
    let Some(row) = health.members.iter().find(|m| m.nodename == nodename) else {
        return false;
    };
    if monitor_row_is_fresh(row) {
        return false;
    }
    healthy_writable_primary_nodename(health).is_some_and(|primary| primary != nodename)
}

/// The state to show for a node: what it last reported, except for a
/// superseded former primary, which shows what the monitor wants it to be
/// (`demoted` once failover settled), so no two nodes read `primary`.
pub(super) fn effective_member_state(
    health: &ClusterHealthReport,
    row: &ClusterMemberHealth,
) -> String {
    if live_state_is_writable_primary(Some(&row.reported_state))
        && primary_superseded(health, &row.nodename)
    {
        if !live_state_is_writable_primary(Some(&row.goal_state)) {
            return row.goal_state.clone();
        }
        return "demoted".to_string();
    }
    row.reported_state.clone()
}

/// Whether removing a data member would leave the cluster without HA.
///
/// pg_auto_failover needs two data members for a standby to take over. A
/// member on a lost node already contributes nothing, so removing it never
/// lowers protection; it is refused only when it is the last data member.
pub(super) fn member_removal_breaks_quorum(data_member_count: usize, member_lost: bool) -> bool {
    if member_lost {
        data_member_count < 2
    } else {
        data_member_count <= 2
    }
}

/// Which cluster member a `pg_stat_replication` row on the primary
/// describes, by nodename.
///
/// pg_auto_failover names each standby's walreceiver
/// `pgautofailover_standby_<nodeid>`, which identifies the member exactly.
/// The standby's `client_addr` is only a fallback, and only when exactly one
/// member registered that host: members sharing a worker report the same
/// `nodehost`, and NAT can rewrite the source address entirely.
///
/// `members` holds `(nodeid, nodename, nodehost)` from the monitor.
pub(super) fn replication_row_member(
    application_name: &str,
    client_host: Option<&str>,
    members: &[(i64, String, String)],
) -> Option<String> {
    let by_application_name = application_name
        .strip_prefix("pgautofailover_standby_")
        .and_then(|id| id.parse::<i64>().ok())
        .and_then(|id| members.iter().find(|(node_id, _, _)| *node_id == id));
    if let Some((_, name, _)) = by_application_name {
        return Some(name.clone());
    }

    let host = client_host?;
    let mut same_host = members.iter().filter(|(_, _, nodehost)| nodehost == host);
    match (same_host.next(), same_host.next()) {
        (Some((_, name, _)), None) => Some(name.clone()),
        _ => None,
    }
}

/// Match monitor-reported primary identity to exactly one persisted member.
///
/// The monitor is authoritative for transient role state, but it is not an
/// authority for credential destinations. Duplicate, missing, stopped, or
/// non-data matches fail closed by returning `None`.
pub(super) fn trusted_primary_member<'a>(
    members: &'a [ServiceMemberInfo],
    monitor_nodename: &str,
) -> Option<&'a ServiceMemberInfo> {
    let mut matches = members.iter().filter(|member| {
        member.is_data_member()
            && member.status == "running"
            && member.container_name == monitor_nodename
    });
    let member = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(member)
}

/// One-line summary of what the monitor reports for each data node, for the
/// error raised when no trustworthy primary can be picked from it: e.g.
/// `orders-1=primary (unhealthy, 45s since report), orders-2=secondary`.
pub(super) fn describe_monitor_states(health: &ClusterHealthReport) -> String {
    if health.members.is_empty() {
        return "no registered data nodes".to_string();
    }
    health
        .members
        .iter()
        .map(|member| {
            let mut notes = Vec::new();
            if member.health != 1 {
                notes.push("unhealthy".to_string());
            }
            if member.seconds_since_report >= 30 {
                notes.push(format!("{}s since report", member.seconds_since_report));
            }
            if notes.is_empty() {
                format!("{}={}", member.nodename, member.reported_state)
            } else {
                format!(
                    "{}={} ({})",
                    member.nodename,
                    member.reported_state,
                    notes.join(", ")
                )
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parse a raw role string (TEXT column / spec) into the typed enum.
/// Returns `None` for unknown values; callers should use the
/// classification helpers below for `is_monitor()` / `is_data_member()`
/// semantics, not direct equality.
pub(super) fn role_from_str(s: &str) -> Option<crate::ClusterRole> {
    use std::str::FromStr;
    crate::ClusterRole::from_str(s).ok()
}

/// pg_auto_failover node states, grouped by what they mean for an application.
///
/// These are `reportedstate` values from `pgautofailover.node` on the monitor,
/// not our own roles — `service_members.role` is static config, while the FSM
/// state is the runtime truth about whether anyone can serve a write.
pub(crate) mod cluster_states {
    /// States in which a node accepts writes.
    ///
    /// `wait_primary` and `single` belong here even though neither is named
    /// "primary": pg_auto_failover clears `synchronous_standby_names` in those
    /// states precisely so writes keep flowing while there is no standby. A
    /// cluster sitting in `wait_primary` is unprotected, not down, and warning
    /// that writes will fail there would be wrong.
    pub const WRITABLE: &[&str] = &["primary", "wait_primary", "single", "apply_settings"];

    /// States a node passes through during a failover.
    ///
    /// While any node reports one of these, an election is underway and the
    /// absence of a writer is expected for a few seconds — so it is reported as
    /// a failover in progress rather than a stuck cluster.
    pub const TRANSITIONAL: &[&str] = &[
        "prepare_promotion",
        "stop_replication",
        "demoted",
        "demote_timeout",
        "draining",
        "prepare_maintenance",
        "wait_maintenance",
    ];
}

/// One data node as the monitor sees it.
#[derive(Debug, Clone)]
pub(crate) struct ClusterNodeState {
    pub name: String,
    /// `reportedstate` — what the node last told the monitor it was doing.
    pub state: String,
    /// Monitor's own health check: -1 not yet checked, 0 failing, 1 responding.
    pub health: i32,
    /// Seconds since the node's keeper last reported to the monitor.
    pub seconds_since_report: i64,
}

impl ClusterNodeState {
    /// Whether this node can serve a write *right now*.
    ///
    /// Requires both a writable FSM state and a health check that isn't
    /// actively failing. `health == 0` alone disqualifies it: when every node
    /// dies at once the monitor cannot promote anything, so it leaves the old
    /// `reportedstate` in place and a dead primary keeps reporting `primary`.
    /// `-1` (not yet checked) is not treated as failure — that would false-
    /// alarm on a freshly registered node.
    fn is_writable(&self) -> bool {
        cluster_states::WRITABLE.contains(&self.state.as_str()) && self.health != 0
    }

    /// Whether the monitor still hears this node: its check is not failing
    /// and its keeper reported within [`STALE_MONITOR_REPORT_SECS`]. A node
    /// silent longer is not trusted to be in the state it last reported.
    fn is_reachable(&self) -> bool {
        self.health != 0 && self.seconds_since_report < STALE_MONITOR_REPORT_SECS
    }

    fn label(&self) -> String {
        if self.health == 0 {
            format!("{}={} (unreachable)", self.name, self.state)
        } else if !self.is_reachable() {
            format!(
                "{}={} (silent for {}s)",
                self.name, self.state, self.seconds_since_report
            )
        } else {
            format!("{}={}", self.name, self.state)
        }
    }
}

/// Opens the verdict of a cluster with no writable primary that a reachable
/// member is failing over: `degraded`, as it normally clears in seconds, but
/// still no writer, so it neither ends an outage nor resolves its alarm.
pub(crate) const FAILOVER_WITHOUT_WRITER: &str =
    "Failover in progress — no node is accepting writes right now.";

/// Turn the monitor's per-node states into a health verdict.
///
/// Split out from `probe_cluster` so the classification is testable without a
/// live monitor — it is the part that decides what an operator is told.
pub(crate) fn classify_cluster_states(
    service_id: i32,
    states: &[ClusterNodeState],
) -> (HealthProbeStatus, Option<String>) {
    const HEALTHY: &[&str] = &["primary", "single", "secondary"];

    let listed =
        |sel: &[ClusterNodeState]| sel.iter().map(|n| n.label()).collect::<Vec<_>>().join(", ");

    let unhealthy: Vec<String> = states
        .iter()
        .filter(|n| !HEALTHY.contains(&n.state.as_str()) || n.health == 0)
        .map(|n| n.label())
        .collect();

    let has_writer = states.iter().any(|n| n.is_writable());

    // No node is accepting writes. This is what actually breaks an
    // application, and it is NOT the same as "no node reports `primary`":
    // `wait_primary` and `single` are writable, so treating those as
    // leaderless would cry wolf on a cluster that is merely unprotected.
    if !has_writer {
        // Only a node the monitor still hears can be failing over: a dead
        // or silent node's last state stays whatever it was, forever.
        let failing_over = states
            .iter()
            .any(|n| n.is_reachable() && cluster_states::TRANSITIONAL.contains(&n.state.as_str()));

        // A failover in flight passes through `prepare_promotion` /
        // `stop_replication` / `demoted` for a few seconds. Saying "no leader,
        // go fix it" there would flap on every normal failover.
        // F-ha-20: a primary whose PostgreSQL fails the monitor's check
        // while its keeper keeps reporting is not failed over by
        // pg_auto_failover. There is a primary; it takes no writes.
        let stuck_primary = states.iter().find(|n| {
            cluster_states::WRITABLE.contains(&n.state.as_str())
                && n.health == 0
                && n.seconds_since_report < STALE_MONITOR_REPORT_SECS
        });
        let message = if failing_over {
            format!(
                "{FAILOVER_WITHOUT_WRITER} Node states: {}. This normally clears within \
                 seconds; if it persists, promote a member explicitly.",
                listed(states)
            )
        } else if let Some(primary) = stuck_primary {
            format!(
                "Cluster is not accepting writes — writes will fail. Primary {} fails the \
                 monitor's health check while its keeper still reports {}, so pg_auto_failover \
                 has not failed over (it does only once the keeper stops reporting). A full \
                 disk on the primary's node is the usual cause. Node states: {}. Once this \
                 lasts {}s Temps asks the monitor to fail over, if a standby is in sync and \
                 eligible; the cluster's failover protection says whether one is, and why \
                 not.",
                primary.name,
                primary.state,
                listed(states),
                crate::services::UNWRITABLE_PRIMARY_FAILOVER_AFTER.as_secs(),
            )
        } else {
            format!(
                "Cluster has no leader — writes will fail. No node is in a writable state \
                 ({}), so the monitor has not elected a primary. Node states: {}. \
                 Recover by promoting a running member \
                 (POST /external-services/{}/members/{{member_id}}/promote). If no member \
                 is running, start or retry the members first — promotion needs a running \
                 container.",
                cluster_states::WRITABLE.join("/"),
                listed(states),
                service_id
            )
        };
        // No writable primary is an outage for every linked app, not a
        // degradation (F-ui-4); only a failover in flight is given time.
        let status = if failing_over {
            HealthProbeStatus::Degraded
        } else {
            HealthProbeStatus::Down
        };
        return (status, Some(message));
    }

    if unhealthy.is_empty() {
        return (HealthProbeStatus::Operational, None);
    }

    // Writable, but something is off. Call out the case where writes work yet
    // there is no standby at all: the next failure is not survivable, which is
    // a materially different warning from "a replica is catching up".
    let unprotected = !states
        .iter()
        .any(|n| n.state == "secondary" && n.health != 0);
    let detail = format!(
        "{}/{} data node(s) not in a healthy state: {}",
        unhealthy.len(),
        states.len(),
        unhealthy.join(", ")
    );
    let message = if unprotected {
        format!(
            "Writes are being accepted, but the cluster has no healthy standby — a failure \
             now would take it down with no node to fail over to. {detail}"
        )
    } else {
        detail
    };

    (HealthProbeStatus::Degraded, Some(message))
}

pub(crate) fn is_role_monitor(s: &str) -> bool {
    role_from_str(s) == Some(crate::ClusterRole::Monitor)
}

/// Cluster parameter recording how far the cluster's authentication has
/// converged (absent on clusters created before SCRAM auth).
pub(super) const CLUSTER_AUTH_VERSION_KEY: &str = "_cluster_scram_auth_version";

/// Every member authenticates pg_auto_failover's infrastructure roles
/// (`autoctl_node`, `pgautofailover_replicator`) with SCRAM. This is what a
/// new member needs from the existing ones.
pub(super) const CLUSTER_INFRA_AUTH_VERSION: u64 = 1;

/// Current version: additionally, every data node has decided its
/// application catch-all rules (`scram-sha-256` once no login role stores an
/// MD5 hash). Clusters marked 1 converged before that decision ran during the
/// upgrade, so they only re-run the data-node step instead of waiting for
/// each member to restart.
pub(super) const CLUSTER_AUTH_VERSION: u64 = 2;

pub(super) fn cluster_auth_version(parameters: &HashMap<String, serde_json::Value>) -> u64 {
    parameters
        .get(CLUSTER_AUTH_VERSION_KEY)
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
}

/// The upgrade steps that bring a cluster at `version` to
/// [`CLUSTER_AUTH_VERSION`], in the order they must run.
pub(super) fn cluster_auth_upgrade_steps(
    version: u64,
) -> &'static [crate::externalsvc::postgres_cluster::AuthUpgradeStep] {
    use crate::externalsvc::postgres_cluster::AuthUpgradeStep;
    if version >= CLUSTER_AUTH_VERSION {
        &[]
    } else if version >= CLUSTER_INFRA_AUTH_VERSION {
        // Re-applies the (idempotent) replicator rules, then the
        // application-rule decision.
        &[AuthUpgradeStep::NodeEnforce]
    } else {
        &AuthUpgradeStep::ORDER
    }
}

pub(super) fn is_role_primary(s: &str) -> bool {
    role_from_str(s) == Some(crate::ClusterRole::Primary)
}

/// Direction of a whole-cluster Stop or Start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClusterLifecycleAction {
    Stop,
    Start,
}

impl ClusterLifecycleAction {
    pub(super) fn verb(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Start => "start",
        }
    }

    /// `service_members.status` of a member this action succeeded on.
    pub(super) fn member_status(self) -> &'static str {
        match self {
            Self::Stop => "stopped",
            Self::Start => "running",
        }
    }

    /// Cluster `status` while this action holds it (see `claim_cluster`).
    pub(super) fn claim_status(self) -> &'static str {
        match self {
            Self::Stop => "stopping",
            Self::Start => "starting",
        }
    }
}

/// What a cluster Stop/Start did to the members it reached.
#[derive(Debug, Default)]
pub(super) struct ClusterLifecycleReport {
    pub(super) done: Vec<String>,
    pub(super) failures: Vec<String>,
    pub(super) not_attempted: Vec<String>,
    /// Ids of the members in `failures`.
    pub(super) failed_member_ids: Vec<i32>,
}

impl ClusterLifecycleReport {
    /// What the action did before it stopped, for an error that ends it
    /// early: the members done, then those it attempted that failed, with
    /// why (a container that changed but whose row could not be written
    /// is one of them). "none" when it acted on no member.
    pub(super) fn progress(&self) -> String {
        match (self.done.is_empty(), self.failures.is_empty()) {
            (true, true) => "none".to_string(),
            (false, true) => self.done.join(", "),
            (true, false) => format!("none done; failed: {}", self.failures.join(", ")),
            (false, false) => format!(
                "{}; failed: {}",
                self.done.join(", "),
                self.failures.join(", ")
            ),
        }
    }
}

/// The members a cluster Stop/Start acts on, in the order it acts on them.
///
/// Stop, when the monitor named the live `primary`: standbys, then the
/// primary, then the monitor. The monitor stays up while the data nodes go
/// down, and once no standby is running it has no candidate to promote, so
/// stopping the primary cannot trigger a failover.
///
/// Stop, when the live primary is unknown (the monitor could not be
/// queried): the monitor first, then the data members. Stored roles cannot
/// stand in for the live primary (the role reconciler records every data
/// member as `replica`), and promotion needs the monitor, so with it down no
/// order of the data members can cause a failover. If the monitor cannot be
/// stopped, Stop halts before touching any data member.
///
/// Start: the monitor first so every keeper can reach it, then the data
/// members (a stored `primary` first).
///
/// A member whose provisioning failed is still stopped (it may have a
/// running container the monitor could promote) but never started.
pub(super) fn cluster_lifecycle_order<'a>(
    members: &'a [service_members::Model],
    primary: Option<&str>,
    action: ClusterLifecycleAction,
) -> Vec<&'a service_members::Model> {
    // Lower tiers go first.
    let tier = |member: &service_members::Model| -> u8 {
        let monitor = is_role_monitor(&member.role);
        match (action, primary) {
            (ClusterLifecycleAction::Stop, Some(_)) if monitor => 2,
            (ClusterLifecycleAction::Stop, Some(primary)) => {
                u8::from(primary == member.container_name)
            }
            (ClusterLifecycleAction::Stop, None) => u8::from(!monitor),
            (ClusterLifecycleAction::Start, _) if monitor => 0,
            (ClusterLifecycleAction::Start, _) => {
                if is_role_primary(&member.role) {
                    1
                } else {
                    2
                }
            }
        }
    };
    let mut ordered: Vec<_> = members
        .iter()
        .filter(|member| action == ClusterLifecycleAction::Stop || !member_is_never_started(member))
        .collect();
    ordered.sort_by_key(|m| (tier(m), m.ordinal));
    ordered
}

/// How long a `stopping`/`starting` claim may go without progress before
/// another Stop or Start may take it over. The claim is refreshed after
/// every member and one member's agent call is bounded at 300s, so only a
/// claim whose process died gets this old.
pub(super) const CLUSTER_CLAIM_STALE_AFTER: chrono::Duration = chrono::Duration::minutes(15);

/// When the claim on cluster `service` was last refreshed: its
/// `claim_heartbeat_at`, or `updated_at` for a claim taken by a binary
/// older than that column. Never `updated_at` otherwise: health results and
/// settings saves stamp it too, which would make an abandoned claim look
/// alive.
pub fn cluster_claim_refreshed_at(service: &external_services::Model) -> chrono::DateTime<Utc> {
    service.claim_heartbeat_at.unwrap_or(service.updated_at)
}

/// Rows whose claim is `token` (`None`: no token, as left by a binary
/// older than the column). Every claim and takeover writes a fresh token,
/// so a holder's write filtered by its own token matches nothing once
/// another action took the cluster over.
pub(super) fn cluster_claim_token_is(token: Option<uuid::Uuid>) -> sea_orm::Condition {
    let column = external_services::Column::ClaimToken;
    sea_orm::Condition::all().add(match token {
        Some(token) => column.eq(token),
        None => column.is_null(),
    })
}

/// Rows whose claim was last refreshed before `cutoff`, judged as
/// [`cluster_claim_refreshed_at`] does.
pub(super) fn cluster_claim_refreshed_before(cutoff: chrono::DateTime<Utc>) -> sea_orm::Condition {
    use external_services::Column;
    sea_orm::Condition::any()
        .add(
            sea_orm::Condition::all()
                .add(Column::ClaimHeartbeatAt.is_not_null())
                .add(Column::ClaimHeartbeatAt.lt(cutoff)),
        )
        .add(
            sea_orm::Condition::all()
                .add(Column::ClaimHeartbeatAt.is_null())
                .add(Column::UpdatedAt.lt(cutoff)),
        )
}

/// Whether a cluster whose status is `status`, its claim last refreshed at
/// `refreshed_at` (see [`cluster_claim_refreshed_at`]), is held by a Stop,
/// a Start or a member restart (see `MEMBER_RESTART_CLAIM_STATUS`) that is
/// still making progress.
pub(super) fn cluster_claim_is_held(
    status: &str,
    refreshed_at: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
) -> bool {
    matches!(
        status,
        "stopping" | "starting" | MEMBER_RESTART_CLAIM_STATUS
    ) && now - refreshed_at < CLUSTER_CLAIM_STALE_AFTER
}

/// Whether `action` may claim a cluster whose status is `status`, its
/// claim last refreshed at `updated_at` (see [`cluster_claim_refreshed_at`]).
pub(super) fn cluster_claim_decision(
    service_id: i32,
    status: &str,
    updated_at: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
    action: ClusterLifecycleAction,
) -> Result<(), ExternalServiceError> {
    let not_settled = |remedy| ExternalServiceError::ClusterNotSettled {
        service_id,
        action: action.verb(),
        status: status.to_string(),
        remedy,
    };
    match (status, action) {
        ("creating", _) => Err(not_settled("Wait until provisioning finishes, then retry")),
        ("failed", ClusterLifecycleAction::Start) => Err(not_settled(
            "Its provisioning failed; use Retry to provision it again instead of starting it",
        )),
        // `restarting`: the health monitor holds it while starting members
        // that exited on their own (see `MEMBER_RESTART_CLAIM_STATUS`).
        (status, _) if cluster_claim_is_held(status, updated_at, now) => {
            Err(ExternalServiceError::ClusterBusy {
                service_id,
                action: action.verb(),
            })
        }
        _ => Ok(()),
    }
}

/// The error for a cluster Stop/Start that did not reach every member:
/// each failed member, what was done, and what was left alone.
pub(super) fn cluster_lifecycle_failure(
    service: &external_services::Model,
    action: ClusterLifecycleAction,
    report: &ClusterLifecycleReport,
) -> ExternalServiceError {
    let list = |names: &[String]| {
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    };
    let mut reason = format!(
        "cluster '{}': could not {} {}. Members {} so far: {}",
        service.name,
        action.verb(),
        report.failures.join("; "),
        action.member_status(),
        list(&report.done)
    );
    if !report.not_attempted.is_empty() {
        reason.push_str(&format!(
            ". Left running so no standby is promoted: {}",
            list(&report.not_attempted)
        ));
    }
    reason.push_str(". Data volumes were not touched; fix the member above and retry");
    match action {
        ClusterLifecycleAction::Stop => ExternalServiceError::StopFailed {
            id: service.id,
            reason,
        },
        ClusterLifecycleAction::Start => ExternalServiceError::StartFailed {
            id: service.id,
            reason,
        },
    }
}

/// The status a cluster returns to when a lifecycle action does not
/// complete: the one it had before. A claim taken over from a process that
/// died has no meaningful "before", and its members may be running.
pub(super) fn cluster_status_before_claim(previous: &str) -> &str {
    match previous {
        "stopping" | "starting" | MEMBER_RESTART_CLAIM_STATUS => "running",
        other => other,
    }
}

/// Whether a cluster Start skips `member` and a Stop leaves its row as it
/// is: one whose provisioning failed (Retry provisions it), and one being
/// removed (`MEMBER_REMOVING_STATUS`), whose removal may have been
/// interrupted. Stopping either's leftover container does not make it
/// startable; removing it again does.
pub(super) fn member_is_never_started(member: &service_members::Model) -> bool {
    matches!(member.status.as_str(), "failed" | MEMBER_REMOVING_STATUS)
}

/// The status to record for `member` once `action` succeeded on it, or
/// `None` to keep its row as is: see [`member_is_never_started`].
pub(super) fn recorded_member_status(
    member: &service_members::Model,
    action: ClusterLifecycleAction,
) -> Option<&'static str> {
    (!member_is_never_started(member)).then(|| action.member_status())
}

/// Treat members a failed cluster left `pending` or `creating` as failed.
/// No provisioning task runs for a cluster whose provisioning failed (Retry
/// takes the lifecycle lock before starting one), so such a member is not
/// "still being provisioned": refusing a Stop because of it would leave the
/// cluster's leftover containers impossible to stop.
///
/// Returns the ids of the members it changed, whose rows must say so too.
pub(super) fn settle_members_of_failed_cluster(members: &mut [service_members::Model]) -> Vec<i32> {
    let mut abandoned = Vec::new();
    for member in members {
        if !cluster_member_is_settled(&member.status) {
            member.status = "failed".to_string();
            abandoned.push(member.id);
        }
    }
    abandoned
}

/// Member states Stop/Start can act on. Anything else (`pending`,
/// `creating`) is still being provisioned by a background task that would
/// race the action. An `exited` member (its container stopped on its own
/// or is missing, see `MEMBER_EXITED_STATUS`) is settled: Stop records it
/// stopped (a missing container has nothing left to stop, see
/// [`member_without_container_counts_as_stopped`]), Start starts it, or
/// reports that its container does not exist. A member being removed is
/// settled too: Stop stops what is left of it and Start skips it (see
/// [`member_is_never_started`]), so a removal that was interrupted never
/// blocks the cluster's Stop or Start. An `unreachable` member (its node
/// is offline) is settled as well: no task owns it, and calling it "still
/// being provisioned" would send the operator after the wrong cause.
pub(super) fn cluster_member_is_settled(status: &str) -> bool {
    matches!(
        status,
        "running"
            | "stopped"
            | "failed"
            | MEMBER_EXITED_STATUS
            | MEMBER_REMOVING_STATUS
            | super::MEMBER_STATUS_UNREACHABLE
    )
}

/// What a remote member's observed container state already decides for
/// `action`: `Some(Ok(()))` when there is nothing left to do, `Some(Err)`
/// when it cannot be done, `None` when the agent must act.
///
/// Agents report Docker's "already stopped/started" and "no such
/// container" as plain errors, so the state is checked rather than the
/// error: a retried Stop must pass members an earlier attempt already
/// stopped instead of halting on them again.
/// Whether a Stop may treat `member`'s missing container as stopped: a
/// member whose provisioning failed may never have had one, a member being
/// removed may have lost it already, and an `exited` one was found without
/// it. None of them can be promoted, so passing it never risks the
/// failover Stop's order avoids; halting on it would leave every later
/// member running. Start still reports it.
pub(super) fn member_without_container_counts_as_stopped(member: &service_members::Model) -> bool {
    member_is_never_started(member) || member.status == MEMBER_EXITED_STATUS
}

pub(super) fn remote_member_outcome(
    member: &service_members::Model,
    action: ClusterLifecycleAction,
    status: &crate::remote_service_client::RemoteServiceStatus,
) -> Option<Result<(), String>> {
    let exists = status.container_id.is_some();
    match action {
        ClusterLifecycleAction::Stop
            if !status.running
                && (exists || member_without_container_counts_as_stopped(member)) =>
        {
            Some(Ok(()))
        }
        ClusterLifecycleAction::Start if status.running => Some(Ok(())),
        _ if !exists => Some(Err(format!(
            "its container '{}' does not exist on that node",
            member.container_name
        ))),
        _ => None,
    }
}

/// `true` for any role that holds data — primary, replica, or any
/// future data role we add. Matches the historical `role != "monitor"`
/// check exactly: unknown roles are treated as data members.
pub(super) fn is_role_data_member(s: &str) -> bool {
    role_from_str(s).map(|r| r.is_data_member()).unwrap_or(true)
}

/// Phases of the async `add_cluster_member` task. The strings here are
/// what gets written to `service_members.provisioning_step`; the
/// frontend renders them as a checklist.
///
/// Ordering: each step starts when the previous one finishes, so a
/// member at `provisioning_container` has already passed `validating`
/// and `inserting_row`. `done` and `failed` are terminal.
pub mod member_provisioning_step {
    pub const VALIDATING: &str = "validating";
    pub const RESOLVING_MONITOR: &str = "resolving_monitor";
    pub const INSERTING_ROW: &str = "inserting_row";
    pub const PROVISIONING_CONTAINER: &str = "provisioning_container";
    /// Initial cluster creation only: the monitor's container is up and the
    /// data nodes wait until it is ready to accept their registration.
    pub const WAITING_FOR_HEALTH: &str = "waiting_for_health";
    pub const REGISTERING_DNS: &str = "registering_dns";
    pub const DONE: &str = "done";
    pub const FAILED: &str = "failed";
    /// The member was only asked for, and nothing was created for it: its row
    /// keeps the layout for a Retry. No phase, so not in [`ORDER`]. Nothing on any
    /// machine is such a member's.
    pub const NOT_CREATED: &str = "not_created";

    /// Ordered list, used by the frontend timeline.
    pub const ORDER: &[&str] = &[
        VALIDATING,
        RESOLVING_MONITOR,
        INSERTING_ROW,
        PROVISIONING_CONTAINER,
        WAITING_FOR_HEALTH,
        REGISTERING_DNS,
        DONE,
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::externalsvc::HealthProbeStatus;
    use crate::services::test_support::*;
    use chrono::Utc;
    use std::collections::HashMap;
    use temps_entities::service_members;

    #[test]
    fn cluster_auth_version_reads_the_marker_and_defaults_to_legacy() {
        let mut parameters = HashMap::new();
        assert_eq!(cluster_auth_version(&parameters), 0);
        parameters.insert(CLUSTER_AUTH_VERSION_KEY.to_string(), serde_json::json!("1"));
        assert_eq!(cluster_auth_version(&parameters), 0, "only integers count");
        parameters.insert(CLUSTER_AUTH_VERSION_KEY.to_string(), serde_json::json!(1));
        assert_eq!(cluster_auth_version(&parameters), 1);
    }

    #[test]
    fn cluster_auth_upgrade_steps_rerun_only_the_data_node_step_after_infra_convergence() {
        use crate::externalsvc::postgres_cluster::AuthUpgradeStep;
        assert_eq!(cluster_auth_upgrade_steps(0), &AuthUpgradeStep::ORDER);
        assert_eq!(
            cluster_auth_upgrade_steps(CLUSTER_INFRA_AUTH_VERSION),
            &[AuthUpgradeStep::NodeEnforce]
        );
        assert!(cluster_auth_upgrade_steps(CLUSTER_AUTH_VERSION).is_empty());
        assert!(cluster_auth_upgrade_steps(CLUSTER_AUTH_VERSION + 1).is_empty());
        // The data-node step is the one that decides the application rules,
        // and the full upgrade includes it, so both paths end at the same
        // version.
        assert!(AuthUpgradeStep::ORDER.contains(&AuthUpgradeStep::NodeEnforce));
        assert!(!AuthUpgradeStep::NodeEnforce.targets_monitor());
    }

    /// Node states with an explicit monitor health value.
    fn st_h(triples: &[(&str, &str, i32)]) -> Vec<ClusterNodeState> {
        triples
            .iter()
            .map(|(n, s, h)| ClusterNodeState {
                name: n.to_string(),
                state: s.to_string(),
                health: *h,
                seconds_since_report: 0,
            })
            .collect()
    }

    #[test]
    fn monitor_primary_identity_cannot_authorize_an_unstored_endpoint() {
        let members = vec![
            service_member_info(1, "cluster-node-1", "node", "running"),
            service_member_info(2, "cluster-node-2", "node", "running"),
            service_member_info(3, "cluster-monitor", "monitor", "running"),
        ];

        let selected = trusted_primary_member(&members, "cluster-node-1")
            .expect("a unique persisted running data member should be selected");
        assert_eq!(selected.id, 1);

        // A forged monitor row can supply any nodehost/nodeport, but only its
        // nodename crosses this boundary. An identity not persisted for this
        // service cannot become a credential destination.
        assert!(trusted_primary_member(&members, "attacker.example").is_none());
        assert!(trusted_primary_member(&members, "cluster-monitor").is_none());

        let stopped = vec![service_member_info(4, "cluster-node-4", "node", "stopped")];
        assert!(trusted_primary_member(&stopped, "cluster-node-4").is_none());

        let duplicates = vec![
            service_member_info(5, "cluster-node-5", "node", "running"),
            service_member_info(6, "cluster-node-5", "node", "running"),
        ];
        assert!(trusted_primary_member(&duplicates, "cluster-node-5").is_none());
    }

    /// Regression for deployment environment resolution and cluster backups:
    /// both paths used to hand-match only `primary | single`, so an application
    /// deployment could fail with "no running primary data node" during the
    /// normal writable `wait_primary` state even though cluster health passed.
    #[test]
    fn writable_primary_live_state_includes_wait_primary() {
        for state in ["primary", "single", "wait_primary"] {
            assert!(
                live_state_is_writable_primary(Some(state)),
                "{state} must be accepted as a writable primary"
            );
        }

        for state in ["secondary", "catchingup", "demoted", "unknown"] {
            assert!(
                !live_state_is_writable_primary(Some(state)),
                "{state} must not be accepted as a writable primary"
            );
        }
        assert!(!live_state_is_writable_primary(None));
    }

    /// A dead node keeps its last reported `primary` state in the monitor.
    /// Selection must ignore that stale row, choose the healthy promoted
    /// `wait_primary`, and fail closed if two live writers are ever reported.
    #[test]
    fn healthy_primary_selection_ignores_stale_rows_and_rejects_ambiguity() {
        let mut unhealthy_primary = cluster_member_health("orders-1", "primary");
        unhealthy_primary.health = 0;
        unhealthy_primary.seconds_since_report = 1;
        let promoted = cluster_member_health("orders-2", "wait_primary");
        let unhealthy_report = ClusterHealthReport {
            configured_standbys: 0,
            down_members: Vec::new(),
            data_members: Vec::new(),
            primary_app_access: None,
            primary_refusal: None,
            checked_at: chrono::Utc::now(),
            monitor_response_ms: 5,
            monitor_error: None,
            members: vec![unhealthy_primary, promoted.clone()],
        };
        assert_eq!(
            healthy_writable_primary_nodename(&unhealthy_report),
            Some("orders-2")
        );

        let mut stale_primary = cluster_member_health("orders-1", "primary");
        stale_primary.health = 1;
        stale_primary.seconds_since_report = 30;
        let stale_report = ClusterHealthReport {
            configured_standbys: 0,
            down_members: Vec::new(),
            data_members: Vec::new(),
            primary_app_access: None,
            primary_refusal: None,
            checked_at: chrono::Utc::now(),
            monitor_response_ms: 5,
            monitor_error: None,
            members: vec![stale_primary, promoted],
        };
        assert_eq!(
            healthy_writable_primary_nodename(&stale_report),
            Some("orders-2")
        );

        let ambiguous = ClusterHealthReport {
            configured_standbys: 0,
            down_members: Vec::new(),
            data_members: Vec::new(),
            primary_app_access: None,
            primary_refusal: None,
            checked_at: chrono::Utc::now(),
            monitor_response_ms: 5,
            monitor_error: None,
            members: vec![
                cluster_member_health("orders-1", "primary"),
                cluster_member_health("orders-2", "wait_primary"),
            ],
        };
        assert!(healthy_writable_primary_nodename(&ambiguous).is_none());

        let unreachable = ClusterHealthReport {
            configured_standbys: 0,
            down_members: Vec::new(),
            data_members: Vec::new(),
            primary_app_access: None,
            primary_refusal: None,
            checked_at: chrono::Utc::now(),
            monitor_response_ms: 0,
            monitor_error: Some("monitor unavailable".to_string()),
            members: vec![cluster_member_health("orders-2", "wait_primary")],
        };
        assert!(healthy_writable_primary_nodename(&unreachable).is_none());
    }

    /// F-ha-6: the former primary on a deleted node keeps reporting
    /// `primary` in the monitor, next to the standby it promoted. The monitor
    /// says who the primary is: the dead row is superseded and shows its
    /// demotion, so no two members read `primary`.
    fn failed_over_report(dead_goal: &str) -> ClusterHealthReport {
        let mut dead = cluster_member_health("orders-1", "primary");
        dead.health = 0;
        dead.seconds_since_report = 600;
        dead.goal_state = dead_goal.to_string();
        health_report(vec![
            dead,
            cluster_member_health("orders-2", "wait_primary"),
        ])
    }

    #[test]
    fn a_failed_over_primary_is_superseded_by_the_promoted_standby() {
        let report = failed_over_report("demoted");
        assert!(primary_superseded(&report, "orders-1"));
        assert!(!primary_superseded(&report, "orders-2"));
        assert!(!primary_superseded(&report, "orders-absent"));

        assert_eq!(
            effective_member_state(&report, &report.members[0]),
            "demoted"
        );
        assert_eq!(
            effective_member_state(&report, &report.members[1]),
            "wait_primary"
        );
        // The monitor may not have moved its goal yet: still not `primary`.
        let lagging = failed_over_report("primary");
        assert_eq!(
            effective_member_state(&lagging, &lagging.members[0]),
            "demoted"
        );
    }

    /// Fail closed: a primary is only superseded when its own row is stale
    /// AND another node is the sole trustworthy writer.
    #[test]
    fn a_primary_is_not_superseded_without_a_trustworthy_replacement() {
        // Total outage: the stale primary is all there is.
        let mut dead = cluster_member_health("orders-1", "primary");
        dead.health = 0;
        dead.seconds_since_report = 600;
        let outage = health_report(vec![
            dead.clone(),
            cluster_member_health("orders-2", "secondary"),
        ]);
        assert!(!primary_superseded(&outage, "orders-1"));
        assert_eq!(
            effective_member_state(&outage, &outage.members[0]),
            "primary"
        );

        // A fresh row (node reachable, still reporting primary) never is.
        let fresh = health_report(vec![
            cluster_member_health("orders-1", "primary"),
            cluster_member_health("orders-2", "secondary"),
        ]);
        assert!(!primary_superseded(&fresh, "orders-1"));

        // The monitor itself could not be read.
        let mut unreadable = failed_over_report("demoted");
        unreadable.monitor_error = Some("monitor unavailable".to_string());
        assert!(!primary_superseded(&unreadable, "orders-1"));
    }

    #[test]
    fn removing_a_member_on_a_lost_node_keeps_only_the_last_data_member() {
        // A healthy member: the usual 2-member floor.
        assert!(member_removal_breaks_quorum(2, false));
        assert!(!member_removal_breaks_quorum(3, false));
        // A lost member protects nothing: removable down to one survivor.
        assert!(!member_removal_breaks_quorum(2, true));
        assert!(member_removal_breaks_quorum(1, true));
    }

    #[test]
    fn an_unreachable_member_is_settled_for_cluster_lifecycle_actions() {
        assert!(cluster_member_is_settled(super::MEMBER_STATUS_UNREACHABLE));
        assert!(!cluster_member_is_settled("creating"));
    }

    /// When no primary can be trusted, the error says what the monitor saw,
    /// so a failed backup explains itself instead of claiming the cluster
    /// simply has no primary.
    #[test]
    fn monitor_state_summary_names_each_node_and_why_it_was_not_trusted() {
        let mut stale_primary = cluster_member_health("orders-1", "primary");
        stale_primary.health = 0;
        stale_primary.seconds_since_report = 45;
        let report = health_report(vec![
            stale_primary,
            cluster_member_health("orders-2", "secondary"),
        ]);
        assert_eq!(
            describe_monitor_states(&report),
            "orders-1=primary (unhealthy, 45s since report), orders-2=secondary"
        );
        assert_eq!(
            describe_monitor_states(&health_report(vec![])),
            "no registered data nodes"
        );
    }

    /// The total-outage case, and the reason `health` is read at all: when
    /// every node dies at once the monitor has nothing to promote, so it never
    /// demotes anyone and `reportedstate` still says primary/secondary. Judging
    /// on state alone reported a dead cluster as Operational.
    #[test]
    fn test_all_nodes_unreachable_is_leaderless_despite_stale_primary_state() {
        let (status, msg) = classify_cluster_states(
            2,
            &st_h(&[("node-1", "primary", 0), ("node-2", "secondary", 0)]),
        );
        let msg = msg.expect("a dead cluster must not be silent");

        assert_eq!(
            status,
            HealthProbeStatus::Down,
            "no writable primary is an outage"
        );
        // Its keeper still reports, so it is a primary taking no writes
        // (F-ha-20), not a cluster without one.
        assert!(msg.contains("not accepting writes"), "got: {msg}");
        assert!(msg.contains("writes will fail"), "got: {msg}");
        // The operator needs to see it is a reachability problem, not an
        // election problem — the state still reads "primary".
        assert!(msg.contains("node-1=primary (unreachable)"), "got: {msg}");
    }

    /// F-ha-20: a primary whose keeper reports while its PostgreSQL fails
    /// the monitor's check is named, with why the monitor has not failed
    /// over and what Temps does about it. Once its keeper is silent too,
    /// that is the monitor's own failover case: the cluster has no leader.
    #[test]
    fn a_reporting_primary_failing_its_check_is_named_as_not_accepting_writes() {
        let (status, msg) = classify_cluster_states(
            3,
            &st_h(&[("app-ha-1", "primary", 0), ("app-ha-2", "secondary", 1)]),
        );
        let msg = msg.expect("an outage explains itself");
        assert_eq!(status, HealthProbeStatus::Down);
        assert!(
            msg.starts_with("Cluster is not accepting writes — writes will fail. Primary app-ha-1 fails the monitor's health check while its keeper still reports primary"),
            "got: {msg}"
        );
        assert!(msg.contains("has not failed over"), "got: {msg}");
        assert!(msg.contains("Once this lasts 60s"), "got: {msg}");
        // CodeRabbit on #2323: whether a standby may be promoted is the
        // protection verdict's to say; the probe never advises it.
        assert!(
            msg.contains("if a standby is in sync and eligible"),
            "got: {msg}"
        );
        assert!(!msg.contains("promote"), "got: {msg}");
        assert!(
            !msg.contains("No node is in a writable state"),
            "got: {msg}"
        );

        let mut silent = st_h(&[("app-ha-1", "primary", 0), ("app-ha-2", "secondary", 1)]);
        silent[0].seconds_since_report = 45;
        let (status, msg) = classify_cluster_states(3, &silent);
        let msg = msg.expect("an outage explains itself");
        assert_eq!(status, HealthProbeStatus::Down);
        assert!(msg.contains("no leader"), "got: {msg}");
    }

    /// A primary the monitor has not yet health-checked (-1) must not be
    /// treated as dead, or every freshly registered cluster would alarm.
    #[test]
    fn test_unchecked_health_is_not_treated_as_failure() {
        let (status, msg) = classify_cluster_states(
            1,
            &st_h(&[("node-1", "primary", -1), ("node-2", "secondary", -1)]),
        );
        assert_eq!(status, HealthProbeStatus::Operational, "got: {msg:?}");
    }

    /// A live primary with a dead standby still serves writes — that is the
    /// unprotected warning, not the leaderless one.
    #[test]
    fn test_dead_standby_leaves_a_working_primary() {
        let (status, msg) = classify_cluster_states(
            1,
            &st_h(&[("node-1", "primary", 1), ("node-2", "secondary", 0)]),
        );
        let msg = msg.expect("degraded");

        assert_eq!(status, HealthProbeStatus::Degraded);
        assert!(!msg.contains("writes will fail"), "got: {msg}");
        assert!(msg.contains("no healthy standby"), "got: {msg}");
        assert!(msg.contains("node-2=secondary (unreachable)"), "got: {msg}");
    }

    /// The condition that actually breaks an application: nothing can accept a
    /// write. The operator has to be told that plainly, and told how to get out
    /// of it — the promote endpoint is the only self-service recovery.
    #[test]
    fn test_no_writable_node_warns_about_writes_and_names_the_recovery() {
        let (status, msg) = classify_cluster_states(
            7,
            &st(&[("node-1", "catchingup"), ("node-2", "wait_standby")]),
        );
        let msg = msg.expect("must explain itself");

        assert_eq!(status, HealthProbeStatus::Down);
        assert!(msg.contains("no leader"), "got: {msg}");
        assert!(msg.contains("writes will fail"), "got: {msg}");
        // Actionable: names the endpoint and the service it applies to.
        assert!(msg.contains("/external-services/7/members/"), "got: {msg}");
        assert!(msg.contains("promote"), "got: {msg}");
        // And still lists the states, so the operator can see why.
        assert!(msg.contains("node-1=catchingup"), "got: {msg}");
    }

    /// `wait_primary` accepts writes — pg_auto_failover clears
    /// `synchronous_standby_names` there so the cluster keeps serving without a
    /// standby. Warning "writes will fail" would be flatly wrong, and this is
    /// the exact state a half-built cluster sits in.
    #[test]
    fn test_wait_primary_is_not_reported_as_leaderless() {
        let (status, msg) = classify_cluster_states(
            1,
            &st(&[("node-1", "wait_primary"), ("node-2", "wait_standby")]),
        );
        let msg = msg.expect("still degraded — no standby");

        assert_eq!(status, HealthProbeStatus::Degraded);
        assert!(!msg.contains("writes will fail"), "got: {msg}");
        assert!(!msg.contains("no leader"), "got: {msg}");
        // It gets the milder, accurate warning instead.
        assert!(msg.contains("Writes are being accepted"), "got: {msg}");
        assert!(msg.contains("no healthy standby"), "got: {msg}");
    }

    /// `single` is a one-node cluster: writable, and legitimately has no
    /// standby.
    #[test]
    fn test_single_node_is_writable() {
        let (status, msg) = classify_cluster_states(1, &st(&[("node-1", "single")]));
        assert_eq!(status, HealthProbeStatus::Operational);
        assert!(msg.is_none(), "got: {msg:?}");
    }

    /// A failover passes through these states for a few seconds. Reporting a
    /// stuck cluster there would flap on every normal promotion.
    #[test]
    fn test_failover_in_flight_is_not_reported_as_stuck() {
        for transient in ["prepare_promotion", "stop_replication", "demoted"] {
            let (status, msg) =
                classify_cluster_states(1, &st(&[("node-1", transient), ("node-2", "catchingup")]));
            let msg = msg.expect("should say something");

            assert_eq!(status, HealthProbeStatus::Degraded);
            assert!(
                msg.starts_with(FAILOVER_WITHOUT_WRITER),
                "{transient} should read as a failover still without a writer, got: {msg}"
            );
            assert!(
                !msg.contains("writes will fail"),
                "{transient} must not be reported as permanently broken, got: {msg}"
            );
        }
    }

    /// F-ha-11's stuck cluster: the lost members still read `primary` and
    /// `demoted`-bound, the survivor waits in `report_lsn`. The dead nodes'
    /// stale states are not a failover in progress: it is an outage.
    #[test]
    fn test_dead_nodes_stale_states_are_not_a_failover_in_progress() {
        let (status, msg) = classify_cluster_states(
            3,
            &st_h(&[
                ("node-1", "primary", 0),
                ("node-2", "draining", 0),
                ("node-3", "report_lsn", 1),
            ]),
        );
        let msg = msg.expect("must explain itself");
        assert_eq!(status, HealthProbeStatus::Down, "got: {msg}");
        assert!(!msg.contains("Failover in progress"), "got: {msg}");

        // The same states with the draining node still reachable: a real
        // failover, given time.
        let (status, _) = classify_cluster_states(
            3,
            &st_h(&[
                ("node-1", "primary", 0),
                ("node-2", "draining", 1),
                ("node-3", "report_lsn", 1),
            ]),
        );
        assert_eq!(status, HealthProbeStatus::Degraded);
    }

    /// CodeRabbit on #2306: a keeper silent for 30s or more, though the
    /// monitor's check of it has not failed yet, is not trusted to be failing
    /// over: with no writer and only silent transitional members, the
    /// cluster is down. A member that reported a moment ago still is.
    #[test]
    fn a_silent_keepers_transitional_state_is_not_a_failover_in_progress() {
        let aged = |secs| {
            let mut states = st(&[("node-1", "demoted"), ("node-2", "prepare_promotion")]);
            for state in &mut states {
                state.seconds_since_report = secs;
            }
            states
        };
        let (status, msg) = classify_cluster_states(1, &aged(45));
        assert_eq!(status, HealthProbeStatus::Down, "{msg:?}");
        assert!(
            msg.as_deref().is_some_and(|m| m.contains("silent for 45s")),
            "{msg:?}"
        );
        let (status, msg) = classify_cluster_states(1, &aged(2));
        assert_eq!(status, HealthProbeStatus::Degraded);
        assert!(msg.is_some_and(|m| m.contains(FAILOVER_WITHOUT_WRITER)));
    }

    /// A healthy pair stays quiet — no warning fatigue.
    #[test]
    fn test_primary_plus_secondary_is_operational() {
        let (status, msg) =
            classify_cluster_states(1, &st(&[("node-1", "primary"), ("node-2", "secondary")]));
        assert_eq!(status, HealthProbeStatus::Operational);
        assert!(msg.is_none());
    }

    /// A primary with a replica still catching up is degraded, but it has a
    /// standby — so it must NOT get the "no standby" wording.
    #[test]
    fn test_catching_up_replica_is_degraded_but_not_unprotected() {
        let (_, msg) =
            classify_cluster_states(1, &st(&[("node-1", "primary"), ("node-2", "catchingup")]));
        let msg = msg.expect("degraded");
        assert!(msg.contains("node-2=catchingup"), "got: {msg}");
        assert!(!msg.contains("writes will fail"), "got: {msg}");
    }

    // ── Cluster member placement ────────────────────────────────────────

    fn lifecycle_names(members: Vec<&service_members::Model>) -> Vec<&str> {
        members
            .into_iter()
            .map(|member| member.container_name.as_str())
            .collect()
    }

    /// Regression for #1353: with the live primary known, a cluster is
    /// stopped standbys first, primary next and monitor last (so no standby
    /// is left for the monitor to promote); it is started monitor first.
    #[test]
    fn cluster_lifecycle_order_stops_standbys_first_and_starts_the_monitor_first() {
        let members = vec![
            cluster_member(0, "monitor", "running"),
            cluster_member(1, "primary", "running"),
            cluster_member(2, "replica", "running"),
            cluster_member(3, "replica", "failed"),
        ];
        assert_eq!(
            lifecycle_names(cluster_lifecycle_order(
                &members,
                Some("postgres-ha-1"),
                ClusterLifecycleAction::Stop
            )),
            [
                "postgres-ha-2",
                "postgres-ha-3",
                "postgres-ha-1",
                "postgres-ha-monitor"
            ]
        );
        // A failed member may still run a container, so it is stopped, but
        // it is never started.
        assert_eq!(
            lifecycle_names(cluster_lifecycle_order(
                &members,
                None,
                ClusterLifecycleAction::Start
            )),
            ["postgres-ha-monitor", "postgres-ha-1", "postgres-ha-2"]
        );
        // After a failover the monitor's live primary wins over the stored
        // role, so the old primary (now a standby) is stopped first.
        assert_eq!(
            lifecycle_names(cluster_lifecycle_order(
                &members,
                Some("postgres-ha-2"),
                ClusterLifecycleAction::Stop
            )),
            [
                "postgres-ha-1",
                "postgres-ha-3",
                "postgres-ha-2",
                "postgres-ha-monitor"
            ]
        );
    }

    /// Greptile on #1366: when the monitor cannot name the live primary,
    /// stored roles cannot stand in for it (data members are all stored as
    /// `replica`), so Stop takes the monitor down first: without it no
    /// standby can be promoted, whatever order the data members follow.
    #[test]
    fn cluster_stop_without_a_known_primary_stops_the_monitor_first() {
        let members = vec![
            cluster_member(1, "replica", "running"),
            cluster_member(0, "monitor", "running"),
            cluster_member(2, "replica", "running"),
            cluster_member(3, "primary", "running"),
        ];
        assert_eq!(
            lifecycle_names(cluster_lifecycle_order(
                &members,
                None,
                ClusterLifecycleAction::Stop
            )),
            [
                "postgres-ha-monitor",
                "postgres-ha-1",
                "postgres-ha-2",
                "postgres-ha-3"
            ]
        );
    }

    /// Greptile on #1366: a claim whose process died is taken over once it
    /// has made no progress for `CLUSTER_CLAIM_STALE_AFTER`; a live one is
    /// busy. Settled clusters can be claimed by either action.
    #[test]
    fn cluster_claims_expire_only_when_stale() {
        let now = Utc::now();
        let fresh = now - chrono::Duration::minutes(1);
        let stale = now - CLUSTER_CLAIM_STALE_AFTER - chrono::Duration::seconds(1);
        let stop = ClusterLifecycleAction::Stop;
        let start = ClusterLifecycleAction::Start;
        assert!(matches!(
            cluster_claim_decision(7, "stopping", fresh, now, start),
            Err(ExternalServiceError::ClusterBusy { .. })
        ));
        assert!(cluster_claim_decision(7, "stopping", stale, now, start).is_ok());
        assert!(cluster_claim_decision(7, "starting", stale, now, stop).is_ok());
        for status in ["running", "stopped"] {
            assert!(cluster_claim_decision(7, status, fresh, now, stop).is_ok());
            assert!(cluster_claim_decision(7, status, fresh, now, start).is_ok());
        }
        assert!(cluster_claim_decision(7, "failed", fresh, now, stop).is_ok());

        assert_eq!(cluster_status_before_claim("stopped"), "stopped");
        assert_eq!(cluster_status_before_claim("failed"), "failed");
        assert_eq!(cluster_status_before_claim("stopping"), "running");
    }

    /// The health monitor's member-restart claim excludes an operator's Stop
    /// or Start like theirs exclude each other, and is taken over the same
    /// way once its process died.
    #[test]
    fn a_member_restart_claim_is_busy_until_stale() {
        let now = Utc::now();
        let fresh = now - chrono::Duration::minutes(1);
        let stale = now - CLUSTER_CLAIM_STALE_AFTER - chrono::Duration::seconds(1);
        for action in [ClusterLifecycleAction::Stop, ClusterLifecycleAction::Start] {
            assert!(matches!(
                cluster_claim_decision(7, MEMBER_RESTART_CLAIM_STATUS, fresh, now, action),
                Err(ExternalServiceError::ClusterBusy { .. })
            ));
            assert!(
                cluster_claim_decision(7, MEMBER_RESTART_CLAIM_STATUS, stale, now, action).is_ok()
            );
        }
        assert_eq!(
            cluster_status_before_claim(MEMBER_RESTART_CLAIM_STATUS),
            "running"
        );
    }

    /// A cluster whose provisioning failed can still be stopped: members it
    /// left `pending`/`creating` are failed, not being provisioned, and keep
    /// that status.
    /// A member whose container exited on its own must not block the
    /// cluster's Stop or Start as if it were still being provisioned: Start
    /// is how an operator brings it back.
    #[test]
    fn an_exited_member_is_settled_and_started_by_a_start() {
        assert!(cluster_member_is_settled(MEMBER_EXITED_STATUS));
        let members = vec![
            cluster_member(0, "monitor", MEMBER_EXITED_STATUS),
            cluster_member(1, "replica", "running"),
        ];
        let order = cluster_lifecycle_order(&members, None, ClusterLifecycleAction::Start);
        assert_eq!(order[0].status, MEMBER_EXITED_STATUS);
        assert_eq!(
            recorded_member_status(&members[0], ClusterLifecycleAction::Start),
            Some("running")
        );
        assert_eq!(
            recorded_member_status(&members[0], ClusterLifecycleAction::Stop),
            Some("stopped")
        );
    }

    #[test]
    fn members_of_a_failed_cluster_are_settled_as_failed() {
        let mut members = vec![
            cluster_member(0, "monitor", "running"),
            cluster_member(1, "primary", "pending"),
            cluster_member(2, "replica", "creating"),
            cluster_member(3, "replica", "stopped"),
        ];
        let abandoned = settle_members_of_failed_cluster(&mut members);
        assert_eq!(abandoned, [members[1].id, members[2].id]);
        let statuses: Vec<&str> = members.iter().map(|m| m.status.as_str()).collect();
        assert_eq!(statuses, ["running", "failed", "failed", "stopped"]);
        assert!(members.iter().all(|m| cluster_member_is_settled(&m.status)));
        assert_eq!(
            recorded_member_status(&members[1], ClusterLifecycleAction::Stop),
            None
        );
    }

    /// Greptile on #1366: stopping a member whose provisioning failed keeps
    /// it `failed`, so the next Start still skips it.
    #[test]
    fn a_failed_member_stays_failed_after_a_lifecycle_action() {
        for action in [ClusterLifecycleAction::Stop, ClusterLifecycleAction::Start] {
            assert_eq!(
                recorded_member_status(&cluster_member(3, "replica", "failed"), action),
                None
            );
        }
        assert_eq!(
            recorded_member_status(
                &cluster_member(1, "primary", "running"),
                ClusterLifecycleAction::Stop
            ),
            Some("stopped")
        );
        assert_eq!(
            recorded_member_status(
                &cluster_member(1, "primary", "stopped"),
                ClusterLifecycleAction::Start
            ),
            Some("running")
        );
        let stopped_failed = cluster_member(3, "replica", "failed");
        assert!(cluster_lifecycle_order(
            std::slice::from_ref(&stopped_failed),
            None,
            ClusterLifecycleAction::Start
        )
        .is_empty());
    }

    /// Greptile on #2267: a member an interrupted removal left `removing`
    /// is settled, so it never blocks the cluster's Stop or Start: Stop
    /// stops what is left of it (a missing container included) and keeps
    /// its row, Start skips it.
    #[test]
    fn a_member_being_removed_is_settled_stopped_and_never_started() {
        let removing = cluster_member(2, "replica", MEMBER_REMOVING_STATUS);
        assert!(cluster_member_is_settled(MEMBER_REMOVING_STATUS));
        assert!(member_is_never_started(&removing));
        assert!(member_without_container_counts_as_stopped(&removing));
        for action in [ClusterLifecycleAction::Stop, ClusterLifecycleAction::Start] {
            assert_eq!(recorded_member_status(&removing, action), None);
        }
        let members = std::slice::from_ref(&removing);
        assert_eq!(
            cluster_lifecycle_order(members, None, ClusterLifecycleAction::Stop).len(),
            1
        );
        assert!(cluster_lifecycle_order(members, None, ClusterLifecycleAction::Start).is_empty());
    }

    /// Greptile on #1366: a retried Stop/Start passes remote members an
    /// earlier attempt already handled, judged by the container's state
    /// because agents report "already stopped/started" as errors.
    /// CodeRabbit on #2293: a member whose container changed but whose row
    /// write failed counted only as a failure, and an error that ended the
    /// action early reported "none", dropping it. Failures are reported too.
    #[test]
    fn progress_names_done_and_failed_members() {
        let report = |done: &[&str], failures: &[&str]| ClusterLifecycleReport {
            done: done.iter().map(|s| s.to_string()).collect(),
            failures: failures.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        assert_eq!(report(&[], &[]).progress(), "none");
        assert_eq!(report(&["pg-0", "pg-1"], &[]).progress(), "pg-0, pg-1");
        assert_eq!(
            report(&[], &["'pg-0' (its row could not be updated)"]).progress(),
            "none done; failed: 'pg-0' (its row could not be updated)"
        );
        assert_eq!(
            report(&["pg-0"], &["'pg-1' (agent unreachable)"]).progress(),
            "pg-0; failed: 'pg-1' (agent unreachable)"
        );
    }

    #[test]
    fn remote_member_outcome_is_judged_by_container_state() {
        use crate::remote_service_client::RemoteServiceStatus;
        let observed = |exists: bool, running: bool| RemoteServiceStatus {
            container_name: "postgres-ha-2".to_string(),
            container_id: exists.then(|| "abc123".to_string()),
            running,
            health: None,
            state: None,
            compute_ip: None,
            observed: None,
            data_volume: None,
        };
        let healthy = cluster_member(2, "replica", "running");
        let failed = cluster_member(2, "replica", "failed");
        let exited = cluster_member(2, "replica", MEMBER_EXITED_STATUS);
        let stop = ClusterLifecycleAction::Stop;
        let start = ClusterLifecycleAction::Start;

        // Already in the wanted state: nothing to do.
        assert_eq!(
            remote_member_outcome(&healthy, stop, &observed(true, false)),
            Some(Ok(()))
        );
        assert_eq!(
            remote_member_outcome(&healthy, start, &observed(true, true)),
            Some(Ok(()))
        );
        // The agent must act.
        assert_eq!(
            remote_member_outcome(&healthy, stop, &observed(true, true)),
            None
        );
        assert_eq!(
            remote_member_outcome(&healthy, start, &observed(true, false)),
            None
        );
        // A missing container: fine to "stop" for a failed member, and for
        // one recorded exited (CodeRabbit on #2267: halting on it left every
        // later member running and the member stuck `exited`). Start still
        // reports it.
        for member in [&failed, &exited] {
            assert_eq!(
                remote_member_outcome(member, stop, &observed(false, false)),
                Some(Ok(())),
                "{}",
                member.status
            );
        }
        for (member, action) in [
            (&healthy, stop),
            (&healthy, start),
            (&failed, start),
            (&exited, start),
        ] {
            let outcome = remote_member_outcome(member, action, &observed(false, false));
            assert!(
                matches!(&outcome, Some(Err(reason)) if reason.contains("does not exist")),
                "{action:?}: {outcome:?}"
            );
        }
    }

    fn replication_keys() -> Vec<(i64, String, String)> {
        // Two data members on the same worker share a nodehost.
        vec![
            (1, "postgres-ha-pg-1".to_string(), "10.52.0.21".to_string()),
            (2, "postgres-ha-pg-2".to_string(), "10.52.0.21".to_string()),
            (3, "postgres-ha-pg-3".to_string(), "10.52.0.22".to_string()),
        ]
    }

    /// Regression: replication state was joined by `client_addr`, so members
    /// sharing a worker (or behind NAT) never showed sync state or lag.
    #[test]
    fn replication_row_matches_standby_by_application_name() {
        let keys = replication_keys();
        // The standby's source address is the worker's Docker gateway, which
        // matches no member at all.
        assert_eq!(
            replication_row_member("pgautofailover_standby_2", Some("10.99.0.1"), &keys),
            Some("postgres-ha-pg-2".to_string())
        );
        // Co-located members are told apart by node id, not by host.
        assert_eq!(
            replication_row_member("pgautofailover_standby_1", Some("10.52.0.21"), &keys),
            Some("postgres-ha-pg-1".to_string())
        );
    }

    #[test]
    fn replication_row_falls_back_to_a_unique_client_address_only() {
        let keys = replication_keys();
        assert_eq!(
            replication_row_member("walreceiver", Some("10.52.0.22"), &keys),
            Some("postgres-ha-pg-3".to_string())
        );
        // Ambiguous: two members registered this host.
        assert_eq!(
            replication_row_member("walreceiver", Some("10.52.0.21"), &keys),
            None
        );
        assert_eq!(
            replication_row_member("pgautofailover_standby_9", None, &keys),
            None
        );
        assert_eq!(
            replication_row_member("pgautofailover_standby_x", None, &keys),
            None
        );
    }
}
