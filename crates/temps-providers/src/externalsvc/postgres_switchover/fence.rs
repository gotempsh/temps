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
///   entry in `postgresql.auto.conf` before the fence, read from the file
///   (`pg_file_settings`), not a session a per-role or per-database setting
///   could mislead (`prior-read-only=unset`,
///   `on` or `off`), which lifting it puts back, and who last applied it
///   (`fenced-by=<process>.<switchover>`, a [`FenceToken`]), so a restore
///   decided before that leaves it alone.
///
/// Only a member holding this block is ever unfenced or restored by Temps:
/// a read-only mode an operator set is never touched.
///
/// Every script holds one lock per member (`flock` on a file in the
/// container's `/tmp`) from before it reads the file until it is done, so a
/// switchover's fence, its re-fence and the write guard's fence or restore
/// never interleave, and the file is only ever replaced whole (a new file
/// in the same directory, then `mv`), never rewritten in place.
///
/// Shell functions shared by the fence scripts (they need [`prelude!`]'s
/// `q`): `fence_hba_set` prints `t` when the block is in `pg_hba.conf`;
/// `fence_prior` prints the recorded prior value and `fence_token` the
/// recorded [`FenceToken`]; `fence_hba_on <prior> <token>` writes the block (keeping
/// the prior value of a block already there), checked by PostgreSQL's
/// parser before anything loads it; `fence_settings_back` puts the prior
/// read-only mode back; `fence_lift` lifts the fence in an order a retry
/// can resume from any point: the prior mode back and the rule removed
/// (its record kept), reloaded, confirmed from a new session, and only then
/// the record removed.
macro_rules! hba_functions {
    () => {
        r##"exec 9>>/tmp/temps-fence.lock || exit 2
flock 9 || exit 2
hba=$(q -c 'SHOW hba_file') || exit 2
fence_hba_set() { if grep -q '^# temps-fence begin' "$hba"; then echo t; else echo f; fi; }
fence_prior() { sed -n 's/^# temps-fence begin prior-read-only=\([a-z]*\).*/\1/p' "$hba" | head -n 1; }
fence_token() { sed -n 's/^# temps-fence begin .*fenced-by=\([0-9a-f]*\.[0-9]*\).*/\1/p' "$hba" | head -n 1; }
fence_newer_than() {
  fenced_by=$(fence_token)
  [ -n "$fenced_by" ] && [ "${fenced_by%.*}" = "$1" ] && [ "${fenced_by##*.}" -gt "$2" ]
}
fence_hba_replace() {
  fence_tmp=$(mktemp "$hba.temps-fence.XXXXXX") || return 1
  if cat > "$fence_tmp" && mv -f "$fence_tmp" "$hba"; then return 0; fi
  rm -f "$fence_tmp"; return 1
}
fence_rule_off() {
  grep -q '^host all "/^(?!pgautofailover_)" all reject$' "$hba" || return 0
  sed '/^# temps-fence begin/,/^# temps-fence end/{/^host all "\/^(?!pgautofailover_)" all reject$/d;}' "$hba" | fence_hba_replace
}
fence_record_off() {
  [ "$(fence_hba_set)" = t ] || return 0
  sed '/^# temps-fence begin/,/^# temps-fence end/d' "$hba" | fence_hba_replace
}
fence_reload() {
  # pg_conf_load_time() advances once the postmaster has applied a reload.
  # It reloads pg_hba.conf in the same pass, before it accepts another
  # connection, so a new session that sees the new time was admitted by the
  # new rules. A configuration with errors is not applied: no new time.
  fence_loaded=$(q -c "SELECT pg_conf_load_time()") || return 1
  q -c "SELECT pg_reload_conf()" >/dev/null || return 1
  i=0
  until [ "$(q -c "SELECT pg_conf_load_time() > '$fence_loaded'::timestamptz" 2>/dev/null)" = t ]; do
    i=$((i + 1))
    if [ "$i" -ge 50 ]; then echo "temps: the server did not apply the reload of its configuration and pg_hba.conf within 5s" >&2; return 1; fi
    sleep 0.1
  done
}
fence_lift() {
  # Resumable: the record (the block's comment lines) goes last, once the
  # server runs without the rule and with the prior read-only mode, so a
  # lift cut short anywhere is still found, and finished, by the next one.
  fence_lift_expected=$(fence_expected_read_only)
  fence_settings_back || return 2
  fence_rule_off || return 2
  fence_reload || return 3
  fence_wait_read_only "$fence_lift_expected" || return 3
  fence_record_off || return 2
}
fence_hba_on() {
  if [ "$(fence_hba_set)" = t ]; then fence_keep=$(fence_prior); else fence_keep=$1; fi
  # Under the lock, compare and set: a fence that runs late (its caller
  # stopped waiting) after a later switchover fenced the member keeps that
  # switchover's token, so its lift still matches and an older lift does not.
  if fence_newer_than "${2%.*}" "${2##*.}"; then fence_by=$(fence_token); else fence_by=$2; fi
  fence_saved=$(mktemp "$hba.temps-fence-prev.XXXXXX") || return 1
  cat "$hba" > "$fence_saved" || { rm -f "$fence_saved"; return 1; }
  { printf '%s\n' "# temps-fence begin prior-read-only=$fence_keep fenced-by=$fence_by: Temps fenced this member for a switchover and removes these lines" 'host all "/^(?!pgautofailover_)" all reject' '# temps-fence end'; sed '/^# temps-fence begin/,/^# temps-fence end/d' "$fence_saved"; } | fence_hba_replace || { rm -f "$fence_saved"; return 1; }
  # A file PostgreSQL cannot parse would be ignored on reload: never leave one.
  bad=$(q -c "SELECT count(*) FROM pg_hba_file_rules WHERE error IS NOT NULL") || bad=1
  if [ "$bad" != 0 ]; then
    fence_hba_replace < "$fence_saved"; rm -f "$fence_saved"
    echo "temps: PostgreSQL could not parse pg_hba.conf with the fence's rule; left it as it was" >&2
    return 1
  fi
  rm -f "$fence_saved"
}
fence_settings_back() {
  case "$(fence_prior)" in
    on|off) q -c "ALTER SYSTEM SET default_transaction_read_only = $(fence_prior)" >/dev/null ;;
    *) q -c "ALTER SYSTEM RESET default_transaction_read_only" >/dev/null ;;
  esac
}
fence_expected_read_only() {
  # `unset`: no postgresql.auto.conf entry, so what the other configuration
  # files set takes effect once the fence's entry is reset (else off).
  case "$(fence_prior)" in
    on) echo on ;;
    off) echo off ;;
    *)
      fence_file=$(q -c "SELECT CASE WHEN lower(setting) IN ('on', 'true', 'yes', '1') THEN 'on' ELSE 'off' END FROM pg_file_settings WHERE name = 'default_transaction_read_only' AND sourcefile NOT LIKE '%postgresql.auto.conf' AND error IS NULL ORDER BY seqno DESC LIMIT 1" 2>/dev/null)
      echo "${fence_file:-off}"
      ;;
  esac
}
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

