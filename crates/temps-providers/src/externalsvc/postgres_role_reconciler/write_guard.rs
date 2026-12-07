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
use std::time::{Duration, Instant};

use tracing::{info, warn};

use super::MonitorNode;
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

/// What the guard needs from the platform: scripts in a member's container
/// and the switchover registry.
#[async_trait::async_trait]
pub trait MemberFence: Send + Sync {
    /// Make the member the monitor calls `node.nodename` read-only and end
    /// its client sessions.
    async fn fence(&self, service_id: i32, node: &MonitorNode) -> Result<FenceReport, String>;

    /// Lift a fence on `node` if one is set and it is a primary, unless a
    /// switchover of `service_id` is running or began after `seen` was read:
    /// then `Ok(None)` and nothing is done, because that switchover owns the
    /// fence. The check and the restore must be atomic with a switchover's
    /// start, so a restore in flight can never lift a fence a switchover
    /// that began meanwhile set.
    async fn restore_if_fenced(
        &self,
        service_id: i32,
        node: &MonitorNode,
        seen: SwitchoverEpoch,
    ) -> Result<Option<RestoreOutcome>, String>;

    /// Give back to the postgres user every entry of `node`'s data
    /// directory it does not own (as root); the number given back.
    async fn repair_rejoin(&self, service_id: i32, node: &MonitorNode) -> Result<u64, String>;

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
}

/// What the guard remembers between ticks of one reconciler.
#[derive(Debug, Default)]
pub struct GuardMemory {
    /// When each stuck member was last fenced.
    fenced_at: HashMap<String, Instant>,
    /// The writable primary whose read-write mode was last confirmed, and
    /// how many switchovers had begun then: any switchover since, even one
    /// that began and failed between two ticks, may have left a fence it
    /// could not lift, so the primary is checked again.
    confirmed_writable: Option<(String, u64)>,
    /// When each member stuck rejoining last had its ownership repaired.
    repaired_at: HashMap<String, Instant>,
}

