// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Putting a new binary into service without closing ports 80/443 (ADR-130).
//!
//! The outgoing process (the *predecessor*) has already swapped the binary and
//! applied migrations, exactly as the exit-and-restart path does. Instead of
//! exiting it starts the new binary as a *successor* and hands it the public
//! listening sockets over Pingora's graceful upgrade, so every application
//! stays reachable while the versions change.
//!
//! ```text
//! predecessor                               successor
//!   spawn `temps serve … --successor <dir>` ───▶ loads pools, plugins, routes
//!   connect to <dir>/control.sock          ◀─── binds it, waits
//!                                          ◀─── ready_for_sockets (at the socket)
//!   Pingora GracefulUpgrade ───── 80/443 ──────▶ accepting at once; predecessor drains
//!   stop background tasks, close the rest ───▶ listeners_released
//!                                          ◀─── serving (bound and running)
//!   sd_notify MAINPID=<successor>, exit 0
//! ```
//!
//! **Nothing is handed over until the successor is there to take it.** The
//! predecessor only triggers the socket transfer after `ready_for_sockets`,
//! and if that never arrives within [`SUCCESSOR_DEADLINE`] — the successor
//! exited, or cannot boot — it kills the successor, puts the `.bak` binary
//! back and keeps serving. That is the whole point: a release that cannot
//! start can no longer take the host down.
//!
//! **Past the transfer there is no way back.** Once Pingora has sent the
//! sockets the predecessor is draining and can serve nothing new, so every
//! later step presses on and is recorded rather than rolled back.

pub(crate) mod capability;
pub(crate) mod notify;
pub(crate) mod probes;
pub(crate) mod protocol;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use temps_core::{HandoffGates, ReleaseSignal};
use tracing::{error, info, warn};

use protocol::{HandoffChannel, HandoffMessage};

/// Directory under the data dir holding one directory per handoff attempt.
const HANDOFF_DIR: &str = "self-update-handoff";

/// How long the successor has, from being spawned, to report that it is at
/// the upgrade socket. Covers its whole boot: database pools, plugin
/// registration and the first routing-table load on a small host.
pub(crate) const SUCCESSOR_DEADLINE: Duration = Duration::from_secs(120);

/// How often the predecessor tries the successor's control socket while it is
/// still booting.
const CONTROL_CONNECT_INTERVAL: Duration = Duration::from_millis(100);

/// How long the predecessor waits for its own listeners and background tasks
/// to stop before telling the successor to take them anyway. Bounded because
/// the public ports have already moved: a subsystem that will not stop must
/// not keep the rest of the platform down. Above every bound the console has
/// for its own part, or the successor would be told to bind a port that is
/// still in use.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(45);
const _: () = assert!(
    RELEASE_TIMEOUT.as_secs()
        > crate::commands::serve::console::LISTENERS_RELEASED_WITHIN.as_secs()
);

/// How long the predecessor waits for the successor to report that it bound
/// the released listeners.
const SERVING_DEADLINE: Duration = Duration::from_secs(90);

/// How long everything held back waits for the writes that come before it.
const FIRST_WRITES_DEADLINE: Duration = Duration::from_secs(30);

/// How long the successor waits to be released before giving up and exiting,
/// so a predecessor that died mid-handoff does not leave a process holding
/// the public sockets and nothing else forever.
const SUCCESSOR_RELEASE_DEADLINE: Duration = Duration::from_secs(180);

/// Longest path a unix socket address can hold.
///
/// `sockaddr_un.sun_path` is 108 bytes on Linux and the address is
/// NUL-terminated, so 107 is the most a path can be. Checked rather than
/// discovered: over it, `bind` fails with an errno that says nothing about
/// the data directory being the cause, and the handoff would be promised and
/// then abandoned on every attempt.
const MAX_SOCKET_PATH_BYTES: usize = 107;

/// How much of the successor's own log the failure report carries. Enough for
/// a panic and its context, bounded so a loud boot cannot put megabytes into
/// the journal file or an API response.
const LOG_TAIL_BYTES: u64 = 16 * 1024;

