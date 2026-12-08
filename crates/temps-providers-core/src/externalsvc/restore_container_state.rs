// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Telling a restore's container that stopped running apart from one that
//! cannot reach the backup's store.
//!
//! While a restore waits for its container to route to the store, every
//! probe runs inside that container. A container whose server exits on
//! start (a restored configuration naming a file that is not there, say)
//! refuses every probe, and the wait used to report that as a store it
//! could not resolve. [`stopped_container_error`] reads the container's
//! state instead, and returns what it found with its last log lines.

use bollard::models::{ContainerInspectResponse, ContainerStateStatusEnum};
use bollard::query_parameters::{InspectContainerOptions, LogsOptions};
use bollard::Docker;
use futures::StreamExt;
use std::time::Duration;

use super::exec_util::keep_tail;
use super::RestoreNetworkError;

/// Log lines read from a container that stopped running.
pub const STOPPED_CONTAINER_LOG_LINES: &str = "20";

/// Most bytes of those lines kept in the error (the end of them).
pub const STOPPED_CONTAINER_LOG_BYTES: usize = 4096;

/// Bound on each Docker call made to read the state, so a daemon that hangs
/// cannot hold the restore past its own deadline.
const DOCKER_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// What a stopped or crash-looping container reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoppedContainer {
    /// Docker's status: `exited`, `restarting`, `dead`, or `running` again
    /// after a restart.
    pub status: String,
    /// Exit code of its last run, when it has ended one.
    pub exit_code: Option<i64>,
    /// Restarts since `restarts_before` was read; `0` when that baseline
    /// was unknown.
    pub restarts: i64,
}

