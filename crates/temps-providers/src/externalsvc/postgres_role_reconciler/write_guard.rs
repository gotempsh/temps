// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The role reconciler's write guard (F-ha-21), run on every tick after the
//! monitor read:
//!
//! - **Fence** every member the monitor is demoting that still reports a
//!   writable state ([`stuck_demotions`]), whoever started the failover. Its
//!   keeper should have stopped PostgreSQL; one that cannot (pg_auto_failover
//!   2.2 has no `wait_primary` → `demote_timeout` transition) keeps taking
//!   writes, directly or through `POSTGRES_URL`'s member fallback, until the
//!   monitor promotes another node and those writes are lost. Read-only, it
//!   takes none, and libpq's `target_session_attrs=read-write` skips it.
//! - **Lift** a fence left on the member pg_auto_failover now runs as its
//!   settled, writable primary (it came back as `single`, or a switchover was
//!   cut short), checked once each time that member changes or a switchover
//!   of the cluster begins, never while one is running, and never in a way a
//!   switchover starting at the same moment could undo (see
//!   [`MemberFence::restore_if_fenced`]).

use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;

use tracing::{debug, info, warn};

use super::MonitorNode;
use crate::externalsvc::postgres_switchover::command::{CommandError, MemberScriptError};
use crate::externalsvc::postgres_switchover::fence::{FenceReport, RestoreOutcome};
use crate::externalsvc::postgres_switchover::{format_lsn, settled_writable, stuck_demotions};

/// How often a stuck member is fenced again, ending sessions opened since
/// (a client may override read-only mode in its own session).
pub const REFENCE_INTERVAL: Duration = Duration::from_secs(10);

/// How often a member stuck rejoining gets its data directory's ownership
/// repaired: [`rejoin_stuck`].
pub const REJOIN_REPAIR_INTERVAL: Duration = Duration::from_secs(30);

/// A member the monitor wants back as a standby (goal `catchingup`) that
/// has not got there: pg_auto_failover is rewinding or copying it, and
/// retries forever if its data directory holds an entry the postgres user
/// cannot remove (one a WAL-G run as root left, F-ha-21). Temps' wrappers
/// of `pg_rewind` and `pg_basebackup` then refuse before touching anything;
/// giving those entries back lets the next attempt through.
pub fn rejoin_stuck(node: &MonitorNode) -> bool {
    node.goal_state == "catchingup" && node.reported_state != "catchingup"
}

/// How long one guard command in a member may take. A member whose host
/// stops answering would otherwise hold the reconciler's tick for the
/// command client's own limit (minutes); past this it counts as a failed
/// attempt and is retried on the next tick.
pub const GUARD_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the guard trusts that it confirmed the primary writable. A
/// command that ran in the member after the guard stopped waiting for it
/// could still change it; past this the primary is checked again.
pub const CONFIRMATION_TTL: Duration = Duration::from_secs(60);

/// `command` within [`GUARD_COMMAND_TIMEOUT`]. Past it the command may
/// still run in the member: [`CommandError::OutcomeUnknown`].
async fn bounded<T>(
    what: &str,
    member: &str,
    command: impl std::future::Future<Output = Result<T, MemberScriptError>>,
) -> Result<T, MemberScriptError> {
    tokio::time::timeout(GUARD_COMMAND_TIMEOUT, command)
        .await
        .unwrap_or_else(|_| {
            Err(MemberScriptError::Command {
                what: what.to_string(),
                member: member.to_string(),
                source: CommandError::OutcomeUnknown {
                    command: "the guard command".to_string(),
                    reason: format!("no answer within {}s", GUARD_COMMAND_TIMEOUT.as_secs()),
                },
            })
        })
}

/// What the guard needs from the platform: scripts in a member's container
/// and the switchover registry.
#[async_trait::async_trait]
pub trait MemberFence: Send + Sync {
    /// Make the member the monitor calls `node.nodename` read-only and end
    /// its client sessions.
    async fn fence(
        &self,
        service_id: i32,
        node: &MonitorNode,
    ) -> Result<FenceReport, MemberScriptError>;

    /// Whether the failover monitor, read now, still shows the member it
    /// calls `nodename` being demoted while it reports a writable state
    /// ([`stuck_demotions`]): the guard's last check before it fences it, so
    /// a demotion the monitor abandoned since its rows were read does not
    /// fence the primary it kept.
    async fn still_demoting(
        &self,
        service_id: i32,
        nodename: &str,
    ) -> Result<bool, MemberScriptError>;