/// `<data_dir>/self-update-handoff`: owner-only, and the one place a handoff
/// has anything on disk.
///
/// The permission lives on the directory, not the sockets, because Pingora
/// chmods its own upgrade socket to `0666` when it binds it — so the
/// directory is the only place it can be enforced at all.
pub(crate) fn handoff_root(data_dir: &Path) -> PathBuf {
    data_dir.join(HANDOFF_DIR)
}

/// Where Pingora transfers the listening sockets.
///
/// One fixed path per install rather than one per attempt: the predecessor's
/// Pingora server is configured with it at startup, long before any update
/// picks an attempt directory, and both halves of a handoff must name the
/// same socket. Staleness is not a hazard — the receiving side unlinks and
/// re-binds it, and the only process that ever sends to it is one an update
/// has just told to hand over.
pub(crate) fn upgrade_socket(data_dir: &Path) -> PathBuf {
    handoff_root(data_dir).join("upgrade.sock")
}

/// Create [`handoff_root`], owner-only, so the sockets inside it are out of
/// reach of other local users.
pub(crate) fn ensure_handoff_root(data_dir: &Path) -> std::io::Result<PathBuf> {
    let root = handoff_root(data_dir);
    std::fs::create_dir_all(&root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(root)
}

/// Whether every socket a handoff under `data_dir` binds has an address that
/// fits (see [`MAX_SOCKET_PATH_BYTES`]).
///
/// Measured against the longest of them — an attempt directory's control
/// socket — so the answer holds for every attempt: the attempt's name is a
/// fixed-width timestamp, so its length does not vary.
pub(crate) fn socket_paths_fit(data_dir: &Path) -> bool {
    longest_socket_path(data_dir).as_os_str().len() <= MAX_SOCKET_PATH_BYTES
}

/// The longest socket path a handoff under `data_dir` would bind.
pub(crate) fn longest_socket_path(data_dir: &Path) -> PathBuf {
    HandoffPaths::for_attempt(data_dir, chrono::Utc::now()).control_socket()
}

/// The directory one attempt keeps its control socket and the successor's log
/// in.
///
/// Per attempt rather than fixed: a control socket left behind by a killed
/// attempt would make a later `bind` fail, and a successor must never be
/// pointed at a directory a finished handoff has removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandoffPaths {
    dir: PathBuf,
}

impl HandoffPaths {
    /// Where the attempt started at `started_at` keeps its control socket.
    pub(crate) fn for_attempt(data_dir: &Path, started_at: chrono::DateTime<chrono::Utc>) -> Self {
        Self {
            dir: handoff_root(data_dir).join(started_at.format("%Y%m%dT%H%M%S%.6fZ").to_string()),
        }
    }

    /// The directory a successor was pointed at.
    pub(crate) fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where the two processes sequence the rest of the handoff.
    pub(crate) fn control_socket(&self) -> PathBuf {
        self.dir.join("control.sock")
    }

    /// Where the successor's own output is kept, so a successor that failed
    /// to boot can say why in the attempt record.
    pub(crate) fn successor_log(&self) -> PathBuf {
        self.dir.join("successor.log")
    }

    /// What the predecessor tells the successor about the listeners it holds
    /// whose address it chose at runtime.
    pub(crate) fn inherited_listeners(&self) -> PathBuf {
        self.dir.join("inherited-listeners.json")
    }

    /// Create the directory, owner-only, inside the owner-only root.
    pub(crate) fn create(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    /// Remove the directory and everything in it. Best effort: a leftover
    /// directory is untidy, never incorrect, because the next attempt uses a
    /// path of its own.
    pub(crate) fn remove(&self) {
        if let Err(error) = std::fs::remove_dir_all(&self.dir) {
            if error.kind() != std::io::ErrorKind::NotFound {
                warn!(
                    dir = %self.dir.display(),
                    %error,
                    "Could not remove the self-update handoff directory"
                );
            }
        }
    }
}

/// Listeners the predecessor holds whose address is not in the arguments
/// both processes share, so the successor cannot work it out for itself.
///
/// Written by the predecessor into the attempt directory before the successor
/// starts, and read by the successor as it configures its proxy. A file
/// rather than another flag so a listener added later needs no change to how
/// a successor is started.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct InheritedListeners {
    /// The control plane's tunnel origin (ADR-107 D3): a loopback port picked
    /// from a range at startup, so a successor that searched the range again
    /// would pick a different one while the predecessor still holds this.
    #[serde(default)]
    pub(crate) tunnel_origin: Option<std::net::SocketAddr>,
    /// Console sockets the service manager passed to the predecessor, by the
    /// descriptor number they keep in the successor. Nothing else can bind
    /// their addresses while the service manager holds its own copy.
    #[serde(default)]
    pub(crate) console_sockets: Vec<std::os::fd::RawFd>,
}

