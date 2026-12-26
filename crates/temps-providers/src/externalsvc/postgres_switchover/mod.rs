// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The rules of a safe PostgreSQL cluster switchover, from the monitor's view.
//! Pure: no I/O, so every rule is unit tested.
//!
//! ## Why Temps fences the primary itself (F-ha-21)
//!
//! pg_auto_failover 2.2 can lose acknowledged writes in a planned switchover:
//!
//! 1. `perform_promotion` sets the primary's goal to `draining` and the
//!    standby's to `prepare_promotion`.
//! 2. A concurrent pass of the monitor's state machine sees the standby no
//!    longer `secondary`, counts no healthy standby and overwrites the
//!    primary's goal with `wait_primary`. The keeper obeys: it turns
//!    synchronous replication off and keeps accepting writes.
//! 3. Once the standby reaches `prepare_promotion` the monitor assigns the
//!    primary `demote_timeout`. The keeper has no `wait_primary` →
//!    `demote_timeout` transition, so it never stops PostgreSQL.
//! 4. After the demote timeout (30 s) the monitor promotes the standby
//!    anyway, presuming the old primary dead. Everything the old primary
//!    acknowledged after the standby stopped replicating is gone.
//!
//! So Temps does not rely on the keeper to stop writes. Before it asks the
//! monitor to promote, it makes the primary read-only (the same
//! `default_transaction_read_only` mechanism pg_auto_failover uses on a
//! promoting standby, which also makes libpq's
//! `target_session_attrs=read-write` skip the node), ends the client sessions,
//! and waits until the target has flushed every WAL byte the primary wrote. A
//! write acknowledged before the fence is then on the target; after it, the
//! old primary acknowledges none. Whatever the monitor's state machine does
//! next, no acknowledged write is lost.
//!
//! The same fence protects a failover Temps did not start: any member the
//! monitor is demoting but which still reports a writable state (see
//! [`stuck_demotions`]) is made read-only by the role reconciler.

pub mod command;
pub mod driver;
pub mod fence;
#[cfg(test)]
#[cfg(feature = "docker-tests")]
mod fence_docker_tests;

use super::postgres_role_reconciler::MonitorNode;
use super::PgAutoFailoverState;
use command::CommandError;

/// How far (bytes of WAL) the target may trail the primary when a switchover
/// starts: one WAL segment. The fence then waits for the exact position, so
/// this only keeps the write pause short; it is not what keeps writes.
pub const MAX_PREFLIGHT_LAG_BYTES: u64 = 16 * 1024 * 1024;

/// Whether the node's keeper reported recently enough for its monitor row
/// to describe it now: the bound the cluster health view and the automatic
/// failover use ([`crate::services::cluster_state::STALE_MONITOR_REPORT_SECS`]).
fn keeper_reported_recently(seconds_since_report: i64) -> bool {
    seconds_since_report < crate::services::cluster_state::STALE_MONITOR_REPORT_SECS
}

/// The states in which a node's PostgreSQL accepts writes, by
/// pg_auto_failover's own definition (`CanTakeWritesInState`).
const WRITABLE_STATES: [&str; 5] = [
    "single",
    "primary",
    "wait_primary",
    "join_primary",
    "apply_settings",
];

/// Whether a node in `state` accepts writes: see [`WRITABLE_STATES`].
pub(crate) fn state_accepts_writes(state: &str) -> bool {
    WRITABLE_STATES.contains(&state)
}

/// Why Temps will not start a switchover now. Nothing has been changed when
/// one of these is returned.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SwitchoverRefusal {
    #[error("the failover monitor does not list member '{target}'")]
    TargetNotListed { target: String },

    #[error(
        "the failover monitor shows '{node}' as '{state}', not a standby: if the switchover \
         stopped part way, Temps could not confirm the primary may take writes again and would \
         have to leave it read-only, so it does not start"
    )]
    UnrestorableMember { node: String, state: String },

    #[error(
        "the failover monitor shows '{node}' moving from '{reported}' to '{goal}'; a switchover \
         only starts from a settled cluster"
    )]
    InTransition {
        node: String,
        reported: String,
        goal: String,
    },

    #[error(
        "no member is the settled primary (the monitor shows {found}); a switchover needs one \
         primary replicating synchronously"
    )]
    NoSettledPrimary { found: String },

    #[error(
        "'{target}' still carries a read-only fence Temps applied when it was a primary, and it \
         could not be lifted ({reason}); promoted with it, '{target}' would refuse every write"
    )]
    TargetStillFenced { target: String, reason: String },

    #[error("the node of '{member}' does not run a step the switchover needs: {refusal}")]
    OperationRefused {
        member: String,
        refusal: command::OperationRefusal,
        /// The target whose earlier fence had been lifted by then: the one
        /// change such a refusal leaves behind.
        lifted_from: Option<String>,
    },

    #[error("'{target}' is '{state}', not a streaming secondary")]
    TargetNotSecondary { target: String, state: String },

    #[error("'{target}' has candidate priority 0, so the monitor never promotes it")]
    TargetNotCandidate { target: String },

    #[error(
        "'{target}' is not in the synchronous replication quorum, so the primary does not wait \
         for it before acknowledging a commit"
    )]
    TargetNotInQuorum { target: String },

    #[error(
        "primary '{primary}' last reported {reported}, not primary: it may have acknowledged \
         writes without a synchronous standby, which a promotion would lose"
    )]
    PrimaryNotSynchronousState { primary: String, reported: String },

    #[error("the failover monitor's health check of '{node}' is failing (health {health})")]
    Unhealthy { node: String, health: i32 },

    #[error("'{node}' last reported to the failover monitor {seconds}s ago")]
    StaleReport { node: String, seconds: i64 },

    #[error(
        "primary '{primary}' is not replicating synchronously (it reports '{replication}'), so \
         a standby may lack writes it acknowledged"
    )]
    PrimaryNotSynchronous {
        primary: String,
        replication: String,
    },

    #[error("the failover monitor has no WAL position for '{node}'")]
    NoWalPosition { node: String },

    #[error(
        "'{target}' at {target_lsn} has not reached primary '{primary}' at {primary_lsn} \
         ({lag_bytes} bytes behind, at most {max} allowed)",
        target_lsn = format_lsn(*target_lsn),
        primary_lsn = format_lsn(*primary_lsn)
    )]
    TargetBehind {
        target: String,
        primary: String,
        target_lsn: u64,
        primary_lsn: u64,
        lag_bytes: u64,
        max: u64,
    },
}