/// The fence's body, after `token=<process>.<switchover>`.
const FENCE_BODY: &str = r#"prior=$(q -c "SELECT coalesce((SELECT CASE WHEN lower(setting) IN ('on', 'true', 'yes', '1') THEN 'on' WHEN lower(setting) IN ('off', 'false', 'no', '0') THEN 'off' END FROM pg_file_settings WHERE name = 'default_transaction_read_only' AND sourcefile LIKE '%postgresql.auto.conf' ORDER BY seqno DESC LIMIT 1), 'unset')") || exit 2
fence_hba_on "$prior" "$token" || exit 2
q -c "ALTER SYSTEM SET default_transaction_read_only = on" >/dev/null || exit 2
fence_reload || exit 3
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
"#;

/// Fence the member so it takes no write, then print
/// `temps-fence:<sessions ended>:<WAL position>`. `token_ms` is when Temps
/// applies it (ms since the Unix epoch, its own clock), recorded in the
/// block: see [`restore_if_fenced_script`]. Applying it again is safe: the
/// block is replaced with the newer time and the first prior value kept.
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
/// 3. Reload, and wait until a new session shows the server applied it
///    (`pg_conf_load_time()` advanced, which also means the new
///    `pg_hba.conf` admits every session from then on) and sees the new
///    setting. Even when read-only was already on, no session the old rules
///    let in can start after the session list is read in step 4.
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
pub fn fence_script(token: FenceToken) -> String {
    [
        prelude!(),
        hba_functions!(),
        &format!("token={}\n", token.render()),
        FENCE_BODY,
    ]
    .concat()
}