impl InheritedListeners {
    /// Read what a predecessor wrote. A missing or unreadable file means
    /// "nothing to inherit", which only costs the successor a fresh choice.
    pub(crate) fn read(paths: &HandoffPaths) -> Self {
        let path = paths.inherited_listeners();
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                warn!(
                    path = %path.display(),
                    %error,
                    "Could not read what the previous version said about its listeners; this \
                     process will choose its own"
                );
                Self::default()
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                warn!(
                    path = %path.display(),
                    %error,
                    "Could not open what the previous version said about its listeners; this \
                     process will choose its own"
                );
                Self::default()
            }
        }
    }

    fn write(&self, paths: &HandoffPaths) -> std::io::Result<()> {
        std::fs::write(
            paths.inherited_listeners(),
            serde_json::to_vec(self).map_err(std::io::Error::other)?,
        )
    }

    /// [`Self::write`] for a successor about to start. Fails, with the reason
    /// to abort the handoff, only when the successor cannot do without it: it
    /// can choose another tunnel origin port, but it does not know of console
    /// sockets nobody names, and cannot bind their addresses because they are
    /// still open.
    fn announce(&self, paths: &HandoffPaths) -> Result<(), String> {
        let Err(error) = self.write(paths) else {
            return Ok(());
        };
        if !self.console_sockets.is_empty() {
            return Err(format!(
                "Could not tell the new version which console sockets it inherits, in {}: {error}",
                paths.inherited_listeners().display()
            ));
        }
        warn!(
            %error,
            "Could not record which listeners the new version inherits; it will choose its own \
             tunnel origin port"
        );
        Ok(())
    }
}

/// What the predecessor needs to run a handoff, assembled at startup and
/// shared with the update job.
pub struct HandoffSupport {
    /// Firing this makes this process's Pingora server send its listening
    /// sockets to the successor and then drain.
    pub hand_over_public_listeners: ReleaseSignal,
    /// This process's own gates. The handoff fires `stop` to close the
    /// non-Pingora listeners and end the background tasks.
    pub gates: HandoffGates,
    /// Where the per-attempt directories go.
    pub data_dir: PathBuf,
    /// The control plane's tunnel origin, so the successor can claim the port
    /// this process holds rather than searching the range again.
    pub tunnel_origin: Option<Arc<temps_core::tunnel_origin::ControlPlaneTunnelOrigin>>,
}

/// How a handoff ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HandoffOutcome {
    /// The successor holds the public sockets and reported its remaining
    /// listeners; systemd has been told it is the main process. This process
    /// must now exit 0 — it is serving nothing.
    HandedOver { successor_pid: u32 },
    /// The sockets never moved. This process is still serving, on the binary
    /// that has been put back.
    Aborted {
        reason: String,
        /// The tail of the successor's own output, when it produced any.
        successor_log: Option<String>,
    },
}

/// Hand the public listeners to a successor started from the binary now on
/// disk, or abort and keep serving.
///
/// `binary_path` is the (already replaced) binary the successor is started
/// from; `backup_path` is the `.bak` copy of the previous one, put back if
/// the successor cannot take over.
pub(crate) async fn hand_over(
    support: &HandoffSupport,
    paths: &HandoffPaths,
    binary_path: &Path,
    backup_path: Option<&Path>,
    to_version: &str,
) -> HandoffOutcome {
    let outcome = run_handoff(support, paths, binary_path, to_version).await;
    if let HandoffOutcome::Aborted { reason, .. } = &outcome {
        error!(
            to = %to_version,
            reason = %reason,
            "Self-update handoff aborted; this process keeps serving"
        );
        restore_previous_binary(binary_path, backup_path);
    }
    paths.remove();
    outcome
}