/// One pass of the guard over the monitor's `nodes`.
pub async fn guard_writes(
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

    // ---- give a member stuck rejoining its data directory back ----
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
        match fence.repair_rejoin(service_id, node).await {
            Ok(0) => {}
            Ok(repaired) => warn!(
                service_id,
                member = %node.nodename,
                reported = %node.reported_state,
                repaired,
                "Gave back to the postgres user data-directory entries root owned on a member \
                 rejoining as a standby, so pg_auto_failover can rewind or copy it"
            ),
            Err(reason) => warn!(
                service_id,
                member = %node.nodename,
                %reason,
                "Could not repair the data directory of a member stuck rejoining; retrying"
            ),
        }
    }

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
        match fence.fence(service_id, node).await {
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
            Err(reason) => warn!(
                service_id,
                member = %node.nodename,
                %reason,
                "Could not fence a member the failover monitor is demoting; retrying next tick"
            ),
        }
    }
    fence.still_fenced(service_id, &stuck_names);

    // ---- lift a fence left on the settled writable primary ----
    let epoch = fence.switchover_epoch(service_id);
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
        .is_some_and(|(name, begun)| *name == primary.nodename && *begun == epoch.begun);
    if confirmed {
        return;
    }
    match fence.restore_if_fenced(service_id, primary, epoch).await {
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
            if outcome != RestoreOutcome::InRecovery {
                lock().confirmed_writable = Some((primary.nodename.clone(), epoch.begun));
            }
        }
        Err(reason) => warn!(
            service_id,
            member = %primary.nodename,
            %reason,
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
        fence_fails: bool,
        restore: Option<RestoreOutcome>,
        still: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl MemberFence for Recorder {
        async fn fence(&self, _: i32, node: &MonitorNode) -> Result<FenceReport, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("fence:{}", node.nodename));
            if self.fence_fails {
                return Err("connection refused".into());
            }
            Ok(FenceReport::Fenced {
                sessions_ended: 1,
                lsn: 1,
            })
        }

        async fn restore_if_fenced(
            &self,
            _: i32,
            node: &MonitorNode,
            seen: SwitchoverEpoch,
        ) -> Result<Option<RestoreOutcome>, String> {
            assert_eq!(seen, self.switchover_epoch(7), "the epoch the guard read");
            self.calls
                .lock()
                .unwrap()
                .push(format!("restore:{}", node.nodename));
            self.restore
                .map(Some)
                .ok_or_else(|| "agent unreachable".to_string())
        }

        async fn repair_rejoin(&self, _: i32, node: &MonitorNode) -> Result<u64, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("repair:{}", node.nodename));
            Ok(1)
        }

        fn switchover_epoch(&self, _: i32) -> SwitchoverEpoch {
            SwitchoverEpoch {
                active: self.active,
                begun: self.begun,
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
        guard_writes(&fence, 7, &nodes, &memory).await;
        assert_eq!(fence.calls(), ["fence:old"]);
        assert_eq!(*fence.still.lock().unwrap(), ["old"]);

        // The next tick does not fence it again before the interval.
        guard_writes(&fence, 7, &nodes, &memory).await;
        assert_eq!(fence.calls(), ["fence:old"]);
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
        guard_writes(&fence, 7, &nodes, &memory).await;
        assert_eq!(fence.calls(), ["repair:old"]);
        guard_writes(&fence, 7, &nodes, &memory).await;
        assert_eq!(
            fence.calls(),
            ["repair:old"],
            "not again before the interval"
        );

        // Once it rejoined it is forgotten: a later stuck rejoin is repaired
        // at once.
        let rejoined = [node("old", "catchingup", "catchingup")];
        guard_writes(&fence, 7, &rejoined, &memory).await;
        guard_writes(&fence, 7, &nodes, &memory).await;
        assert_eq!(fence.calls(), ["repair:old", "repair:old"]);
    }

    #[tokio::test]
    async fn a_failed_fence_is_retried_on_the_next_tick() {
        let fence = Recorder {
            fence_fails: true,
            ..Default::default()
        };
        let nodes = [node("old", "primary", "draining")];
        let memory = Mutex::new(GuardMemory::default());
        guard_writes(&fence, 7, &nodes, &memory).await;
        guard_writes(&fence, 7, &nodes, &memory).await;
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
        )
        .await;
        guard_writes(&fence, 7, &[node("old", "demoted", "catchingup")], &memory).await;
        assert!(fence.still.lock().unwrap().is_empty());
        assert!(memory.lock().unwrap().fenced_at.is_empty());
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
        guard_writes(&fence, 7, &one, &memory).await;
        guard_writes(&fence, 7, &one, &memory).await;
        assert_eq!(fence.calls(), ["restore:a"]);
        let other = [
            node("a", "secondary", "secondary"),
            node("b", "primary", "primary"),
        ];
        guard_writes(&fence, 7, &other, &memory).await;
        assert_eq!(fence.calls(), ["restore:a", "restore:b"]);
    }

    #[tokio::test]
    async fn a_failed_read_write_check_is_retried() {
        let fence = Recorder::default();
        let memory = Mutex::new(GuardMemory::default());
        let one = [node("a", "primary", "primary")];
        guard_writes(&fence, 7, &one, &memory).await;
        guard_writes(&fence, 7, &one, &memory).await;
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
        guard_writes(&fence, 7, &[node("a", "primary", "primary")], &memory).await;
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
        guard_writes(&idle, 7, &one, &memory).await;
        let running = Recorder {
            active: true,
            begun: 1,
            ..Default::default()
        };
        guard_writes(&running, 7, &one, &memory).await;
        let after = Recorder {
            begun: 1,
            restore: Some(RestoreOutcome::Restored),
            ..Default::default()
        };
        guard_writes(&after, 7, &one, &memory).await;
        assert_eq!(after.calls(), ["restore:a"]);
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
        guard_writes(&idle, 7, &one, &memory).await;
        guard_writes(&idle, 7, &one, &memory).await;
        assert_eq!(idle.calls(), ["restore:a"], "confirmed once");

        let after = Recorder {
            begun: 1,
            restore: Some(RestoreOutcome::Restored),
            ..Default::default()
        };
        guard_writes(&after, 7, &one, &memory).await;
        guard_writes(&after, 7, &one, &memory).await;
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
        guard_writes(&fence, 7, &[unhealthy], &memory).await;
        guard_writes(&fence, 7, &[node("a", "primary", "draining")], &memory).await;
        assert_eq!(
            fence.calls(),
            ["fence:a"],
            "a draining primary is fenced, never lifted"
        );
    }
}
