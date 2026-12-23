// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The agent's side: keep one standby running, armed with the current
//! configuration and policy, and hold its connection open exactly while the
//! agent's own resolver answers.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use temps_workload_netpol::dns::DnsPolicy;
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::codec::{Framed, LinesCodec};
use tracing::{info, warn};

use super::protocol::{
    build_identity, AgentMessage, StandbyConfig, StandbyMessage, MAX_LINE_BYTES, PROTOCOL_VERSION,
};
use super::StandbyError;
use crate::{DnsPolicySlot, ResolverLiveness};

/// Starts a standby process listening on a control socket. The agent's
/// implementation runs `temps agent dns-standby` outside the agent's own
/// service; tests run the standby in-process.
#[async_trait::async_trait]
pub trait StandbyLauncher: Send + Sync + 'static {
    /// Start a standby on `socket`. Returns once it is started; the link
    /// then waits for the socket to answer.
    async fn launch(&self, socket: &Path) -> Result<(), StandbyError>;
}

/// How the link paces itself. Tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct StandbyLinkTimings {
    /// How often the policy slot is compared with what the standby holds.
    /// One atomic load; a changed policy reaches the standby within this.
    pub policy_check: Duration,
    /// Longest wait for a reply (hello, armed, the close after exit).
    pub reply_timeout: Duration,
    /// Longest wait for a just-launched standby's socket.
    pub launch_wait: Duration,
    /// First and longest wait after a failure to reach the standby.
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    /// How long, from the link's start, the standby is armed without a
    /// policy while the slot holds the placeholder it starts with
    /// ([`crate::is_placeholder_dns_policy`]): the standby stands down but
    /// keeps the restrictions it holds from the previous agent until this
    /// agent's enforcer stores a snapshot. Past it (an enforcer that cannot
    /// start), it is armed with the placeholder, which is what the agent's
    /// own resolver answers with too.
    pub placeholder_grace: Duration,
}

impl Default for StandbyLinkTimings {
    fn default() -> Self {
        Self {
            policy_check: Duration::from_secs(1),
            reply_timeout: Duration::from_secs(5),
            launch_wait: Duration::from_secs(5),
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            placeholder_grace: Duration::from_secs(120),
        }
    }
}

/// What the agent wants from the standby.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Desired {
    /// The agent's resolver does not answer: let go of the standby, which
    /// answers if it was ever armed.
    Detached,
    /// The agent's resolver answers with this configuration, while its
    /// liveness holds.
    Armed(StandbyConfig, ResolverLiveness),
    /// Cluster DNS is off: no standby.
    Retired,
}

/// Where the link stands, for logs and status reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StandbyLinkState {
    /// A standby of this build holds the current configuration and policy:
    /// DNS keeps answering if the agent goes down now.
    pub armed: bool,
    /// Why the last attempt to reach or arm the standby failed, until one
    /// succeeds.
    pub last_error: Option<String>,
    /// How many arms (a configuration or a policy) a standby confirmed
    /// since the link started: moves on every change that reached it.
    pub arms: u64,
}

/// The agent's handle on its standby. Dropping it (the agent exiting)
/// closes the connection, which is what makes the standby answer.
pub struct StandbyLink {
    desired: watch::Sender<Desired>,
    state: watch::Receiver<StandbyLinkState>,
    task: JoinHandle<()>,
}

impl Drop for StandbyLink {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl StandbyLink {
    /// Start the link, detached until [`StandbyLink::arm`]: it never starts
    /// a standby before the agent's resolver answers, and leaves one that
    /// is already answering alone until then.
    pub fn start(
        socket: PathBuf,
        launcher: Arc<dyn StandbyLauncher>,
        policy: DnsPolicySlot,
    ) -> Self {
        Self::start_with(socket, launcher, policy, StandbyLinkTimings::default())
    }

    pub fn start_with(
        socket: PathBuf,
        launcher: Arc<dyn StandbyLauncher>,
        policy: DnsPolicySlot,
        timings: StandbyLinkTimings,
    ) -> Self {
        // This process's build, read now: an upgrade that replaces the
        // executable later must not change what the agent says it runs.
        let _ = build_identity();
        let (desired, receiver) = watch::channel(Desired::Detached);
        let (state_tx, state) = watch::channel(StandbyLinkState::default());
        let task = tokio::spawn(run(socket, launcher, policy, receiver, state_tx, timings));
        Self {
            desired,
            state,
            task,
        }
    }

    /// Where the link stands now.
    pub fn state(&self) -> StandbyLinkState {
        self.state.borrow().clone()
    }

