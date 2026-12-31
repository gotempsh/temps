// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Interactive container shells, shared by the control plane (local Docker)
//! and the worker agent so both start, report on and end a shell identically.
//!
//! Docker does not end an exec when the client attached to it goes away: a
//! closed browser tab leaves the shell, and whatever it was running, alive in
//! the container. On a worker it also keeps the container's operation slot, so
//! the next terminal is refused. Docker has no API to signal an exec either,
//! so every shell carries a unique environment marker, inherited by everything
//! it starts, that [`hang_up`] uses to find the session's processes.

use bollard::exec::StartExecOptions;
use bollard::models::{ExecConfig, ExecInspectResponse};
use bollard::Docker;
use std::time::Duration;

/// Environment variable marking the processes of one terminal session.
const SESSION_ENV: &str = "TEMPS_TERMINAL_SESSION";

/// Exec configuration for an interactive shell: bash when the image has it,
/// `sh` otherwise.
pub fn exec_config(session_id: &str) -> ExecConfig {
    ExecConfig {
        attach_stdin: Some(true),
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        tty: Some(true),
        env: Some(vec![
            "TERM=xterm-256color".to_string(),
            format!("{SESSION_ENV}={session_id}"),
        ]),
        cmd: Some(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi".to_string(),
        ]),
        ..Default::default()
    }
}

/// How often [`hang_up`] looks at the shell before it gives up, waiting
/// [`HANG_UP_FIRST_WAIT`] and then twice as long each time: about 6 seconds.
const HANG_UP_ATTEMPTS: u32 = 6;
const HANG_UP_FIRST_WAIT: Duration = Duration::from_millis(100);

/// How long [`hang_up`] waits for a shell that Docker accepted and has not
/// started, and how often it looks. A loaded engine takes seconds.
const START_WAIT: Duration = Duration::from_secs(60);
const START_POLL: Duration = Duration::from_millis(250);

/// End a session whose client is gone by sending its processes the SIGHUP a
/// closed terminal window would. Processes that ignore it (`nohup`) keep
/// running, as they would on any host.
///
/// Docker accepts the attachment before it has started the shell, so a client
/// that leaves at once leaves a shell that is still to appear. This therefore
/// repeats until Docker reports the shell's exit code, and returns whether it
/// did: `false` means the shell may still be running, or yet to start.
pub async fn hang_up(
    docker: &Docker,
    container_id: &str,
    exec_id: &str,
    session_id: &str,
) -> Result<bool, bollard::errors::Error> {
    hang_up_started_within(START_WAIT, docker, container_id, exec_id, session_id).await
}

async fn hang_up_started_within(
    start_wait: Duration,
    docker: &Docker,
    container_id: &str,
    exec_id: &str,
    session_id: &str,
) -> Result<bool, bollard::errors::Error> {
    let start_by = tokio::time::Instant::now() + start_wait;
    let mut wait = HANG_UP_FIRST_WAIT;
    let mut attempts = 0;
    loop {
        let shell = docker.inspect_exec(exec_id).await?;
        if has_exited(&shell) {
            return Ok(true);
        }
        if shell.running == Some(true) {
            if attempts == HANG_UP_ATTEMPTS {
                return Ok(false);
            }
            attempts += 1;
            signal_session(docker, container_id, session_id).await?;
            tokio::time::sleep(wait).await;
            wait *= 2;
        } else if tokio::time::Instant::now() >= start_by {
            return Ok(false);
        } else {
            tokio::time::sleep(START_POLL).await;
        }
    }
}

/// A shell that has not started is not running either, but has no exit code.
fn has_exited(shell: &ExecInspectResponse) -> bool {
    shell.running != Some(true) && shell.exit_code.is_some()
}

async fn signal_session(
    docker: &Docker,
    container_id: &str,
    session_id: &str,
) -> Result<(), bollard::errors::Error> {
    let exec = docker
        .create_exec(
            container_id,
            ExecConfig {
                cmd: Some(hang_up_command(session_id)),
                ..Default::default()
            },
        )
        .await?;
    docker
        .start_exec(
            &exec.id,
            Some(StartExecOptions {
                detach: true,
                ..Default::default()
            }),
        )
        .await?;
    Ok(())
}