/// A lift cut short after removing the fence's rule, before the reload:
/// what a lift whose command was killed part way leaves.
#[cfg(test)]
#[cfg(feature = "docker-tests")]
pub(super) const LIFT_CUT_SHORT_BEFORE_THE_RELOAD: &str = concat!(
    prelude!(),
    hba_functions!(),
    "fence_settings_back || exit 2\nfence_rule_off || exit 2\nexit 9\n"
);

/// Whether `script` is a [`fence_script`].
pub fn is_fence_script(script: &str) -> bool {
    script.contains(FENCE_BODY)
}

/// The unfence's body, after `own_process=<process>` and
/// `own_switchover=<switchover>`.
const UNFENCE_BODY: &str = r#"if [ "$(fence_hba_set)" = t ]; then
  if fence_newer_than "$own_process" "$own_switchover"; then
    echo "temps-unfence:newer"
    exit 0
  fi
  fence_lift || exit $?
fi
echo "temps-unfenced"
"#;

/// Lift the fence the switchover `own` applied: the member's own read-only
/// mode back, the fence's rule removed, reloaded, the setting confirmed
/// from a new session, and only then the fence's record removed (so a lift
/// cut short is resumed by the next); then print `temps-unfenced`. Does
/// nothing to a member without the fence's block (`temps-unfenced` too):
/// Temps lifts only what it set. A fence a later switchover of this process
/// applied is left alone (`temps-unfence:newer`): an unfence whose answer
/// was lost may still run in the member after its switchover ended and the
/// next one fenced it, and must not open the next one's fence.
pub fn unfence_script(own: FenceToken) -> String {
    [
        prelude!(),
        hba_functions!(),
        &format!(
            "own_process={:016x}\nown_switchover={}\n",
            own.process, own.issued
        ),
        UNFENCE_BODY,
    ]
    .concat()
}

/// Whether `script` is an [`unfence_script`].
pub fn is_unfence_script(script: &str) -> bool {
    script.contains(UNFENCE_BODY)
}

/// The restore's body, after `seen_process=<process>` and
/// `seen_switchover=<switchover>`.
const RESTORE_BODY: &str = r#"state=$(q -c "SELECT CASE WHEN pg_is_in_recovery() THEN 'recovery' ELSE 'already' END") || exit 2
if [ "$state" = already ] && [ "$(fence_hba_set)" = t ]; then
  if fence_newer_than "$seen_process" "$seen_switchover"; then
    state=newer
  else
    fence_lift || exit $(($? + 1))
    state=restored
  fi
fi
echo "temps-writable:$state"
"#;

/// Lift a fence Temps left on a member pg_auto_failover now runs as its
/// writable primary: one not in recovery that holds the fence's
/// `pg_hba.conf` block, unless that fence was applied by this Temps process
/// for a switchover that began after `seen` (the cluster's switchover state
/// when the write guard decided to restore): that one is left alone
/// (`newer`), so a restore whose command ran late (its caller stopped
/// waiting, but the command still ran in the container) never lifts a
/// fence a new switchover just set. No clock is compared. A read-only mode set by
/// anyone else is left alone. Prints `temps-writable:<what>`, `<what>`
/// being `restored`, `already`, `newer` or `recovery`.
pub fn restore_if_fenced_script(seen: FenceToken) -> String {
    [
        prelude!(),
        hba_functions!(),
        &format!(
            "seen_process={:016x}\nseen_switchover={}\n",
            seen.process, seen.issued
        ),
        RESTORE_BODY,
    ]
    .concat()
}

/// Whether `script` is a [`restore_if_fenced_script`].
pub fn is_restore_script(script: &str) -> bool {
    script.contains(RESTORE_BODY)
}

