// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The standby process: wait for agents on the control socket, answer DNS
//! whenever none holds it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use futures_util::{SinkExt, StreamExt};
use temps_workload_netpol::dns::DnsPolicy;
use tokio::net::{UnixListener, UnixStream};
use tokio_util::codec::{Framed, LinesCodec};
use tracing::{info, warn};

use super::protocol::{
    build_identity, AgentMessage, StandbyConfig, StandbyMessage, MAX_LINE_BYTES, PROTOCOL_VERSION,
};
use super::StandbyError;
use crate::handle::ResolverHandle;
use crate::DnsPolicySlot;

/// How the standby paces itself. The defaults are what the process uses;
/// tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct StandbyTimings {
    /// Between attempts to start answering, and between health checks of
    /// the resolver while answering.
    pub retry: Duration,
    /// How long a standby that was never armed waits for an agent before it
    /// exits: an agent that started it and then died before arming it would
    /// otherwise leave an idle process behind forever.
    pub unarmed_exit: Duration,
}

impl Default for StandbyTimings {
    fn default() -> Self {
        Self {
            retry: Duration::from_secs(1),
            unarmed_exit: Duration::from_secs(600),
        }
    }
}

/// What the last agent armed the standby with.
struct Armed {
    config: StandbyConfig,
    policy: DnsPolicySlot,
}

#[derive(Default)]
struct State {
    armed: Option<Armed>,
    serving: Option<ResolverHandle>,
    /// The last start failure, logged once until it changes.
    last_start_error: Option<String>,
}

impl State {
    async fn stand_down(&mut self) {
        if let Some(handle) = self.serving.take() {
            handle.shutdown().await;
            info!("agent resolver answers again; standby resolver stopped answering");
        }
    }

    /// Answer in the agent's place, if armed and not answering yet. A dead
    /// resolver (its tasks exited) is replaced.
    async fn ensure_serving(&mut self) {
        let Some(armed) = &self.armed else {
            return;
        };
        if let Some(handle) = &self.serving {
            if handle.status().tasks_alive {
                return;
            }
            warn!("standby resolver tasks exited; starting them again");
            if let Some(handle) = self.serving.take() {
                handle.shutdown().await;
            }
        }
        let config = armed.config.resolver_config();
        match ResolverHandle::start_with_policy(config, Some(armed.policy.clone())).await {
            Ok(handle) => {
                let status = handle.status();
                warn!(
                    listen = ?armed.config.listen_addrs,
                    zone_generation = status.zone_generation,
                    records = status.record_count,
                    restricted_sources = armed.policy.load().restricted_sources(),
                    "the agent is not answering DNS; the standby resolver answers in its place \
                     from the last zone snapshot until it is back"
                );
                self.serving = Some(handle);
                self.last_start_error = None;
            }
            Err(error) => {
                let message = error.to_string();
                if self.last_start_error.as_deref() != Some(message.as_str()) {
                    warn!(
                        listen = ?armed.config.listen_addrs,
                        error = %message,
                        "the agent is not answering DNS and the standby resolver could not \
                         start; retrying"
                    );
                }
                self.last_start_error = Some(message);
            }
        }
    }
}

/// How long a starting standby waits for the one before it to let go of the
/// control socket's lock: a standby told to exit releases it as it exits.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// The lock file next to the control socket `path`.
pub fn control_socket_lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

/// Take the lock that makes one standby at a time own the control socket
/// at `path`, waiting up to `wait` for one that is exiting. Held for the
/// standby's whole life, from before it probes the socket until after it
/// removed it: two standbys started together cannot both find the socket
/// free, and one can never unlink the socket of another that is live. The
/// lock file stays; only the lock on it is released.
pub fn lock_control_socket(path: &Path, wait: Duration) -> Result<std::fs::File, StandbyError> {
    let lock_path = control_socket_lock_path(path);
    if let Some(dir) = lock_path.parent() {
        std::fs::create_dir_all(dir).map_err(|source| StandbyError::ControlSocket {
            path: path.to_path_buf(),
            operation: "create its directory",
            source,
        })?;
    }
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|source| StandbyError::ControlSocket {
            path: lock_path.clone(),
            operation: "open its lock file",
            source,
        })?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(StandbyError::AlreadyRunning {
                    path: path.to_path_buf(),
                })
            }
            Err(std::fs::TryLockError::Error(source)) => {
                return Err(StandbyError::ControlSocket {
                    path: lock_path,
                    operation: "lock",
                    source,
                })
            }
        }
    }
}

/// Bind the control socket at `path`, readable and writable by this user
/// only. The standby process takes [`lock_control_socket`] first. Refuses when a standby already answers there; a socket file left
/// by a standby that died is replaced.
pub fn bind_control_socket(path: &Path) -> Result<UnixListener, StandbyError> {
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        return Err(StandbyError::AlreadyRunning {
            path: path.to_path_buf(),
        });
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|source| StandbyError::ControlSocket {
            path: path.to_path_buf(),
            operation: "create its directory",
            source,
        })?;
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(StandbyError::ControlSocket {
                path: path.to_path_buf(),
                operation: "remove the stale socket file",
                source,
            })
        }
    }
    let listener = UnixListener::bind(path).map_err(|source| StandbyError::ControlSocket {
        path: path.to_path_buf(),
        operation: "bind",
        source,
    })?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|source| {
        StandbyError::ControlSocket {
            path: path.to_path_buf(),
            operation: "restrict it to this user",
            source,
        }
    })?;
    Ok(listener)
}