async fn run_handoff(
    support: &HandoffSupport,
    paths: &HandoffPaths,
    binary_path: &Path,
    to_version: &str,
) -> HandoffOutcome {
    if let Err(error) = paths.create() {
        return HandoffOutcome::Aborted {
            reason: format!(
                "Could not create the handoff directory {}: {error}",
                paths.dir().display()
            ),
            successor_log: None,
        };
    }

    // Before the successor starts, so it is there when it configures its
    // proxy: it cannot work these out for itself while this process still
    // holds them.
    let inherited = InheritedListeners {
        tunnel_origin: support
            .tunnel_origin
            .as_ref()
            .and_then(|origin| origin.bound_port())
            .map(|port| {
                std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port)
            }),
        console_sockets: crate::inherited_sockets::descriptors(),
    };
    if let Err(reason) = inherited.announce(paths) {
        return HandoffOutcome::Aborted {
            reason,
            successor_log: None,
        };
    }

    let mut successor = match Successor::spawn(binary_path, paths, inherited.console_sockets) {
        Ok(successor) => successor,
        Err(error) => {
            return HandoffOutcome::Aborted {
                reason: format!("Could not start {} as a successor: {error}", to_version),
                successor_log: None,
            }
        }
    };
    let successor_pid = successor.pid();
    info!(
        to = %to_version,
        pid = successor_pid,
        dir = %paths.dir().display(),
        "Started the new version as a successor; waiting for it to reach the socket handoff"
    );

    // --- Before the transfer: every failure here leaves this process serving.
    let mut channel = match successor
        .await_control_channel(&paths.control_socket(), SUCCESSOR_DEADLINE)
        .await
    {
        Ok(channel) => channel,
        Err(reason) => return successor.abort(reason).await,
    };
    let announced_pid = match successor
        .await_ready(&mut channel, SUCCESSOR_DEADLINE)
        .await
    {
        Ok(pid) => pid,
        Err(reason) => return successor.abort(reason).await,
    };

    // --- The transfer. From here the sockets are the successor's and this
    //     process can serve nothing new, so nothing below aborts.
    info!(
        to = %to_version,
        pid = announced_pid,
        "The new version is at the socket handoff; sending it ports 80/443"
    );
    support.hand_over_public_listeners.fire();

    let outstanding = support.gates.stop.release(RELEASE_TIMEOUT).await;
    if outstanding.is_empty() {
        info!("Released every listener and background task for the new version");
    } else {
        warn!(
            outstanding = ?outstanding,
            timeout_secs = RELEASE_TIMEOUT.as_secs(),
            "Some listeners did not stop before the handoff deadline; the new version may fail \
             to bind them until this process exits"
        );
    }

    if let Err(error) = channel.send(&HandoffMessage::ListenersReleased).await {
        warn!(
            %error,
            "Could not tell the new version its listeners were released; it will start them \
             once this process exits"
        );
    } else {
        match tokio::time::timeout(SERVING_DEADLINE, channel.recv()).await {
            Ok(Ok(Some(HandoffMessage::Serving))) => {
                info!(to = %to_version, "The new version is serving")
            }
            Ok(Ok(Some(other))) => warn!(
                message = ?other,
                "The new version reported an unexpected handoff step instead of serving"
            ),
            Ok(Ok(None)) => warn!(
                "The new version closed the handoff channel before reporting that it is serving"
            ),
            Ok(Err(error)) => {
                warn!(%error, "The handoff channel failed while waiting to be told the new version is serving")
            }
            Err(_) => warn!(
                timeout_secs = SERVING_DEADLINE.as_secs(),
                "The new version did not report that it is serving; it holds the public ports \
                 either way, so this process is handing the unit over regardless"
            ),
        }
    }

    // systemd tracks the unit by its main process. Moving it BEFORE exiting is
    // what keeps the unit active when this process goes away; doing it after
    // would be too late, and not doing it at all would have systemd stop the
    // whole cgroup — the successor with it.
    match notify::notify_main_pid(announced_pid) {
        Ok(true) => info!(pid = announced_pid, "systemd now tracks the new process"),
        Ok(false) => warn!(
            pid = announced_pid,
            "No NOTIFY_SOCKET to move the unit's main process with; systemd may stop the unit \
             when this process exits"
        ),
        Err(error) => error!(
            pid = announced_pid,
            %error,
            "Could not tell systemd the main process moved; systemd may stop the unit when this \
             process exits"
        ),
    }
    // The successor outlives this process: it is reparented to init and stays
    // in the unit's cgroup, which is what systemd tracks.
    successor.leave_running();
    HandoffOutcome::HandedOver {
        successor_pid: announced_pid,
    }
}