/// `Some` when `inspect` shows a container that is not serving: it exited,
/// is dead or being removed, is restarting, or has restarted since its
/// restart count was `restarts_before`. A container that is running and has
/// not restarted, or was created and not started yet, is `None`. With no
/// baseline (`None`: it could not be read), only the current status counts:
/// restarts from before the wait never look like new ones.
pub fn stopped_container(
    inspect: &ContainerInspectResponse,
    restarts_before: Option<i64>,
) -> Option<StoppedContainer> {
    let state = inspect.state.as_ref();
    let status = state.and_then(|state| state.status);
    let restarts = restarts_before
        .map(|before| {
            inspect
                .restart_count
                .unwrap_or(0)
                .saturating_sub(before)
                .max(0)
        })
        .unwrap_or(0);
    let stopped = matches!(
        status,
        Some(
            ContainerStateStatusEnum::EXITED
                | ContainerStateStatusEnum::DEAD
                | ContainerStateStatusEnum::REMOVING
                | ContainerStateStatusEnum::RESTARTING
                | ContainerStateStatusEnum::STOPPING
        )
    ) || state.and_then(|state| state.restarting) == Some(true);
    if !stopped && restarts == 0 {
        return None;
    }
    let status = status
        .filter(|status| *status != ContainerStateStatusEnum::EMPTY)
        .map(|status| status.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    // Docker reports 0 for a container that never ended a run; a zero is
    // kept only when a run did end: the status says so, it restarted, or it
    // has a finish time.
    let ended_a_run = matches!(status.as_str(), "exited" | "dead" | "restarting")
        || restarts > 0
        || inspect.restart_count.unwrap_or(0) > 0
        || state
            .and_then(|state| state.finished_at.as_deref())
            .is_some_and(finished_at_is_set);
    // A container running again after a restart has its exit code reset to
    // 0 by Docker: it describes no run that ended, so it is left out.
    let exit_code = state
        .and_then(|state| state.exit_code)
        .filter(|code| *code != 0 || ended_a_run)
        .filter(|_| status != "running");
    Some(StoppedContainer {
        status,
        exit_code,
        restarts,
    })
}

/// Docker's `FinishedAt` of a container that never finished a run is its
/// zero time, `0001-01-01T00:00:00Z`.
fn finished_at_is_set(finished_at: &str) -> bool {
    !finished_at.is_empty() && !finished_at.starts_with("0001-01-01")
}

/// `status`, exit code and restarts, as an error reads them:
/// `restarting, last exit code 1, restarted 3 times while Temps waited for
/// it`.
pub fn describe_stopped(status: &str, exit_code: &Option<i64>, restarts: &i64) -> String {
    let mut text = status.to_string();
    if let Some(code) = exit_code {
        text.push_str(&format!(", last exit code {code}"));
    }
    match restarts {
        0 => {}
        1 => text.push_str(", restarted once while Temps waited for it"),
        n => text.push_str(&format!(", restarted {n} times while Temps waited for it")),
    }
    text
}

/// The restart count of `container` now, the baseline
/// [`stopped_container_error`] compares against; `None` when it cannot be
/// read.
pub async fn restart_count(docker: &Docker, container: &str) -> Option<i64> {
    inspect(docker, container)
        .await
        .map(|inspect| inspect.restart_count.unwrap_or(0))
}

/// [`RestoreNetworkError::ContainerNotRunning`] for `container` when it is
/// not serving ([`stopped_container`]), with its last log lines. `None`
/// when it is running, or its state cannot be read: the caller keeps the
/// failure it already has.
pub async fn stopped_container_error(
    docker: &Docker,
    container: &str,
    restarts_before: Option<i64>,
) -> Option<RestoreNetworkError> {
    let (stopped, last_logs) = stopped_container_report(docker, container, restarts_before).await?;
    Some(RestoreNetworkError::ContainerNotRunning {
        container: container.to_string(),
        status: stopped.status,
        exit_code: stopped.exit_code,
        restarts: stopped.restarts,
        last_logs,
    })
}

/// What [`stopped_container`] found for `container`, and its last log
/// lines; `None` when it is serving or its state cannot be read. For a
/// caller outside a restore (waiting for a container's health, say).
pub async fn stopped_container_report(
    docker: &Docker,
    container: &str,
    restarts_before: Option<i64>,
) -> Option<(StoppedContainer, String)> {
    let inspect = inspect(docker, container).await?;
    let stopped = stopped_container(&inspect, restarts_before)?;
    Some((stopped, last_log_lines(docker, container).await))
}

async fn inspect(docker: &Docker, container: &str) -> Option<ContainerInspectResponse> {
    match tokio::time::timeout(
        DOCKER_CALL_TIMEOUT,
        docker.inspect_container(container, None::<InspectContainerOptions>),
    )
    .await
    {
        Ok(Ok(inspect)) => Some(inspect),
        Ok(Err(error)) => {
            tracing::debug!(container, %error, "Could not inspect the restore's container");
            None
        }
        Err(_) => {
            tracing::debug!(container, "Inspecting the restore's container timed out");
            None
        }
    }
}

/// The last [`STOPPED_CONTAINER_LOG_LINES`] lines `container` wrote,
/// trimmed to [`STOPPED_CONTAINER_LOG_BYTES`], or a note saying why there
/// are none.
async fn last_log_lines(docker: &Docker, container: &str) -> String {
    let mut stream = docker.logs(
        container,
        Some(LogsOptions {
            stdout: true,
            stderr: true,
            tail: STOPPED_CONTAINER_LOG_LINES.to_string(),
            ..Default::default()
        }),
    );
    let mut tail = String::new();
    let read = tokio::time::timeout(DOCKER_CALL_TIMEOUT, async {
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => keep_tail(&mut tail, &chunk.to_string(), STOPPED_CONTAINER_LOG_BYTES),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    })
    .await;
    let note = match read {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(format!("(could not read the rest of its logs: {error})")),
        Err(_) => Some("(reading its logs timed out)".to_string()),
    };
    let mut text = tail.trim_end().to_string();
    if text.is_empty() {
        text = "(it wrote no log lines)".to_string();
    }
    if let Some(note) = note {
        text.push('\n');
        text.push_str(&note);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::ContainerState;

    fn inspected(
        status: ContainerStateStatusEnum,
        exit_code: i64,
        restart_count: i64,
    ) -> ContainerInspectResponse {
        ContainerInspectResponse {
            restart_count: Some(restart_count),
            state: Some(ContainerState {
                status: Some(status),
                running: Some(status == ContainerStateStatusEnum::RUNNING),
                restarting: Some(status == ContainerStateStatusEnum::RESTARTING),
                exit_code: Some(exit_code),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_running_container_that_never_restarted_is_not_stopped() {
        let inspect = inspected(ContainerStateStatusEnum::RUNNING, 0, 2);
        assert_eq!(stopped_container(&inspect, Some(2)), None);
        let created = inspected(ContainerStateStatusEnum::CREATED, 0, 0);
        assert_eq!(stopped_container(&created, Some(0)), None);
    }

    #[test]
    fn a_crash_looping_container_is_stopped_with_its_exit_code_and_restarts() {
        let inspect = inspected(ContainerStateStatusEnum::RESTARTING, 1, 5);
        assert_eq!(
            stopped_container(&inspect, Some(2)),
            Some(StoppedContainer {
                status: "restarting".to_string(),
                exit_code: Some(1),
                restarts: 3,
            })
        );
    }

    #[test]
    fn a_container_running_again_after_a_restart_is_stopped() {
        // Docker resets the exit code of a container running again, so the
        // one it reports names no run that ended.
        let inspect = inspected(ContainerStateStatusEnum::RUNNING, 0, 1);
        assert_eq!(
            stopped_container(&inspect, Some(0)),
            Some(StoppedContainer {
                status: "running".to_string(),
                exit_code: None,
                restarts: 1,
            })
        );
    }

    #[test]
    fn an_exited_container_keeps_even_a_zero_exit_code() {
        let inspect = inspected(ContainerStateStatusEnum::EXITED, 0, 0);
        assert_eq!(
            stopped_container(&inspect, Some(0)),
            Some(StoppedContainer {
                status: "exited".to_string(),
                exit_code: Some(0),
                restarts: 0,
            })
        );
    }

    /// A baseline that could not be read is not zero: a healthy container
    /// with restarts from before the wait is not a new crash.
    #[test]
    fn without_a_baseline_only_the_current_status_counts() {
        let healthy = inspected(ContainerStateStatusEnum::RUNNING, 0, 4);
        assert_eq!(stopped_container(&healthy, None), None);
        let looping = inspected(ContainerStateStatusEnum::RESTARTING, 1, 4);
        assert_eq!(
            stopped_container(&looping, None),
            Some(StoppedContainer {
                status: "restarting".to_string(),
                exit_code: Some(1),
                restarts: 0,
            })
        );
    }

    /// A zero exit code is kept when a run ended, and left out when Docker
    /// reports its default for a container that never ended one.
    #[test]
    fn a_zero_exit_code_is_kept_only_when_a_run_ended() {
        let restarting = inspected(ContainerStateStatusEnum::RESTARTING, 0, 1);
        assert_eq!(
            stopped_container(&restarting, Some(1)).map(|s| s.exit_code),
            Some(Some(0))
        );
        let restarted = inspected(ContainerStateStatusEnum::RUNNING, 0, 2);
        assert_eq!(
            stopped_container(&restarted, Some(1)).map(|s| s.exit_code),
            Some(None)
        );
        let mut finished = inspected(ContainerStateStatusEnum::STOPPING, 0, 0);
        if let Some(state) = finished.state.as_mut() {
            state.finished_at = Some("2026-12-06T10:00:00.5Z".to_string());
        }
        assert_eq!(
            stopped_container(&finished, Some(0)).map(|s| s.exit_code),
            Some(Some(0))
        );
        let mut never_ran = inspected(ContainerStateStatusEnum::STOPPING, 0, 0);
        if let Some(state) = never_ran.state.as_mut() {
            state.finished_at = Some("0001-01-01T00:00:00Z".to_string());
        }
        assert_eq!(
            stopped_container(&never_ran, Some(0)).map(|s| s.exit_code),
            Some(None)
        );
    }

    #[test]
    fn the_description_names_the_state_exit_code_and_restarts() {
        assert_eq!(
            describe_stopped("restarting", &Some(1), &3),
            "restarting, last exit code 1, restarted 3 times while Temps waited for it"
        );
        assert_eq!(
            describe_stopped("running", &None, &1),
            "running, restarted once while Temps waited for it"
        );
        assert_eq!(
            describe_stopped("exited", &Some(2), &0),
            "exited, last exit code 2"
        );
    }

    /// The error a crash-looping container gets reports the crash and its
    /// logs, and says nothing about names, routes or the overlay: the store
    /// was never what failed.
    #[test]
    fn a_stopped_container_error_reports_the_crash_not_the_network() {
        let error = RestoreNetworkError::ContainerNotRunning {
            container: "postgres-orders-copy".to_string(),
            status: "restarting".to_string(),
            exit_code: Some(1),
            restarts: 4,
            last_logs: "FATAL:  could not load server certificate file \
                        \"/var/lib/postgresql/tls-current/server.crt\": No such file or directory"
                .to_string(),
        };
        let text = error.to_string();
        assert!(text.contains("postgres-orders-copy"), "{text}");
        assert!(text.contains("stopped or restarted (restarting"), "{text}");
        assert!(!text.contains("not running"), "{text}");
        assert!(text.contains("last exit code 1"), "{text}");
        assert!(text.contains("restarted 4 times"), "{text}");
        assert!(
            text.contains("could not load server certificate file"),
            "{text}"
        );
        for network_word in ["resolve", "overlay", "route", "DNS", "network status"] {
            assert!(!text.contains(network_word), "{network_word} in: {text}");
        }
        assert!(!error.is_network_failure());
    }
}
