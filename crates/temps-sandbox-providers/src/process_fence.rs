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
# instead: this script must be in the table. snapshot runs in this shell,
# never in a $(...) subshell, so fail can exit. The helpers below answer
# from the last snapshot and set $result; one snapshot serves a whole pass.
snapshot() {
  table=$(ps -eo pid=,ppid=,pgid=,stat=) || fail 71
  printf '%s\n' "$table" | awk -v self="$self_pid" \
    '$1 == self { found = 1 } END { exit !found }' || fail 71
}

# The processes in $1 that still run. A zombie has exited: only its parent's
# wait is missing.
running() {
  result=$(printf '%s\n' "$table" | awk -v pids=" $1 " \
    'index(pids, " " $1 " ") && $4 !~ /^Z/ { printf "%s ", $1 }')
}

# The processes in $1 that run and have not stopped yet.
unstopped() {
  result=$(printf '%s\n' "$table" | awk -v pids=" $1 " \
    'index(pids, " " $1 " ") && $4 !~ /^[ZTt]/ { printf "%s ", $1 }')
}

# The running processes not yet recorded that belong to the trees: children
# of the processes in $1, and members of a process group a recorded process
# leads. A child whose parent has exited is no one's child any more, but it
# keeps its process group unless it leaves it on purpose. The group this
# script runs in is never one of them.
related() {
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
# each to $targets, until two passes in a row find none. A process is
# searched for children only in a snapshot that shows it stopped (or gone):
# kill returns when the stop is queued, and a process that has not stopped
# yet can still start a child after the search. On a busy host a process may
# not be scheduled to take the stop for seconds; past FREEZE_SECONDS it is
# searched as it is, and what it starts later is found by the searches during
# the grace and after SIGKILL, so the fence does not fail for it.
#
# A snapshot is not taken at one instant: ps lists the process ids first and
# reads each process's state after. One snapshot can show a process that has
# just exited and miss the child it started before exiting, so "nothing
# more" is believed only when the next snapshot, begun after that one ended,
# agrees.
freeze() {
  kill -STOP $targets 2>/dev/null || true
  frontier="$targets"
  settled=0
  deadline=$(( $(now) + FREEZE_SECONDS + 1 ))
  while :; do
    snapshot
    unstopped "$frontier"
    while [ -n "$result" ] && [ "$(now)" -lt "$deadline" ]; do
      sleep 0.05
      snapshot
      unstopped "$frontier"
    done
    related "$targets"
    frontier="$result"
    if [ -z "$frontier" ]; then
      [ "$settled" -eq 0 ] || break
      settled=1
      continue
    fi
    settled=0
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
# As in freeze, "nothing runs" is believed only when two snapshots in a row
# say so: a handler that starts a child and exits can be read as gone by a
# snapshot that listed the process ids before the child existed.
grace_end=$(( $(now) + GRACE_SECONDS + 1 ))
settled=0
while :; do
  snapshot
  related "$recorded"
  if [ -n "$result" ]; then
    targets="$targets $result"
    recorded="$recorded $result"
  fi
  running "$targets"
  if [ -z "$result" ]; then
    [ "$settled" -eq 0 ] || exit 0
    settled=1
    continue
  fi
  settled=0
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
# A process that never took its stop may have started a child after the last
# search; it is found here as a child or a member of a recorded group, and
# killed too. As in the grace, "all gone" is believed only when two
# snapshots in a row say so.
kill_end=$(( $(now) + KILL_SECONDS + 1 ))
settled=0
while :; do
  snapshot
  related "$recorded"
  if [ -n "$result" ]; then
    kill -KILL $result 2>/dev/null || true
    targets="$targets $result"
    recorded="$recorded $result"
  fi
  running "$targets"
  if [ -z "$result" ]; then
    [ "$settled" -eq 0 ] || break
    settled=1
    continue
  fi
  settled=0
  if [ "$(now)" -ge "$kill_end" ]; then
    printf 'still running after SIGKILL: %s\n' "$result"
    exit 70
  fi
  sleep 0.1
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
mod tests {
    //! Every process these tests signal is one the test started itself and finds
    //! by a marker unique to this test process, anchored with `$`. The tests that
    //! need `ps` or `pgrep` to behave in a particular way put stand-ins first on
    //! `PATH`; when a stand-in `pgrep` finds nothing, nothing is signalled.

    use super::*;
    use crate::local::LocalSandboxProvider;
    use crate::{
        KillSignal, SandboxBackend, SandboxCreateConfig, SandboxExecResult, SandboxProvider,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use temps_agent_core::OnEventCallback;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;

    fn handle(name: &str) -> SandboxHandle {
        SandboxHandle {
            node_id: None,
            sandbox_id: name.to_string(),
            sandbox_name: name.to_string(),
            work_dir: std::env::current_dir().expect("current directory"),
            backend: SandboxBackend::Local,
            image: String::new(),
            conditions: Vec::new(),
        }
    }

    /// Whether `pid` runs: listed and not a zombie.
    async fn is_running(pid: u32) -> bool {
        let output = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .await
            .expect("run ps");
        let state = String::from_utf8_lossy(&output.stdout);
        let state = state.trim();
        !state.is_empty() && !state.starts_with('Z')
    }

    /// SIGKILL `pids` if they still run. Only ever given processes this test
    /// started.
    async fn kill_if_running(pids: &[u32]) {
        for pid in pids {
            if *pid > 1 && is_running(*pid).await {
                // SAFETY: kill(2) with a pid this test spawned and SIGKILL.
                unsafe {
                    libc::kill(*pid as i32, libc::SIGKILL);
                }
            }
        }
    }

    /// Write an executable stand-in for a tool into `dir`.
    fn stand_in(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write stand-in");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make stand-in executable");
    }

    /// Run the fence script itself, with `path` as its `PATH` and `env` added.
    async fn run_script(patterns: &[&str], path: &str, env: &[(&str, &str)]) -> (i32, String) {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(process_fence_script())
            .arg(PROCESS_FENCE_NAME)
            .args(patterns)
            .env("PATH", path);
        for (key, value) in env {
            command.env(key, value);
        }
        let output = tokio::time::timeout(PROCESS_FENCE_TIMEOUT, command.output())
            .await
            .expect("the fence script finishes within its timeout")
            .expect("run the fence script");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )
    }

    #[test]
    fn anchored_patterns_are_accepted() {
        let sandbox = handle("sbx-fence");
        validate_fence_patterns(
            &sandbox,
            &[
                r"(^|/)claude --print( |$)",
                r"(^|/)codex exec( |$)",
                r"(^|/)opencode run( |$)",
                "temps-fence-test-1-root$",
            ],
        )
        .expect("the harness patterns are anchored");
    }

    /// Patterns that would match nearly every process: anchored, but they match
    /// an empty or a generic command line.
    const CATCH_ALL_PATTERNS: [&str; 6] = ["^", "$", "^$", "^.*$", "^.", r"(^|/)sh( |$)"];

    #[test]
    fn empty_unanchored_catch_all_or_missing_patterns_are_refused() {
        let sandbox = handle("sbx-fence");
        let refusal = |patterns: &[&str]| {
            let error = validate_fence_patterns(&sandbox, patterns).expect_err("must be refused");
            let AgentError::Validation { message } = error else {
                panic!("expected a validation error for {patterns:?}, got {error:?}");
            };
            assert!(message.contains("sbx-fence"), "{message}");
            message
        };
        for patterns in [&[""][..], &["x"], &["claude --print"], &["^ok", ""]] {
            let message = refusal(patterns);
            assert!(message.contains("must be anchored"), "{message}");
        }
        for pattern in CATCH_ALL_PATTERNS {
            let message = refusal(&["^ok", pattern]);
            assert!(message.contains("generic command line"), "{message}");
            assert!(message.contains(&format!("{pattern:?}")), "{message}");
        }
        let message = refusal(&["^("]);
        assert!(message.contains("not a valid pattern"), "{message}");
        let AgentError::Validation { message } =
            validate_fence_patterns(&sandbox, &[]).expect_err("no pattern must be refused")
        else {
            panic!("expected a validation error for no pattern");
        };
        assert!(message.contains("no pattern"), "{message}");
    }

    #[test]
    fn failures_say_which_step_failed_and_what_the_script_saw() {
        let survived = process_fence_failure(70, "still running after SIGKILL: 41 42 \n");
        assert!(survived.contains("exit code 70"), "{survived}");
        assert!(survived.contains("after SIGKILL"), "{survived}");
        assert!(survived.contains("41 42"), "{survived}");
        assert!(process_fence_failure(72, "").contains("not anchored"));
        assert!(process_fence_failure(71, "").contains("pgrep"));
        assert!(process_fence_failure(9, "").contains("exited with code 9"));
    }

    /// A provider that records every command it is asked to run and runs none.
    struct ExecRecorder {
        commands: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait]
    impl SandboxProvider for ExecRecorder {
        async fn create(&self, _config: SandboxCreateConfig) -> Result<SandboxHandle, AgentError> {
            unreachable!("the fence never creates a sandbox")
        }
        async fn exec(
            &self,
            _handle: &SandboxHandle,
            cmd: Vec<String>,
            _env: HashMap<String, String>,
            _on_output: Option<OnEventCallback>,
        ) -> Result<SandboxExecResult, AgentError> {
            self.commands.lock().expect("commands").push(cmd);
            Ok(SandboxExecResult {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
        async fn is_alive(&self, _handle: &SandboxHandle) -> Result<bool, AgentError> {
            Ok(true)
        }
        async fn write_file(
            &self,
            _handle: &SandboxHandle,
            _path: &str,
            _content: &[u8],
            _mode: u32,
        ) -> Result<(), AgentError> {
            unreachable!("the fence never writes files")
        }
        async fn read_file(
            &self,
            _handle: &SandboxHandle,
            _path: &str,
        ) -> Result<Vec<u8>, AgentError> {
            unreachable!("the fence never reads files")
        }
        async fn write_directory(
            &self,
            _handle: &SandboxHandle,
            _local_dir: &Path,
            _target_path: &str,
        ) -> Result<(), AgentError> {
            unreachable!("the fence never writes directories")
        }
        async fn kill_processes(
            &self,
            _handle: &SandboxHandle,
            _pattern: &str,
            _signal: KillSignal,
        ) -> Result<(), AgentError> {
            unreachable!("the fence never calls kill_processes")
        }
        async fn destroy(&self, _handle: &SandboxHandle, _purge: bool) -> Result<(), AgentError> {
            unreachable!("the fence never destroys a sandbox")
        }
        async fn recover(&self, _run_id: i32) -> Result<Option<SandboxHandle>, AgentError> {
            Ok(None)
        }
        fn name(&self) -> &str {
            "exec-recorder"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn image_status(&self) -> Result<(bool, String), AgentError> {
            Ok((true, String::new()))
        }
        async fn rebuild_image(&self) -> Result<String, AgentError> {
            Ok(String::new())
        }
    }

    /// A refused pattern never reaches the sandbox: nothing is run in it at all.
    #[tokio::test]
    async fn a_refused_pattern_runs_nothing_in_the_sandbox() {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let provider = ExecRecorder {
            commands: commands.clone(),
        };
        let sandbox = handle("sbx-fence-refused");
        for patterns in [&[""][..], &["x"], &["^"], &["^.*$"], &[]] {
            let error = provider
                .fence_process_trees(&sandbox, patterns)
                .await
                .expect_err("must be refused");
            assert!(
                matches!(error, AgentError::Validation { .. }),
                "{patterns:?}: {error:?}"
            );
        }
        assert!(commands.lock().expect("commands").is_empty());

        provider
            .fence_process_trees(&sandbox, &[r"(^|/)claude --print( |$)"])
            .await
            .expect("an anchored pattern is fenced");
        let commands = commands.lock().expect("commands").clone();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0][..2], ["sh", "-c"]);
        assert_eq!(
            commands[0][3..],
            [PROCESS_FENCE_NAME, r"(^|/)claude --print( |$)"]
        );
    }

    /// The script refuses on its own too, before it lists a single process: a
    /// stray word in a pattern's place (the script run by hand with one argument
    /// too many), or a catch-all such as `^`, must not become "every process".
    #[tokio::test]
    async fn the_script_refuses_a_broad_pattern_before_listing_processes() {
        let tools = tempfile::tempdir().expect("stand-in directory");
        let log = tools.path().join("calls");
        for tool in ["pgrep", "ps"] {
            stand_in(
                tools.path(),
                tool,
                &format!("echo {tool} >> '{}'\nexit 1\n", log.display()),
            );
        }
        // The stand-ins come first; grep, which checks catch-alls, is the real one.
        let path = format!(
            "{}:{}",
            tools.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        for patterns in [&[""][..], &["x"], &["x", "^ok"], &[]] {
            let (code, _) = run_script(patterns, &path, &[]).await;
            assert_eq!(code, 72, "{patterns:?} must be refused");
        }
        for pattern in CATCH_ALL_PATTERNS {
            let (code, _) = run_script(&["^ok", pattern], &path, &[]).await;
            assert_eq!(code, 72, "{pattern:?} must be refused");
        }
        assert!(
            !log.exists(),
            "the script listed processes before refusing: {}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
    }

    /// A TERM-resistant root that starts a new child when it gets SIGTERM, during
    /// the grace: that child was never in the first freeze's tree. It must die
    /// with its parent, not be left behind as an orphan when the parent is
    /// killed.
    #[tokio::test]
    async fn a_child_started_during_the_term_grace_is_killed_with_its_parent() {
        let root_marker = format!("temps-fence-late-{}-root", std::process::id());
        let script = r#"trap 'sh -c "trap \"\" TERM; exec sleep 300" temps-fence-late-child & echo "$!"' TERM
    echo ready
    while :; do sleep 0.1; done"#;
        let mut root = Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg(&root_marker)
            .stdout(std::process::Stdio::piped())
            // The shell reports its children killed by SIGTERM on stderr.
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn TERM-resistant root");
        let root_pid = root.id().expect("root process id");
        let mut lines = BufReader::new(root.stdout.take().expect("root stdout")).lines();
        assert_eq!(
            lines
                .next_line()
                .await
                .expect("read root output")
                .as_deref(),
            Some("ready")
        );

        let provider = LocalSandboxProvider::new();
        let fenced = provider
            .fence_process_trees(&handle(&root_marker), &[&format!("{root_marker}$")])
            .await;

        // The root printed the late child's pid when it handled SIGTERM.
        let late_pid = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .ok()
            .and_then(|line| line.ok().flatten())
            .and_then(|line| line.trim().parse::<u32>().ok());
        let late_running = match late_pid {
            Some(pid) => is_running(pid).await,
            None => false,
        };
        kill_if_running(&[root_pid, late_pid.unwrap_or(0)]).await;
        let _ = root.wait().await;

        fenced.expect("the fence succeeds");
        let late_pid =
            late_pid.expect("the root handled SIGTERM during the grace and started a child");
        assert!(
            !late_running,
            "child {late_pid}, started during the TERM grace, survived the fence"
        );
    }

    /// A process is not gone when SIGKILL is sent: it still has to run its exit,
    /// which for a process with a large heap takes most of a second. Here `ps`
    /// keeps reporting the killed root as running for a second or two more; the
    /// fence must wait for it to be gone, not give up after a fixed pause.
    #[tokio::test]
    async fn the_fence_waits_for_a_killed_process_to_finish_exiting() {
        let marker = format!("temps-fence-slow-{}-root", std::process::id());
        let mut root = Command::new("sh")
            .arg("-c")
            .arg("trap '' TERM; while :; do sleep 1; done")
            .arg(&marker)
            .kill_on_drop(true)
            .spawn()
            .expect("spawn TERM-resistant root");
        let root_pid = root.id().expect("root process id");

        let tools = tempfile::tempdir().expect("stand-in directory");
        let lies = tools.path().join("lies");
        // ps, except that once the root has exited (or is a zombie) it is
        // reported running for FENCE_TEST_LIE_SECONDS more, counted from the
        // first such report: a slow exit measured in time, as a real one is, so
        // the test does not depend on how fast a loaded machine runs ps. The
        // first line of the log is when the lies began. The state is the last
        // column; a faked row is `pid ppid pgid state`.
        stand_in(
            tools.path(),
            "ps",
            r#"out=$(PATH="$FENCE_TEST_PATH" ps "$@"); status=$?
    case "$*" in
      *stat*) ;;
      *) printf '%s\n' "$out"; exit $status ;;
    esac
    state=$(printf '%s\n' "$out" | awk -v pid="$FENCE_TEST_PID" '$1 == pid { print $NF }')
    case "$state" in
      ""|Z*)
        now=$(date +%s)
        [ -f "$FENCE_TEST_LIES" ] || echo "$now" > "$FENCE_TEST_LIES"
        began=$(head -n 1 "$FENCE_TEST_LIES")
        if [ "$now" -lt $(( began + FENCE_TEST_LIE_SECONDS )) ]; then
          echo lie >> "$FENCE_TEST_LIES"
          printf '%s\n' "$out" | awk -v pid="$FENCE_TEST_PID" '$1 != pid'
          echo "$FENCE_TEST_PID 1 $FENCE_TEST_PID R"
          exit 0
        fi ;;
    esac
    printf '%s\n' "$out"
    exit $status
    "#,
        );
        let real_path = std::env::var("PATH").unwrap_or_default();
        let path = format!("{}:{real_path}", tools.path().display());
        let root_pid_text = root_pid.to_string();
        let lies_text = lies.to_string_lossy().into_owned();
        let (code, output) = run_script(
            &[&format!("{marker}$")],
            &path,
            &[
                ("FENCE_TEST_PATH", real_path.as_str()),
                ("FENCE_TEST_PID", root_pid_text.as_str()),
                ("FENCE_TEST_LIES", lies_text.as_str()),
                ("FENCE_TEST_LIE_SECONDS", "2"),
            ],
        )
        .await;
        let root_running = is_running(root_pid).await;
        kill_if_running(&[root_pid]).await;
        let _ = root.wait().await;

        assert_eq!(
            code, 0,
            "the fence gave up on a process still exiting: {output}"
        );
        let told = std::fs::read_to_string(&lies)
            .unwrap_or_default()
            .lines()
            .filter(|line| *line == "lie")
            .count();
        assert!(
            told > 0,
            "ps was never asked about the killed root while it was exiting"
        );
        assert!(!root_running, "the root survived the fence");
    }

    /// A TERM handler that starts a child and exits leaves that child with no
    /// parent in the tree: it is re-parented, and a walk by parent no longer
    /// finds it. It keeps the root's process group, and dies with the fence.
    #[tokio::test]
    async fn a_child_left_behind_by_an_exiting_parent_is_killed() {
        let root_marker = format!("temps-fence-orphan-{}-root", std::process::id());
        let script = r#"trap 'sh -c "trap \"\" TERM; exec sleep 300" temps-fence-orphan-child & echo "$!"; exit 0' TERM
    echo ready
    while :; do sleep 0.1; done"#;
        let mut root = Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg(&root_marker)
            // Its own process group, as a harness started from a shell or a
            // supervisor is: the group this test runs in is never fenced.
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn root");
        let root_pid = root.id().expect("root process id");
        let mut lines = BufReader::new(root.stdout.take().expect("root stdout")).lines();
        assert_eq!(
            lines
                .next_line()
                .await
                .expect("read root output")
                .as_deref(),
            Some("ready")
        );

        let provider = LocalSandboxProvider::new();
        let fenced = provider
            .fence_process_trees(&handle(&root_marker), &[&format!("{root_marker}$")])
            .await;

        let orphan_pid = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .ok()
            .and_then(|line| line.ok().flatten())
            .and_then(|line| line.trim().parse::<u32>().ok());
        let orphan_running = match orphan_pid {
            Some(pid) => is_running(pid).await,
            None => false,
        };
        kill_if_running(&[root_pid, orphan_pid.unwrap_or(0)]).await;
        let _ = root.wait().await;

        fenced.expect("the fence succeeds");
        let orphan_pid = orphan_pid.expect("the root handled SIGTERM and started a child");
        assert!(
            !orphan_running,
            "child {orphan_pid}, left behind by its exiting parent, survived the fence"
        );
    }

    /// `ps` lists the process ids first and reads each process's state after,
    /// so one snapshot can show a parent that has just exited without the child
    /// it started before exiting. Here the first snapshot that shows the root
    /// gone hides its child, as such a snapshot would; the fence must not take
    /// it as "nothing runs" and leave the child alive.
    #[tokio::test]
    async fn a_snapshot_that_misses_an_exiting_parents_child_is_not_believed() {
        let root_marker = format!("temps-fence-torn-{}-root", std::process::id());
        let script = r#"trap 'sh -c "trap \"\" TERM; exec sleep 300" temps-fence-torn-child & echo "$!"; exit 0' TERM
    echo ready
    while :; do sleep 0.1; done"#;
        let mut root = Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg(&root_marker)
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn root");
        let root_pid = root.id().expect("root process id");
        let mut lines = BufReader::new(root.stdout.take().expect("root stdout")).lines();
        assert_eq!(
            lines
                .next_line()
                .await
                .expect("read root output")
                .as_deref(),
            Some("ready")
        );

        let tools = tempfile::tempdir().expect("stand-in directory");
        let hidden = tools.path().join("hidden");
        // ps, except that the first table showing the root exited (or a
        // zombie) leaves out its children and its group, whose ids it writes
        // to FENCE_TEST_HIDDEN. Rows are `pid ppid pgid state`.
        stand_in(
            tools.path(),
            "ps",
            r#"out=$(PATH="$FENCE_TEST_PATH" ps "$@"); status=$?
    state=$(printf '%s\n' "$out" | awk -v pid="$FENCE_TEST_PID" '$1 == pid { print $NF }')
    case "$state" in
      ""|Z*)
        if [ ! -f "$FENCE_TEST_HIDDEN" ]; then
          printf '%s\n' "$out" | awk -v pid="$FENCE_TEST_PID" \
            '$1 != pid && ($2 == pid || $3 == pid) { print $1 }' > "$FENCE_TEST_HIDDEN"
          printf '%s\n' "$out" | awk -v pid="$FENCE_TEST_PID" \
            '$1 == pid || ($2 != pid && $3 != pid)'
          exit $status
        fi ;;
    esac
    printf '%s\n' "$out"
    exit $status
    "#,
        );
        let real_path = std::env::var("PATH").unwrap_or_default();
        let path = format!("{}:{real_path}", tools.path().display());
        let root_pid_text = root_pid.to_string();
        let hidden_text = hidden.to_string_lossy().into_owned();
        let (code, output) = run_script(
            &[&format!("{root_marker}$")],
            &path,
            &[
                ("FENCE_TEST_PATH", real_path.as_str()),
                ("FENCE_TEST_PID", root_pid_text.as_str()),
                ("FENCE_TEST_HIDDEN", hidden_text.as_str()),
            ],
        )
        .await;

        let child_pid = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .ok()
            .and_then(|line| line.ok().flatten())
            .and_then(|line| line.trim().parse::<u32>().ok());
        let child_running = match child_pid {
            Some(pid) => is_running(pid).await,
            None => false,
        };
        kill_if_running(&[root_pid, child_pid.unwrap_or(0)]).await;
        let _ = root.wait().await;

        assert_eq!(code, 0, "the fence failed: {output}");
        let child_pid = child_pid.expect("the root handled SIGTERM and started a child");
        let hid = std::fs::read_to_string(&hidden).unwrap_or_default();
        assert!(
            hid.split_whitespace()
                .any(|pid| pid == child_pid.to_string()),
            "the stand-in never hid child {child_pid} (hid: {hid:?})"
        );
        assert!(
            !child_running,
            "child {child_pid}, missing from one snapshot as its parent exited, survived the fence"
        );
    }

    /// The same torn snapshot, at the freeze after the grace: a survivor that
    /// starts a child and exits just as the grace ends is gone when the fence
    /// stops the survivors, and the first table that shows it gone can miss
    /// the child. Here `ps` reports the exited root still running, its child
    /// hidden, until the grace is over, then shows the root gone with the
    /// child still hidden once.
    #[tokio::test]
    async fn a_survivor_that_exits_as_the_grace_ends_does_not_hide_its_child() {
        let root_marker = format!("temps-fence-late-exit-{}-root", std::process::id());
        let script = r#"trap 'sh -c "trap \"\" TERM; exec sleep 300" temps-fence-late-exit-child & echo "$!"; exit 0' TERM
    echo ready
    while :; do sleep 0.1; done"#;
        let mut root = Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg(&root_marker)
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn root");
        let root_pid = root.id().expect("root process id");
        let mut lines = BufReader::new(root.stdout.take().expect("root stdout")).lines();
        assert_eq!(
            lines
                .next_line()
                .await
                .expect("read root output")
                .as_deref(),
            Some("ready")
        );

        let tools = tempfile::tempdir().expect("stand-in directory");
        let log = tools.path().join("log");
        // ps, except that once the root has exited it is reported running,
        // with its children and group left out, for FENCE_TEST_LIE_SECONDS
        // (longer than the grace) counted from the first such table; the next
        // table shows the root gone and still leaves them out. The first line
        // of the log is when the lies began. Rows are `pid ppid pgid state`.
        stand_in(
            tools.path(),
            "ps",
            r#"out=$(PATH="$FENCE_TEST_PATH" ps "$@"); status=$?
    hide() { printf '%s\n' "$out" | awk -v pid="$FENCE_TEST_PID" '$1 == pid || ($2 != pid && $3 != pid)'; }
    state=$(printf '%s\n' "$out" | awk -v pid="$FENCE_TEST_PID" '$1 == pid { print $NF }')
    case "$state" in
      ""|Z*)
        now=$(date +%s)
        [ -f "$FENCE_TEST_LOG" ] || echo "$now" > "$FENCE_TEST_LOG"
        began=$(head -n 1 "$FENCE_TEST_LOG")
        if [ "$now" -lt $(( began + FENCE_TEST_LIE_SECONDS )) ]; then
          echo lie >> "$FENCE_TEST_LOG"
          hide | awk -v pid="$FENCE_TEST_PID" '$1 != pid'
          echo "$FENCE_TEST_PID 1 $FENCE_TEST_PID S"
          exit 0
        fi
        if ! grep -q '^torn$' "$FENCE_TEST_LOG"; then
          echo torn >> "$FENCE_TEST_LOG"
          hide
          exit $status
        fi ;;
    esac
    printf '%s\n' "$out"
    exit $status
    "#,
        );
        let real_path = std::env::var("PATH").unwrap_or_default();
        let path = format!("{}:{real_path}", tools.path().display());
        let root_pid_text = root_pid.to_string();
        let log_text = log.to_string_lossy().into_owned();
        let lie_seconds = (GRACE_SECONDS + 2).to_string();
        let (code, output) = run_script(
            &[&format!("{root_marker}$")],
            &path,
            &[
                ("FENCE_TEST_PATH", real_path.as_str()),
                ("FENCE_TEST_PID", root_pid_text.as_str()),
                ("FENCE_TEST_LOG", log_text.as_str()),
                ("FENCE_TEST_LIE_SECONDS", lie_seconds.as_str()),
            ],
        )
        .await;

        let child_pid = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .ok()
            .and_then(|line| line.ok().flatten())
            .and_then(|line| line.trim().parse::<u32>().ok());
        let child_running = match child_pid {
            Some(pid) => is_running(pid).await,
            None => false,
        };
        kill_if_running(&[root_pid, child_pid.unwrap_or(0)]).await;
        let _ = root.wait().await;

        assert_eq!(code, 0, "the fence failed: {output}");
        let child_pid = child_pid.expect("the root handled SIGTERM and started a child");
        let told = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            told.lines().any(|line| line == "torn"),
            "the stand-in never showed the root gone with its child hidden: {told:?}"
        );
        assert!(
            !child_running,
            "child {child_pid}, left by a survivor that exited as the grace ended, survived the fence"
        );
    }

    /// On a busy host a process can go unscheduled for seconds after SIGSTOP,
    /// so its stop shows late. The fence must not fail for it, and must still
    /// kill what it started. Here `ps` never shows the root stopped, and hides
    /// the root's child and group while the root lives, as if the child were
    /// started after the last search; the fence must find it once the root
    /// is killed.
    #[tokio::test]
    async fn a_process_that_never_shows_stopped_is_killed_with_what_it_started() {
        let root_marker = format!("temps-fence-unstopped-{}-root", std::process::id());
        let script = r#"trap '' TERM
    sh -c "trap '' TERM; exec sleep 300" temps-fence-unstopped-child &
    echo "$!"
    while :; do sleep 1; done"#;
        let mut root = Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg(&root_marker)
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn root");
        let root_pid = root.id().expect("root process id");
        let mut lines = BufReader::new(root.stdout.take().expect("root stdout")).lines();
        let child_pid: u32 = lines
            .next_line()
            .await
            .expect("read root output")
            .and_then(|line| line.trim().parse().ok())
            .expect("the root started a child");

        let tools = tempfile::tempdir().expect("stand-in directory");
        let log = tools.path().join("log");
        // ps, except that while the root lives it is never shown stopped, and
        // its children and group are left out. Each table that hid a stop
        // adds a line to FENCE_TEST_LOG. Rows are `pid ppid pgid state`.
        stand_in(
            tools.path(),
            "ps",
            r#"out=$(PATH="$FENCE_TEST_PATH" ps "$@"); status=$?
    case "$*" in
      *stat*) ;;
      *) printf '%s\n' "$out"; exit $status ;;
    esac
    state=$(printf '%s\n' "$out" | awk -v pid="$FENCE_TEST_PID" '$1 == pid { print $NF }')
    case "$state" in
      ""|Z*) printf '%s\n' "$out" ;;
      *)
        case "$state" in T*) echo unstopped >> "$FENCE_TEST_LOG" ;; esac
        printf '%s\n' "$out" | awk -v pid="$FENCE_TEST_PID" '
          $1 == pid { if ($NF ~ /^T/) $NF = "S"; print; next }
          $2 == pid || $3 == pid { next }
          { print }' ;;
    esac
    exit $status
    "#,
        );
        let real_path = std::env::var("PATH").unwrap_or_default();
        let path = format!("{}:{real_path}", tools.path().display());
        let root_pid_text = root_pid.to_string();
        let log_text = log.to_string_lossy().into_owned();
        let (code, output) = run_script(
            &[&format!("{root_marker}$")],
            &path,
            &[
                ("FENCE_TEST_PATH", real_path.as_str()),
                ("FENCE_TEST_PID", root_pid_text.as_str()),
                ("FENCE_TEST_LOG", log_text.as_str()),
            ],
        )
        .await;
        let root_running = is_running(root_pid).await;
        let child_running = is_running(child_pid).await;
        kill_if_running(&[root_pid, child_pid]).await;
        let _ = root.wait().await;

        assert_eq!(code, 0, "the fence failed: {output}");
        let told = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            told.lines().any(|line| line == "unstopped"),
            "the stand-in never hid the root's stop"
        );
        assert!(!root_running, "the root survived the fence");
        assert!(
            !child_running,
            "child {child_pid}, started by a root that never showed stopped, survived the fence"
        );
    }

    /// A `ps` that stops working part way through must fail the fence. Read as
    /// an empty process table it would mean "nothing runs", and the fence would
    /// report success with the tree still running.
    #[tokio::test]
    async fn a_process_table_that_cannot_be_read_fails_the_fence() {
        let marker = format!("temps-fence-blind-{}-root", std::process::id());
        let mut root = Command::new("sh")
            .arg("-c")
            .arg("trap '' TERM; while :; do sleep 1; done")
            .arg(&marker)
            .kill_on_drop(true)
            .spawn()
            .expect("spawn TERM-resistant root");
        let root_pid = root.id().expect("root process id");

        let tools = tempfile::tempdir().expect("stand-in directory");
        let calls = tools.path().join("calls");
        // ps answers its first call and fails every later one.
        stand_in(
            tools.path(),
            "ps",
            r#"echo call >> "$FENCE_TEST_CALLS"
    [ "$(( $(wc -l < "$FENCE_TEST_CALLS") ))" -le 1 ] || exit 1
    PATH="$FENCE_TEST_PATH" exec ps "$@"
    "#,
        );
        let real_path = std::env::var("PATH").unwrap_or_default();
        let path = format!("{}:{real_path}", tools.path().display());
        let calls_text = calls.to_string_lossy().into_owned();
        let (code, output) = run_script(
            &[&format!("{marker}$")],
            &path,
            &[
                ("FENCE_TEST_PATH", real_path.as_str()),
                ("FENCE_TEST_CALLS", calls_text.as_str()),
            ],
        )
        .await;
        kill_if_running(&[root_pid]).await;
        let _ = root.wait().await;

        assert_eq!(
            code, 71,
            "a fence that could not read the process table must fail: {output}"
        );
    }
}