/// Put the previous binary back after an aborted handoff.
///
/// A copy, not a rename, so the `.bak` stays available if the copy itself
/// fails halfway; and never fatal, because this process is still serving the
/// old version from memory either way — the operator is told the path in the
/// attempt record.
fn restore_previous_binary(binary_path: &Path, backup_path: Option<&Path>) {
    let Some(backup) = backup_path else {
        warn!(
            binary = %binary_path.display(),
            "No backup of the previous binary was kept, so the new one stays on disk; it takes \
             effect on the next restart"
        );
        return;
    };
    match std::fs::copy(backup, binary_path) {
        Ok(_) => info!(
            binary = %binary_path.display(),
            backup = %backup.display(),
            "Put the previous binary back after the aborted handoff"
        ),
        Err(error) => error!(
            binary = %binary_path.display(),
            backup = %backup.display(),
            %error,
            "Could not put the previous binary back; the new one is on disk and will be used on \
             the next restart"
        ),
    }
}

/// The successor process, from the predecessor's side.
struct Successor {
    child: tokio::process::Child,
    log: PathBuf,
}

impl Successor {
    /// Start the new binary with this process's own arguments plus
    /// `--successor <dir>`.
    ///
    /// `console_sockets` stay open in it, under the same descriptor numbers.
    fn spawn(
        binary_path: &Path,
        paths: &HandoffPaths,
        console_sockets: Vec<std::os::fd::RawFd>,
    ) -> std::io::Result<Self> {
        let log = paths.successor_log();
        let out = std::fs::File::create(&log)?;
        let err = out.try_clone()?;
        let mut command = tokio::process::Command::new(binary_path);
        command
            .args(successor_args(std::env::args_os().skip(1), paths.dir()))
            .stdin(std::process::Stdio::null())
            // Into a file, not a pipe: a pipe nobody drains blocks the
            // successor's first noisy boot, and the predecessor is about to
            // exit, so there would be nothing left to drain it.
            .stdout(out)
            .stderr(err);
        crate::inherited_sockets::pass_on(&mut command, console_sockets);
        let child = command.spawn()?;
        Ok(Self { child, log })
    }

    fn pid(&self) -> u32 {
        self.child.id().unwrap_or_default()
    }

    /// Wait for the successor to bind its control socket and connect to it,
    /// or for the successor to exit first.
    async fn await_control_channel(
        &mut self,
        path: &Path,
        deadline: Duration,
    ) -> Result<HandoffChannel, String> {
        let until = tokio::time::Instant::now() + deadline;
        loop {
            if let Ok(channel) = HandoffChannel::connect_to(path).await {
                return Ok(channel);
            }
            if let Some(status) = self
                .child
                .try_wait()
                .map_err(|error| format!("Could not check on the new version: {error}"))?
            {
                return Err(format!(
                    "The new version exited with {status} before it reached the socket handoff"
                ));
            }
            if tokio::time::Instant::now() >= until {
                return Err(format!(
                    "The new version did not reach the socket handoff within {} s",
                    deadline.as_secs()
                ));
            }
            tokio::time::sleep(CONTROL_CONNECT_INTERVAL).await;
        }
    }

    /// Read the successor's `ready_for_sockets` and return the PID it named.
    async fn await_ready(
        &mut self,
        channel: &mut HandoffChannel,
        deadline: Duration,
    ) -> Result<u32, String> {
        match tokio::time::timeout(deadline, channel.recv()).await {
            Ok(Ok(Some(HandoffMessage::ReadyForSockets { pid }))) => Ok(pid),
            Ok(Ok(Some(other))) => Err(format!(
                "The new version reported {other:?} instead of being ready for the sockets"
            )),
            Ok(Ok(None)) => Err(
                "The new version closed the handoff channel before it was ready for the sockets"
                    .to_string(),
            ),
            Ok(Err(error)) => Err(format!("The handoff channel failed: {error}")),
            Err(_) => Err(format!(
                "The new version did not report that it was ready for the sockets within {} s",
                deadline.as_secs()
            )),
        }
    }