    /// Lift a fence on `node` if one is set and it is a primary, unless a
    /// switchover of `service_id` is running or began after `seen` was read:
    /// then `Ok(None)` and nothing is done, because that switchover owns the
    /// fence. The check and the restore must be atomic with a switchover's
    /// start, so a restore in flight can never lift a fence a switchover
    /// that began meanwhile set; the monitor, read again inside that, must
    /// confirm `node` may take writes; and the command must leave alone a
    /// fence issued after this restore, should it run late (its
    /// [`FenceToken`](crate::externalsvc::postgres_switchover::fence::FenceToken)).
    async fn restore_if_fenced(
        &self,
        service_id: i32,
        node: &MonitorNode,
        seen: SwitchoverEpoch,
    ) -> Result<Option<RestoreOutcome>, MemberScriptError>;

    /// Give back to the postgres user every entry of `node`'s data
    /// directory it does not own (as root); the number given back.
    async fn repair_rejoin(
        &self,
        service_id: i32,
        node: &MonitorNode,
    ) -> Result<u64, MemberScriptError>;

    /// The switchovers of `service_id`: whether one is running, and how many
    /// have begun.
    fn switchover_epoch(&self, service_id: i32) -> SwitchoverEpoch;

    /// The members still stuck (and fenced); every other is forgotten.
    fn still_fenced(&self, service_id: i32, nodenames: &[&str]);
}

/// The switchovers of one cluster, as the write guard sees them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwitchoverEpoch {
    /// A switchover is running: it owns the fence.
    pub active: bool,
    /// How many switchovers have begun (since the process started).
    pub begun: u64,
    /// The Temps process (a random id drawn when it starts), the one in
    /// every [`FenceToken`] it issues.
    pub process: u64,
}

/// What the guard remembers between ticks of one reconciler.
#[derive(Debug, Default)]
pub struct GuardMemory {
    /// When each stuck member was last fenced.
    fenced_at: HashMap<String, Instant>,
    /// The writable primary whose read-write mode was last confirmed, how
    /// many switchovers had begun then, and when: any switchover since, even
    /// one that began and failed between two ticks, may have left a fence it
    /// could not lift, so the primary is checked again, as it is once
    /// [`CONFIRMATION_TTL`] has passed.
    confirmed_writable: Option<(String, u64, Instant)>,
    /// When each member stuck rejoining last had its ownership repaired.
    repaired_at: HashMap<String, Instant>,
}

