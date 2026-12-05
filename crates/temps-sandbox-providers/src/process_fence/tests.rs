// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every process these tests signal is one the test started itself and finds
//! by a marker unique to this test process, anchored with `$`. The tests that
//! need `ps` or `pgrep` to behave in a particular way put stand-ins first on
//! `PATH`; when a stand-in `pgrep` finds nothing, nothing is signalled.

use super::*;
use crate::local::LocalSandboxProvider;
use crate::{KillSignal, SandboxBackend, SandboxCreateConfig, SandboxExecResult, SandboxProvider};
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
    assert!(process_fence_failure(73, "").contains("did not stop"));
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
    async fn read_file(&self, _handle: &SandboxHandle, _path: &str) -> Result<Vec<u8>, AgentError> {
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
    let late_pid = late_pid.expect("the root handled SIGTERM during the grace and started a child");
    assert!(
        !late_running,
        "child {late_pid}, started during the TERM grace, survived the fence"
    );
}

/// A process is not gone when SIGKILL is sent: it still has to run its exit,
/// which for a process with a large heap takes most of a second. Here `ps`
/// keeps reporting the killed root as running for a few more calls; the fence
/// must wait for it to be gone, not give up after a fixed pause.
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
    // reported running for FENCE_TEST_POLLS more calls that ask for states.
    // The state is the last column; a faked row is `pid ppid pgid state`.
    stand_in(
        tools.path(),
        "ps",
        r#"out=$(PATH="$FENCE_TEST_PATH" ps "$@"); status=$?
case "$*" in
  *stat*) ;;
  *) printf '%s\n' "$out"; exit $status ;;
esac
case "$*" in
  *-p*)
    case " $* " in
      *" $FENCE_TEST_PID "*) state=$(printf '%s' "$out" | tr -d ' ') ;;
      *) printf '%s\n' "$out"; exit $status ;;
    esac ;;
  *) state=$(printf '%s\n' "$out" | awk -v pid="$FENCE_TEST_PID" '$1 == pid { print $NF }') ;;
esac
told=0
[ -f "$FENCE_TEST_LIES" ] && told=$(( $(wc -l < "$FENCE_TEST_LIES") ))
case "$state" in
  ""|Z*)
    if [ "$told" -lt "$FENCE_TEST_POLLS" ]; then
      echo lie >> "$FENCE_TEST_LIES"
      case "$*" in
        *-p*) echo R ;;
        *) printf '%s\n' "$out" | awk -v pid="$FENCE_TEST_PID" '$1 != pid'
           echo "$FENCE_TEST_PID 1 $FENCE_TEST_PID R" ;;
      esac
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
            ("FENCE_TEST_POLLS", "5"),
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
        .count();
    assert_eq!(told, 5, "ps reported the killed root running {told} times");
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
