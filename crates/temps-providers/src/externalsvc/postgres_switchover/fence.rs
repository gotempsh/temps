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

/// The fence's record, at the top of `pg_hba.conf` between
/// `# temps-fence begin` and `# temps-fence end`. It is both the fence's
/// enforcement and Temps' durable record that it fenced this member:
///
/// - its rule rejects every TCP login but pg_auto_failover's own roles (the
///   monitor's health checks, the standbys' replication), superusers
///   included. Apps reach a member only over TCP; pg_autoctl's keeper uses
///   the local socket. `pg_hba.conf` is a local file, never replicated, so
///   the promoted standby is untouched, and a rejoin (rewind or full copy)
///   takes the new primary's;
/// - its first line records the member's own `default_transaction_read_only`
///   from `postgresql.auto.conf` before the fence (`prior-read-only=unset`,
///   `on` or `off`), which lifting it puts back.
///
/// Only a member holding this block is ever unfenced or restored by Temps:
/// a read-only mode an operator set is never touched.
///
/// Shell functions shared by the fence scripts (they need [`prelude!`]'s
/// `q`): `fence_hba_set` prints `t` when the block is in `pg_hba.conf`;
/// `fence_prior` prints the recorded prior value; `fence_hba_on <prior>`
/// writes the block, checked by PostgreSQL's parser before anything loads
/// it; `fence_hba_off` removes it; `fence_settings_back` puts the prior
/// read-only mode back.
macro_rules! hba_functions {
    () => {
        r##"hba=$(q -c 'SHOW hba_file') || exit 2
fence_hba_set() { if grep -q '^# temps-fence begin' "$hba"; then echo t; else echo f; fi; }
fence_prior() { sed -n 's/^# temps-fence begin prior-read-only=\([a-z]*\).*/\1/p' "$hba" | head -n 1; }
fence_hba_off() {
  [ "$(fence_hba_set)" = t ] || return 0
  sed '/^# temps-fence begin/,/^# temps-fence end/d' "$hba" > "$hba.temps-fence" && cat "$hba.temps-fence" > "$hba" && rm -f "$hba.temps-fence"
}
fence_hba_on() {
  [ "$(fence_hba_set)" = f ] || return 0
  cp "$hba" "$hba.temps-fence-prev" || return 1
  { printf '%s\n' "# temps-fence begin prior-read-only=$1: Temps fenced this member for a switchover and removes these lines" 'host all "/^(?!pgautofailover_)" all reject' '# temps-fence end'; cat "$hba.temps-fence-prev"; } > "$hba.temps-fence" && cat "$hba.temps-fence" > "$hba" || { cat "$hba.temps-fence-prev" > "$hba"; return 1; }
  rm -f "$hba.temps-fence"
  # A file PostgreSQL cannot parse would be ignored on reload: never leave one.
  bad=$(q -c "SELECT count(*) FROM pg_hba_file_rules WHERE error IS NOT NULL") || bad=1
  if [ "$bad" != 0 ]; then
    cat "$hba.temps-fence-prev" > "$hba"; rm -f "$hba.temps-fence-prev"
    echo "temps: PostgreSQL could not parse pg_hba.conf with the fence's rule; left it as it was" >&2
    return 1
  fi
  rm -f "$hba.temps-fence-prev"
}
fence_settings_back() {
  case "$(fence_prior)" in
    on|off) q -c "ALTER SYSTEM SET default_transaction_read_only = $(fence_prior)" >/dev/null ;;
    *) q -c "ALTER SYSTEM RESET default_transaction_read_only" >/dev/null ;;
  esac
}
fence_expected_read_only() { case "$(fence_prior)" in on) echo on ;; *) echo off ;; esac; }
fence_wait_read_only() {
  # A new session's value, unless a per-database or per-role setting hides
  # the server's (that one is someone else's, and the server's took effect).
  i=0
  until [ "$(q -c "SELECT CASE WHEN source IN ('database', 'user', 'database user') THEN '$1' ELSE setting END FROM pg_settings WHERE name = 'default_transaction_read_only'" 2>/dev/null)" = "$1" ]; do
    i=$((i + 1))
    if [ "$i" -ge 50 ]; then echo "temps: default_transaction_read_only did not become $1 within 5s after the reload" >&2; return 1; fi
    sleep 0.1
  done
}
"##
    };
}