/// The two monitor rows a switchover acts on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SwitchoverPair<'a> {
    pub primary: &'a MonitorNode,
    pub target: &'a MonitorNode,
}

/// Whether the monitor's view allows promoting the node `is_target` picks
/// (`target_label` names it in a refusal)
/// without losing an acknowledged write:
///
/// - every node is settled (its reported state is its goal);
/// - exactly one node is a settled `primary` (not `wait_primary`, which
///   replicates asynchronously), passes the health check and reports
///   recently;
/// - [`promotion_is_safe`] holds for that primary and the target.
pub fn preflight<'a>(
    nodes: &'a [MonitorNode],
    target_label: &str,
    is_target: impl Fn(&str) -> bool,
) -> Result<SwitchoverPair<'a>, SwitchoverRefusal> {
    let target = nodes
        .iter()
        .find(|n| is_target(&n.nodename))
        .ok_or_else(|| SwitchoverRefusal::TargetNotListed {
            target: target_label.to_string(),
        })?;
    if let Some(moving) = nodes.iter().find(|n| n.reported_state != n.goal_state) {
        return Err(SwitchoverRefusal::InTransition {
            node: moving.nodename.clone(),
            reported: moving.reported_state.clone(),
            goal: moving.goal_state.clone(),
        });
    }
    let primaries: Vec<&MonitorNode> = nodes
        .iter()
        .filter(|n| n.state() == PgAutoFailoverState::Primary)
        .collect();
    let primary = match primaries.as_slice() {
        [only] => *only,
        _ => {
            let writable: Vec<String> = nodes
                .iter()
                .filter(|n| WRITABLE_STATES.contains(&n.reported_state.as_str()))
                .map(|n| format!("'{}' as '{}'", n.nodename, n.reported_state))
                .collect();
            return Err(SwitchoverRefusal::NoSettledPrimary {
                found: if writable.is_empty() {
                    "no writable node".to_string()
                } else {
                    writable.join(", ")
                },
            });
        }
    };
    if primary.health != 1 {
        return Err(SwitchoverRefusal::Unhealthy {
            node: primary.nodename.clone(),
            health: primary.health,
        });
    }
    if !keeper_reported_recently(primary.seconds_since_report) {
        return Err(SwitchoverRefusal::StaleReport {
            node: primary.nodename.clone(),
            seconds: primary.seconds_since_report,
        });
    }
    // A switchover that stops part way lifts its fence only if the cluster
    // is back as it is now and [`primary_may_resume_writes`] holds: start
    // only from a cluster where it does.
    if let Some(other) = nodes.iter().find(|n| {
        n.nodename != primary.nodename
            && !matches!(
                n.goal(),
                PgAutoFailoverState::Secondary | PgAutoFailoverState::Catchingup
            )
    }) {
        return Err(SwitchoverRefusal::UnrestorableMember {
            node: other.nodename.clone(),
            state: other.goal_state.clone(),
        });
    }
    promotion_is_safe(primary, target, MAX_PREFLIGHT_LAG_BYTES)?;
    Ok(SwitchoverPair { primary, target })
}

/// What a promotion check reads about one member, from the failover
/// monitor's rows ([`MonitorNode`], the switchover's view) or the cluster
/// health report ([`crate::services::ClusterMemberHealth`], the automatic
/// failover's view), so both decide with the one [`promotion_is_safe`].
pub trait PromotionMember {
    fn nodename(&self) -> &str;
    fn reported_state(&self) -> &str;
    fn goal_state(&self) -> &str;
    /// The monitor's health check: 1 passing, 0 failing, -1 not run yet.
    fn health(&self) -> i32;
    fn seconds_since_report(&self) -> i64;
    fn candidate_priority(&self) -> i32;
    fn replication_quorum(&self) -> bool;
    /// The last WAL position the node reported, as a byte position.
    fn reported_lsn(&self) -> Option<u64>;
    /// On a primary, the replication state the monitor reports for it
    /// (`sync`, `quorum`, `async`, `potential`, empty without a standby);
    /// `None` where the view does not carry it.
    fn replication_state(&self) -> Option<&str>;
}

