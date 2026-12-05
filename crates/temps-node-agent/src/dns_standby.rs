// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The node's standby resolver, from the agent's side
//! ([`temps_node_dns::standby`]).
//!
//! The agent starts `temps agent dns-standby` from its own executable and
//! keeps it armed while its resolver answers; the standby answers DNS for the
//! node's containers whenever the agent is not running.
//!
//! **Outside the agent's service.** On a systemd host, as root, the standby
//! runs as its own transient unit, [`STANDBY_UNIT`], started with
//! `systemd-run`: stopping, restarting or upgrading `temps-agent` never stops
//! it, whatever the agent unit's `KillMode`, and operators find it with
//! `systemctl status temps-dns-standby`. Elsewhere (no systemd, not root, a
//! foreground agent) it is a child in its own process group, which outlives
//! the agent unless the agent's whole service is killed with it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

pub use temps_node_dns::standby::StandbyError;
use temps_node_dns::standby::{StandbyLauncher, StandbyLink, CONTROL_SOCKET_NAME};
use temps_node_dns::DnsPolicySlot;
use tracing::{info, warn};

/// The transient systemd unit the standby runs as.
pub const STANDBY_UNIT: &str = "temps-dns-standby.service";

/// The `temps` subcommand that runs the standby.
pub const STANDBY_SUBCOMMAND: [&str; 2] = ["agent", "dns-standby"];

/// Longest a `systemd-run`/`systemctl` call may take.
const SYSTEMD_TIMEOUT: Duration = Duration::from_secs(15);

/// The standby's control socket for a resolver persisting its zone in
/// `dns_data_dir`.
pub fn socket_path(dns_data_dir: &Path) -> PathBuf {
    dns_data_dir.join(CONTROL_SOCKET_NAME)
}

/// Start the agent's link to its standby. Nothing is launched until the
/// agent's own resolver answers and arms it.
pub fn start_link(dns_data_dir: &Path, policy: DnsPolicySlot) -> StandbyLink {
    let launcher = ProcessLauncher::for_this_host(current_program());
    StandbyLink::start(socket_path(dns_data_dir), Arc::new(launcher), policy)
}

/// The executable this agent runs from, for starting the standby with the
/// same build. Read once at startup: an upgrade replaces the file later.
fn current_program() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|error| {
        warn!(%error, "cannot tell which executable runs the agent; starting the standby resolver as `temps` from PATH");
        PathBuf::from("temps")
    })
}

/// Run the standby on `socket` until an agent tells it to exit: what
/// `temps agent dns-standby` does.
pub async fn run_standby(socket: &Path) -> Result<(), StandbyError> {
    temps_node_dns::standby::run(socket, temps_node_dns::standby::StandbyTimings::default()).await
}

/// How the standby process is started on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    /// Its own transient systemd unit.
    SystemdUnit,
    /// A child of the agent in its own process group.
    DetachedChild,
}

/// Starts `temps agent dns-standby` from `program`.
#[derive(Debug, Clone)]
pub struct ProcessLauncher {
    program: PathBuf,
    mode: LaunchMode,
}

impl ProcessLauncher {
    pub fn new(program: PathBuf, mode: LaunchMode) -> Self {
        Self { program, mode }
    }

    /// A systemd unit when systemd manages this host and the agent runs as
    /// root (a transient unit runs as root, and the standby must be the same
    /// user as the agent to share its DNS address); a child otherwise.
    pub fn for_this_host(program: PathBuf) -> Self {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let root = unsafe { libc::geteuid() } == 0;
        let systemd = Path::new("/run/systemd/system").is_dir();
        let mode = if root && systemd {
            LaunchMode::SystemdUnit
        } else {
            LaunchMode::DetachedChild
        };
        Self::new(program, mode)
    }

    pub fn mode(&self) -> LaunchMode {
        self.mode
    }
}

/// The `systemd-run` arguments starting the standby as [`STANDBY_UNIT`].
pub fn systemd_run_args(program: &Path, socket: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "--unit",
        STANDBY_UNIT,
        "--description",
        "Temps standby DNS resolver (answers for containers while temps-agent is down)",
        "--collect",
        "--quiet",
        "--property=UMask=0077",
        "--",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    args.push(program.as_os_str().to_os_string());
    args.extend(standby_args(socket));
    args
}

/// The standby's own arguments.
pub fn standby_args(socket: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = STANDBY_SUBCOMMAND.iter().map(OsString::from).collect();
    args.push(OsString::from("--socket"));
    args.push(socket.as_os_str().to_os_string());
    args
}