/// Fence the member so it takes no write, then print
/// `temps-fence:<sessions ended>:<WAL position>`.
///
/// Order matters:
/// 1. Write the fence's block into `pg_hba.conf` (see [`hba_functions!`])
///    first: it records that Temps fenced the member (and its prior
///    read-only mode) before anything else changes, so a fence cut short is
///    still found and lifted by Temps, and only by Temps.
/// 2. `default_transaction_read_only = on` through `ALTER SYSTEM`. This is
///    what libpq's `target_session_attrs=read-write` reads, so routing skips
///    the member. It is only a default, which a session can override: the
///    `pg_hba.conf` rule is what enforces the fence.
/// 3. Reload, and wait until a new session sees the new settings.
/// 4. End every client session but pg_auto_failover's (by role) and the
///    keeper's (the local socket, as the role this script runs as), and wait
///    at most 5 s until each has exited: `pg_terminate_backend` only
///    signals, and a signalled backend can still be finishing a commit. If
///    one has not exited by then the fence fails, naming it. A client
///    chooses its application name, but neither its role's being
///    pg_auto_failover's nor its transport.
/// 5. Read the WAL *insert* position last. Once every app backend has
///    exited and none can log in, no commit can follow, and every commit
///    record already acknowledged was inserted at or below it, including
///    an asynchronous commit (`synchronous_commit = off`) acknowledged before
///    its WAL was written or flushed, which `pg_current_wal_lsn()` (the
///    write position) can trail. The standby's flush position must reach
///    it before the promotion.
pub const FENCE_SCRIPT: &str = concat!(
    prelude!(),
    hba_functions!(),
    r#"prior=$(q -c "SELECT coalesce((SELECT setting FROM pg_settings WHERE name = 'default_transaction_read_only' AND sourcefile LIKE '%postgresql.auto.conf'), 'unset')") || exit 2
fence_hba_on "$prior" || exit 2
q -c "ALTER SYSTEM SET default_transaction_read_only = on" >/dev/null || exit 2
q -c "SELECT pg_reload_conf()" >/dev/null || exit 2
fence_wait_read_only on || exit 3
pids=$(q -c "SELECT coalesce(string_agg(pid::text, ','), '') FROM pg_stat_activity WHERE backend_type = 'client backend' AND pid <> pg_backend_pid() AND usename NOT LIKE 'pgautofailover%' AND NOT (client_addr IS NULL AND usename = current_user)") || exit 4
ended=0
if [ -n "$pids" ]; then
  ended=$(q -c "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE pid IN ($pids)") || exit 4
  i=0
  until [ "$(q -c "SELECT count(*) FROM pg_stat_activity WHERE pid IN ($pids)" 2>/dev/null)" = 0 ]; do
    i=$((i + 1))
    if [ "$i" -ge 50 ]; then
      echo "temps: ended sessions had not exited within 5s, so a commit may still land after the fence: $(q -c "SELECT string_agg(pid::text || ' (' || usename || ', ' || coalesce(application_name, '') || ')', ', ') FROM pg_stat_activity WHERE pid IN ($pids)" 2>&1)" >&2
      exit 6
    fi
    sleep 0.1
  done
fi
lsn=$(q -c "SELECT CASE WHEN pg_is_in_recovery() THEN 'recovery' ELSE pg_current_wal_insert_lsn()::text END") || exit 5
echo "temps-fence:$ended:$lsn"
"#
);

/// Lift the fence: the member's own read-only mode back, the fence's
/// `pg_hba.conf` block removed, reloaded, and the setting confirmed from a
/// new session; then print `temps-unfenced`. Does nothing to a member
/// without the fence's block (`temps-unfenced` too): Temps lifts only what
/// it set.
pub const UNFENCE_SCRIPT: &str = concat!(
    prelude!(),
    hba_functions!(),
    r#"if [ "$(fence_hba_set)" = t ]; then
  expected=$(fence_expected_read_only)
  fence_settings_back || exit 2
  fence_hba_off || exit 2
  q -c "SELECT pg_reload_conf()" >/dev/null || exit 2
  fence_wait_read_only "$expected" || exit 3
fi
echo "temps-unfenced"
"#
);

/// Lift a fence Temps left on a member pg_auto_failover now runs as its
/// writable primary: one not in recovery that holds the fence's
/// `pg_hba.conf` block. A read-only mode set by anyone else is left alone.
/// Prints `temps-writable:<what>`, `<what>` being `restored`, `already` or
/// `recovery`.
pub const RESTORE_IF_FENCED_SCRIPT: &str = concat!(
    prelude!(),
    hba_functions!(),
    r#"state=$(q -c "SELECT CASE WHEN pg_is_in_recovery() THEN 'recovery' ELSE 'already' END") || exit 2
if [ "$state" = already ] && [ "$(fence_hba_set)" = t ]; then
  expected=$(fence_expected_read_only)
  fence_settings_back || exit 3
  fence_hba_off || exit 3
  q -c "SELECT pg_reload_conf()" >/dev/null || exit 3
  fence_wait_read_only "$expected" || exit 4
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
    fn the_fence_records_itself_first_ends_sessions_after_read_only_holds_and_reads_the_position_last(
    ) {
        let body = &FENCE_SCRIPT[FENCE_SCRIPT.find("prior=$(").expect("the script body")..];
        let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));
        let record = at("fence_hba_on \"$prior\"");
        let set = at("default_transaction_read_only = on");
        let confirm = at("fence_wait_read_only on");
        let terminate = at("pg_terminate_backend");
        let position = at("pg_current_wal_insert_lsn()");
        assert!(record < set && set < confirm && confirm < terminate && terminate < position);
        assert!(FENCE_SCRIPT.contains("backend_type = 'client backend'"));
        assert!(FENCE_SCRIPT.contains("pid <> pg_backend_pid()"));
    }
}
