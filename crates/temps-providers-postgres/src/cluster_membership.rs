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

/// How long a forced drop may run inside the monitor container before it
/// is sent `SIGTERM`, and how long after that before `SIGKILL`. Their sum
/// stays under the 30 s Temps waits for one drop, so a drop it gave up on
/// is no longer running when the next health check tries again: waiting on
/// an exec stops on cancellation, the command does not.
pub const FORCED_DROP_RUN_SECS: u64 = 20;
/// See [`FORCED_DROP_RUN_SECS`].
pub const FORCED_DROP_KILL_AFTER_SECS: u64 = 5;
// The drop must be gone before Temps' 30 s wait for it ends.
const _: () = assert!(FORCED_DROP_RUN_SECS + FORCED_DROP_KILL_AFTER_SECS < 30);

/// The command, run as `postgres` in the monitor container, that drops the
/// data member registered as `node_name`. A forced drop runs under
/// coreutils `timeout` (see [`FORCED_DROP_RUN_SECS`]) when the image has it.
pub fn drop_node_command(node_name: &str, mode: MonitorDrop) -> Vec<String> {
    let drop = drop_node_args(node_name, mode);
    if mode != MonitorDrop::Force {
        return drop;
    }
    let mut command: Vec<String> = vec![
        "sh".to_string(),
        "-c".to_string(),
        format!(
            "if command -v timeout >/dev/null 2>&1; then exec timeout --kill-after={FORCED_DROP_KILL_AFTER_SECS} {FORCED_DROP_RUN_SECS} \"$@\"; else exec \"$@\"; fi"
        ),
        "sh".to_string(),
    ];
    command.extend(drop);
    command
}

fn drop_node_args(node_name: &str, mode: MonitorDrop) -> Vec<String> {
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
        assert_eq!(forced[..2], ["sh", "-c"]);
        assert_eq!(forced[4..4 + graceful.len()], graceful[..]);
        assert_eq!(forced.last().map(String::as_str), Some("--force"));
    }

    /// CodeRabbit on #2306: a forced drop is killed inside the container
    /// before Temps stops waiting for it, and runs unchanged on an image
    /// without `timeout`. The wrapper passes the command through as is.
    #[test]
    fn a_forced_drop_is_bounded_inside_the_container() {
        let forced = drop_node_command("postgres-orders-2", MonitorDrop::Force);
        assert!(
            forced[2].contains("timeout --kill-after=5 20 \"$@\""),
            "{}",
            forced[2]
        );
        let output = std::process::Command::new(&forced[0])
            .args(&forced[1..4])
            .args(["printf", "%s|", "a b", "--force"])
            .output()
            .expect("run the wrapper");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "a b|--force|");
    }
}