/// The standby process: bind `path` and [`serve`] until an agent says exit.
pub async fn run(path: &Path, timings: StandbyTimings) -> Result<(), StandbyError> {
    // This process's build, read before anything can replace its file.
    let _ = build_identity();
    let lock_path = path.to_path_buf();
    let _lock = tokio::task::spawn_blocking(move || lock_control_socket(&lock_path, LOCK_WAIT))
        .await
        .map_err(|error| StandbyError::ControlSocket {
            path: path.to_path_buf(),
            operation: "lock",
            source: std::io::Error::other(error.to_string()),
        })??;
    let listener = bind_control_socket(path)?;
    info!(
        socket = %path.display(),
        build = %build_identity(),
        "standby resolver waiting for the agent"
    );
    serve(listener, path.to_path_buf(), timings).await
}

/// Answer DNS whenever no agent holds a connection, until one says exit.
/// `path` is the socket file, removed before the exiting agent is told, so
/// a replacement it starts next never finds it.
pub async fn serve(
    listener: UnixListener,
    path: PathBuf,
    timings: StandbyTimings,
) -> Result<(), StandbyError> {
    let mut state = State::default();
    loop {
        // No agent holds the socket here.
        state.ensure_serving().await;
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(source) => {
                    warn!(socket = %path.display(), error = %source, "standby resolver could not accept a connection");
                    tokio::time::sleep(timings.retry).await;
                    continue;
                }
            },
            _ = tokio::time::sleep(timings.retry), if state.armed.is_some() => continue,
            _ = tokio::time::sleep(timings.unarmed_exit), if state.armed.is_none() => {
                info!(
                    socket = %path.display(),
                    waited_secs = timings.unarmed_exit.as_secs(),
                    "no agent armed the standby resolver; exiting"
                );
                remove_socket_file(&path);
                return Ok(());
            }
        };
        match attend(stream, &path, &mut state).await {
            Ended::Disconnected(reason) => {
                if state.armed.is_some() {
                    warn!(socket = %path.display(), error = %reason, "agent connection ended");
                } else {
                    info!(socket = %path.display(), error = %reason, "agent connection ended before it armed the standby");
                }
            }
            Ended::Exit(mut framed) => {
                state.stand_down().await;
                remove_socket_file(&path);
                drop(listener);
                // Tells the agent everything is released: it waits for this
                // before starting a replacement.
                let _ = SinkExt::<String>::close(&mut framed).await;
                info!(socket = %path.display(), "standby resolver exiting as the agent asked");
                return Ok(());
            }
        }
    }
}

fn remove_socket_file(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            warn!(socket = %path.display(), %error, "could not remove the standby control socket");
        }
    }
}

enum Ended {
    /// Why the connection ended; [`StandbyError::Closed`] when the agent
    /// closed it, which is how an exiting agent hands DNS over.
    Disconnected(StandbyError),
    Exit(Framed<UnixStream, LinesCodec>),
}

/// Serve one agent's connection until it closes or says exit.
async fn attend(stream: UnixStream, path: &Path, state: &mut State) -> Ended {
    let mut framed = Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE_BYTES));
    let hello = StandbyMessage::Hello {
        protocol: PROTOCOL_VERSION,
        build: build_identity(),
        pid: std::process::id(),
        serving: state.serving.is_some(),
    };
    if let Err(error) = send(&mut framed, &hello, path).await {
        return Ended::Disconnected(error);
    }
    loop {
        let line = match framed.next().await {
            None => {
                return Ended::Disconnected(StandbyError::Closed {
                    path: path.to_path_buf(),
                    operation: "waiting for the agent",
                })
            }
            Some(Err(source)) => {
                return Ended::Disconnected(StandbyError::Frame {
                    path: path.to_path_buf(),
                    operation: "waiting for the agent",
                    source,
                })
            }
            Some(Ok(line)) => line,
        };
        let message = match serde_json::from_str::<AgentMessage>(&line) {
            Ok(message) => message,
            Err(source) => {
                return Ended::Disconnected(StandbyError::Decode {
                    path: path.to_path_buf(),
                    operation: "waiting for the agent",
                    source,
                })
            }
        };
        match message {
            AgentMessage::Arm { config, policy } => {
                temps_core::outbound::set_private_server(config.private_server);
                state.stand_down().await;
                let policy = match policy {
                    Some(wire) => Arc::new(DnsPolicy::from_wire(&wire)),
                    // The agent has no policy yet: keep the one held.
                    None => state.armed.as_ref().map_or_else(
                        || Arc::new(DnsPolicy::open()),
                        |armed| armed.policy.load_full(),
                    ),
                };
                match &state.armed {
                    // Keep one slot, so a resolver started from it later
                    // always reads the latest policy.
                    Some(armed) if armed.config == config => armed.policy.store(policy),
                    _ => {
                        state.armed = Some(Armed {
                            config,
                            policy: Arc::new(ArcSwap::new(policy)),
                        })
                    }
                }
                state.last_start_error = None;
                if let Err(error) = send(&mut framed, &StandbyMessage::Armed, path).await {
                    return Ended::Disconnected(error);
                }
            }
            AgentMessage::Exit => return Ended::Exit(framed),
        }
    }
}

async fn send(
    framed: &mut Framed<UnixStream, LinesCodec>,
    message: &StandbyMessage,
    path: &Path,
) -> Result<(), StandbyError> {
    let line = serde_json::to_string(message).map_err(|source| StandbyError::Encode {
        path: path.to_path_buf(),
        source,
    })?;
    framed
        .send(line)
        .await
        .map_err(|source| StandbyError::Frame {
            path: path.to_path_buf(),
            operation: "answering the agent",
            source,
        })
}