    /// Wait until the link's state satisfies `ready`, or `timeout` passes.
    pub async fn wait_for(
        &self,
        timeout: Duration,
        ready: impl Fn(&StandbyLinkState) -> bool,
    ) -> Option<StandbyLinkState> {
        let mut state = self.state.clone();
        tokio::time::timeout(timeout, async {
            state
                .wait_for(|current| ready(current))
                .await
                .ok()
                .map(|s| s.clone())
        })
        .await
        .ok()
        .flatten()
    }

    /// The agent's resolver answers with `config`: keep a standby armed
    /// while `liveness` says its tasks run. The link checks it every
    /// [`StandbyLinkTimings::policy_check`] on its own, so a resolver that
    /// dies hands DNS to the standby even when the agent's reconcile loop
    /// does not run (a control plane it cannot reach). Cheap when nothing
    /// changed.
    pub fn arm(&self, config: StandbyConfig, liveness: ResolverLiveness) {
        self.set(Desired::Armed(config, liveness));
    }

    /// The agent's resolver does not answer: hand DNS to the standby.
    pub fn detach(&self) {
        self.set(Desired::Detached);
    }

    /// Cluster DNS is off: stop the standby.
    pub fn retire(&self) {
        self.set(Desired::Retired);
    }

    fn set(&self, desired: Desired) {
        self.desired.send_if_modified(|current| {
            if *current == desired {
                false
            } else {
                *current = desired;
                true
            }
        });
    }
}

/// One open connection to a standby.
struct Connection {
    framed: Framed<UnixStream, LinesCodec>,
    path: PathBuf,
    build: String,
    protocol: u32,
    /// What it was last armed with (the policy by identity: the enforcer
    /// swaps in a new `Arc` for every change), and whether the policy was
    /// left out so the standby keeps the one it holds.
    armed_with: Option<(StandbyConfig, Arc<DnsPolicy>, bool)>,
}

impl Connection {
    async fn open(path: &Path, timings: &StandbyLinkTimings) -> Result<Self, StandbyError> {
        let stream = within(
            path,
            "accept the connection",
            timings.reply_timeout,
            async {
                UnixStream::connect(path)
                    .await
                    .map_err(|source| StandbyError::ControlSocket {
                        path: path.to_path_buf(),
                        operation: "connect",
                        source,
                    })
            },
        )
        .await?;
        let mut framed = Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE_BYTES));
        let hello = within(path, "say hello", timings.reply_timeout, async {
            receive(&mut framed, path, "waiting for its hello").await
        })
        .await?;
        match hello {
            StandbyMessage::Hello {
                protocol,
                build,
                pid,
                serving,
            } => {
                info!(
                    socket = %path.display(),
                    pid,
                    serving,
                    %build,
                    "connected to the standby resolver"
                );
                Ok(Self {
                    framed,
                    path: path.to_path_buf(),
                    build,
                    protocol,
                    armed_with: None,
                })
            }
            other => Err(StandbyError::UnexpectedMessage {
                path: path.to_path_buf(),
                operation: "waiting for its hello",
                received: other.kind(),
            }),
        }
    }

    fn is_current_build(&self) -> bool {
        self.protocol == PROTOCOL_VERSION && self.build == build_identity()
    }

    async fn arm(
        &mut self,
        config: &StandbyConfig,
        policy: Arc<DnsPolicy>,
        keep_held_policy: bool,
        timings: &StandbyLinkTimings,
    ) -> Result<(), StandbyError> {
        let message = AgentMessage::Arm {
            config: config.clone(),
            policy: (!keep_held_policy).then(|| policy.to_wire()),
        };
        let path = self.path.clone();
        let reply = within(&path, "confirm it is armed", timings.reply_timeout, async {
            send(&mut self.framed, &message, &path).await?;
            receive(&mut self.framed, &path, "arming it").await
        })
        .await?;
        if reply != StandbyMessage::Armed {
            return Err(StandbyError::UnexpectedMessage {
                path,
                operation: "arming it",
                received: reply.kind(),
            });
        }
        self.armed_with = Some((config.clone(), policy, keep_held_policy));
        Ok(())
    }

    /// Tell the standby to exit and wait until it closed the connection,
    /// which it does after letting go of every address and its socket file.
    async fn exit(mut self, timings: &StandbyLinkTimings) -> Result<(), StandbyError> {
        let path = self.path.clone();
        within(&path, "exit", timings.reply_timeout, async {
            send(&mut self.framed, &AgentMessage::Exit, &path).await?;
            while let Some(Ok(_)) = self.framed.next().await {}
            Ok(())
        })
        .await
    }

    /// Resolves once the standby closed the connection (it exited or died).
    async fn closed(&mut self) {
        while let Some(Ok(_)) = self.framed.next().await {}
    }
}

async fn within<T>(
    path: &Path,
    operation: &'static str,
    timeout: Duration,
    work: impl std::future::Future<Output = Result<T, StandbyError>>,
) -> Result<T, StandbyError> {
    tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| StandbyError::Timeout {
            path: path.to_path_buf(),
            operation,
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        })?
}