impl PromotionMember for MonitorNode {
    fn nodename(&self) -> &str {
        &self.nodename
    }
    fn reported_state(&self) -> &str {
        &self.reported_state
    }
    fn goal_state(&self) -> &str {
        &self.goal_state
    }
    fn health(&self) -> i32 {
        self.health
    }
    fn seconds_since_report(&self) -> i64 {
        self.seconds_since_report
    }
    fn candidate_priority(&self) -> i32 {
        self.candidate_priority
    }
    fn replication_quorum(&self) -> bool {
        self.replication_quorum
    }
    fn reported_lsn(&self) -> Option<u64> {
        self.reported_lsn
    }
    fn replication_state(&self) -> Option<&str> {
        Some(&self.replication_state)
    }
}

impl PromotionMember for crate::services::ClusterMemberHealth {
    fn nodename(&self) -> &str {
        &self.nodename
    }
    fn reported_state(&self) -> &str {
        &self.reported_state
    }
    fn goal_state(&self) -> &str {
        &self.goal_state
    }
    fn health(&self) -> i32 {
        self.health
    }
    fn seconds_since_report(&self) -> i64 {
        self.seconds_since_report
    }
    fn candidate_priority(&self) -> i32 {
        self.candidate_priority
    }
    fn replication_quorum(&self) -> bool {
        self.replication_quorum
    }
    fn reported_lsn(&self) -> Option<u64> {
        self.reported_lsn.and_then(|lsn| u64::try_from(lsn).ok())
    }
    /// The health report reads the monitor's node rows without
    /// `reportedrepstate`; `reported_state` being `primary` stands for it.
    fn replication_state(&self) -> Option<&str> {
        None
    }
}

/// Whether `primary` is in a state from which a promotion keeps every
/// write it acknowledged, whoever its standby: it last reported (and is
/// meant to stay) `primary`, the only state in which pg_auto_failover waits
/// for a synchronous standby before acknowledging a commit (`wait_primary`
/// and `single` acknowledge without one); it reports synchronous
/// replication where the view carries it; and the monitor has its WAL
/// position. Says nothing about whether `primary` passes its health check,
/// which only a planned switchover requires.
pub fn primary_allows_promotion(primary: &impl PromotionMember) -> Result<u64, SwitchoverRefusal> {
    if primary.reported_state() != "primary" || primary.goal_state() != "primary" {
        return Err(SwitchoverRefusal::PrimaryNotSynchronousState {
            primary: primary.nodename().to_string(),
            reported: primary.reported_state().to_string(),
        });
    }
    if let Some(replication) = primary.replication_state() {
        if !matches!(replication, "sync" | "quorum") {
            return Err(SwitchoverRefusal::PrimaryNotSynchronous {
                primary: primary.nodename().to_string(),
                replication: if replication.is_empty() {
                    "no standby".to_string()
                } else {
                    replication.to_string()
                },
            });
        }
    }
    primary
        .reported_lsn()
        .ok_or_else(|| SwitchoverRefusal::NoWalPosition {
            node: primary.nodename().to_string(),
        })
}

/// Whether promoting `target` over `primary` keeps every write `primary`
/// acknowledged. Every promotion Temps asks the monitor for passes it: a
/// planned switchover ([`preflight`], with `max_lag_bytes` of
/// [`MAX_PREFLIGHT_LAG_BYTES`], because it then fences the primary and
/// waits for the target to flush its last write) and the automatic failover
/// away from a primary that takes no writes (with 0: the target must have
/// reached the primary's last reported position).
///
/// - [`primary_allows_promotion`] holds;
/// - `target` passes its health check, reported within
///   the last 30 s (the cluster health view's bound), is a settled `secondary` in the replication
///   quorum, and the monitor may promote it (candidate priority above 0);
/// - `target` trails `primary` by at most `max_lag_bytes` of the WAL
///   positions both last reported.
pub fn promotion_is_safe(
    primary: &impl PromotionMember,
    target: &impl PromotionMember,
    max_lag_bytes: u64,
) -> Result<(), SwitchoverRefusal> {
    let primary_lsn = primary_allows_promotion(primary)?;
    let target_lsn = target_allows_promotion(target)?;
    let lag_bytes = primary_lsn.saturating_sub(target_lsn);
    if lag_bytes > max_lag_bytes {
        return Err(SwitchoverRefusal::TargetBehind {
            target: target.nodename().to_string(),
            primary: primary.nodename().to_string(),
            target_lsn,
            primary_lsn,
            lag_bytes,
            max: max_lag_bytes,
        });
    }
    Ok(())
}