/// The standby lift's body, after `own_process=<process>` and
/// `own_issued=<number>`. Whether the member is in recovery is read under
/// the fence lock, so no fence or restore runs between that and the lift.
const STANDBY_LIFT_BODY: &str = r#"state=$(q -c "SELECT CASE WHEN pg_is_in_recovery() THEN 'standby' ELSE 'primary' END") || exit 2
if [ "$state" = standby ]; then
  if [ "$(fence_hba_set)" != t ]; then
    state=unfenced
  elif fence_newer_than "$own_process" "$own_issued"; then
    state=newer
  else
    fence_lift || exit $(($? + 1))
    state=lifted
  fi
fi
echo "temps-standby:$state"
"#;

/// Lift a fence Temps left on a member that is now a standby (F-ha-22): an
/// old primary the monitor demoted keeps the switchover's `pg_hba.conf`
/// block and read-only mode, which refuse every app login, reads included,
/// and would refuse every write once it is promoted again. A member in
/// recovery takes no write whatever its fence, so lifting it never lets a
/// write through that a promotion could lose. A member not in recovery is
/// never touched here (`primary`): a primary's fence is lifted only once
/// the failover monitor confirms it may take writes. A fence issued after
/// `own` is left alone (`newer`). Prints `temps-standby:<what>`, `<what>`
/// being `lifted`, `unfenced`, `newer` or `primary`.
pub fn lift_standby_fence_script(own: FenceToken) -> String {
    [
        prelude!(),
        hba_functions!(),
        &format!(
            "own_process={:016x}\nown_issued={}\n",
            own.process, own.issued
        ),
        STANDBY_LIFT_BODY,
    ]
    .concat()
}

/// Whether `script` is a [`lift_standby_fence_script`].
pub fn is_standby_lift_script(script: &str) -> bool {
    script.contains(STANDBY_LIFT_BODY)
}

/// What [`lift_standby_fence_script`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandbyLift {
    /// A standby's fence was lifted.
    Lifted,
    /// A standby without a fence: nothing to do.
    Unfenced,
    /// A standby holding a fence issued after the lift: left alone.
    Newer,
    /// Not in recovery: a primary, whose fence this never lifts.
    NotInRecovery,
}

/// Parse [`lift_standby_fence_script`]'s output.
pub fn parse_standby_lift(stdout: &str) -> Result<StandbyLift, String> {
    match marked(stdout, "temps-standby:") {
        Some("lifted") => Ok(StandbyLift::Lifted),
        Some("unfenced") => Ok(StandbyLift::Unfenced),
        Some("newer") => Ok(StandbyLift::Newer),
        Some("primary") => Ok(StandbyLift::NotInRecovery),
        other => Err(format!(
            "lifting a standby's fence printed no result ({other:?}): {:?}",
            stdout.trim()
        )),
    }
}

/// Who issued a fence or a lift, recorded with a fence: the Temps process
/// (a random id drawn when it starts) and the number that process gave the
/// command when it issued it. Every fence and every lift (the switchover's
/// and the write guard's alike) draws the next number, so within one
/// process a fence with a higher number than a lift was issued after it,
/// and the lift, should it run late, leaves that fence alone; a fence from
/// another process predates this one's every command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FenceToken {
    pub process: u64,
    pub issued: u64,
}

impl FenceToken {
    fn render(self) -> String {
        format!("{:016x}.{}", self.process, self.issued)
    }
}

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

/// What [`fence_script`] reported.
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

/// Parse [`fence_script`]'s output.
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

/// Parse [`unfence_script`]'s output.
pub fn parse_unfence(stdout: &str) -> Result<(), String> {
    if marked(stdout, "temps-unfence:newer").is_some() {
        return Err(
            "a later switchover's fence is in place; it was left for that switchover".to_string(),
        );
    }
    marked(stdout, "temps-unfenced")
        .map(|_| ())
        .ok_or_else(|| format!("lifting the fence printed no result: {:?}", stdout.trim()))
}

