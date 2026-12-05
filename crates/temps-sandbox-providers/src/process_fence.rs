// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The strict process fence behind
//! [`SandboxProvider::fence_process_trees`](crate::SandboxProvider::fence_process_trees).
//!
//! The fence is one POSIX shell script, run through the provider's `exec`, so
//! it works the same inside a Docker container, a microVM guest and on the
//! host of the local backend. It finds the root processes whose command line
//! matches a pattern, freezes their whole tree, asks it to stop with SIGTERM,
//! kills what is left with SIGKILL, and only succeeds once every process it
//! recorded is gone.
//!
//! The tree is every descendant of a root, and every member of a process
//! group one of them leads, so a child keeps being counted after its parent
//! exits. A process that leaves its process group on purpose (`setsid`, a
//! daemon) after its parent has exited cannot be told apart from unrelated
//! processes by `ps`, and is not fenced.

use std::time::Duration;

use temps_agent_core::error::AgentError;

use crate::SandboxHandle;

/// The script's `$0`, so its own command line never starts with a pattern.
pub(crate) const PROCESS_FENCE_NAME: &str = "temps-process-fence";

/// Exit codes of [`PROCESS_FENCE_SCRIPT`] other than 0 (fenced, or nothing
/// matched).
const EXIT_SURVIVED_KILL: i32 = 70;
const EXIT_DISCOVERY_FAILED: i32 = 71;
const EXIT_BROAD_PATTERN: i32 = 72;
const EXIT_DID_NOT_STOP: i32 = 73;

/// How long the script gives a process to stop after SIGSTOP, to handle
/// SIGTERM, and to be gone after SIGKILL. `date +%s` counts whole seconds, so
/// each wait lasts between its value and one second more.
const FREEZE_SECONDS: u64 = 5;
const GRACE_SECONDS: u64 = 3;
const KILL_SECONDS: u64 = 10;

/// The longest the script can take: two freezes, the grace and the wait after
/// SIGKILL, each up to a second longer than its value, plus time for the
/// `ps` snapshots on a busy host. Past this the provider's exec is treated as
/// hung and the fence fails closed.
pub(crate) const PROCESS_FENCE_TIMEOUT: Duration =
    Duration::from_secs(2 * (FREEZE_SECONDS + 1) + (GRACE_SECONDS + 1) + (KILL_SECONDS + 1) + 15);

/// Freeze the trees, SIGTERM them, SIGKILL what is left, and succeed only
/// once every recorded process is gone.
///
/// Every wait is bounded by the clock, not by a number of polls: on a busy
/// host each `ps` takes longer, and a poll count would stretch the grace and
/// the whole fence past its timeout.
pub(crate) const PROCESS_FENCE_SCRIPT: &str = r#"
set -eu

FREEZE_SECONDS=@FREEZE_SECONDS@
GRACE_SECONDS=@GRACE_SECONDS@
KILL_SECONDS=@KILL_SECONDS@

# `pgrep -f` matches anywhere in a command line: an empty pattern, a stray
# word such as "x", or "^" match nearly every process this user may signal,
# and the fence would stop and kill all of them. Every pattern must be
# anchored, and must not match an empty or a generic command line.
[ "$#" -gt 0 ] || exit 72
for pattern in "$@"; do
  case "$pattern" in
    *'^'*|*'$') ;;
    *) exit 72 ;;
  esac
  generic=0
  printf '%s\n' @GENERIC_COMMAND_LINES@ | grep -Eq -- "$pattern" || generic=$?
  [ "$generic" -eq 1 ] || exit 72
done

self_pid=$$
roots=""
for pattern in "$@"; do
  set +e
  matches=$(pgrep -f "$pattern" 2>/dev/null)
  match_status=$?
  set -e
  [ "$match_status" -le 1 ] || exit 71
  for pid in $matches; do
    [ "$pid" = "$self_pid" ] && continue
    case " $roots " in
      *" $pid "*) ;;
      *) roots="$roots $pid" ;;
    esac
  done
done

[ -n "$roots" ] || exit 0

# $targets are the processes still to be signalled; $recorded is every
# process the fence has ever counted as part of the trees.
targets=""
recorded=""

now() { date +%s; }

# Exit with $1, first killing what was recorded, so a fence that cannot
# finish never leaves a frozen tree behind.
fail() {
  [ -z "$targets" ] || kill -KILL $targets 2>/dev/null || true
  exit "$1"
}