    /// Kill the successor and report why the handoff did not happen.
    async fn abort(mut self, reason: String) -> HandoffOutcome {
        // Killed, not asked to stop: it has not been given anything yet, and
        // a successor stuck mid-boot is exactly the case this guards.
        if let Err(error) = self.child.kill().await {
            warn!(%error, "Could not stop the new version's process after the aborted handoff");
        }
        let successor_log = read_log_tail(&self.log);
        HandoffOutcome::Aborted {
            reason,
            successor_log,
        }
    }

    /// Stop owning the successor: it is the unit's main process now.
    ///
    /// `tokio::process::Child` only kills on drop with `kill_on_drop`, which
    /// is deliberately not set here — the successor must outlive this
    /// process. Dropping the handle stops reaping it, and this process is
    /// exiting anyway, so the successor is reparented to init and stays in
    /// the unit's cgroup, which is what systemd tracks.
    fn leave_running(self) {
        std::mem::drop(self);
    }
}

/// The last [`LOG_TAIL_BYTES`] of `path`, as text, if it has any.
fn read_log_tail(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let from = len.saturating_sub(LOG_TAIL_BYTES);
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut tail = Vec::with_capacity(LOG_TAIL_BYTES as usize);
    file.take(LOG_TAIL_BYTES).read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail).trim().to_string();
    (!tail.is_empty()).then_some(tail)
}

/// This process's arguments with `--successor <dir>` on the end, and any
/// `--successor` it was itself started with removed.
///
/// A successor that is later the predecessor of another update must not pass
/// its own, finished, handoff directory to the next one: the new process
/// would wait on a socket in a directory that has been removed and the
/// handoff would time out, every time, after the first update on a host.
///
/// `--start-with-unopened-data-keys` is what an operator said about one start,
/// so it is removed as well. When the keys still do not open, the successor
/// refuses to start and this process goes on serving.
pub(crate) fn successor_args<I>(args: I, dir: &Path) -> Vec<std::ffi::OsString>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    const FLAG: &str = "--successor";
    let mut out: Vec<std::ffi::OsString> = Vec::new();
    let mut skip_value = false;
    for arg in args {
        if skip_value {
            skip_value = false;
            continue;
        }
        let as_str = arg.to_string_lossy();
        if as_str == FLAG {
            // `--successor <dir>`: the value is the next argument.
            skip_value = true;
            continue;
        }
        if as_str.starts_with("--successor=") || as_str == "--start-with-unopened-data-keys" {
            continue;
        }
        out.push(arg);
    }
    out.push(FLAG.into());
    out.push(dir.as_os_str().to_owned());
    out
}

/// Wrap a background task or listener so a handoff can sequence it (ADR-130).
///
/// It does not start until this process is released — a successor waits for
/// its predecessor to stop the same work — and it ends when this process
/// releases that work to a successor of its own, which is what lets the
/// successor bind the port or own the schedule.
///
/// In every ordinary process `start` has already fired and `stop` never
/// does, so this is the task itself plus one completed `await`.
pub(crate) fn scoped<F>(
    gates: &HandoffGates,
    name: &'static str,
    work: F,
) -> impl std::future::Future<Output = ()> + Send + 'static
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let start = gates.start.clone();
    let stop = gates.stop.clone();
    async move {
        start.wait().await;
        // Taken after the start, so the predecessor of THIS process is not
        // waiting on a holder that has not begun.
        let _hold = stop.hold(name);
        tokio::select! {
            () = work => {}
            () = stop.wait() => info!(
                task = name,
                "Stopped so the new version can take it over"
            ),
        }
    }
}

/// Like [`scoped`], for work that stops itself.
///
/// `scoped` ends a task by dropping its future, which is right for a sweep or
/// a poll loop but wrong for anything with connections in flight: a listener
/// needs to stop accepting, finish what it is serving and only then report
/// that the port is free. Such a task is handed the `stop` signal and watches
/// it; returning is how it says it has finished, and the handoff waits for
/// exactly that before telling the successor the port is its own.
pub(crate) fn gated<F>(
    gates: &HandoffGates,
    name: &'static str,
    work: F,
) -> impl std::future::Future<Output = ()> + Send + 'static
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let start = gates.start.clone();
    let stop = gates.stop.clone();
    async move {
        start.wait().await;
        let _hold = stop.hold(name);
        work.await;
        info!(task = name, "Finished; its listeners are free");
    }
}