async fn send(
    framed: &mut Framed<UnixStream, LinesCodec>,
    message: &AgentMessage,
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
            operation: "sending a message",
            source,
        })
}

async fn receive(
    framed: &mut Framed<UnixStream, LinesCodec>,
    path: &Path,
    operation: &'static str,
) -> Result<StandbyMessage, StandbyError> {
    let line = match framed.next().await {
        Some(Ok(line)) => line,
        Some(Err(source)) => {
            return Err(StandbyError::Frame {
                path: path.to_path_buf(),
                operation,
                source,
            })
        }
        None => {
            return Err(StandbyError::Closed {
                path: path.to_path_buf(),
                operation,
            })
        }
    };
    serde_json::from_str(&line).map_err(|source| StandbyError::Decode {
        path: path.to_path_buf(),
        operation,
        source,
    })
}

/// Connect to the standby on `path`, starting one when none answers and
/// replacing one from another build.
///
/// A standby the link starts runs whatever executable is installed now.
/// After an upgrade replaced it and before the agent restarts, that is a
/// newer build than the agent's: it is kept (its build is remembered in
/// `launched`), not replaced over and over, as long as it speaks this
/// protocol. The restarted agent then finds it current.
async fn reach(
    path: &Path,
    launcher: &dyn StandbyLauncher,
    timings: &StandbyLinkTimings,
    launched: &mut Option<String>,
) -> Result<Connection, StandbyError> {
    let connection = match Connection::open(path, timings).await {
        Ok(connection) => connection,
        Err(_) => return keep_launched(launch_and_open(path, launcher, timings).await?, launched),
    };
    if connection.is_current_build()
        || (connection.protocol == PROTOCOL_VERSION
            && launched.as_deref() == Some(connection.build.as_str()))
    {
        return Ok(connection);
    }
    info!(
        socket = %path.display(),
        found = %connection.build,
        expected = %build_identity(),
        "replacing the standby resolver started by another Temps build"
    );
    connection.exit(timings).await?;
    keep_launched(launch_and_open(path, launcher, timings).await?, launched)
}

/// A standby the link just started, if it speaks this protocol.
fn keep_launched(
    connection: Connection,
    launched: &mut Option<String>,
) -> Result<Connection, StandbyError> {
    if connection.protocol != PROTOCOL_VERSION {
        return Err(StandbyError::BuildMismatch {
            path: connection.path.clone(),
            found: format!("{} (protocol {})", connection.build, connection.protocol),
            expected: format!("{} (protocol {PROTOCOL_VERSION})", build_identity()),
        });
    }
    if !connection.is_current_build() {
        info!(
            socket = %connection.path.display(),
            standby = %connection.build,
            agent = %build_identity(),
            "the standby resolver runs the installed build, not this agent's (an upgrade \
             replaced the executable); keeping it, the restarted agent runs the same build"
        );
    }
    *launched = Some(connection.build.clone());
    Ok(connection)
}

