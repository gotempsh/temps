// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The shell scripts Temps runs inside a data member's container (as the
//! `postgres` user, over the local socket on the member's `$NODE_PORT`) to
//! fence it, lift the fence and watch a standby catch up, and the parsers of
//! what they print.
//!
//! Every `psql` call is bounded (`PGCONNECT_TIMEOUT`, `statement_timeout`,
//! `lock_timeout`), and each script prints one `temps-…:` line the caller
//! parses, so the rest of the output (notices, warnings) never confuses it.

use super::{format_lsn, parse_lsn};

/// Common prelude: bounded `psql` against the member's own PostgreSQL.
macro_rules! prelude {
    () => {
        r#"set -u
export PGCONNECT_TIMEOUT=5 PGOPTIONS='-c statement_timeout=5s -c lock_timeout=2s'
q() { psql -X -At -v ON_ERROR_STOP=1 -p "${NODE_PORT:-5432}" -d postgres "$@"; }
"#
    };
}

/// Make the member read-only and end its client sessions, then print
/// `temps-fence:<sessions ended>:<WAL insert position>`.
///
/// Order matters:
/// 1. `default_transaction_read_only = on` through `ALTER SYSTEM`, so it also
///    holds after a restart, and reload. This is pg_auto_failover's own
///    split-brain guard (a promoting standby gets it), so libpq's
///    `target_session_attrs=read-write` skips the member and its keeper turns
///    it off again the next time the member is promoted.
/// 2. Wait until a new session sees it: the reload is asynchronous.
/// 3. End every client session but the keeper's and the monitor's, so no
///    session keeps the old default or a transaction in flight.
/// 4. Read the WAL insert position *after* that: every transaction committed
///    before the fence ends at or below it.
pub const FENCE_SCRIPT: &str = concat!(
    prelude!(),
    r#"q -c "ALTER SYSTEM SET default_transaction_read_only = on" -c "SELECT pg_reload_conf()" >/dev/null || exit 2
i=0
until [ "$(q -c 'SHOW default_transaction_read_only' 2>/dev/null)" = on ]; do
  i=$((i + 1))
  if [ "$i" -ge 50 ]; then echo "temps: read-only mode did not take effect within 5s" >&2; exit 3; fi
  sleep 0.1
done
ended=$(q -c "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE backend_type = 'client backend' AND pid <> pg_backend_pid() AND usename NOT LIKE 'pgautofailover%' AND coalesce(application_name, '') NOT LIKE 'pg_autoctl%'") || exit 4
lsn=$(q -c "SELECT CASE WHEN pg_is_in_recovery() THEN 'recovery' ELSE pg_current_wal_lsn()::text END") || exit 5
echo "temps-fence:$ended:$lsn"
"#
);

/// Lift the fence: back to the server's configured default (read-write),
/// then print `temps-unfenced`.
pub const UNFENCE_SCRIPT: &str = concat!(
    prelude!(),
    r#"q -c "ALTER SYSTEM RESET default_transaction_read_only" -c "SELECT pg_reload_conf()" >/dev/null || exit 2
echo "temps-unfenced"
"#
);

/// Lift a fence left on a member pg_auto_failover now runs as its writable
/// primary, and only then: a primary (not in recovery) whose
/// `default_transaction_read_only` comes from `postgresql.auto.conf`, where
/// both Temps' fence and pg_autoctl write it. Prints `temps-writable:<what>`,
/// `<what>` being `restored`, `already` or `recovery`.
pub const RESTORE_IF_FENCED_SCRIPT: &str = concat!(
    prelude!(),
    r#"state=$(q -c "SELECT CASE WHEN pg_is_in_recovery() THEN 'recovery' WHEN EXISTS (SELECT 1 FROM pg_settings WHERE name = 'default_transaction_read_only' AND setting = 'on' AND sourcefile LIKE '%postgresql.auto.conf') THEN 'fenced' ELSE 'already' END") || exit 2
if [ "$state" = fenced ]; then
  q -c "ALTER SYSTEM RESET default_transaction_read_only" -c "SELECT pg_reload_conf()" >/dev/null || exit 3
  state=restored
fi
echo "temps-writable:$state"
"#
);