/// Why a helper command (`systemd-run`, `systemctl`) or the standby
/// process could not be started.
#[derive(Debug, thiserror::Error)]
pub enum StandbyCommandError {
    #[error("could not run {program}: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{program} did not finish within {timeout_secs} s and was stopped")]
    Timeout { program: String, timeout_secs: u64 },
    #[error("{program} exited {status}: {stderr}")]
    Failed {
        program: String,
        status: std::process::ExitStatus,
        stderr: String,
    },
}

async fn run_quietly(program: &str, args: &[OsString]) -> Result<(), StandbyCommandError> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(SYSTEMD_TIMEOUT, command.output())
        .await
        .map_err(|_| StandbyCommandError::Timeout {
            program: program.to_string(),
            timeout_secs: SYSTEMD_TIMEOUT.as_secs(),
        })?
        .map_err(|source| StandbyCommandError::Spawn {
            program: program.to_string(),
            source,
        })?;
    if output.status.success() {
        Ok(())
    } else {
        Err(StandbyCommandError::Failed {
            program: program.to_string(),
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        })
    }
}

#[async_trait::async_trait]
impl StandbyLauncher for ProcessLauncher {
    async fn launch(&self, socket: &Path) -> Result<(), StandbyError> {
        let failed = |source: StandbyCommandError| StandbyError::Launch {
            program: self.program.display().to_string(),
            source: Box::new(source),
        };
        match self.mode {
            LaunchMode::SystemdUnit => {
                let args = systemd_run_args(&self.program, socket);
                if let Err(first) = run_quietly("systemd-run", &args).await {
                    // The name is still taken: by the standby this agent just
                    // told to exit (an upgrade replaces it, and its unit is
                    // gone only once the process is), or by one that does
                    // not answer on its socket (the file was removed, the
                    // process hung). Neither can serve this agent: stop it.
                    info!(unit = STANDBY_UNIT, error = %first, "the standby resolver unit name is still taken; stopping that unit and starting it again");
                    let stop = [OsString::from("stop"), OsString::from(STANDBY_UNIT)];
                    let _ = run_quietly("systemctl", &stop).await;
                    run_quietly("systemd-run", &args).await.map_err(failed)?;
                }
                info!(unit = STANDBY_UNIT, socket = %socket.display(), "started the standby resolver");
            }
            LaunchMode::DetachedChild => {
                let mut command = tokio::process::Command::new(&self.program);
                command
                    .args(standby_args(socket))
                    .stdin(Stdio::null())
                    // Its own process group: a terminal's Ctrl-C to the agent
                    // does not reach it.
                    .process_group(0)
                    .kill_on_drop(false);
                let mut child = command.spawn().map_err(|source| {
                    failed(StandbyCommandError::Spawn {
                        program: self.program.display().to_string(),
                        source,
                    })
                })?;
                info!(pid = child.id(), socket = %socket.display(), "started the standby resolver");
                // Reap it if it exits while the agent runs.
                tokio::spawn(async move {
                    let _ = child.wait().await;
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_standby_runs_as_its_own_unit_from_the_agents_executable() {
        let args = systemd_run_args(
            Path::new("/usr/local/bin/temps"),
            Path::new("/var/lib/temps/dns/standby.sock"),
        );
        let args: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let program = args.iter().position(|arg| arg == "--").unwrap() + 1;
        assert_eq!(
            &args[program..],
            [
                "/usr/local/bin/temps",
                "agent",
                "dns-standby",
                "--socket",
                "/var/lib/temps/dns/standby.sock"
            ]
        );
        assert_eq!(args[0..2], ["--unit", STANDBY_UNIT]);
        assert!(
            args.contains(&"--collect".to_string()),
            "a failed standby does not keep the unit name"
        );
    }

    #[test]
    fn the_socket_lives_with_the_zone_snapshot() {
        assert_eq!(
            socket_path(Path::new("/var/lib/temps/dns")),
            PathBuf::from("/var/lib/temps/dns/standby.sock")
        );
    }

    #[tokio::test]
    async fn a_missing_program_is_a_launch_error_naming_it() {
        let launcher = ProcessLauncher::new(
            PathBuf::from("/nonexistent/temps-standby-test"),
            LaunchMode::DetachedChild,
        );
        let error = launcher
            .launch(Path::new("/nonexistent/standby.sock"))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("/nonexistent/temps-standby-test"),
            "{error}"
        );
        // The cause travels typed, not as text.
        let cause = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<StandbyCommandError>());
        assert!(
            matches!(cause, Some(StandbyCommandError::Spawn { .. })),
            "{cause:?}"
        );
    }
}