async fn launch_and_open(
    path: &Path,
    launcher: &dyn StandbyLauncher,
    timings: &StandbyLinkTimings,
) -> Result<Connection, StandbyError> {
    launcher.launch(path).await?;
    let deadline = tokio::time::Instant::now() + timings.launch_wait;
    loop {
        match Connection::open(path, timings).await {
            Ok(connection) => return Ok(connection),
            Err(error) if tokio::time::Instant::now() >= deadline => return Err(error),
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

async fn run(
    path: PathBuf,
    launcher: Arc<dyn StandbyLauncher>,
    policy: DnsPolicySlot,
    mut desired: watch::Receiver<Desired>,
    state: watch::Sender<StandbyLinkState>,
    timings: StandbyLinkTimings,
) {
    let publish = |armed: bool, last_error: Option<String>, confirmed: bool| {
        state.send_if_modified(|current| {
            let next = StandbyLinkState {
                armed,
                last_error,
                arms: current.arms + u64::from(confirmed),
            };
            if *current == next {
                false
            } else {
                *current = next;
                true
            }
        });
    };
    let mut connection: Option<Connection> = None;
    let mut backoff = timings.initial_backoff;
    let mut last_error: Option<String> = None;
    // The build of the last standby this link started.
    let mut launched: Option<String> = None;
    let started = tokio::time::Instant::now();
    let mut kept_held_policy = false;
    loop {
        let want = desired.borrow_and_update().clone();
        match want {
            Desired::Detached => {
                publish(false, None, false);
                if connection.take().is_some() {
                    warn!(
                        socket = %path.display(),
                        "the agent's resolver is not answering; the standby resolver answers \
                         until it does"
                    );
                }
                if desired.changed().await.is_err() {
                    return;
                }
            }
            Desired::Retired => {
                publish(false, None, false);
                // A standby that does not answer on its socket is gone (or
                // can no longer be told anything); one that answers is told
                // to exit until it confirms, however long DNS stays off.
                let current = match connection.take() {
                    Some(connection) => Some(connection),
                    None => Connection::open(&path, &timings).await.ok(),
                };
                let stopped = match current {
                    None => true,
                    Some(current) => match current.exit(&timings).await {
                        Ok(()) => {
                            info!(socket = %path.display(), "cluster DNS is off; stopped the standby resolver");
                            true
                        }
                        Err(error) => {
                            warn!(
                                socket = %path.display(),
                                %error,
                                retry_secs = backoff.as_secs(),
                                "could not stop the standby resolver; retrying"
                            );
                            false
                        }
                    },
                };
                if stopped {
                    backoff = timings.initial_backoff;
                    if desired.changed().await.is_err() {
                        return;
                    }
                } else {
                    tokio::select! {
                        changed = desired.changed() => if changed.is_err() { return },
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(timings.max_backoff);
                }
            }
            Desired::Armed(mut config, liveness) => {
                // As it is now, not as it was when the resolver started: the
                // control plane can change it while the resolver runs.
                config.private_server = temps_core::outbound::is_private_server();
                if !liveness.is_alive() {
                    // The agent's resolver died: let go, so the standby
                    // answers until the agent starts one again and arms it.
                    if connection.take().is_some() {
                        warn!(
                            socket = %path.display(),
                            "the agent's resolver stopped; the standby resolver answers \
                             until it is back"
                        );
                    }
                    publish(false, None, false);
                    if desired.changed().await.is_err() {
                        return;
                    }
                    continue;
                }
                if connection.is_none() {
                    match reach(&path, launcher.as_ref(), &timings, &mut launched).await {
                        Ok(reached) => connection = Some(reached),
                        Err(error) => {
                            let message = error.to_string();
                            if last_error.as_deref() != Some(message.as_str()) {
                                warn!(
                                    socket = %path.display(),
                                    error = %message,
                                    retry_secs = backoff.as_secs(),
                                    "no standby resolver: containers on this node lose DNS \
                                     while the agent is down; retrying"
                                );
                            }
                            publish(false, Some(message.clone()), false);
                            last_error = Some(message);
                            tokio::select! {
                                changed = desired.changed() => if changed.is_err() { return },
                                _ = tokio::time::sleep(backoff) => {}
                            }
                            backoff = (backoff * 2).min(timings.max_backoff);
                            continue;
                        }
                    }
                }
                let Some(current) = connection.as_mut() else {
                    continue;
                };
                let latest = policy.load_full();
                // Nothing enforced yet: arming with the placeholder would
                // replace the policy a standby answering for the previous
                // agent holds with "everything open". Arm it without one
                // until the enforcer's first snapshot (or the grace runs
                // out): it stands down, so it stops serving its zone, and
                // keeps the restrictions it holds.
                let keep_held_policy = crate::is_placeholder_dns_policy(&latest)
                    && started.elapsed() < timings.placeholder_grace;
                if keep_held_policy && !kept_held_policy {
                    info!(
                        socket = %path.display(),
                        "the standby resolver keeps the network policy it holds until this \
                         agent's first policy pass"
                    );
                    kept_held_policy = true;
                }
                let up_to_date =
                    current
                        .armed_with
                        .as_ref()
                        .is_some_and(|(held, held_policy, held_kept)| {
                            *held == config
                                && Arc::ptr_eq(held_policy, &latest)
                                && *held_kept == keep_held_policy
                        });
                if !up_to_date {
                    // Reaching the standby can take seconds: a resolver that
                    // died meanwhile must not have the standby stand down.
                    // The top of the loop lets go of it instead.
                    if !liveness.is_alive() {
                        continue;
                    }
                    let first = current.armed_with.is_none();
                    if let Err(error) = current
                        .arm(&config, latest, keep_held_policy, &timings)
                        .await
                    {
                        warn!(socket = %path.display(), %error, "could not arm the standby resolver; reconnecting");
                        publish(false, Some(error.to_string()), false);
                        connection = None;
                        continue;
                    }
                    publish(true, None, true);
                    if first {
                        info!(
                            socket = %path.display(),
                            listen = ?config.listen_addrs,
                            "standby resolver armed: DNS keeps answering while the agent is down"
                        );
                    }
                    backoff = timings.initial_backoff;
                    last_error = None;
                }
                let closed = tokio::select! {
                    changed = desired.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        false
                    }
                    _ = tokio::time::sleep(timings.policy_check) => false,
                    _ = current.closed() => true,
                };
                if closed {
                    warn!(socket = %path.display(), "the standby resolver exited; starting another");
                    publish(false, None, false);
                    connection = None;
                }
            }
        }
    }
}
