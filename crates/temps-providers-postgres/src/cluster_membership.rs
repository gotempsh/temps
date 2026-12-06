// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing a data member from a pg_auto_failover monitor.
//!
//! A member the monitor still lists takes part in every later failover:
//! the monitor waits for each candidate to report its WAL position before
//! it promotes one. A member whose host is gone never reports, so it blocks
//! every failover until it is dropped. A plain `pg_autoctl drop node` asks
//! the member to confirm, which a dead member never does: the drop waits
//! (60 s by default) and the member stays listed. `--force` removes it from
//! the monitor at once, without the member's confirmation.

/// Where the monitor container's pg_autoctl keeps its state; the data
/// members use `/var/lib/postgresql/pgdata`.
pub const MONITOR_PGDATA: &str = "/var/lib/postgresql/monitor";

/// How a member is dropped from the monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorDrop {
    /// The member confirms the drop (it is running): it stops replicating
    /// and the monitor forgets it once it reports `dropped`.
    Graceful,
    /// The monitor forgets the member at once. For a member that cannot
    /// confirm: its host is gone, or it was already removed.
    Force,
}

/// The command, run as `postgres` in the monitor container, that drops the
/// data member registered as `node_name`.
pub fn drop_node_command(node_name: &str, mode: MonitorDrop) -> Vec<String> {
    let mut command: Vec<String> = [
        "pg_autoctl",
        "drop",
        "node",
        "--formation",
        "default",
        "--name",
        node_name,
        "--pgdata",
        MONITOR_PGDATA,
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    if mode == MonitorDrop::Force {
        command.push("--force".to_string());
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forced_drop_does_not_wait_for_the_member() {
        let graceful = drop_node_command("postgres-orders-2", MonitorDrop::Graceful);
        assert_eq!(
            graceful.join(" "),
            "pg_autoctl drop node --formation default --name postgres-orders-2 \
             --pgdata /var/lib/postgresql/monitor"
        );
        let forced = drop_node_command("postgres-orders-2", MonitorDrop::Force);
        assert_eq!(forced[..graceful.len()], graceful[..]);
        assert_eq!(forced.last().map(String::as_str), Some("--force"));
    }
}