/// What [`restore_if_fenced_script`] (or the platform around it) did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// A fence was lifted.
    Restored,
    /// It was writable already.
    AlreadyWritable,
    /// It is a standby; nothing to do.
    InRecovery,
    /// It holds a fence applied after the restore was decided, which a
    /// switchover that began since owns: left alone.
    FencedSince,
    /// The failover monitor, read again just before, does not confirm it
    /// may take writes (or could not be read): the fence is kept.
    NotConfirmed,
}

/// Parse [`restore_if_fenced_script`]'s output.
pub fn parse_restore(stdout: &str) -> Result<RestoreOutcome, String> {
    match marked(stdout, "temps-writable:") {
        Some("restored") => Ok(RestoreOutcome::Restored),
        Some("already") => Ok(RestoreOutcome::AlreadyWritable),
        Some("recovery") => Ok(RestoreOutcome::InRecovery),
        Some("newer") => Ok(RestoreOutcome::FencedSince),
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
        assert!(parse_unfence("temps-unfence:newer\n").is_err());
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
        assert_eq!(
            parse_restore("temps-writable:newer"),
            Ok(RestoreOutcome::FencedSince)
        );
        assert!(parse_restore("temps-writable:fenced").is_err());
    }

    #[test]
    fn a_standby_lift_result_is_parsed() {
        for (out, expected) in [
            ("temps-standby:lifted\n", StandbyLift::Lifted),
            ("NOTICE: x\ntemps-standby:unfenced\n", StandbyLift::Unfenced),
            ("temps-standby:newer", StandbyLift::Newer),
            ("temps-standby:primary", StandbyLift::NotInRecovery),
        ] {
            assert_eq!(parse_standby_lift(out), Ok(expected), "{out:?}");
        }
        assert!(parse_standby_lift("").is_err());
        assert!(parse_standby_lift("temps-standby:maybe").is_err());
    }

    /// The standby lift reads whether the member is in recovery under the
    /// fence lock, and lifts only then.
    #[test]
    fn the_standby_lift_checks_recovery_under_the_lock_before_lifting() {
        let script = lift_standby_fence_script(FenceToken {
            process: 0xab,
            issued: 4,
        });
        let at = |needle: &str| script.find(needle).unwrap_or_else(|| panic!("{needle}"));
        assert!(at("flock 9") < at("pg_is_in_recovery()"));
        assert!(at("pg_is_in_recovery()") < at("    fence_lift ||"));
        assert!(script.contains("own_process=00000000000000ab\nown_issued=4\n"));
        assert!(is_standby_lift_script(&script));
        assert!(!is_fence_script(&script) && !is_unfence_script(&script));
        assert!(!is_restore_script(&script));
    }

    /// The fence must make a session started afterwards read-only before it
    /// ends the open ones, and read the WAL position only after that.
    #[test]
    fn the_fence_records_itself_first_ends_sessions_after_read_only_holds_and_reads_the_position_last(
    ) {
        let script = fence_script(FenceToken {
            process: 0xab,
            issued: 1,
        });
        let body = &script[script.find("prior=$(").expect("the script body")..];
        let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));
        let record = at("fence_hba_on \"$prior\" \"$token\"");
        let set = at("default_transaction_read_only = on");
        let reloaded = at("fence_reload");
        let confirm = at("fence_wait_read_only on");
        let terminate = at("pg_terminate_backend");
        let position = at("pg_current_wal_insert_lsn()");
        assert!(
            record < set
                && set < reloaded
                && reloaded < confirm
                && confirm < terminate
                && terminate < position
        );
        assert!(script.contains("pg_conf_load_time() > "));
        // The prior value comes from the file, not the session.
        assert!(body.find("pg_file_settings").unwrap_or(usize::MAX) < record);
        assert!(script.contains("backend_type = 'client backend'"));
        assert!(script.contains("pid <> pg_backend_pid()"));
        // The lock is taken before anything reads pg_hba.conf.
        assert!(
            script.find("flock 9").unwrap_or(usize::MAX)
                < script.find("SHOW hba_file").unwrap_or(0)
        );
        assert!(script.contains("token=00000000000000ab.1\n") && is_fence_script(&script));
        assert!(!is_restore_script(&script));
    }
}