/// Ask the primary how far the standby the monitor knows as node
/// `standby_nodeid` has flushed, against `fence_lsn`. Prints
/// `temps-catchup:<t|f>:<flush position>`, or `temps-catchup:none:` while no
/// such standby is streaming. pg_auto_failover names each standby's WAL
/// receiver `pgautofailover_standby_<nodeid>`.
pub fn catch_up_script(standby_nodeid: i64, fence_lsn: u64) -> String {
    let query = format!(
        "SELECT flush_lsn >= '{lsn}'::pg_lsn, flush_lsn FROM pg_stat_replication \
         WHERE application_name = 'pgautofailover_standby_{standby_nodeid}' \
         AND flush_lsn IS NOT NULL ORDER BY flush_lsn DESC LIMIT 1",
        lsn = format_lsn(fence_lsn),
    );
    [
        prelude!(),
        "row=$(q -F : -c \"",
        &query,
        "\") || exit 2\n",
        "if [ -z \"$row\" ]; then echo \"temps-catchup:none:\"; else echo \"temps-catchup:$row\"; fi\n",
    ]
    .concat()
}

/// What [`FENCE_SCRIPT`] reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceReport {
    /// Fenced: `sessions_ended` client sessions ended, every committed
    /// transaction at or below `lsn`.
    Fenced { sessions_ended: u32, lsn: u64 },
    /// The member is in recovery: it is not the primary.
    InRecovery,
}

/// How far a standby has flushed, from [`catch_up_script`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatchUp {
    /// Flushed at or past the fence position.
    Reached { flushed: u64 },
    /// Still behind.
    Behind { flushed: u64 },
    /// Not streaming from this member.
    NotStreaming,
}

/// The value after `marker` on the line that starts with it.
fn marked<'a>(stdout: &'a str, marker: &str) -> Option<&'a str> {
    stdout
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(marker))
}

/// Parse [`FENCE_SCRIPT`]'s output.
pub fn parse_fence(stdout: &str) -> Result<FenceReport, String> {
    let value = marked(stdout, "temps-fence:")
        .ok_or_else(|| format!("the fence printed no result: {:?}", stdout.trim()))?;
    let (ended, position) = value
        .split_once(':')
        .ok_or_else(|| format!("unreadable fence result {value:?}"))?;
    if position == "recovery" {
        return Ok(FenceReport::InRecovery);
    }
    Ok(FenceReport::Fenced {
        sessions_ended: ended
            .parse()
            .map_err(|_| format!("unreadable session count in fence result {value:?}"))?,
        lsn: parse_lsn(position)
            .ok_or_else(|| format!("unreadable WAL position in fence result {value:?}"))?,
    })
}

/// Parse [`catch_up_script`]'s output.
pub fn parse_catch_up(stdout: &str) -> Result<CatchUp, String> {
    let value = marked(stdout, "temps-catchup:")
        .ok_or_else(|| format!("the catch-up check printed no result: {:?}", stdout.trim()))?;
    let (reached, position) = value
        .split_once(':')
        .ok_or_else(|| format!("unreadable catch-up result {value:?}"))?;
    if reached == "none" {
        return Ok(CatchUp::NotStreaming);
    }
    let flushed = parse_lsn(position)
        .ok_or_else(|| format!("unreadable WAL position in catch-up result {value:?}"))?;
    match reached {
        "t" => Ok(CatchUp::Reached { flushed }),
        "f" => Ok(CatchUp::Behind { flushed }),
        other => Err(format!("unreadable catch-up verdict {other:?}")),
    }
}

/// Parse [`UNFENCE_SCRIPT`]'s output.
pub fn parse_unfence(stdout: &str) -> Result<(), String> {
    marked(stdout, "temps-unfenced")
        .map(|_| ())
        .ok_or_else(|| format!("lifting the fence printed no result: {:?}", stdout.trim()))
}