/// The write guard of one cluster's reconciler. [`Self::start_pass`] runs
/// a pass over the monitor's rows in its own task and returns at once, so
/// routing (the primary endpoint, role DNS) never waits on a member command,
/// however long a member's host takes to answer. One pass at a time: a
/// pass started while the previous one still runs is skipped, and the next
/// tick tries again with fresh rows. Dropping it aborts the pass in flight.
pub struct WriteGuard {
    fence: std::sync::Arc<dyn MemberFence>,
    memory: std::sync::Arc<std::sync::Mutex<GuardMemory>>,
    pass: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl WriteGuard {
    pub fn new(fence: std::sync::Arc<dyn MemberFence>) -> Self {
        Self {
            fence,
            memory: Default::default(),
            pass: std::sync::Mutex::new(None),
        }
    }

    /// The cluster's switchover state now: read it before the monitor.
    pub fn switchover_epoch(&self, service_id: i32) -> SwitchoverEpoch {
        self.fence.switchover_epoch(service_id)
    }

    /// Start a pass of [`guard_writes`] over `nodes` in its own task,
    /// unless the previous pass still runs. Whether one started.
    pub fn start_pass(
        &self,
        service_id: i32,
        nodes: Vec<MonitorNode>,
        epoch: SwitchoverEpoch,
    ) -> bool {
        let mut pass = self
            .pass
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pass.as_ref().is_some_and(|task| !task.is_finished()) {
            return false;
        }
        let (fence, memory) = (self.fence.clone(), self.memory.clone());
        *pass = Some(tokio::spawn(async move {
            guard_writes(fence.as_ref(), service_id, &nodes, &memory, epoch).await;
        }));
        true
    }
}

impl Drop for WriteGuard {
    fn drop(&mut self) {
        if let Some(task) = self
            .pass
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }
}

/// One pass of the guard over the monitor's `nodes`. `epoch` is the
/// cluster's switchover state read *before* `nodes` were: a switchover that
/// began after the monitor was read then changes it, and the restore,
/// which checks it again under the cluster's switchover lock, does nothing.
pub async fn guard_writes(
    fence: &dyn MemberFence,
    service_id: i32,
    nodes: &[MonitorNode],
    memory: &std::sync::Mutex<GuardMemory>,
    epoch: SwitchoverEpoch,
) {
    // F-ha-23: the fence of a member being demoted and the lift of a fence
    // left on the primary act on different members, and run side by side:
    // a demoted member whose host stopped answering holds each of its
    // commands for up to [`GUARD_COMMAND_TIMEOUT`], which must not hold back
    // the primary's writes.
    tokio::join!(
        fence_demoted_members(fence, service_id, nodes, memory),
        lift_primary_fence(fence, service_id, nodes, memory, epoch),
    );
}

/// The guard's fence of every member the monitor is demoting that still
/// takes writes, then the ownership repair of members stuck rejoining.
async fn fence_demoted_members(
    fence: &dyn MemberFence,
    service_id: i32,
    nodes: &[MonitorNode],
    memory: &std::sync::Mutex<GuardMemory>,
) {
    let lock = || {
        memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };

    // ---- fence what the monitor is demoting but still takes writes ----
    let stuck = stuck_demotions(nodes);
    let stuck_names: Vec<&str> = stuck.iter().map(|n| n.nodename.as_str()).collect();
    lock()
        .fenced_at
        .retain(|name, _| stuck_names.contains(&name.as_str()));
    for node in &stuck {
        let due = lock()
            .fenced_at
            .get(&node.nodename)
            .is_none_or(|at| at.elapsed() >= REFENCE_INTERVAL);
        if !due {
            continue;
        }
        // The rows may be seconds old: fence only a demotion the monitor,
        // read again now, still shows. A monitor that cannot be read leaves
        // the decision as it was: fencing is the safe side.
        match bounded(
            "the demotion check",
            &node.nodename,
            fence.still_demoting(service_id, &node.nodename),
        )
        .await
        {
            Ok(false) => {
                info!(
                    service_id,
                    member = %node.nodename,
                    "Did not fence a member: the failover monitor no longer demotes it"
                );
                continue;
            }
            Ok(true) => {}
            Err(error) => debug!(
                service_id,
                member = %node.nodename,
                %error,
                "Could not read the failover monitor again before fencing; fencing as decided"
            ),
        }
        // A fence, even one that fails part way, may leave this member
        // read-only: if the demotion is then abandoned and it settles as
        // the primary again, it must be checked again, not taken as
        // confirmed writable from before.
        lock().confirmed_writable = None;
        match bounded("the fence", &node.nodename, fence.fence(service_id, node)).await {
            Ok(FenceReport::Fenced {
                sessions_ended,
                lsn,
            }) => {
                lock()
                    .fenced_at
                    .insert(node.nodename.clone(), Instant::now());
                warn!(
                    service_id,
                    member = %node.nodename,
                    reported = %node.reported_state,
                    goal = %node.goal_state,
                    sessions_ended,
                    lsn = %format_lsn(lsn),
                    "Fenced a member the failover monitor is demoting but which still took writes: \
                     it is read-only so it acknowledges none the new primary would lose"
                );
            }
            Ok(FenceReport::InRecovery) => {
                lock()
                    .fenced_at
                    .insert(node.nodename.clone(), Instant::now());
            }
            // PostgreSQL stopped (the keeper demoting it after all) also
            // lands here: then nothing takes writes. Retried next tick.
            Err(error) => warn!(
                service_id,
                member = %node.nodename,
                %error,
                "Could not fence a member the failover monitor is demoting; retrying next tick"
            ),
        }
    }
    fence.still_fenced(service_id, &stuck_names);

    // ---- give a member stuck rejoining its data directory back ----
    //
    // After the fence: housekeeping never delays stopping writes.
    let rejoining: Vec<&MonitorNode> = nodes.iter().filter(|n| rejoin_stuck(n)).collect();
    lock()
        .repaired_at
        .retain(|name, _| rejoining.iter().any(|n| &n.nodename == name));
    for node in rejoining {
        let due = lock()
            .repaired_at
            .get(&node.nodename)
            .is_none_or(|at| at.elapsed() >= REJOIN_REPAIR_INTERVAL);
        if !due {
            continue;
        }
        lock()
            .repaired_at
            .insert(node.nodename.clone(), Instant::now());
        match bounded(
            "the data directory's ownership repair",
            &node.nodename,
            fence.repair_rejoin(service_id, node),
        )
        .await
        {
            Ok(0) => {}
            Ok(repaired) => warn!(
                service_id,
                member = %node.nodename,
                reported = %node.reported_state,
                repaired,
                "Gave back to the postgres user data-directory entries root owned on a member \
                 rejoining as a standby, so pg_auto_failover can rewind or copy it"
            ),
            Err(error) => warn!(
                service_id,
                member = %node.nodename,
                %error,
                "Could not repair the data directory of a member stuck rejoining; retrying"
            ),
        }
    }
}

/// The guard's lift of a fence left on the cluster's settled writable
/// primary.
async fn lift_primary_fence(
    fence: &dyn MemberFence,
    service_id: i32,
    nodes: &[MonitorNode],
    memory: &std::sync::Mutex<GuardMemory>,
    epoch: SwitchoverEpoch,
) {
    let lock = || {
        memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };

    // ---- lift a fence left on the settled writable primary ----
    if epoch.active {
        return;
    }
    let writable: Vec<&MonitorNode> = nodes
        .iter()
        .filter(|n| settled_writable(n) && n.health == 1)
        .collect();
    let [primary] = writable.as_slice() else {
        return;
    };
    let confirmed = lock()
        .confirmed_writable
        .as_ref()
        .is_some_and(|(name, begun, at)| {
            *name == primary.nodename && *begun == epoch.begun && at.elapsed() < CONFIRMATION_TTL
        });
    if confirmed {
        return;
    }
    match bounded(
        "the read-write check",
        &primary.nodename,
        fence.restore_if_fenced(service_id, primary, epoch),
    )
    .await
    {
        // A switchover began since the epoch was read; it owns the fence.
        Ok(None) => {}
        Ok(Some(outcome)) => {
            if outcome == RestoreOutcome::Restored {
                info!(
                    service_id,
                    member = %primary.nodename,
                    "Lifted a read-only fence from the cluster's writable primary"
                );
            }
            match outcome {
                RestoreOutcome::Restored | RestoreOutcome::AlreadyWritable => {
                    lock().confirmed_writable =
                        Some((primary.nodename.clone(), epoch.begun, Instant::now()));
                }
                RestoreOutcome::FencedSince => info!(
                    service_id,
                    member = %primary.nodename,
                    "Left alone a fence applied after the read-write check was decided"
                ),
                RestoreOutcome::NotConfirmed => info!(
                    service_id,
                    member = %primary.nodename,
                    "Kept the primary's fence: the failover monitor does not confirm it may take writes"
                ),
                RestoreOutcome::InRecovery => {}
            }
        }
        Err(error) => warn!(
            service_id,
            member = %primary.nodename,
            %error,
            "Could not check the primary's read-write mode; retrying next tick"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn node(name: &str, reported: &str, goal: &str) -> MonitorNode {
        MonitorNode {
            nodename: name.to_string(),
            reported_state: reported.to_string(),
            goal_state: goal.to_string(),
            health: 1,
            ..Default::default()
        }
    }

    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<String>>,
        active: bool,
        begun: u64,
        /// Every member command hangs, as on a host that stopped answering.
        hangs: bool,
        /// Only the ownership repair hangs.
        repair_hangs: bool,
        /// Only the fence hangs, as on a demoted member whose host stopped
        /// answering.
        fence_hangs: bool,
        /// When the last restore was asked for.
        restored_at: Mutex<Option<Instant>>,
        fence_fails: bool,
        /// The monitor, read again before a fence, no longer demotes it.
        demotion_over: bool,
        restore: Option<RestoreOutcome>,
        still: Mutex<Vec<String>>,
        /// The epoch each restore was asked to check.
        seen: Mutex<Vec<SwitchoverEpoch>>,
    }

    impl Recorder {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl MemberFence for Recorder {
        async fn fence(
            &self,
            _: i32,
            node: &MonitorNode,
        ) -> Result<FenceReport, MemberScriptError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("fence:{}", node.nodename));
            if self.hangs || self.fence_hangs {
                std::future::pending::<()>().await;
            }
            if self.fence_fails {
                return Err(MemberScriptError::Exited {
                    what: "the fence".to_string(),
                    member: node.nodename.clone(),
                    exit_code: 2,
                    detail: "connection refused".to_string(),
                });
            }
            Ok(FenceReport::Fenced {
                sessions_ended: 1,
                lsn: 1,
            })
        }

        async fn still_demoting(&self, _: i32, _: &str) -> Result<bool, MemberScriptError> {
            Ok(!self.demotion_over)
        }

        async fn restore_if_fenced(
            &self,
            _: i32,
            node: &MonitorNode,
            seen: SwitchoverEpoch,
        ) -> Result<Option<RestoreOutcome>, MemberScriptError> {
            self.seen.lock().unwrap().push(seen);
            *self.restored_at.lock().unwrap() = Some(Instant::now());
            self.calls
                .lock()
                .unwrap()
                .push(format!("restore:{}", node.nodename));
            if self.hangs {
                std::future::pending::<()>().await;
            }
            self.restore
                .map(Some)
                .ok_or_else(|| MemberScriptError::Command {
                    what: "the read-write check".to_string(),
                    member: node.nodename.clone(),
                    source: CommandError::NotStarted {
                        command: "exec".to_string(),
                        reason: "agent unreachable".to_string(),
                    },
                })
        }

        async fn repair_rejoin(
            &self,
            _: i32,
            node: &MonitorNode,
        ) -> Result<u64, MemberScriptError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("repair:{}", node.nodename));
            if self.hangs || self.repair_hangs {
                std::future::pending::<()>().await;
            }
            Ok(1)
        }