/// Whether `target` may be promoted, whatever the primary: it passes its
/// health check, reported within the last 30 s (the cluster health view's
/// bound), is a settled `secondary` in the replication quorum, the monitor
/// may promote it (candidate priority above 0), and the monitor has its WAL
/// position, which it returns. Part of [`promotion_is_safe`], and checked
/// again on its own after a switchover's fence, when the primary may no
/// longer replicate synchronously.
pub fn target_allows_promotion(target: &impl PromotionMember) -> Result<u64, SwitchoverRefusal> {
    let name = || target.nodename().to_string();
    if target.health() != 1 {
        return Err(SwitchoverRefusal::Unhealthy {
            node: name(),
            health: target.health(),
        });
    }
    if !keeper_reported_recently(target.seconds_since_report()) {
        return Err(SwitchoverRefusal::StaleReport {
            node: name(),
            seconds: target.seconds_since_report(),
        });
    }
    if target.reported_state() != "secondary" || target.goal_state() != "secondary" {
        return Err(SwitchoverRefusal::TargetNotSecondary {
            target: name(),
            state: target.reported_state().to_string(),
        });
    }
    if target.candidate_priority() <= 0 {
        return Err(SwitchoverRefusal::TargetNotCandidate { target: name() });
    }
    if !target.replication_quorum() {
        return Err(SwitchoverRefusal::TargetNotInQuorum { target: name() });
    }
    target
        .reported_lsn()
        .ok_or_else(|| SwitchoverRefusal::NoWalPosition { node: name() })
}

/// Nodes the monitor is demoting (goal `draining`, `demote_timeout` or
/// `demoted`) that still report a state in which PostgreSQL takes writes.
///
/// pg_auto_failover expects such a node's keeper to stop PostgreSQL; a keeper
/// that cannot reach the goal (2.2 has no `wait_primary` → `demote_timeout`
/// transition) leaves it writable while the monitor promotes another node,
/// and every write it acknowledges then is lost. The monitor has already
/// decided this node must stop taking writes, so making it read-only never
/// contradicts it.
pub fn stuck_demotions(nodes: &[MonitorNode]) -> Vec<&MonitorNode> {
    nodes
        .iter()
        .filter(|n| {
            matches!(
                n.goal(),
                PgAutoFailoverState::Draining
                    | PgAutoFailoverState::DemoteTimeout
                    | PgAutoFailoverState::Demoted
            ) && WRITABLE_STATES.contains(&n.reported_state.as_str())
        })
        .collect()
}

/// Whether `node` is settled in a writable state (`single`, `primary`,
/// `wait_primary`): pg_auto_failover then expects it to take writes.
pub fn settled_writable(node: &MonitorNode) -> bool {
    node.reported_state == node.goal_state && node.state().is_primary()
}

/// Whether the monitor's `nodes` confirm that `primary`, which Temps fenced,
/// may take writes again: it is the settled writable primary, and no other
/// member is being promoted in its place ([`not_being_promoted`]). The one
/// rule for lifting a fence a switchover set: anything else, or a monitor
/// that cannot be read, keeps the fence, because a fence lifted under a
/// promotion that goes ahead lets the old primary acknowledge writes the new
/// one never gets.
///
/// Another member still being demoted (goal `draining`, `demoted` or
/// `demote_timeout`) does not keep it fenced (F-ha-23): after a failover the
/// old primary keeps that goal for as long as its keeper does not answer,
/// which a hung or dead keeper never does. The monitor's primary is where
/// the cluster's writes go either way; what protects them from the old
/// primary is the write guard fencing the old primary, not keeping the new
/// one fenced.
pub fn primary_may_resume_writes(nodes: &[MonitorNode], primary: &str) -> bool {
    nodes
        .iter()
        .any(|n| n.nodename == primary && settled_writable(n))
        && nodes
            .iter()
            .filter(|n| n.nodename != primary)
            .all(not_being_promoted)
}

/// Whether the monitor's goal for `node` keeps it from being promoted: a
/// standby (`secondary`, `catchingup`), a member being demoted (`draining`,
/// `demoted`, `demote_timeout`), or one being dropped. Any other goal
/// (`prepare_promotion`, `stop_replication`, `wait_primary`, `report_lsn`,
/// maintenance, a state Temps does not know) may end with it promoted.
fn not_being_promoted(node: &MonitorNode) -> bool {
    matches!(
        node.goal(),
        PgAutoFailoverState::Secondary
            | PgAutoFailoverState::Catchingup
            | PgAutoFailoverState::Draining
            | PgAutoFailoverState::Demoted
            | PgAutoFailoverState::DemoteTimeout
            | PgAutoFailoverState::DropNode
    )
}

/// Where a promotion stands, from the monitor's view of the old primary and
/// the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromotionProgress {
    /// The target is settled writable and passes the monitor's health
    /// check: the switchover is done.
    Promoted,
    /// The monitor gave the old primary back its writable goal and nothing
    /// is being promoted ([`primary_may_resume_writes`]): the promotion was
    /// undone.
    Abandoned,
    /// Still moving.
    InProgress,
}

/// Judge a promotion's progress from the monitor's rows.
pub fn promotion_progress(
    nodes: &[MonitorNode],
    old_primary: &str,
    target: &str,
) -> PromotionProgress {
    let find = |name: &str| nodes.iter().find(|n| n.nodename == name);
    if find(target).is_some_and(|n| {
        settled_writable(n) && n.health == 1 && keeper_reported_recently(n.seconds_since_report)
    }) {
        return PromotionProgress::Promoted;
    }
    if primary_may_resume_writes(nodes, old_primary) {
        return PromotionProgress::Abandoned;
    }
    PromotionProgress::InProgress
}