# One snapshot of the process table in $table: pid, parent, process group,
# state. A ps that fails, or lists nothing, would read as "nothing runs"
# and let the fence succeed without stopping anything, so the fence fails
# instead: this script must be in the table. The helpers below set $result
# and run in this shell, never in a $(...) subshell, so fail can exit.
snapshot() {
  table=$(ps -eo pid=,ppid=,pgid=,stat=) || fail 71
  printf '%s\n' "$table" | awk -v self="$self_pid" \
    '$1 == self { found = 1 } END { exit !found }' || fail 71
}

# The processes in $1 that still run. A zombie has exited: only its parent's
# wait is missing.
running() {
  snapshot
  result=$(printf '%s\n' "$table" | awk -v pids=" $1 " \
    'index(pids, " " $1 " ") && $4 !~ /^Z/ { printf "%s ", $1 }')
}

# The processes in $1 that run and have not stopped yet.
unstopped() {
  snapshot
  result=$(printf '%s\n' "$table" | awk -v pids=" $1 " \
    'index(pids, " " $1 " ") && $4 !~ /^[ZTt]/ { printf "%s ", $1 }')
}

# The running processes not yet recorded that belong to the trees: children
# of the processes in $1, and members of a process group a recorded process
# leads. A child whose parent has exited is no one's child any more, but it
# keeps its process group unless it leaves it on purpose. The group this
# script runs in is never one of them.
related() {
  snapshot
  result=$(printf '%s\n' "$table" | awk -v parents=" $1 " -v known=" $recorded " \
    -v self="$self_pid" -v own_group="$self_group" \
    '!index(known, " " $1 " ") && $1 != self && $4 !~ /^Z/ &&
     (index(parents, " " $2 " ") || ($3 != own_group && index(known, " " $3 " "))) {
       printf "%s ", $1 }')
}

snapshot
self_group=$(printf '%s\n' "$table" | awk -v self="$self_pid" '$1 == self { print $3 }')
targets="$roots"
recorded="$roots"

# Stop every process in $targets and every process related to one, adding
# each to $targets, until a pass finds none. A process is searched for
# children only once ps shows it stopped: kill returns when the stop is
# queued, and a process that has not stopped yet can still start a child
# after the search.
freeze() {
  kill -STOP $targets 2>/dev/null || true
  frontier="$targets"
  deadline=$(( $(now) + FREEZE_SECONDS + 1 ))
  while [ -n "$frontier" ]; do
    unstopped "$frontier"
    while [ -n "$result" ]; do
      if [ "$(now)" -ge "$deadline" ]; then
        printf 'did not stop: %s\n' "$result"
        fail 73
      fi
      sleep 0.05
      unstopped "$frontier"
    done
    related "$frontier"
    frontier="$result"
    [ -n "$frontier" ] || break
    kill -STOP $frontier 2>/dev/null || true
    targets="$targets $frontier"
    recorded="$recorded $frontier"
  done
}

freeze

# SIGTERM is queued while the tree is stopped. SIGCONT lets graceful handlers
# run; what still runs after the grace is killed. A process the trees start
# during the grace (a handler's cleanup child) is recorded as it appears and
# may finish within the grace.
kill -TERM $targets 2>/dev/null || true
kill -CONT $targets 2>/dev/null || true
grace_end=$(( $(now) + GRACE_SECONDS + 1 ))
while :; do
  related "$recorded"
  if [ -n "$result" ]; then
    targets="$targets $result"
    recorded="$recorded $result"
  fi
  running "$targets"
  [ -n "$result" ] || exit 0
  [ "$(now)" -lt "$grace_end" ] || break
  sleep 0.1
done

# The survivors ran through the grace and may have started processes no
# earlier pass saw: freeze them again and search their trees anew.
targets="$result"
freeze
kill -KILL $targets 2>/dev/null || true

# SIGKILL cannot be caught, but a process is not gone when kill returns: it
# still has to run its exit, which for a large heap takes most of a second.
kill_end=$(( $(now) + KILL_SECONDS + 1 ))
running "$targets"
while [ -n "$result" ]; do
  if [ "$(now)" -ge "$kill_end" ]; then
    printf 'still running after SIGKILL: %s\n' "$result"
    exit 70
  fi
  sleep 0.1
  running "$targets"
done
exit 0
"#;

/// Command lines no fence pattern may match: one that matches any of them
/// would match nearly every process (`^`, `$`, `^.*$`, `(^|/)sh( |$)`).
/// None contains a single quote, so each is a single-quoted shell word.
const GENERIC_COMMAND_LINES: [&str; 3] = ["", "sh", "/bin/sh -c true"];

/// [`PROCESS_FENCE_SCRIPT`] with its waits and generic command lines filled in.
pub(crate) fn process_fence_script() -> String {
    let generic = GENERIC_COMMAND_LINES
        .iter()
        .map(|line| format!("'{line}'"))
        .collect::<Vec<_>>()
        .join(" ");
    PROCESS_FENCE_SCRIPT
        .replace("@FREEZE_SECONDS@", &FREEZE_SECONDS.to_string())
        .replace("@GRACE_SECONDS@", &GRACE_SECONDS.to_string())
        .replace("@KILL_SECONDS@", &KILL_SECONDS.to_string())
        .replace("@GENERIC_COMMAND_LINES@", &generic)
}

/// The command that fences the trees matching `patterns`.
pub(crate) fn process_fence_command(patterns: &[&str]) -> Vec<String> {
    let mut command = vec![
        "sh".to_string(),
        "-c".to_string(),
        process_fence_script(),
        PROCESS_FENCE_NAME.to_string(),
    ];
    command.extend(patterns.iter().map(|pattern| (*pattern).to_string()));
    command
}

/// Refuse what would make the fence match more than the caller meant: no
/// pattern at all; one that is not anchored with `^` or `$`, which `pgrep -f`
/// would match anywhere in any command line (an empty pattern matches every
/// process); and one that matches an empty or a generic command line, such
/// as `^` or `^.*$`. The script applies the same rules with `grep -E`.
pub(crate) fn validate_fence_patterns(
    handle: &SandboxHandle,
    patterns: &[&str],
) -> Result<(), AgentError> {
    let refuse = |pattern: &str, why: String| AgentError::Validation {
        message: format!(
            "process fence for sandbox {} refused pattern {:?}: {}",
            handle.sandbox_id, pattern, why
        ),
    };
    if patterns.is_empty() {
        return Err(AgentError::Validation {
            message: format!(
                "process fence for sandbox {} was given no pattern; it needs at least one \
                 anchored pattern naming the processes to stop",
                handle.sandbox_id
            ),
        });
    }
    for pattern in patterns {
        if !(pattern.contains('^') || pattern.ends_with('$')) {
            return Err(refuse(
                pattern,
                "it must be anchored with ^ or end with $, or it matches every command line \
                 that contains it"
                    .to_string(),
            ));
        }
        let regex = regex::Regex::new(pattern)
            .map_err(|error| refuse(pattern, format!("it is not a valid pattern: {error}")))?;
        if let Some(line) = GENERIC_COMMAND_LINES
            .iter()
            .find(|line| regex.is_match(line))
        {
            return Err(refuse(
                pattern,
                format!(
                    "it matches the generic command line {line:?}, so it would match nearly \
                     every process"
                ),
            ));
        }
    }
    Ok(())
}

/// Why the fence failed, for an exit code other than 0, with what the script
/// printed about the processes involved.
pub(crate) fn process_fence_failure(exit_code: i32, output: &str) -> String {
    let what = match exit_code {
        EXIT_SURVIVED_KILL => format!("processes were still running {KILL_SECONDS}s after SIGKILL"),
        EXIT_DISCOVERY_FAILED => "pgrep or ps could not list the sandbox's processes".to_string(),
        EXIT_BROAD_PATTERN => "the script refused a pattern that is not anchored with ^ or $, \
             or that matches a generic command line"
            .to_string(),
        EXIT_DID_NOT_STOP => {
            format!("processes did not stop within {FREEZE_SECONDS}s of SIGSTOP")
        }
        other => format!("the script exited with code {other}"),
    };
    let detail: String = output.trim().chars().take(512).collect();
    if detail.is_empty() {
        format!("verified process fencing failed (exit code {exit_code}): {what}")
    } else {
        format!("verified process fencing failed (exit code {exit_code}): {what}; {detail}")
    }
}

#[cfg(test)]
mod tests;