        fn switchover_epoch(&self, _: i32) -> SwitchoverEpoch {
            SwitchoverEpoch {
                active: self.active,
                begun: self.begun,
                process: 0,
            }
        }

        fn still_fenced(&self, _: i32, names: &[&str]) {
            *self.still.lock().unwrap() = names.iter().map(|n| n.to_string()).collect();
        }
    }

    /// F-ha-21: the old primary in `wait_primary` assigned `demote_timeout`,
    /// the new one already promoting. The stuck one is fenced at once; the
    /// promoting one is left alone.
    #[tokio::test]
    async fn a_member_stuck_in_a_demotion_is_fenced() {
        let fence = Recorder {
            restore: Some(RestoreOutcome::AlreadyWritable),
            ..Default::default()
        };
        let nodes = [
            node("old", "wait_primary", "demote_timeout"),
            node("new", "stop_replication", "stop_replication"),
        ];
        let memory = Mutex::new(GuardMemory::default());
        guard_writes(&fence, 7, &nodes, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["fence:old"]);
        assert_eq!(*fence.still.lock().unwrap(), ["old"]);

        // The next tick does not fence it again before the interval.
        guard_writes(&fence, 7, &nodes, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["fence:old"]);
    }

    /// The monitor's rows the pass started from showed a demotion that the
    /// monitor abandoned since: read again just before the fence, it keeps
    /// the member as the primary, so the guard does not fence it, and fences
    /// it on a later pass if the demotion comes back.
    #[tokio::test]
    async fn a_demotion_the_monitor_abandoned_since_its_rows_were_read_is_not_fenced() {
        let fence = Recorder {
            demotion_over: true,
            ..Default::default()
        };
        let nodes = [node("old", "primary", "draining")];
        let memory = Mutex::new(GuardMemory::default());
        guard_writes(&fence, 7, &nodes, &memory, fence.switchover_epoch(7)).await;
        assert!(fence.calls().is_empty(), "{:?}", fence.calls());
    }

    /// F-ha-21: an old primary the monitor wants back as a standby that
    /// cannot get there (pg_auto_failover retrying a rewind or a copy) gets
    /// its data directory's ownership repaired, at most once per interval,
    /// also while a switchover runs; one that rejoined does not.
    #[tokio::test]
    async fn a_member_stuck_rejoining_gets_its_data_directory_back() {
        let fence = Recorder {
            active: true,
            ..Default::default()
        };
        let nodes = [
            node("old", "demoted", "catchingup"),
            node("new", "wait_primary", "wait_primary"),
            node("rejoined", "catchingup", "catchingup"),
        ];
        let memory = Mutex::new(GuardMemory::default());
        guard_writes(&fence, 7, &nodes, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["repair:old"]);
        guard_writes(&fence, 7, &nodes, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(
            fence.calls(),
            ["repair:old"],
            "not again before the interval"
        );

        // Once it rejoined it is forgotten: a later stuck rejoin is repaired
        // at once.
        let rejoined = [node("old", "catchingup", "catchingup")];
        guard_writes(&fence, 7, &rejoined, &memory, fence.switchover_epoch(7)).await;
        guard_writes(&fence, 7, &nodes, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["repair:old", "repair:old"]);
    }

    /// The ownership repair is housekeeping: it runs after the fence, so a
    /// repair stuck on a host that stopped answering never delays stopping
    /// writes, and it is bounded, so the pass still ends.
    #[tokio::test(start_paused = true)]
    async fn a_repair_that_never_returns_neither_delays_the_fence_nor_holds_the_pass() {
        let fence = Recorder {
            repair_hangs: true,
            ..Default::default()
        };
        let nodes = [
            node("old", "primary", "draining"),
            node("other", "demoted", "catchingup"),
        ];
        let memory = Mutex::new(GuardMemory::default());
        tokio::time::timeout(
            GUARD_COMMAND_TIMEOUT * 3,
            guard_writes(&fence, 7, &nodes, &memory, fence.switchover_epoch(7)),
        )
        .await
        .expect("the repair is bounded");
        assert_eq!(fence.calls(), ["fence:old", "repair:other"]);
    }

    /// F-ha-23: a demoted member whose host stopped answering holds its
    /// fence for the guard's command bound; the new primary's fence is
    /// lifted meanwhile, not after.
    #[tokio::test(start_paused = true)]
    async fn a_fence_that_hangs_on_the_old_primary_does_not_delay_the_new_primarys_lift() {
        let fence = Recorder {
            fence_hangs: true,
            restore: Some(RestoreOutcome::Restored),
            ..Default::default()
        };
        let nodes = [
            node("old", "primary", "demote_timeout"),
            node("new", "wait_primary", "wait_primary"),
        ];
        let memory = Mutex::new(GuardMemory::default());
        let began = Instant::now();
        guard_writes(&fence, 7, &nodes, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["fence:old", "restore:new"]);
        let restored_after = fence.restored_at.lock().unwrap().expect("restored") - began;
        assert!(
            restored_after < GUARD_COMMAND_TIMEOUT,
            "the lift waited {restored_after:?} for the old primary's fence"
        );
    }

    #[tokio::test]
    async fn a_failed_fence_is_retried_on_the_next_tick() {
        let fence = Recorder {
            fence_fails: true,
            ..Default::default()
        };
        let nodes = [node("old", "primary", "draining")];
        let memory = Mutex::new(GuardMemory::default());
        guard_writes(&fence, 7, &nodes, &memory, fence.switchover_epoch(7)).await;
        guard_writes(&fence, 7, &nodes, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["fence:old", "fence:old"]);
    }

    #[tokio::test]
    async fn a_member_no_longer_stuck_is_forgotten() {
        let fence = Recorder {
            restore: Some(RestoreOutcome::AlreadyWritable),
            ..Default::default()
        };
        let memory = Mutex::new(GuardMemory::default());
        guard_writes(
            &fence,
            7,
            &[node("old", "wait_primary", "demoted")],
            &memory,
            fence.switchover_epoch(7),
        )
        .await;
        guard_writes(
            &fence,
            7,
            &[node("old", "demoted", "catchingup")],
            &memory,
            fence.switchover_epoch(7),
        )
        .await;
        assert!(fence.still.lock().unwrap().is_empty());
        assert!(memory.lock().unwrap().fenced_at.is_empty());
    }

    /// The guard checks the switchover state it was given, read before the
    /// monitor, not one read later: a switchover that began after the
    /// monitor read (and may already have stopped, so is no longer active)
    /// must make the restore refuse, which it can only if the restore is
    /// asked about the earlier state.
    #[tokio::test]
    async fn the_restore_is_checked_against_the_state_read_before_the_monitor() {
        let fence = Recorder {
            restore: Some(RestoreOutcome::AlreadyWritable),
            begun: 1,
            ..Default::default()
        };
        let memory = Mutex::new(GuardMemory::default());
        let before_the_monitor = SwitchoverEpoch {
            active: false,
            begun: 0,
            process: 5,
        };
        guard_writes(
            &fence,
            7,
            &[node("a", "primary", "primary")],
            &memory,
            before_the_monitor,
        )
        .await;
        assert_eq!(*fence.seen.lock().unwrap(), [before_the_monitor]);

        // A switchover running when the monitor was read: no restore at all.
        guard_writes(
            &fence,
            7,
            &[node("b", "primary", "primary")],
            &memory,
            SwitchoverEpoch {
                active: true,
                ..before_the_monitor
            },
        )
        .await;
        assert_eq!(fence.calls(), ["restore:a"]);
    }

    /// A member command that never returns holds only the guard's own
    /// task: starting a pass returns at once, so the reconciler publishes
    /// the primary's routes without waiting, and the next tick does not
    /// pile a second pass on the stuck one.
    #[tokio::test]
    async fn a_member_command_that_never_returns_never_holds_up_the_tick() {
        let fence = std::sync::Arc::new(Recorder {
            hangs: true,
            ..Default::default()
        });
        let guard = WriteGuard::new(fence.clone());
        let stuck = vec![node("old", "wait_primary", "demote_timeout")];
        let started = tokio::time::timeout(Duration::from_millis(100), async {
            guard.start_pass(7, stuck.clone(), guard.switchover_epoch(7))
        })
        .await
        .expect("starting a pass does not wait for the member");
        assert!(started);
        // Let the pass reach the member command, which never returns.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(fence.calls(), ["fence:old"]);
        assert!(
            !guard.start_pass(7, stuck, guard.switchover_epoch(7)),
            "a second pass started on top of the stuck one"
        );
        assert_eq!(fence.calls(), ["fence:old"]);
    }

    /// A confirmation expires: a command that ran in the member after the
    /// guard stopped waiting for it could have fenced it since, so the
    /// primary is checked again once [`CONFIRMATION_TTL`] has passed.
    #[tokio::test(start_paused = true)]
    async fn a_confirmed_primary_is_checked_again_once_the_confirmation_expires() {
        let fence = Recorder {
            restore: Some(RestoreOutcome::AlreadyWritable),
            ..Default::default()
        };
        let memory = Mutex::new(GuardMemory::default());
        let one = [node("a", "primary", "primary")];
        guard_writes(&fence, 7, &one, &memory, fence.switchover_epoch(7)).await;
        tokio::time::advance(CONFIRMATION_TTL - Duration::from_secs(1)).await;
        guard_writes(&fence, 7, &one, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["restore:a"]);
        tokio::time::advance(Duration::from_secs(2)).await;
        guard_writes(&fence, 7, &one, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["restore:a", "restore:a"]);
    }

    /// A restore that left the fence (the monitor did not confirm the
    /// primary, or a newer fence is there) confirms nothing: next tick the
    /// primary is checked again.
    #[tokio::test]
    async fn a_restore_that_kept_the_fence_is_retried() {
        for outcome in [RestoreOutcome::NotConfirmed, RestoreOutcome::FencedSince] {
            let fence = Recorder {
                restore: Some(outcome),
                ..Default::default()
            };
            let memory = Mutex::new(GuardMemory::default());
            let one = [node("a", "primary", "primary")];
            guard_writes(&fence, 7, &one, &memory, fence.switchover_epoch(7)).await;
            guard_writes(&fence, 7, &one, &memory, fence.switchover_epoch(7)).await;
            assert_eq!(fence.calls(), ["restore:a", "restore:a"], "{outcome:?}");
        }
    }

    /// A fence left on a member that is the settled primary again (it came
    /// back as `single`) is lifted, once per primary.
    #[tokio::test]
    async fn the_settled_primary_is_checked_once_per_change() {
        let fence = Recorder {
            restore: Some(RestoreOutcome::Restored),
            ..Default::default()
        };
        let memory = Mutex::new(GuardMemory::default());
        let one = [node("a", "single", "single")];
        guard_writes(&fence, 7, &one, &memory, fence.switchover_epoch(7)).await;
        guard_writes(&fence, 7, &one, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["restore:a"]);
        let other = [
            node("a", "secondary", "secondary"),
            node("b", "primary", "primary"),
        ];
        guard_writes(&fence, 7, &other, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["restore:a", "restore:b"]);
    }

    #[tokio::test]
    async fn a_failed_read_write_check_is_retried() {
        let fence = Recorder::default();
        let memory = Mutex::new(GuardMemory::default());
        let one = [node("a", "primary", "primary")];
        guard_writes(&fence, 7, &one, &memory, fence.switchover_epoch(7)).await;
        guard_writes(&fence, 7, &one, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["restore:a", "restore:a"]);
    }

    /// A switchover fences the primary while the monitor still shows it
    /// settled: the guard must not lift that fence under it.
    #[tokio::test]
    async fn no_fence_is_lifted_while_a_switchover_runs() {
        let fence = Recorder {
            active: true,
            restore: Some(RestoreOutcome::Restored),
            ..Default::default()
        };
        let memory = Mutex::new(GuardMemory::default());
        guard_writes(
            &fence,
            7,
            &[node("a", "primary", "primary")],
            &memory,
            fence.switchover_epoch(7),
        )
        .await;
        assert!(fence.calls().is_empty());
    }

    /// A switchover that could not lift its fence leaves the primary
    /// read-only; the guard checks it again once the switchover ends, even
    /// if it had confirmed that primary before.
    #[tokio::test]
    async fn the_primary_is_checked_again_after_a_switchover() {
        let memory = Mutex::new(GuardMemory::default());
        let one = [node("a", "primary", "primary")];
        let idle = Recorder {
            restore: Some(RestoreOutcome::AlreadyWritable),
            ..Default::default()
        };
        guard_writes(&idle, 7, &one, &memory, idle.switchover_epoch(7)).await;
        let running = Recorder {
            active: true,
            begun: 1,
            ..Default::default()
        };
        guard_writes(&running, 7, &one, &memory, running.switchover_epoch(7)).await;
        let after = Recorder {
            begun: 1,
            restore: Some(RestoreOutcome::Restored),
            ..Default::default()
        };
        guard_writes(&after, 7, &one, &memory, after.switchover_epoch(7)).await;
        assert_eq!(after.calls(), ["restore:a"]);
    }

    /// A member whose host stops answering holds a guard pass at most
    /// [`GUARD_COMMAND_TIMEOUT`] per command, never the command client's own
    /// limit, and the attempt is retried on the next tick.
    #[tokio::test(start_paused = true)]
    async fn a_member_that_stops_answering_holds_the_guard_only_briefly() {
        let fence = Recorder {
            hangs: true,
            ..Default::default()
        };
        let memory = Mutex::new(GuardMemory::default());
        let stuck = [
            node("old", "primary", "demote_timeout"),
            node("new", "wait_primary", "wait_primary"),
        ];
        let started = tokio::time::Instant::now();
        guard_writes(&fence, 7, &stuck, &memory, fence.switchover_epoch(7)).await;
        assert!(
            started.elapsed() <= GUARD_COMMAND_TIMEOUT * 2,
            "{:?}",
            started.elapsed()
        );
        guard_writes(&fence, 7, &stuck, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(
            fence.calls(),
            ["fence:old", "restore:new", "fence:old", "restore:new"],
            "a timed-out fence is retried on the next tick"
        );
    }

    /// The guard fenced the primary it had confirmed writable (a demotion it
    /// did not start), and the monitor then abandoned that demotion: the
    /// member settles as the primary again, with no switchover begun, and
    /// must be checked again so the fence comes off.
    #[tokio::test]
    async fn a_primary_the_guard_fenced_is_checked_again_once_it_settles() {
        let memory = Mutex::new(GuardMemory::default());
        let settled = [node("a", "primary", "primary")];
        let fence = Recorder {
            restore: Some(RestoreOutcome::Restored),
            ..Default::default()
        };
        guard_writes(&fence, 7, &settled, &memory, fence.switchover_epoch(7)).await;
        guard_writes(
            &fence,
            7,
            &[node("a", "primary", "demote_timeout")],
            &memory,
            fence.switchover_epoch(7),
        )
        .await;
        guard_writes(&fence, 7, &settled, &memory, fence.switchover_epoch(7)).await;
        assert_eq!(fence.calls(), ["restore:a", "fence:a", "restore:a"]);
    }

    /// A switchover that began and failed between two ticks, leaving its
    /// fence on the primary, is never seen running by the guard: the
    /// primary it confirmed before is checked again all the same.
    #[tokio::test]
    async fn the_primary_is_checked_again_after_a_switchover_the_guard_never_saw() {
        let memory = Mutex::new(GuardMemory::default());
        let one = [node("a", "primary", "primary")];
        let idle = Recorder {
            restore: Some(RestoreOutcome::AlreadyWritable),
            ..Default::default()
        };
        guard_writes(&idle, 7, &one, &memory, idle.switchover_epoch(7)).await;
        guard_writes(&idle, 7, &one, &memory, idle.switchover_epoch(7)).await;
        assert_eq!(idle.calls(), ["restore:a"], "confirmed once");

        let after = Recorder {
            begun: 1,
            restore: Some(RestoreOutcome::Restored),
            ..Default::default()
        };
        guard_writes(&after, 7, &one, &memory, after.switchover_epoch(7)).await;
        guard_writes(&after, 7, &one, &memory, after.switchover_epoch(7)).await;
        assert_eq!(after.calls(), ["restore:a"]);
    }

    #[tokio::test]
    async fn nothing_is_lifted_without_a_single_healthy_settled_primary() {
        let fence = Recorder {
            restore: Some(RestoreOutcome::Restored),
            ..Default::default()
        };
        let memory = Mutex::new(GuardMemory::default());
        let mut unhealthy = node("a", "primary", "primary");
        unhealthy.health = 0;
        guard_writes(&fence, 7, &[unhealthy], &memory, fence.switchover_epoch(7)).await;
        guard_writes(
            &fence,
            7,
            &[node("a", "primary", "draining")],
            &memory,
            fence.switchover_epoch(7),
        )
        .await;
        assert_eq!(
            fence.calls(),
            ["fence:a"],
            "a draining primary is fenced, never lifted"
        );
    }
}