/// Ask the monitor `client` is connected to to promote `nodename` in
/// `formation`: what `pg_autoctl perform promotion` asks, without waiting for
/// the promotion to finish. The monitor refuses a member that is not a
/// stable standby, or a group in the middle of a transition. `Ok(false)` when
/// it had nothing to do (the member is already the primary). The one place
/// Temps calls `perform_promotion`: the planned switchover
/// ([`perform_promotion_on_monitor`]) and the automatic failover away from
/// an unwritable primary (on the connection it re-read the monitor with).
pub async fn request_promotion(
    client: &tokio_postgres::Client,
    formation: &str,
    nodename: &str,
) -> Result<bool, tokio_postgres::Error> {
    let row = client
        .query_one(
            "SELECT pgautofailover.perform_promotion($1::text, $2::text)",
            &[&formation, &nodename],
        )
        .await?;
    row.try_get(0)
}

/// How many times [`perform_promotion_on_monitor`] retries a call the monitor
/// aborted with a deadlock or serialization failure. pg_auto_failover 2.2's
/// monitor deadlocks between concurrent node reports under load (F-ha-21);
/// the call is idempotent until it commits, so a retry is safe.
const PROMOTION_CALL_ATTEMPTS: u32 = 3;

/// Call `pgautofailover.perform_promotion(formation, nodename)` on the
/// monitor at `conn_str` (the `autoctl_node` login every keeper uses), with
/// a [`command::MONITOR_STATEMENT_TIMEOUT`] statement timeout. `Ok(true)`
/// when the monitor started a promotion. Unlike `pg_autoctl perform
/// promotion`, it does not wait for the promotion to finish (that waited up
/// to 60 s and left the API hanging): the caller follows it on the monitor.
///
/// A failure says what it may have done: no connection, or the statement
/// timeout not set, is [`CommandError::NotStarted`]; an error the monitor
/// answered (the call rolled back) is [`CommandError::Refused`]; a
/// connection lost while the call ran is [`CommandError::OutcomeUnknown`].
pub async fn perform_promotion_on_monitor(
    conn_str: &str,
    formation: &str,
    nodename: &str,
) -> Result<bool, CommandError> {
    let command = || format!("pgautofailover.perform_promotion('{formation}', '{nodename}')");
    let mut attempt = 0;
    loop {
        attempt += 1;
        let client = temps_providers_postgres::query::connect_with_self_signed_tls(conn_str)
            .await
            .map_err(|e| CommandError::NotStarted {
                command: command(),
                reason: format!("could not connect to the failover monitor: {e}"),
            })?;
        client
            .batch_execute(&format!(
                "SET statement_timeout = '{}s'",
                command::MONITOR_STATEMENT_TIMEOUT.as_secs()
            ))
            .await
            .map_err(|e| CommandError::NotStarted {
                command: command(),
                reason: format!("could not set its statement timeout: {e}"),
            })?;
        let error = match request_promotion(&client, formation, nodename).await {
            Ok(started) => return Ok(started),
            Err(error) => error,
        };
        let Some(db) = error.as_db_error() else {
            // No answer from the monitor: the call may have committed.
            return Err(CommandError::OutcomeUnknown {
                command: command(),
                reason: error.to_string(),
            });
        };
        let code = db.code();
        if attempt < PROMOTION_CALL_ATTEMPTS
            && (*code == tokio_postgres::error::SqlState::T_R_DEADLOCK_DETECTED
                || *code == tokio_postgres::error::SqlState::T_R_SERIALIZATION_FAILURE)
        {
            tracing::warn!(formation, nodename, attempt, reason = %db.message(), "The failover monitor aborted perform_promotion; retrying");
            tokio::time::sleep(std::time::Duration::from_millis(200 * u64::from(attempt))).await;
            continue;
        }
        return Err(CommandError::Refused {
            command: command(),
            reason: db.message().to_string(),
        });
    }
}

/// Parse a PostgreSQL `pg_lsn` (`16/B374D848`) into its byte position.
pub fn parse_lsn(text: &str) -> Option<u64> {
    let (high, low) = text.trim().split_once('/')?;
    let high = u32::from_str_radix(high, 16).ok()?;
    let low = u32::from_str_radix(low, 16).ok()?;
    Some((u64::from(high) << 32) | u64::from(low))
}