/// What [`RESTORE_IF_FENCED_SCRIPT`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// A fence was lifted.
    Restored,
    /// It was writable already.
    AlreadyWritable,
    /// It is a standby; nothing to do.
    InRecovery,
}

/// Parse [`RESTORE_IF_FENCED_SCRIPT`]'s output.
pub fn parse_restore(stdout: &str) -> Result<RestoreOutcome, String> {
    match marked(stdout, "temps-writable:") {
        Some("restored") => Ok(RestoreOutcome::Restored),
        Some("already") => Ok(RestoreOutcome::AlreadyWritable),
        Some("recovery") => Ok(RestoreOutcome::InRecovery),
        other => Err(format!(
            "the read-write check printed no result ({other:?}): {:?}",
            stdout.trim()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fence_result_is_read_from_its_marked_line() {
        let out = "WARNING: something\ntemps-fence:3:0/3000148\n";
        assert_eq!(
            parse_fence(out),
            Ok(FenceReport::Fenced {
                sessions_ended: 3,
                lsn: 0x0300_0148
            })
        );
        assert_eq!(
            parse_fence("temps-fence:0:recovery\n"),
            Ok(FenceReport::InRecovery)
        );
        for bad in ["", "temps-fence:", "temps-fence:x:0/1", "temps-fence:1:zz"] {
            assert!(parse_fence(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_catch_up_result_says_whether_the_standby_reached_the_fence() {
        assert_eq!(
            parse_catch_up("temps-catchup:t:0/3000060\n"),
            Ok(CatchUp::Reached {
                flushed: 0x300_0060
            })
        );
        assert_eq!(
            parse_catch_up("temps-catchup:f:0/2FFFFFF\n"),
            Ok(CatchUp::Behind {
                flushed: 0x2FF_FFFF
            })
        );
        assert_eq!(
            parse_catch_up("temps-catchup:none:\n"),
            Ok(CatchUp::NotStreaming)
        );
        assert!(parse_catch_up("temps-catchup:maybe:0/1").is_err());
        assert!(parse_catch_up("nothing").is_err());
    }

    #[test]
    fn the_catch_up_query_names_the_standby_and_the_fence_position() {
        let script = catch_up_script(12, 0x0300_0148);
        assert!(script.contains("'pgautofailover_standby_12'"), "{script}");
        assert!(
            script.contains("flush_lsn >= '0/03000148'::pg_lsn"),
            "{script}"
        );
    }

    #[test]
    fn restore_and_unfence_results_are_parsed() {
        assert_eq!(parse_unfence("temps-unfenced\n"), Ok(()));
        assert!(parse_unfence("").is_err());
        assert_eq!(
            parse_restore("temps-writable:restored"),
            Ok(RestoreOutcome::Restored)
        );
        assert_eq!(
            parse_restore("temps-writable:already"),
            Ok(RestoreOutcome::AlreadyWritable)
        );
        assert_eq!(
            parse_restore("temps-writable:recovery"),
            Ok(RestoreOutcome::InRecovery)
        );
        assert!(parse_restore("temps-writable:fenced").is_err());
    }

    /// The fence must make a session started afterwards read-only before it
    /// ends the open ones, and read the WAL position only after that.
    #[test]
    fn the_fence_ends_sessions_after_read_only_holds_and_reads_the_position_last() {
        let set = FENCE_SCRIPT
            .find("default_transaction_read_only = on")
            .expect("sets read-only");
        let confirm = FENCE_SCRIPT
            .find("SHOW default_transaction_read_only")
            .expect("confirms it");
        let terminate = FENCE_SCRIPT
            .find("pg_terminate_backend")
            .expect("ends sessions");
        let position = FENCE_SCRIPT
            .find("pg_current_wal_lsn()")
            .expect("reads the position");
        assert!(set < confirm && confirm < terminate && terminate < position);
        assert!(FENCE_SCRIPT.contains("backend_type = 'client backend'"));
        assert!(FENCE_SCRIPT.contains("pid <> pg_backend_pid()"));
    }
}