/// Runs in the container as the shell's own user. SIGCONT follows so a
/// suspended job gets to act on the SIGHUP. Processes whose environment is
/// unreadable are skipped. The id is an argument, never part of the script.
///
/// It uses only what the shell itself provides, because an image that has a
/// shell may have none of the usual tools. `read` skips the NULs that separate
/// the variables, so the marker is looked for anywhere in what it returns.
fn hang_up_command(session_id: &str) -> Vec<String> {
    let script = format!(
        r#"found=
for p in /proc/[0-9]*; do
  while IFS= read -r line || [ -n "$line" ]; do
    case $line in *"{SESSION_ENV}=$1"*) found="$found ${{p#/proc/}}"; break ;; esac
  done <"$p/environ"
done 2>/dev/null
[ -z "$found" ] && exit 0
kill -HUP $found 2>/dev/null
kill -CONT $found 2>/dev/null
exit 0"#
    );
    vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        script,
        "sh".to_string(),
        session_id.to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        docker_or_skip, remove_container, start_container, start_sleeping_container,
    };
    use bollard::exec::StartExecResults;
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn hang_up_passes_the_session_id_as_an_argument_only() {
        let command = hang_up_command("session-1; reboot");
        assert_eq!(
            command.last().map(String::as_str),
            Some("session-1; reboot")
        );
        assert!(!command[2].contains("session-1"));
    }

    /// Opens a shell, types `input`, then drops the connection.
    async fn abandoned_shell(
        docker: &Docker,
        container_id: &str,
        session_id: &str,
        input: &str,
    ) -> String {
        let exec = docker
            .create_exec(container_id, exec_config(session_id))
            .await
            .expect("create terminal exec");
        let started = docker
            .start_exec(
                &exec.id,
                Some(StartExecOptions {
                    detach: false,
                    tty: true,
                    ..Default::default()
                }),
            )
            .await
            .expect("start terminal exec");
        let StartExecResults::Attached {
            mut output,
            input: mut stdin,
        } = started
        else {
            panic!("terminal exec started detached");
        };
        // Reading the prompt proves the shell is up before input is sent.
        tokio::time::timeout(Duration::from_secs(10), output.next())
            .await
            .expect("shell printed a prompt");
        stdin
            .write_all(input.as_bytes())
            .await
            .expect("type into the shell");
        tokio::time::sleep(Duration::from_millis(500)).await;
        exec.id
    }

    /// An image can have a shell and none of the tools around it.
    #[tokio::test]
    async fn hang_up_needs_nothing_but_the_shell() {
        let Some(docker) = docker_or_skip("hang_up_needs_nothing_but_the_shell").await else {
            return;
        };
        // Whatever runs in this container finds no command by its name.
        let container = start_container(
            &docker,
            "hang-up-bare",
            &["/bin/sleep", "300"],
            &["PATH=/none"],
        )
        .await;
        let exec = docker
            .create_exec(
                &container,
                ExecConfig {
                    // The launcher of `exec_config` looks its shell up in PATH.
                    cmd: Some(vec!["/bin/sh".to_string()]),
                    ..exec_config("bare")
                },
            )
            .await;
        let hung_up = match &exec {
            Ok(exec) => {
                let started = docker.start_exec(&exec.id, detached_tty()).await;
                started
                    .map(|_| ())
                    .and(hang_up(&docker, &container, &exec.id, "bare").await)
            }
            Err(_) => Ok(false),
        };

        remove_container(&docker, &container).await;

        exec.expect("create the shell");
        assert!(hung_up.expect("hang up the shell"), "the shell must exit");
    }

    /// Reporting such a shell as ended would hide one that then starts.
    #[tokio::test]
    async fn a_shell_that_has_not_started_is_not_reported_as_ended() {
        let Some(docker) =
            docker_or_skip("a_shell_that_has_not_started_is_not_reported_as_ended").await
        else {
            return;
        };
        let container = start_sleeping_container(&docker, "hang-up-unstarted").await;
        let exec = docker
            .create_exec(&container, exec_config("unstarted"))
            .await;
        let hung_up = match &exec {
            Ok(exec) => {
                let wait = Duration::from_millis(500);
                hang_up_started_within(wait, &docker, &container, &exec.id, "unstarted").await
            }
            Err(_) => Ok(true),
        };

        remove_container(&docker, &container).await;

        exec.expect("create the shell");
        assert!(!hung_up.expect("look at the shell"));
    }

    fn detached_tty() -> Option<StartExecOptions> {
        Some(StartExecOptions {
            detach: true,
            tty: true,
            ..Default::default()
        })
    }

    async fn is_running(docker: &Docker, exec_id: &str) -> bool {
        docker
            .inspect_exec(exec_id)
            .await
            .expect("inspect terminal exec")
            .running
            == Some(true)
    }

    async fn stops_soon(docker: &Docker, exec_id: &str) -> bool {
        for _ in 0..50 {
            if !is_running(docker, exec_id).await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    #[tokio::test]
    async fn hang_up_ends_only_the_abandoned_session() {
        let Some(docker) = docker_or_skip("hang_up_ends_only_the_abandoned_session").await else {
            return;
        };
        let container = start_sleeping_container(&docker, "hang-up").await;

        let abandoned = abandoned_shell(&docker, &container, "abandoned", "sleep 250\n").await;
        let other = abandoned_shell(&docker, &container, "other", "").await;
        let survived_disconnect = is_running(&docker, &abandoned).await;

        let hang_up_result = hang_up(&docker, &container, &abandoned, "abandoned").await;
        let stopped = stops_soon(&docker, &abandoned).await;
        let other_running = is_running(&docker, &other).await;
        let repeated = hang_up(&docker, &container, &abandoned, "abandoned").await;

        remove_container(&docker, &container).await;

        assert!(
            survived_disconnect,
            "Docker now ends abandoned execs itself; hang_up may be unnecessary"
        );
        assert!(hang_up_result.expect("hang up the abandoned session"));
        assert!(stopped, "the abandoned shell must exit");
        assert!(other_running, "other sessions must be left alone");
        assert!(repeated.expect("hanging up an exited session is a no-op"));
    }

    /// Docker answers the attachment before the shell exists, so a client can
    /// be gone before there is anything to signal, by longer than a running
    /// shell gets to react.
    #[tokio::test]
    async fn hang_up_ends_a_shell_that_starts_after_its_client_left() {
        let Some(docker) =
            docker_or_skip("hang_up_ends_a_shell_that_starts_after_its_client_left").await
        else {
            return;
        };
        let container = start_sleeping_container(&docker, "hang-up-late").await;
        let exec = docker
            .create_exec(&container, exec_config("late"))
            .await
            .expect("create terminal exec");

        let (hung_up, started) =
            tokio::join!(hang_up(&docker, &container, &exec.id, "late"), async {
                tokio::time::sleep(Duration::from_secs(7)).await;
                docker.start_exec(&exec.id, detached_tty()).await
            });
        let running = is_running(&docker, &exec.id).await;

        remove_container(&docker, &container).await;

        started.expect("start terminal exec");
        assert!(hung_up.expect("hang up the late session"));
        assert!(!running, "the late shell must exit");
    }
}