/// Format a byte position as PostgreSQL 18 writes a `pg_lsn` (`3/0A000060`;
/// older releases omit the zero padding, and both parse).
pub fn format_lsn(position: u64) -> String {
    format!("{:X}/{:08X}", position >> 32, position & 0xFFFF_FFFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: i64, name: &str, reported: &str, goal: &str) -> MonitorNode {
        MonitorNode {
            nodeid: id,
            nodename: name.to_string(),
            nodehost: format!("{name}.example.internal"),
            nodeport: 6000 + id as i32,
            reported_state: reported.to_string(),
            goal_state: goal.to_string(),
            health: 1,
            formation: "default".to_string(),
            candidate_priority: 50,
            replication_quorum: true,
            replication_state: String::new(),
            reported_lsn: Some(0x2000_0000),
            seconds_since_report: 1,
        }
    }

    /// A protected two-node cluster: `pg-1` primary in sync, `pg-2` standby.
    fn protected() -> Vec<MonitorNode> {
        let mut primary = node(1, "pg-1", "primary", "primary");
        primary.replication_state = "sync".to_string();
        let standby = node(2, "pg-2", "secondary", "secondary");
        vec![primary, standby]
    }

    fn is(name: &'static str) -> impl Fn(&str) -> bool {
        move |n: &str| n == name
    }

    #[test]
    fn a_protected_cluster_may_switch_over_to_its_standby() {
        let nodes = protected();
        let pair = preflight(&nodes, "pg-2", is("pg-2")).expect("protected");
        assert_eq!(pair.primary.nodename, "pg-1");
        assert_eq!(pair.target.nodename, "pg-2");
    }

    /// The check an automatic failover shares: it does not require the
    /// primary to pass its health check (that is why the failover runs), but
    /// it still requires synchronous replication and a caught-up standby.
    #[test]
    fn promotion_is_safe_ignores_the_primary_health_but_not_its_replication() {
        let mut nodes = protected();
        nodes[0].health = 0;
        nodes[0].seconds_since_report = 120;
        assert_eq!(
            promotion_is_safe(&nodes[0], &nodes[1], MAX_PREFLIGHT_LAG_BYTES),
            Ok(())
        );
        assert!(matches!(
            preflight(&nodes, "pg-2", is("pg-2")),
            Err(SwitchoverRefusal::Unhealthy { node, .. }) if node == "pg-1"
        ));

        nodes[0].replication_state = "async".to_string();
        assert!(matches!(
            promotion_is_safe(&nodes[0], &nodes[1], MAX_PREFLIGHT_LAG_BYTES),
            Err(SwitchoverRefusal::PrimaryNotSynchronous { .. })
        ));

        let mut nodes = protected();
        nodes[0].reported_lsn = Some(0x2000_0000 + MAX_PREFLIGHT_LAG_BYTES + 1);
        assert!(matches!(
            promotion_is_safe(&nodes[0], &nodes[1], MAX_PREFLIGHT_LAG_BYTES),
            Err(SwitchoverRefusal::TargetBehind { .. })
        ));
        nodes[0].reported_lsn = None;
        assert!(matches!(
            promotion_is_safe(&nodes[0], &nodes[1], MAX_PREFLIGHT_LAG_BYTES),
            Err(SwitchoverRefusal::NoWalPosition { node }) if node == "pg-1"
        ));
    }

    #[test]
    fn a_member_the_monitor_does_not_list_is_refused() {
        let nodes = protected();
        assert!(matches!(
            preflight(&nodes, "pg-9", is("pg-9")),
            Err(SwitchoverRefusal::TargetNotListed { .. })
        ));
    }

    /// F-ha-21: the primary had been moved to `wait_primary` (no synchronous
    /// standby). Promoting then can lose what it acknowledged asynchronously.
    #[test]
    fn a_primary_in_wait_primary_is_refused() {
        let mut nodes = protected();
        nodes[0].reported_state = "wait_primary".to_string();
        nodes[0].goal_state = "wait_primary".to_string();
        let refusal = preflight(&nodes, "pg-2", is("pg-2")).expect_err("async primary");
        assert!(
            matches!(&refusal, SwitchoverRefusal::NoSettledPrimary { found } if found.contains("'pg-1' as 'wait_primary'")),
            "{refusal}"
        );
    }

    #[test]
    fn a_primary_moving_to_wait_primary_is_refused_as_in_transition() {
        let mut nodes = protected();
        nodes[0].goal_state = "wait_primary".to_string();
        assert_eq!(
            preflight(&nodes, "pg-2", is("pg-2")),
            Err(SwitchoverRefusal::InTransition {
                node: "pg-1".to_string(),
                reported: "primary".to_string(),
                goal: "wait_primary".to_string(),
            })
        );
    }

    #[test]
    fn a_primary_without_synchronous_replication_is_refused() {
        for (reported, shown) in [
            ("async", "async"),
            ("potential", "potential"),
            ("", "no standby"),
        ] {
            let mut nodes = protected();
            nodes[0].replication_state = reported.to_string();
            assert_eq!(
                preflight(&nodes, "pg-2", is("pg-2")),
                Err(SwitchoverRefusal::PrimaryNotSynchronous {
                    primary: "pg-1".to_string(),
                    replication: shown.to_string(),
                }),
                "{reported}"
            );
        }
        let mut nodes = protected();
        nodes[0].replication_state = "quorum".to_string();
        assert!(
            preflight(&nodes, "pg-2", is("pg-2")).is_ok(),
            "quorum is synchronous"
        );
    }

    #[test]
    fn an_unhealthy_or_silent_target_or_primary_is_refused() {
        for index in [0, 1] {
            for health in [0, -1] {
                let mut nodes = protected();
                nodes[index].health = health;
                assert!(
                    matches!(
                        preflight(&nodes, "pg-2", is("pg-2")),
                        Err(SwitchoverRefusal::Unhealthy { health: h, .. }) if h == health
                    ),
                    "node {index} health {health}"
                );
            }
            let mut nodes = protected();
            nodes[index].seconds_since_report =
                crate::services::cluster_state::STALE_MONITOR_REPORT_SECS;
            assert!(matches!(
                preflight(&nodes, "pg-2", is("pg-2")),
                Err(SwitchoverRefusal::StaleReport { .. })
            ));
        }
    }

    #[test]
    fn a_target_that_is_not_a_promotable_secondary_is_refused() {
        let mut nodes = protected();
        nodes[1].reported_state = "catchingup".to_string();
        nodes[1].goal_state = "catchingup".to_string();
        assert!(matches!(
            preflight(&nodes, "pg-2", is("pg-2")),
            Err(SwitchoverRefusal::TargetNotSecondary { .. })
        ));

        let mut nodes = protected();
        nodes[1].candidate_priority = 0;
        assert!(matches!(
            preflight(&nodes, "pg-2", is("pg-2")),
            Err(SwitchoverRefusal::TargetNotCandidate { .. })
        ));

        // The primary itself is not a target.
        let nodes = protected();
        assert!(matches!(
            preflight(&nodes, "pg-1", is("pg-1")),
            Err(SwitchoverRefusal::TargetNotSecondary { .. })
        ));
    }

    #[test]
    fn a_target_that_trails_by_more_than_a_segment_is_refused() {
        let mut nodes = protected();
        nodes[0].reported_lsn = Some(0x2000_0000 + MAX_PREFLIGHT_LAG_BYTES);
        assert!(
            preflight(&nodes, "pg-2", is("pg-2")).is_ok(),
            "exactly the bound"
        );
        nodes[0].reported_lsn = Some(0x2000_0000 + MAX_PREFLIGHT_LAG_BYTES + 1);
        assert_eq!(
            preflight(&nodes, "pg-2", is("pg-2")),
            Err(SwitchoverRefusal::TargetBehind {
                target: "pg-2".to_string(),
                primary: "pg-1".to_string(),
                target_lsn: 0x2000_0000,
                primary_lsn: 0x2000_0000 + MAX_PREFLIGHT_LAG_BYTES + 1,
                lag_bytes: MAX_PREFLIGHT_LAG_BYTES + 1,
                max: MAX_PREFLIGHT_LAG_BYTES,
            })
        );
        nodes[1].reported_lsn = None;
        assert!(matches!(
            preflight(&nodes, "pg-2", is("pg-2")),
            Err(SwitchoverRefusal::NoWalPosition { .. })
        ));
    }

    #[test]
    fn a_third_node_moving_blocks_the_switchover() {
        let mut nodes = protected();
        nodes.push(node(3, "pg-3", "catchingup", "secondary"));
        assert!(matches!(
            preflight(&nodes, "pg-2", is("pg-2")),
            Err(SwitchoverRefusal::InTransition { node, .. }) if node == "pg-3"
        ));
    }

    /// The exact F-ha-21 state: the monitor assigned `demote_timeout` to a
    /// primary still reporting `wait_primary`.
    #[test]
    fn a_wait_primary_assigned_demote_timeout_is_stuck() {
        let nodes = vec![
            node(3, "old", "wait_primary", "demote_timeout"),
            node(2, "new", "stop_replication", "stop_replication"),
        ];
        let stuck: Vec<&str> = stuck_demotions(&nodes)
            .into_iter()
            .map(|n| n.nodename.as_str())
            .collect();
        assert_eq!(stuck, ["old"]);
    }

    #[test]
    fn only_writable_nodes_the_monitor_is_demoting_are_stuck() {
        for (reported, goal, stuck) in [
            ("primary", "draining", true),
            ("wait_primary", "demoted", true),
            ("single", "demote_timeout", true),
            ("apply_settings", "draining", true),
            ("join_primary", "demoted", true),
            // Already stopped or stopping: the keeper reached the goal.
            ("draining", "demoted", false),
            ("demoted", "demoted", false),
            ("demote_timeout", "demote_timeout", false),
            // Not being demoted.
            ("primary", "primary", false),
            ("wait_primary", "primary", false),
            ("secondary", "prepare_promotion", false),
            ("secondary", "catchingup", false),
        ] {
            let nodes = vec![node(1, "n", reported, goal)];
            assert_eq!(
                !stuck_demotions(&nodes).is_empty(),
                stuck,
                "{reported} -> {goal}"
            );
        }
    }

    #[test]
    fn promotion_progress_follows_the_target_and_the_old_primary() {
        let mut nodes = vec![
            node(1, "old", "primary", "draining"),
            node(2, "new", "secondary", "prepare_promotion"),
        ];
        assert_eq!(
            promotion_progress(&nodes, "old", "new"),
            PromotionProgress::InProgress
        );
        nodes[1].reported_state = "wait_primary".to_string();
        nodes[1].goal_state = "wait_primary".to_string();
        assert_eq!(
            promotion_progress(&nodes, "old", "new"),
            PromotionProgress::Promoted
        );

        let undone = vec![
            node(1, "old", "primary", "primary"),
            node(2, "new", "secondary", "secondary"),
        ];
        assert_eq!(
            promotion_progress(&undone, "old", "new"),
            PromotionProgress::Abandoned
        );
        // Before the monitor processed the call, the old primary is still
        // settled but the target already has its promotion goal.
        let starting = vec![
            node(1, "old", "primary", "primary"),
            node(2, "new", "secondary", "prepare_promotion"),
        ];
        assert_eq!(
            promotion_progress(&starting, "old", "new"),
            PromotionProgress::InProgress
        );
    }

    /// A target the monitor shows settled writable but failing its health
    /// check is not yet a primary the operator can be told about: the
    /// switchover stays in progress until it passes.
    /// A third member in `maintenance` would keep the primary read-only if
    /// the switchover stopped part way (the lift rule wants every other
    /// member a standby), so the switchover does not start; once it is a
    /// standby again, it may.
    #[test]
    fn a_formation_a_rollback_could_not_restore_is_refused_before_the_fence() {
        let mut nodes = protected();
        nodes.push(node(3, "pg-3", "maintenance", "maintenance"));
        assert!(
            matches!(
                preflight(&nodes, "pg-2", is("pg-2")),
                Err(SwitchoverRefusal::UnrestorableMember { node, state })
                    if node == "pg-3" && state == "maintenance"
            ),
            "{:?}",
            preflight(&nodes, "pg-2", is("pg-2")).err()
        );
        nodes[2].reported_state = "secondary".to_string();
        nodes[2].goal_state = "secondary".to_string();
        assert!(preflight(&nodes, "pg-2", is("pg-2")).is_ok());
    }

    #[test]
    fn an_unhealthy_writable_target_is_not_reported_promoted() {
        let mut nodes = vec![
            node(1, "old", "demoted", "catchingup"),
            node(2, "new", "wait_primary", "wait_primary"),
        ];
        nodes[1].health = 0;
        assert_eq!(
            promotion_progress(&nodes, "old", "new"),
            PromotionProgress::InProgress
        );
        nodes[1].health = 1;
        // A keeper that stopped reporting: its row no longer describes it.
        nodes[1].seconds_since_report = crate::services::cluster_state::STALE_MONITOR_REPORT_SECS;
        assert_eq!(
            promotion_progress(&nodes, "old", "new"),
            PromotionProgress::InProgress
        );
        nodes[1].seconds_since_report = 0;
        assert_eq!(
            promotion_progress(&nodes, "old", "new"),
            PromotionProgress::Promoted
        );
    }

    /// F-ha-23: after a failover, an old primary whose keeper hung keeps its
    /// demotion goal forever (it reports `primary`, its goal `demoted` or
    /// `demote_timeout`). That must not keep the new primary's fence: the
    /// monitor's primary takes the cluster's writes either way. A member the
    /// monitor may still promote does keep it.
    #[test]
    fn a_hung_old_primary_does_not_keep_the_new_primarys_fence() {
        for goal in ["demoted", "demote_timeout", "draining"] {
            let mut old = node(1, "old", "primary", goal);
            old.health = 0;
            old.seconds_since_report = 800;
            let nodes = vec![old, node(2, "new", "wait_primary", "wait_primary")];
            assert!(primary_may_resume_writes(&nodes, "new"), "{goal}");
            // Never the old one: it is not settled writable.
            assert!(!primary_may_resume_writes(&nodes, "old"), "{goal}");
        }
        // Every goal that could end with the other member promoted, or that
        // Temps does not know, keeps the fence: only `secondary`,
        // `catchingup`, the demotion goals and `dropped` let it be lifted,
        // and none of those leads to a promotion without first streaming
        // from the new primary.
        for goal in [
            "prepare_promotion",
            "stop_replication",
            "wait_primary",
            "primary",
            "single",
            "report_lsn",
            "fast_forward",
            "join_primary",
            "join_secondary",
            "wait_standby",
            "apply_settings",
            "init",
            "maintenance",
            "prepare_maintenance",
            "wait_maintenance",
            "a_state_temps_does_not_know",
        ] {
            let nodes = vec![
                node(1, "other", "secondary", goal),
                node(2, "new", "primary", "primary"),
            ];
            assert!(!primary_may_resume_writes(&nodes, "new"), "{goal}");
            // A hung old primary alongside does not change that.
            let mut old = node(3, "old", "primary", "demote_timeout");
            old.health = 0;
            let nodes = vec![
                old,
                node(1, "other", "secondary", goal),
                node(2, "new", "wait_primary", "wait_primary"),
            ];
            assert!(!primary_may_resume_writes(&nodes, "new"), "{goal}");
        }
    }

    #[test]
    fn lsns_round_trip_through_their_text_form() {
        assert_eq!(parse_lsn("0/3000148"), Some(0x0300_0148));
        assert_eq!(parse_lsn("16/B374D848"), Some((0x16 << 32) | 0xB374_D848));
        assert_eq!(parse_lsn("0/03000148"), Some(0x0300_0148));
        assert_eq!(format_lsn(0x0300_0148), "0/03000148");
        assert_eq!(parse_lsn(&format_lsn(u64::MAX)), Some(u64::MAX));
        for bad in ["", "12", "x/1", "1/", "/1", "1/2/3"] {
            assert_eq!(parse_lsn(bad), None, "{bad:?}");
        }
    }
}