/// The successor's half of the handoff: announce readiness, wait to be
/// released, then start everything that was held back.
///
/// Returns when the predecessor has gone, so the caller can refresh what the
/// predecessor wrote about the attempt.
///
/// `first_writes` runs once the predecessor stopped writing and before anything
/// held back does.
pub(crate) async fn run_successor<W, F>(
    paths: &HandoffPaths,
    gates: &HandoffGates,
    at_the_socket: std::sync::Arc<tokio::sync::Notify>,
    first_writes: W,
    serving: F,
) -> Result<(), String>
where
    W: std::future::Future<Output = ()>,
    F: std::future::Future<Output = ()>,
{
    let mut channel = tokio::time::timeout(
        SUCCESSOR_RELEASE_DEADLINE,
        HandoffChannel::accept_at(&paths.control_socket()),
    )
    .await
    .map_err(|_| {
        format!(
            "the predecessor did not connect to the handoff control socket within {} s",
            SUCCESSOR_RELEASE_DEADLINE.as_secs()
        )
    })?
    .map_err(|error| format!("could not accept the handoff control connection: {error}"))?;

    // Only once Pingora is actually waiting on the upgrade socket: its
    // transfer gives up after a few seconds, so announcing earlier would have
    // the predecessor send into a socket nothing has bound yet.
    at_the_socket.notified().await;
    channel
        .send(&HandoffMessage::ReadyForSockets {
            pid: std::process::id(),
        })
        .await
        .map_err(|error| format!("could not announce readiness for the sockets: {error}"))?;

    match tokio::time::timeout(SUCCESSOR_RELEASE_DEADLINE, channel.recv()).await {
        Ok(Ok(Some(HandoffMessage::ListenersReleased))) => {}
        Ok(Ok(Some(other))) => {
            return Err(format!(
                "the predecessor reported {other:?} instead of releasing its listeners"
            ))
        }
        Ok(Ok(None)) => {
            // The predecessor exited rather than releasing in order. Its
            // listeners are gone with it, so starting is correct — just
            // unsequenced, which costs a bind retry at worst.
            warn!(
                "The previous version closed the handoff channel without releasing its \
                 listeners; starting the rest of this process anyway"
            );
        }
        Ok(Err(error)) => return Err(format!("the handoff channel failed: {error}")),
        Err(_) => {
            return Err(format!(
                "the predecessor did not release its listeners within {} s",
                SUCCESSOR_RELEASE_DEADLINE.as_secs()
            ))
        }
    }

    if tokio::time::timeout(FIRST_WRITES_DEADLINE, first_writes)
        .await
        .is_err()
    {
        warn!(
            timeout_secs = FIRST_WRITES_DEADLINE.as_secs(),
            "The first writes of this process did not finish in time; starting the rest anyway"
        );
    }
    info!("The previous version released its listeners; starting this process's own");
    gates.start.fire();

    // Bounded: the predecessor is waiting to hand the unit over, and it has
    // nothing left to serve. A console that is slow (or that fails) must not
    // hold that up — the public ports are already being served from here.
    if tokio::time::timeout(SERVING_DEADLINE, serving)
        .await
        .is_err()
    {
        warn!(
            timeout_secs = SERVING_DEADLINE.as_secs(),
            "This process did not finish starting its own listeners within the handoff window;              telling the previous version to hand over regardless"
        );
    }
    if let Err(error) = channel.send(&HandoffMessage::Serving).await {
        warn!(%error, "Could not tell the previous version this process is serving");
        return Ok(());
    }

    // The predecessor writes the attempt record and exits, which closes this
    // channel. Waiting for that is how the successor knows the record is on
    // disk and can be read back.
    match channel.recv().await {
        Ok(None) => info!("The previous version has gone; this process owns the install"),
        Ok(Some(other)) => warn!(message = ?other, "Unexpected handoff step after serving"),
        Err(error) => warn!(%error, "The handoff channel failed after reporting serving"),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
