// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Applies a published release to the running install, on request from the API.
//!
//! This is the implementation behind `temps_core::SelfUpdater`; the HTTP surface
//! lives in temps-config (`GET/POST /settings/update`). It reuses the download,
//! checksum, Sigstore signature and atomic-swap machinery of `temps upgrade` —
//! the only genuinely new problems here are (a) deciding honestly whether the
//! process will come back after it exits, and (b) reporting the outcome of an
//! operation that by definition kills the process that started it.
//!
//! **How the restart works.** Nothing in temps restarts temps. Where a
//! supervisor is detected (systemd, launchd `KeepAlive`) the binary is swapped
//! and the process exits, and the supervisor brings it back on the new one.
//! Under systemd the unit's `Restart=` and exit-status settings, read again
//! right before exiting, pick a status it relaunches on (see
//! `automatic_restart_plan`); a unit that relaunches on none (`no`,
//! `on-abnormal`, a `RestartPreventExitStatus=` for both, ...) gets the manual
//! mode below instead of an outage. Elsewhere the status is
//! [`RESTART_EXIT_CODE`]. Where no supervisor is detected the binary is still
//! installed — the operator asked for the update and gets it — but the process
//! deliberately keeps running the OLD version instead of exiting into an
//! outage nothing would recover from. The capability says which of the two
//! will happen BEFORE the click, and the result says the update is not live
//! until temps is restarted. See `detect_supervisor` and `SelfUpdateRestartMode`.
//!
//! **How the outcome is reported.** The attempt is written to
//! `<data_dir>/self-update.json` as `pending` immediately before exiting, and
//! resolved on the next boot by comparing the running version against the
//! target (`reconcile_journal`). So the console can say "updated to v0.2.0" or
//! "came back on the old version" instead of the operator staring at a
//! reconnecting spinner with no idea what happened. Where this process serves
//! the public ports, booting on the target version is not enough: the attempt
//! stays `pending` until they accept connections, and fails if they never do
//! (`confirm_public_listeners`, issue #2251).

pub mod handoff;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use chrono::Utc;
use temps_core::{
    AvailableUpdate, ReleaseCheckResult, SelfUpdateAttempt, SelfUpdateBlocker,
    SelfUpdateCapability, SelfUpdateError, SelfUpdatePath, SelfUpdatePhase, SelfUpdatePolicy,
    SelfUpdateRestartMode, SelfUpdateStatus, SelfUpdater, StartedSelfUpdate, SupervisorKind,
    UpdateStatusSlot, SELF_UPDATE_JOURNAL_FILE,
};
use tracing::{error, info, warn};

use handoff::capability::{HandoffDecision, HandoffFacts, SystemdNotify};
use handoff::{HandoffPaths, HandoffSupport};

use super::exit_signal::ExitSignal;

use crate::commands::upgrade::{
    check_release_channel, check_write_permission, create_upgrade_temp_file, current_version_tag,
    download_asset_to_file, ensure_signature_published, extract_binary_from_tarball_file,
    fetch_expected_checksum, fetch_specific_release, finalize_staged_binary, host_unsigned_remedy,
    platform_target, preflight_staged_binary, seal_staged_binary, stage_vm_agent_from_tarball,
    verify_computed_checksum, verify_release_asset, ChannelCheck, GitHubRelease,
    ReleaseTrustSource, UpdateVerdict, UpgradeChannel,
};

/// Grace period between accepting the update and exiting the process. Long
/// enough for the 202 response and one status poll to reach the console, so the
/// UI can show "restarting" instead of an unexplained connection drop.
const RESTART_GRACE: std::time::Duration = std::time::Duration::from_millis(1_500);

/// Exit status of the process handing over to its supervisor after an update,
/// unless a readable systemd policy relaunches on a clean `0` (see
/// `automatic_restart_plan`).
///
/// Non-zero on purpose. A clean `0` reads as "stopped on purpose" to systemd's
/// common `Restart=on-failure` and to launchd's `KeepAlive.SuccessfulExit =
/// false`, which then leave temps down on the new binary; a non-zero status
/// is relaunched by those and by `Restart=always` alike. 75 is `EX_TEMPFAIL`
/// ("try again"), which is what the exit means.
pub(crate) const RESTART_EXIT_CODE: i32 = 75;

/// Bound on asking systemd for the unit's restart policy.
const SYSTEMCTL_SHOW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Which systemd manager runs the unit: the system one, or a user's
/// (`systemctl --user`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SystemdScope {
    System,
    User,
}

/// The systemd unit temps runs as and the settings that decide whether systemd
/// starts it again after it exits. Read at startup for the capability, and
/// again right before an update exits, so an update never exits into a unit
/// that will not relaunch it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SystemdRestartPolicy {
    pub(crate) unit: String,
    pub(crate) scope: SystemdScope,
    /// `Restart=`.
    pub(crate) restart: String,
    /// Exit statuses of `SuccessExitStatus=`, counted as a clean exit.
    pub(crate) success_exit_status: Vec<i32>,
    /// Exit statuses of `RestartPreventExitStatus=`, never restarted.
    pub(crate) prevent_exit_status: Vec<i32>,
    /// Exit statuses of `RestartForceExitStatus=`, always restarted.
    pub(crate) force_exit_status: Vec<i32>,
}

impl SystemdRestartPolicy {
    /// Whether systemd starts the unit again after its main process exits with
    /// `code`, following systemd.service(5): `RestartPreventExitStatus=` wins,
    /// then `RestartForceExitStatus=`, then `Restart=`, where 0 and the
    /// `SuccessExitStatus=` codes are clean exits. `on-abnormal`, `on-abort` and
    /// `on-watchdog` react to signals, timeouts and watchdogs, never to an exit
    /// status, and `no` never restarts.
    pub(crate) fn restarts_on_exit(&self, code: i32) -> bool {
        if self.prevent_exit_status.contains(&code) {
            return false;
        }
        if self.force_exit_status.contains(&code) {
            return true;
        }
        let clean = code == 0 || self.success_exit_status.contains(&code);
        match self.restart.as_str() {
            "always" => true,
            "on-success" => clean,
            "on-failure" => !clean,
            _ => false,
        }
    }

    /// The status an update exits with so this unit starts temps again: a clean
    /// 0 when the unit restarts on it, else [`RESTART_EXIT_CODE`], else `None`
    /// when no exit brings temps back.
    pub(crate) fn relaunch_exit_code(&self) -> Option<i32> {
        [0, RESTART_EXIT_CODE]
            .into_iter()
            .find(|code| self.restarts_on_exit(*code))
    }

    pub(crate) fn relaunches_after_update(&self) -> bool {
        self.relaunch_exit_code().is_some()
    }

    /// The command that restarts the unit through the manager that owns it.
    pub(crate) fn restart_command(&self) -> String {
        match self.scope {
            SystemdScope::System => format!("sudo systemctl restart {}", self.unit),
            SystemdScope::User => format!("systemctl --user restart {}", self.unit),
        }
    }

    /// `Restart=` plus the exit-status settings that change its meaning, as
    /// the operator would write them in the unit.
    pub(crate) fn describe(&self) -> String {
        let mut parts = vec![format!("Restart={}", self.restart)];
        for (key, codes) in [
            ("SuccessExitStatus", &self.success_exit_status),
            ("RestartPreventExitStatus", &self.prevent_exit_status),
            ("RestartForceExitStatus", &self.force_exit_status),
        ] {
            if !codes.is_empty() {
                let codes: Vec<String> = codes.iter().map(i32::to_string).collect();
                parts.push(format!("{key}={}", codes.join(" ")));
            }
        }
        parts.join(", ")
    }
}

/// How a finished update hands over to the new binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestartPlan {
    /// Exit with this status; the supervisor starts the new binary.
    Exit(i32),
    /// Keep serving the old binary until the operator restarts temps.
    Manual,
}

/// The hand-over for an install whose capability promised an automatic
/// restart. Under systemd the unit's policy picks the exit status, or turns the
/// update manual when no exit would bring temps back. An unknown policy and
/// other supervisors exit with [`RESTART_EXIT_CODE`], which `Restart=always`,
/// `Restart=on-failure`, launchd's `KeepAlive` and container restart policies
/// all relaunch.
pub(crate) fn automatic_restart_plan(
    supervisor: SupervisorKind,
    policy: Option<&SystemdRestartPolicy>,
) -> RestartPlan {
    match (supervisor, policy) {
        (SupervisorKind::Systemd, Some(policy)) => policy
            .relaunch_exit_code()
            .map_or(RestartPlan::Manual, RestartPlan::Exit),
        _ => RestartPlan::Exit(RESTART_EXIT_CODE),
    }
}

/// What the console should budget for the server to come back: the systemd unit
/// installed by `deploy.sh` uses `RestartSec=5`, plus boot (migrations, plugin
/// init). Advisory only — it drives the polling timeout, nothing else.
const ESTIMATED_RESTART_SECS: u64 = 45;

/// Bound on an operator-triggered check so a hung release API cannot leave the
/// request (and the spinner behind it) waiting indefinitely.
const CHECK_NOW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long the new version has, from the start of the check, to accept
/// connections on its public ports before the update is reported failed.
/// Pingora alone retries a busy port for 30 s before it gives up.
const LISTENER_CONFIRM_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);

/// Wait between two checks of the public ports.
const LISTENER_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Beside the journal: when the first process on an attempt's target version
/// started checking its public ports. The deadline counts from there, so a
/// process that keeps dying before its ports answer (it cannot bind them)
/// does not restart the window on every boot.
const LISTENER_CHECK_FILE: &str = "self-update-listener-check.json";

/// What [`LISTENER_CHECK_FILE`] holds.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ListenerCheckStart {
    /// The attempt it belongs to, by its `started_at`.
    attempt_started_at: chrono::DateTime<Utc>,
    first_check_at: chrono::DateTime<Utc>,
}

#[derive(Debug, Default)]
struct UpdaterState {
    phase: SelfUpdatePhase,
    phase_error: Option<String>,
    last_attempt: Option<SelfUpdateAttempt>,
    /// Live migration progress — populated while `phase == Migrating`.
    migrations_applied: Option<u32>,
    migrations_total: Option<u32>,
    current_migration_name: Option<String>,
    /// The pre-update lock capacity warning (see
    /// [`refresh_lock_capacity_warning`]), shown as a caveat.
    lock_capacity_warning: Option<String>,
}

/// Re-read the PostgreSQL lock table against the TimescaleDB chunk count and
/// record the warning, if any, for the update caveat. A check that cannot run
/// is logged and leaves the previous result in place.
async fn refresh_lock_capacity_warning(state: &RwLock<UpdaterState>, database_url: &str) {
    match crate::commands::upgrade::lock_capacity_warning(database_url).await {
        Ok(warning) => {
            if let Some(warning) = &warning {
                warn!("{warning}");
            }
            if let Ok(mut state) = state.write() {
                state.lock_capacity_warning = warning;
            }
        }
        Err(reason) => warn!("Could not check PostgreSQL lock capacity before updating: {reason}"),
    }
}

/// The public ports a `temps serve` process serves, and the signal that its
/// own proxy holds them: what decides whether an update left them serving.
pub struct PublicListeners {
    /// `--address` and `--tls-address` under `--role=all`; empty under
    /// `--role=console`, whose proxy is another process.
    pub addresses: Vec<String>,
    pub bound: temps_proxy::fatal_service::ListenersBound,
}

/// Replaces the on-disk binary and exits so the supervisor restarts it.
pub struct BinarySelfUpdater {
    /// Binary that gets replaced — the running executable, symlinks resolved.
    binary_path: PathBuf,
    /// Directory holding the update journal.
    data_dir: PathBuf,
    /// `temps serve --disable-self-update` or `TEMPS_DISABLE_SELF_UPDATE`. A hard, API-proof off switch: unlike
    /// the settings toggle, nothing reachable over HTTP can clear it.
    disabled_by_flag: bool,
    /// This machine's host policy (ADR-135). When it denies `self_update`,
    /// the binary is never replaced from the console, whatever the settings
    /// say: this updater is the execution site, so it refuses even a caller
    /// that did not pass through the handler's check.
    host_policy: temps_host_policy::LocalHostPolicy,
    supervisor: SupervisorKind,
    /// The unit's `Restart=` setting when `supervisor` is systemd and it could
    /// be read. `None` keeps the automatic restart: the non-zero exit status
    /// already covers the two policies that relaunch on one.
    systemd_restart: Option<SystemdRestartPolicy>,
    /// Split-topology note supplied by the caller, merged into `caveats()`.
    topology_caveat: Option<String>,
    /// Shared notice slot the background notifier also writes. An on-demand
    /// check republishes it so the banner and the version page never disagree.
    update_status: Arc<UpdateStatusSlot>,
    state: Arc<RwLock<UpdaterState>>,
    /// Database URL passed explicitly to the migrate child process so it works
    /// even when the parent was started with `--database-url` (not the env var).
    database_url: String,
    /// `temps serve --pre-migration-backup` or `TEMPS_PRE_MIGRATION_BACKUP`,
    /// forwarded to the migrate child as the flag (so it does not depend on the
    /// child inheriting the environment).
    pre_migration_backup: bool,
    /// The public proxy's addresses when this process serves them
    /// (`--role=all`): an update is a success only once they accept
    /// connections. Empty when another process does (`--role=console`).
    public_listeners: Vec<String>,
    /// Turns true once this process's own proxy holds those listeners. A
    /// connection alone could be answered by another program on the port.
    listeners_bound: temps_proxy::fatal_service::ListenersBound,
    /// What this process needs to hand its public listeners to a successor
    /// instead of exiting (ADR-130). `None` where the caller cannot support
    /// one at all — a `--role=console` process, or a host whose Pingora
    /// server is not in this process.
    handoff: Option<Arc<HandoffSupport>>,
    /// What the systemd unit declares about notifications, read once at
    /// startup (`systemctl show` is a subprocess; the capability endpoint is
    /// polled). `None` under any other supervisor, and until the read lands.
    systemd_notify: Arc<RwLock<Option<SystemdNotify>>>,
    /// Asked to end this process once the new binary is in place, so the
    /// requests in progress are answered first.
    exit: ExitSignal,
}

impl BinarySelfUpdater {
    /// Build the updater and resolve any attempt left `pending` by the previous
    /// process. Never fails: a bad journal or an unresolvable binary path
    /// degrades to "self-update unavailable", which the capability endpoint
    /// reports with a reason.
    ///
    /// `database_url` is set explicitly on the migrate child process rather than
    /// relying on environment inheritance, because the parent may have received
    /// it as a `--database-url` flag (not in env) and a naively-spawned child
    /// would then hard-fail clap's required-arg check.
    #[allow(
        clippy::too_many_arguments,
        reason = "every argument is a distinct process-wide fact or handle this updater owns \
                  for the life of the process; grouping them would only rename them"
    )]
    pub(crate) fn new(
        data_dir: PathBuf,
        disabled_by_flag: bool,
        host_policy: temps_host_policy::LocalHostPolicy,
        topology_caveat: Option<String>,
        update_status: Arc<UpdateStatusSlot>,
        database_url: String,
        pre_migration_backup: bool,
        public: PublicListeners,
        handoff: Option<HandoffSupport>,
        exit: ExitSignal,
    ) -> Self {
        let binary_path = std::env::current_exe()
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
            .unwrap_or_else(|e| {
                warn!("Could not determine the running binary path: {}", e);
                PathBuf::new()
            });

        let supervisor = detect_supervisor();
        let systemd_restart = match supervisor {
            SupervisorKind::Systemd => read_systemd_restart_policy(),
            _ => None,
        };
        info!(
            supervisor = supervisor.as_str(),
            systemd_unit = systemd_restart.as_ref().map(|p| p.unit.as_str()),
            systemd_restart = systemd_restart.as_ref().map(|p| p.describe()),
            binary = %binary_path.display(),
            disabled_by_flag,
            "Self-update capability initialized"
        );

        let updater = Self {
            binary_path,
            data_dir,
            disabled_by_flag,
            host_policy,
            supervisor,
            systemd_restart,
            topology_caveat,
            update_status,
            state: Arc::new(RwLock::new(UpdaterState::default())),
            database_url,
            pre_migration_backup,
            public_listeners: public.addresses,
            listeners_bound: public.bound,
            handoff: handoff.map(Arc::new),
            systemd_notify: Arc::new(RwLock::new(None)),
            exit,
        };

        let last_attempt = updater.reconcile_journal();
        if let Ok(mut state) = updater.state.write() {
            state.last_attempt = last_attempt;
        }
        // So the version page can show the lock capacity caveat before the
        // operator clicks, without waiting for a manual check.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let state = updater.state.clone();
            let database_url = updater.database_url.clone();
            runtime.spawn(async move {
                refresh_lock_capacity_warning(&state, &database_url).await;
            });
            // Whether a handoff is possible depends on the unit's `Type=` and
            // `NotifyAccess=`, which only `systemctl show` knows. Read once,
            // off the startup path: the capability endpoint is polled, and
            // spawning a subprocess per poll is not what a poll should cost.
            if supervisor == SupervisorKind::Systemd && updater.handoff.is_some() {
                let notify = updater.systemd_notify.clone();
                runtime.spawn(async move {
                    let read = match handoff::probes::systemd_unit_name() {
                        Some((unit, scope)) => {
                            handoff::probes::read_systemd_notify(&unit, scope).await
                        }
                        None => None,
                    };
                    match &read {
                        Some(read) => info!(
                            service_type = %read.service_type,
                            notify_access = %read.notify_access,
                            notify_socket = read.notify_socket,
                            accepts_main_pid = read.accepts_main_pid(),
                            "Read the systemd unit's notify settings for zero-downtime updates"
                        ),
                        None => info!(
                            "Could not read the systemd unit's notify settings; updates will \
                             restart rather than hand their listeners over"
                        ),
                    }
                    if let Ok(mut notify) = notify.write() {
                        *notify = read;
                    }
                });
            }
        }
        updater
    }

    /// The facts the handoff decision is made from, read fresh so the memory
    /// figures are the ones the operator would see now. Three small `/proc`
    /// reads; the unit's settings are the cached startup read.
    fn handoff_facts(&self) -> HandoffFacts {
        HandoffFacts {
            console_only: self.public_listeners.is_empty(),
            serves_public_ports: !self.public_listeners.is_empty() && self.handoff.is_some(),
            linux: cfg!(target_os = "linux"),
            supervisor: self.supervisor,
            notify: self
                .systemd_notify
                .read()
                .ok()
                .and_then(|notify| notify.clone()),
            memory: handoff::probes::read_memory_headroom(),
            socket_paths_fit: handoff::socket_paths_fit(&self.data_dir),
        }
    }

    /// How this install would put a new binary into service, and why.
    fn handoff_decision(&self) -> HandoffDecision {
        handoff::capability::decide(&self.handoff_facts(), self.restart_mode())
    }

    /// What the console should wait for an automatic restart to report its
    /// outcome: the restart, plus, where this process serves the public
    /// ports, the time their check may take. Otherwise a check still running
    /// would read in the console as a server that has not come back.
    fn estimated_restart_secs(&self) -> u64 {
        if self.public_listeners.is_empty() {
            ESTIMATED_RESTART_SECS
        } else {
            ESTIMATED_RESTART_SECS + LISTENER_CONFIRM_DEADLINE.as_secs()
        }
    }

    /// Whether `attempt` is waiting for this process's public ports: it
    /// targeted the running version and has not been decided.
    fn awaits_listeners(&self, attempt: &SelfUpdateAttempt) -> bool {
        !self.public_listeners.is_empty()
            && attempt.status == SelfUpdateStatus::Pending
            && attempt.to_version.as_deref() == Some(current_version_tag().as_str())
    }

    /// Decide an attempt left `pending` by [`Self::reconcile_journal`]: a
    /// success once this process's proxy holds every public listener and
    /// each accepts connections, a failure if that is still not so after
    /// [`LISTENER_CONFIRM_DEADLINE`]. Returns at once when nothing waits. Run
    /// once per process, after startup begins.
    pub(crate) async fn confirm_public_listeners(&self) {
        self.confirm_public_listeners_within(LISTENER_CONFIRM_DEADLINE, LISTENER_PROBE_INTERVAL)
            .await;
    }

    async fn confirm_public_listeners_within(
        &self,
        deadline: std::time::Duration,
        interval: std::time::Duration,
    ) {
        let waiting = self
            .state
            .read()
            .ok()
            .and_then(|state| state.last_attempt.clone())
            .filter(|attempt| self.awaits_listeners(attempt));
        let Some(mut attempt) = waiting else {
            return;
        };
        // What is left of the window the first boot on this version opened.
        let spent = (Utc::now() - self.listener_check_started(&attempt))
            .to_std()
            .unwrap_or_default();
        let remaining = deadline.saturating_sub(spent);
        let started = tokio::time::Instant::now();
        // Bound by this process first: before that, whatever answers on the
        // port (another program, the startup bind check) is not the proxy.
        let outcome = if self.listeners_bound.wait(remaining).await {
            super::listener_probe::wait_for_listeners(
                &self.public_listeners,
                remaining.saturating_sub(started.elapsed()),
                interval,
            )
            .await
        } else {
            Err(self.public_listeners.clone())
        };
        record_listener_outcome(&mut attempt, outcome, &self.binary_path, deadline);

        // The journal is written under the state lock, which a new attempt
        // takes in `try_claim` before it writes its own journal. So either
        // this write lands first and the new attempt's replaces it, or a new
        // attempt is under way (or done) and this one is no longer the last.
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let still_ours = !state.phase.is_active()
            && state.last_attempt.as_ref().is_some_and(|current| {
                current.started_at == attempt.started_at
                    && current.status == SelfUpdateStatus::Pending
            });
        if !still_ours {
            return;
        }
        match write_journal(&self.journal_path(), &attempt) {
            // Only once the outcome is on disk: otherwise the next boot
            // retries within the window this one started, not a new one.
            Ok(()) => self.forget_listener_check(),
            Err(e) => warn!("Could not persist the self-update outcome: {}", e),
        }
        state.last_attempt = Some(attempt);
    }

    /// When the check of `attempt`'s public ports began: as recorded by an
    /// earlier boot on its version, or now, recorded for the next one. An
    /// unreadable or unwritable record degrades to now, which only means the
    /// window starts over.
    fn listener_check_started(&self, attempt: &SelfUpdateAttempt) -> chrono::DateTime<Utc> {
        let path = self.data_dir.join(LISTENER_CHECK_FILE);
        let recorded = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ListenerCheckStart>(&bytes).ok())
            .filter(|check| check.attempt_started_at == attempt.started_at);
        if let Some(check) = recorded {
            return check.first_check_at;
        }
        let check = ListenerCheckStart {
            attempt_started_at: attempt.started_at,
            first_check_at: Utc::now(),
        };
        let written = serde_json::to_vec(&check)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&path, bytes));
        if let Err(e) = written {
            warn!(path = %path.display(), "Could not record when the self-update listener check began: {}", e);
        }
        check.first_check_at
    }

    /// Re-read the attempt record from disk.
    ///
    /// A successor read the journal when it was built, which was before the
    /// process it took over from wrote the record of the very update that
    /// started it. Without this the console would keep reporting the update
    /// before last.
    pub(crate) fn refresh_last_attempt(&self) {
        match read_journal(&self.journal_path()) {
            Ok(Some(attempt)) => {
                if let Ok(mut state) = self.state.write() {
                    state.last_attempt = Some(attempt);
                }
            }
            Ok(None) => {}
            Err(e) => warn!("Could not re-read the self-update journal after the handoff: {e}"),
        }
    }

    fn journal_path(&self) -> PathBuf {
        self.data_dir.join(SELF_UPDATE_JOURNAL_FILE)
    }

    /// Resolve an attempt the previous process left `pending`.
    ///
    /// The process that started the update cannot record its own outcome — it
    /// exits mid-flight by design. So its successor decides: if we are running
    /// the version the attempt targeted it succeeded, otherwise the swap did not
    /// take effect and the operator needs to know that (and where the previous
    /// binary was kept).
    fn reconcile_journal(&self) -> Option<SelfUpdateAttempt> {
        let path = self.journal_path();
        let mut attempt = match read_journal(&path) {
            Ok(attempt) => attempt?,
            Err(e) => {
                warn!(
                    "Ignoring unreadable self-update journal at {}: {}",
                    path.display(),
                    e
                );
                return None;
            }
        };

        // `InstalledPendingRestart` is resolvable too: the operator may be
        // restarting right now, which is exactly this boot.
        if !matches!(
            attempt.status,
            SelfUpdateStatus::Pending | SelfUpdateStatus::InstalledPendingRestart
        ) {
            return Some(attempt);
        }

        let running = current_version_tag();
        let awaiting_manual_restart = attempt.status == SelfUpdateStatus::InstalledPendingRestart;
        attempt.finished_at = Some(Utc::now());
        if attempt.to_version.as_deref() == Some(running.as_str()) {
            if self.public_listeners.is_empty() {
                attempt.status = SelfUpdateStatus::Succeeded;
                info!(
                    from = %attempt.from_version,
                    to = %running,
                    "Self-update completed: restarted on the new version"
                );
            } else if self.listener_window_spent(&attempt) {
                // Earlier boots on this version used up the window without
                // their ports ever answering: they kept dying first, for
                // example on a port another program holds. Decided here,
                // before this boot can die the same way.
                record_listener_outcome(
                    &mut attempt,
                    Err(self.public_listeners.clone()),
                    &self.binary_path,
                    LISTENER_CONFIRM_DEADLINE,
                );
            } else {
                // Decided by `confirm_public_listeners` once the public ports
                // answer, or not. Left `pending` on disk too, so a process that
                // dies before they do (it cannot bind them) is checked again on
                // the next boot instead of having been called a success.
                attempt.status = SelfUpdateStatus::Pending;
                attempt.finished_at = None;
                info!(
                    from = %attempt.from_version,
                    to = %running,
                    listeners = ?self.public_listeners,
                    "Restarted on the new version; the update succeeds once the public ports accept connections"
                );
            }
        } else if awaiting_manual_restart {
            // Still on the old binary, but nothing ever promised otherwise:
            // this install is waiting on a restart the operator hasn't done.
            // Calling that a failure would hide a pending upgrade, so the
            // attempt stays exactly where it is.
            attempt.finished_at = None;
            info!(
                installed = ?attempt.to_version,
                running = %running,
                "A self-update is installed and waiting for a restart"
            );
        } else {
            attempt.status = SelfUpdateStatus::Failed;
            let target = attempt
                .to_version
                .clone()
                .unwrap_or_else(|| "?".to_string());
            attempt.error = Some(format!(
                "Restarted on {running} instead of {target}. The binary swap did not take effect \
                 — the supervisor may have relaunched an older binary from a different path, or \
                 the new binary failed to start and was rolled back by the supervisor.{}",
                match &attempt.previous_binary_path {
                    Some(p) => format!(" The replaced binary was kept at {p}."),
                    None => String::new(),
                }
            ));
            error!(
                from = %attempt.from_version,
                target = %target,
                running = %running,
                "Self-update did not take effect"
            );
        }

        match write_journal(&path, &attempt) {
            Ok(()) if attempt.status != SelfUpdateStatus::Pending => self.forget_listener_check(),
            Ok(()) => {}
            Err(e) => warn!("Could not persist resolved self-update journal: {}", e),
        }
        Some(attempt)
    }

    /// Whether the boots on `attempt`'s version have used up the window for
    /// its public ports. Records the window's start on the first boot,
    /// synchronously, so a process that dies before any task runs still
    /// counts toward it.
    fn listener_window_spent(&self, attempt: &SelfUpdateAttempt) -> bool {
        let spent = (Utc::now() - self.listener_check_started(attempt))
            .to_std()
            .unwrap_or_default();
        spent >= LISTENER_CONFIRM_DEADLINE
    }

    /// Drop the record of when the listener check began, once the attempt it
    /// belongs to is decided on disk.
    fn forget_listener_check(&self) {
        let check = self.data_dir.join(LISTENER_CHECK_FILE);
        if let Err(e) = std::fs::remove_file(&check) {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!(path = %check.display(), "Could not remove the self-update listener check: {}", e);
            }
        }
    }

    /// The command an operator runs by hand when the API path is unavailable.
    /// Always answerable — there is no state in which the manual path is gone.
    fn manual_command(&self, blocker: Option<SelfUpdateBlocker>) -> String {
        match blocker {
            Some(SelfUpdateBlocker::BinaryNotWritable) => "sudo temps upgrade".to_string(),
            _ if self.supervisor == SupervisorKind::Container => {
                "docker compose pull && docker compose up -d".to_string()
            }
            _ => "temps upgrade".to_string(),
        }
    }

    /// The systemd unit's restart policy when it is known not to relaunch temps
    /// after an update exits.
    fn systemd_policy_without_relaunch(&self) -> Option<&SystemdRestartPolicy> {
        if self.supervisor != SupervisorKind::Systemd {
            return None;
        }
        self.systemd_restart
            .as_ref()
            .filter(|policy| !policy.relaunches_after_update())
    }

    /// How this install picks up a new binary. The supervisor decides, except
    /// that a systemd unit whose `Restart=` would not relaunch temps gets the
    /// manual mode: exiting there is an outage nothing recovers from.
    fn restart_mode(&self) -> SelfUpdateRestartMode {
        if self.systemd_policy_without_relaunch().is_some() {
            return SelfUpdateRestartMode::Manual;
        }
        self.supervisor.restart_mode()
    }

    /// Everything true about this install that the operator should know before
    /// clicking, but that does not stop the update. Composed rather than
    /// single-valued because a split-topology console in a container has two
    /// separate things worth saying.
    fn caveats(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if let Some(policy) = self.systemd_policy_without_relaunch() {
            parts.push(format!(
                "temps runs as the systemd unit {unit} with {settings}, which does not start it \
                 again after it exits. The new binary will be installed and temps will keep \
                 serving the current version until you run `{command}`. Set Restart=always in \
                 the unit, without a RestartPreventExitStatus= for 0 or {code}, to let updates \
                 restart temps on their own.",
                unit = policy.unit,
                settings = policy.describe(),
                command = policy.restart_command(),
                code = RESTART_EXIT_CODE,
            ));
        }
        match self.supervisor {
            SupervisorKind::Container => parts.push(
                "This server runs in a container. The new binary is written into the container's \
                 filesystem and survives a restart, but recreating the container (for example \
                 `docker compose up -d` after an image change) reverts it to the image's version \
                 — update your image tag for a durable upgrade."
                    .to_string(),
            ),
            SupervisorKind::None => parts.push(
                "No process supervisor was detected, so temps cannot restart itself. The new \
                 binary will be installed and temps will keep serving the current version until \
                 you restart it."
                    .to_string(),
            ),
            SupervisorKind::Systemd | SupervisorKind::Launchd => {}
        }
        if let Some(topology) = &self.topology_caveat {
            parts.push(topology.clone());
        }
        if let Some(warning) = self
            .state
            .read()
            .ok()
            .and_then(|state| state.lock_capacity_warning.clone())
        {
            parts.push(warning);
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    /// First blocker that applies, or `None` when an update can run.
    ///
    /// Order is deliberate: an explicit operator decision (`--disable-self-update`/`TEMPS_DISABLE_SELF_UPDATE`,
    /// then the settings toggle) is reported before any environmental problem,
    /// because "you turned this off" is the honest answer even on a host that
    /// also happens to be unsupervised.
    fn find_blocker(&self, policy: &SelfUpdatePolicy) -> Option<(SelfUpdateBlocker, String)> {
        // First: like the flag, a host policy is a decision made on the
        // machine, and no other blocker can be cleared while it stands.
        if let Err(denied) = self
            .host_policy
            .ensure_allowed(temps_host_policy::HostCapability::SelfUpdate)
        {
            return Some((SelfUpdateBlocker::DisabledByHostPolicy, denied.to_string()));
        }
        if self.disabled_by_flag {
            return Some((
                SelfUpdateBlocker::DisabledByFlag,
                "The server was started with --disable-self-update (or TEMPS_DISABLE_SELF_UPDATE). \
                 Restart it without that flag and variable to allow updates from the console; \
                 this cannot be re-enabled from the UI."
                    .to_string(),
            ));
        }
        if !policy.enabled {
            return Some((
                SelfUpdateBlocker::DisabledBySetting,
                "One-click updates are turned off in Settings → Platform. An admin can re-enable \
                 them there."
                    .to_string(),
            ));
        }
        // NOTE: a missing supervisor is deliberately NOT a blocker. Installing
        // the binary is still exactly what the operator asked for; only the
        // restart is out of reach, and `restart_mode` says so up front.
        if let Err(e) = platform_target() {
            return Some((SelfUpdateBlocker::UnsupportedPlatform, e.to_string()));
        }
        if self.binary_path.as_os_str().is_empty() {
            return Some((
                SelfUpdateBlocker::BinaryNotWritable,
                "The path of the running binary could not be determined, so it cannot be replaced."
                    .to_string(),
            ));
        }
        if let Err(e) = check_write_permission(&self.binary_path) {
            return Some((
                SelfUpdateBlocker::BinaryNotWritable,
                format!(
                    "The server user cannot replace {}: {}",
                    self.binary_path.display(),
                    e
                ),
            ));
        }
        // Checked last: an in-flight attempt is transient, and reporting it
        // ahead of a permanent blocker would hide the real problem.
        let phase = self
            .state
            .read()
            .map(|s| s.phase)
            .unwrap_or(SelfUpdatePhase::Idle);
        if phase.is_active() {
            return Some((
                SelfUpdateBlocker::InProgress,
                format!("An update is already running ({}).", phase.as_str()),
            ));
        }
        if phase == SelfUpdatePhase::PendingRestart {
            return Some((
                SelfUpdateBlocker::InProgress,
                self.awaiting_restart_reason(),
            ));
        }
        None
    }

    /// Why another update waits while an installed one has not been activated:
    /// a second install would overwrite the rollback copy of the version still
    /// serving, and leave the console unable to say which install a restart
    /// activates.
    fn awaiting_restart_reason(&self) -> String {
        let installed = self
            .state
            .read()
            .ok()
            .and_then(|s| s.last_attempt.as_ref().and_then(|a| a.to_version.clone()))
            .unwrap_or_else(|| "A new version".to_string());
        let restart = match self.systemd_restart.as_ref() {
            Some(policy) if self.supervisor == SupervisorKind::Systemd => {
                format!("run `{}`", policy.restart_command())
            }
            _ => "restart temps".to_string(),
        };
        format!(
            "{installed} is installed and waits for a restart to take effect. To activate it, \
             {restart}. Another update can be installed after that restart, so the copy of the \
             version serving now stays available for rollback."
        )
    }

    /// Test-only: production code moves the phase through `try_claim` and the
    /// job itself, which owns the transitions after the claim succeeds.
    #[cfg(test)]
    fn set_phase(&self, phase: SelfUpdatePhase, phase_error: Option<String>) {
        if let Ok(mut state) = self.state.write() {
            state.phase = phase;
            state.phase_error = phase_error;
        }
    }

    /// Take exclusive ownership of the updater, or report who already has it.
    ///
    /// Tests and sets the phase in ONE lock acquisition. The equivalent check
    /// inside `find_blocker` is advisory only: two concurrent callers can both
    /// observe `Idle` there and both proceed, which would put two jobs on the
    /// same binary, backup and temp files — capable of leaving a truncated
    /// executable behind. This is the check that actually excludes them.
    fn try_claim(&self) -> Result<(), SelfUpdateError> {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.phase.is_active() || state.phase == SelfUpdatePhase::PendingRestart {
            return Err(SelfUpdateError::AlreadyRunning {
                phase: state.phase.as_str(),
            });
        }
        state.phase = SelfUpdatePhase::Resolving;
        state.phase_error = None;
        Ok(())
    }
}

/// Refuse to install a release just because it is the newest on the tracked
/// channel when it is older than the running build, or may be -- e.g. a nightly
/// install whose channel was switched to beta, where the newest beta predates
/// the running nightly, or a development or fork build whose tag is not a
/// version. Installing it is still possible, but only by pinning the version
/// explicitly. `verdict` is the channel check's, `None` when the version was
/// pinned.
fn ensure_not_implicit_downgrade(
    verdict: Option<UpdateVerdict>,
    channel: UpgradeChannel,
    from_version: &str,
    to_version: &str,
) -> anyhow::Result<()> {
    if verdict == Some(UpdateVerdict::AheadOfChannel) {
        return Err(anyhow::anyhow!(
            "Refusing to downgrade from {from_version} to {to_version}: {to_version} is the \
             newest release on the '{}' channel, but it is older than the running build. \
             Pin {to_version} explicitly to roll back on purpose.",
            channel.as_str()
        ));
    }
    if matches!(
        verdict,
        Some(UpdateVerdict::Undetermined | UpdateVerdict::Incomparable)
    ) {
        return Err(anyhow::anyhow!(
            "Could not establish that {to_version}, the newest release on the '{}' channel, is \
             newer than the running {from_version}, so installing it could be a downgrade. To \
             install it anyway, pin {to_version} explicitly.",
            channel.as_str()
        ));
    }
    Ok(())
}

/// Resolve the channel to track: the operator's explicit setting, else the one
/// implied by the running version tag. An unparsable setting falls back to
/// inference rather than erroring, so a bad value can never wedge the checker.
pub(crate) fn resolve_channel(
    configured: Option<&str>,
    current_version: &str,
) -> (UpgradeChannel, bool) {
    match configured.and_then(UpgradeChannel::from_setting) {
        Some(channel) => (channel, true),
        None => (
            UpgradeChannel::for_installed_version(current_version),
            false,
        ),
    }
}

#[async_trait::async_trait]
impl SelfUpdater for BinarySelfUpdater {
    fn capability(&self, policy: &SelfUpdatePolicy) -> SelfUpdateCapability {
        let blocker = self.find_blocker(policy);
        let handoff = self.handoff_decision();
        let current_version = current_version_tag();
        // The capability also backs the version page, so it reports the
        // effective channel even when no update is pending.
        let (channel, pinned) = resolve_channel(policy.channel.as_deref(), &current_version);
        let (
            phase,
            phase_error,
            last_attempt,
            migrations_applied,
            migrations_total,
            current_migration_name,
        ) = match self.state.read() {
            Ok(state) => (
                state.phase,
                state.phase_error.clone(),
                state.last_attempt.clone(),
                state.migrations_applied,
                state.migrations_total,
                state.current_migration_name.clone(),
            ),
            Err(poisoned) => {
                let state = poisoned.into_inner();
                (
                    state.phase,
                    state.phase_error.clone(),
                    state.last_attempt.clone(),
                    state.migrations_applied,
                    state.migrations_total,
                    state.current_migration_name.clone(),
                )
            }
        };

        SelfUpdateCapability {
            can_apply: blocker.is_none(),
            blocker: blocker.as_ref().map(|(b, _)| *b),
            reason: blocker.as_ref().map(|(_, r)| r.clone()),
            manual_command: self.manual_command(blocker.as_ref().map(|(b, _)| *b)),
            current_version: current_version.clone(),
            worker_install: temps_core::worker_install::PlaneBuild::new(env!("TEMPS_VERSION"))
                .worker_install(),
            channel: channel.as_str().to_string(),
            channel_is_pinned: pinned,
            supervisor: self.supervisor,
            restart_mode: self.restart_mode(),
            update_path: handoff.path,
            update_path_reason: handoff.reason,
            handoff_blocker: handoff.blocker,
            binary_path: self.binary_path.display().to_string(),
            caveat: self.caveats(),
            phase,
            phase_error,
            last_attempt,
            migrations_applied,
            migrations_total,
            current_migration_name,
        }
    }

    fn start(
        &self,
        target_version: Option<String>,
        triggered_by_user_id: Option<i32>,
        policy: &SelfUpdatePolicy,
    ) -> Result<StartedSelfUpdate, SelfUpdateError> {
        if let Some((blocker, reason)) = self.find_blocker(policy) {
            if blocker == SelfUpdateBlocker::InProgress {
                let phase = self
                    .state
                    .read()
                    .map(|s| s.phase)
                    .unwrap_or(SelfUpdatePhase::Idle);
                if phase.is_active() {
                    return Err(SelfUpdateError::AlreadyRunning {
                        phase: phase.as_str(),
                    });
                }
            }
            return Err(SelfUpdateError::Unavailable { blocker, reason });
        }

        // Validate the pin BEFORE claiming the updater, so a typo fails the
        // request outright rather than occupying the updater and surfacing as
        // a background failure the caller has to go hunting for. This is also
        // the security boundary for the tag — see `normalize_release_tag`.
        let target_version = match target_version {
            Some(version) => Some(
                crate::commands::upgrade::normalize_release_tag(&version).map_err(|e| {
                    SelfUpdateError::InvalidVersion {
                        reason: e.to_string(),
                    }
                })?,
            ),
            None => None,
        };

        self.try_claim()?;

        let current_version = current_version_tag();

        let restart_mode = self.restart_mode();
        let decision = self.handoff_decision();
        // Resolved at the click, not at the handover: the operator was shown
        // this path in the capability, and a memory reading that moved in
        // between must not quietly turn a promised zero-downtime update into
        // a restart (or the reverse) minutes later.
        let handoff = (decision.path == SelfUpdatePath::SocketHandoff)
            .then(|| self.handoff.clone())
            .flatten();
        let (channel, _) = resolve_channel(policy.channel.as_deref(), &current_version);
        let job = UpdateJob {
            binary_path: self.binary_path.clone(),
            journal_path: self.journal_path(),
            from_version: current_version.clone(),
            target_version,
            triggered_by_user_id,
            restart_mode,
            supervisor: self.supervisor,
            systemd_restart: self.systemd_restart.clone(),
            channel,
            state: self.state.clone(),
            database_url: self.database_url.clone(),
            pre_migration_backup: self.pre_migration_backup.then(|| self.data_dir.clone()),
            handoff,
            exit: self.exit.clone(),
        };
        tokio::spawn(job.run());

        info!(
            user_id = ?triggered_by_user_id,
            from = %current_version,
            restart_mode = restart_mode.as_str(),
            update_path = decision.path.as_str(),
            "Self-update accepted; downloading in the background"
        );

        Ok(StartedSelfUpdate {
            current_version,
            // Nothing goes down in manual mode, so the caller has nothing to
            // wait out.
            estimated_restart_secs: match restart_mode {
                SelfUpdateRestartMode::Automatic => self.estimated_restart_secs(),
                SelfUpdateRestartMode::Manual => 0,
            },
            restart_mode,
        })
    }

    async fn check_now(&self, channel: Option<String>) -> Result<ReleaseCheckResult, String> {
        refresh_lock_capacity_warning(&self.state, &self.database_url).await;
        let current_version = current_version_tag();
        let (channel, _) = resolve_channel(channel.as_deref(), &current_version);

        let ChannelCheck {
            release,
            verdict,
            security_update,
        } = tokio::time::timeout(
            CHECK_NOW_TIMEOUT,
            check_release_channel(channel, &current_version),
        )
        .await
        .map_err(|_| {
            format!(
                "Checking the {} channel timed out after {}s.",
                channel.as_str(),
                CHECK_NOW_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| format!("Could not check the {} channel: {e}", channel.as_str()))?;

        let update_available = verdict == UpdateVerdict::Available;
        if update_available {
            self.update_status.set(AvailableUpdate {
                security_update,
                current_version: current_version.clone(),
                latest_version: release.tag_name.clone(),
                channel: channel.as_str().to_string(),
                release_url: release.html_url.clone(),
                checked_at: Utc::now(),
            });
        } else {
            // Clear rather than leave the previous notice: after switching from
            // nightly to stable the newest stable is OLDER, so it can never
            // overwrite the stale nightly notice and the banner would lie.
            self.update_status.clear();
        }

        info!(
            channel = channel.as_str(),
            current = %current_version,
            latest = %release.tag_name,
            update_available,
            ?verdict,
            "Release check requested from the console"
        );

        Ok(ReleaseCheckResult {
            channel: channel.as_str().to_string(),
            current_version,
            latest_version: Some(release.tag_name),
            release_url: Some(release.html_url),
            update_available,
            comparison: verdict.comparison(),
        })
    }

    fn available_update(&self) -> Option<AvailableUpdate> {
        self.update_status.get()
    }
}

/// The background half of an update: everything between "accepted" and "the
/// process is gone". Owns clones rather than borrowing the updater so it can
/// outlive the request that started it.
struct UpdateJob {
    binary_path: PathBuf,
    journal_path: PathBuf,
    from_version: String,
    target_version: Option<String>,
    triggered_by_user_id: Option<i32>,
    restart_mode: SelfUpdateRestartMode,
    /// What `restart_mode` was decided from. Under systemd the unit's policy
    /// is read again right before exiting, since it may have been changed and
    /// reloaded since startup; `systemd_restart` is the startup reading,
    /// used when that second read fails.
    supervisor: SupervisorKind,
    systemd_restart: Option<SystemdRestartPolicy>,
    /// Channel the "newest release" lookup uses when no version is pinned.
    channel: UpgradeChannel,
    state: Arc<RwLock<UpdaterState>>,
    /// Passed explicitly to the `temps migrate` child so the DB URL is
    /// guaranteed to be in its environment regardless of how the parent
    /// received it (flag vs env var).
    database_url: String,
    /// Data dir to pass with `--pre-migration-backup` to the migrate child,
    /// when `temps serve` was started with that flag.
    pre_migration_backup: Option<PathBuf>,
    /// Set when this update hands its public listeners to a successor instead
    /// of exiting (ADR-130). `None` keeps the exit-and-restart path.
    handoff: Option<Arc<HandoffSupport>>,
    exit: ExitSignal,
}

/// A release that is on disk with its migrations applied: what is left is
/// putting the running process onto it.
struct Applied {
    to_version: String,
    /// Where the replaced binary was kept, so an aborted handoff can put it
    /// back. `None` when keeping a backup failed, which is best effort.
    backup_path: Option<PathBuf>,
    /// How to hand over when no socket handoff is possible, decided against
    /// the unit as it was right before this point.
    plan: RestartPlan,
}

/// Failure discriminator for `UpdateJob::execute`.
///
/// The two variants have completely different semantics: a pre-swap failure
/// means the running binary was never touched, while a post-swap failure means
/// the new binary is on disk and the DB may be partially migrated — the error
/// message and journal entry must reflect that honestly.
#[derive(Debug)]
enum ExecuteError {
    /// Failed before the binary was replaced. The running binary is untouched.
    PreSwap(anyhow::Error),
    /// Binary was replaced with `to_version`, but `temps migrate` exited
    /// non-zero or could not be launched. The schema may be partially migrated.
    PostSwapMigration {
        to_version: String,
        backup_path: Option<String>,
        error: String,
        /// How many migrations completed before the failure, if known.
        migrations_applied: Option<u32>,
        /// Total migrations that were planned, if known.
        migrations_total: Option<u32>,
    },
}

impl std::fmt::Display for ExecuteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PreSwap(e) => write!(f, "{e}"),
            Self::PostSwapMigration {
                to_version,
                backup_path,
                error,
                ..
            } => {
                write!(
                    f,
                    "The binary was replaced with {to_version} but database migrations failed: \
                     {error}. The schema may be partially migrated. {}Inspect the database and \
                     re-run `temps migrate` to complete the upgrade before restarting.",
                    backup_path
                        .as_ref()
                        .map(|p| format!(
                            "The previous binary was kept at {p} — restore it with \
                             `mv {p} <binary_path>` if needed. "
                        ))
                        .unwrap_or_default()
                )
            }
        }
    }
}

/// A single NDJSON progress line emitted by `temps migrate --progress-format=json`.
///
/// Field names must match what `print_progress_json` in `migrate.rs` emits exactly.
#[derive(serde::Deserialize)]
struct MigrateProgressLine {
    event: String,
    #[serde(default)]
    index: u32,
    #[serde(default)]
    total: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    success: bool,
    /// Present on `complete` events — total migrations applied in the run.
    #[serde(default)]
    migrations_applied: u32,
    /// Present on `finished` events where `success == false` — the migration
    /// runner's own error text (e.g. the underlying DB error). Without this,
    /// a migrate failure is reported as only "migrate exited with code N",
    /// leaving the operator to go hunting through logs for what actually
    /// broke.
    #[serde(default)]
    error: Option<String>,
}

impl UpdateJob {
    fn set_phase(&self, phase: SelfUpdatePhase, phase_error: Option<String>) {
        if let Ok(mut state) = self.state.write() {
            state.phase = phase;
            state.phase_error = phase_error;
        }
    }

    /// Hand the public listeners to a successor started from the new binary.
    /// `true` when it took over and this process must exit; `false` when the
    /// handoff was aborted, the previous binary is back and this process is
    /// still serving.
    async fn hand_over(
        &self,
        support: &HandoffSupport,
        to_version: &str,
        backup_path: Option<&Path>,
        started_at: chrono::DateTime<Utc>,
    ) -> bool {
        let paths = HandoffPaths::for_attempt(&support.data_dir, started_at);
        info!(
            from = %self.from_version,
            to = %to_version,
            "Binary replaced and migrations applied — handing ports 80/443 to the new version \
             without closing them"
        );
        match handoff::hand_over(support, &paths, &self.binary_path, backup_path, to_version).await
        {
            handoff::HandoffOutcome::HandedOver { successor_pid } => {
                info!(
                    from = %self.from_version,
                    to = %to_version,
                    successor_pid,
                    "The new version has the public listeners; this process is handing the unit \
                     over and exiting"
                );
                true
            }
            handoff::HandoffOutcome::Aborted {
                reason,
                successor_log,
            } => {
                let message = format!(
                    "{to_version} was installed, its migrations were applied, but it did not \
                     take over the public ports: {reason}. The previous binary has been put \
                     back and this server is still serving {from}. Nothing went down.{log}",
                    from = self.from_version,
                    log = match &successor_log {
                        Some(log) => format!(" The new version's last output was: {log}"),
                        None => String::new(),
                    }
                );
                let attempt =
                    SelfUpdateAttempt {
                        from_version: self.from_version.clone(),
                        to_version: Some(to_version.to_string()),
                        status: SelfUpdateStatus::Failed,
                        started_at,
                        finished_at: Some(Utc::now()),
                        triggered_by_user_id: self.triggered_by_user_id,
                        error: Some(message.clone()),
                        previous_binary_path: backup_path.map(|p| p.display().to_string()),
                        // Migrations DID run, on the new binary, before the
                        // handoff was attempted: the counts are already in the
                        // journal entry `execute` wrote, and are re-stated here so
                        // the failed record does not read as "nothing happened".
                        migrations_applied: self.state.read().ok().and_then(|s| {
                            s.last_attempt.as_ref().and_then(|a| a.migrations_applied)
                        }),
                        migrations_total: self
                            .state
                            .read()
                            .ok()
                            .and_then(|s| s.last_attempt.as_ref().and_then(|a| a.migrations_total)),
                    };
                if let Err(e) = write_journal(&self.journal_path, &attempt) {
                    warn!("Could not persist the aborted handoff: {}", e);
                }
                if let Ok(mut state) = self.state.write() {
                    state.phase = SelfUpdatePhase::Failed;
                    state.phase_error = Some(message);
                    state.last_attempt = Some(attempt);
                }
                false
            }
        }
    }

    async fn run(self) {
        let started_at = Utc::now();
        match self.execute(started_at).await {
            Ok(Applied {
                to_version: target,
                backup_path,
                plan,
            }) => match plan {
                RestartPlan::Exit(code) => {
                    // The swap is done, migrations applied, and the journal
                    // says `pending`. What is left is putting this process on
                    // the new binary: by handing the public listeners to a
                    // successor where that is possible (ADR-130), otherwise
                    // by exiting so the supervisor relaunches, which the next
                    // boot resolves from the journal.
                    self.set_phase(SelfUpdatePhase::Restarting, None);
                    if let Some(support) = self.handoff.clone() {
                        if self
                            .hand_over(&support, &target, backup_path.as_deref(), started_at)
                            .await
                        {
                            // Never returns: the successor holds the ports and
                            // systemd has been told it is the main process, so
                            // this one is serving nothing. Exit status 0 — this
                            // is a deliberate, completed handover, and a
                            // supervisor must NOT start a third process.
                            tokio::time::sleep(RESTART_GRACE).await;
                            std::process::exit(0);
                        }
                        // Aborted: the sockets never moved and the previous
                        // binary is back. Keep serving; the failure is
                        // recorded.
                        return;
                    }
                    warn!(
                        from = %self.from_version,
                        to = %target,
                        exit_status = code,
                        "Binary replaced and migrations applied — finishing requests in progress, \
                         then exiting so the supervisor restarts temps on the new version"
                    );
                    tokio::time::sleep(RESTART_GRACE).await;
                    self.exit.exit_for_update(code).await;
                    std::process::exit(code);
                }
                RestartPlan::Manual => {
                    // Installed and migrated, but exiting here would take the
                    // server down with nothing to bring it back. Keep serving
                    // the old binary and make the outstanding restart obvious.
                    self.set_phase(SelfUpdatePhase::PendingRestart, None);
                    warn!(
                        from = %self.from_version,
                        to = %target,
                        "Binary replaced and migrations applied, but nothing would start temps \
                         again after it exits — temps is STILL RUNNING {} and will pick up {} \
                         when you restart it",
                        self.from_version,
                        target
                    );
                }
            },
            Err(e) => {
                // `Display` is the single source of truth for the operator
                // -facing message in both variants — building it separately
                // here would drift from `ExecuteError`'s own wording.
                let message = e.to_string();
                match e {
                    ExecuteError::PreSwap(_) => {
                        error!(
                            from = %self.from_version,
                            error = %message,
                            "Self-update failed; the running binary was left untouched"
                        );
                        // Record the failure so it survives to the UI even if
                        // the operator's tab was closed when it happened.
                        let attempt = SelfUpdateAttempt {
                            from_version: self.from_version.clone(),
                            to_version: None,
                            status: SelfUpdateStatus::Failed,
                            started_at,
                            finished_at: Some(Utc::now()),
                            triggered_by_user_id: self.triggered_by_user_id,
                            error: Some(message.clone()),
                            previous_binary_path: None,
                            migrations_applied: None,
                            migrations_total: None,
                        };
                        if let Err(e) = write_journal(&self.journal_path, &attempt) {
                            warn!("Could not persist failed self-update attempt: {}", e);
                        }
                        if let Ok(mut state) = self.state.write() {
                            state.phase = SelfUpdatePhase::Failed;
                            state.phase_error = Some(message);
                            state.last_attempt = Some(attempt);
                        }
                    }
                    ExecuteError::PostSwapMigration {
                        to_version,
                        backup_path,
                        migrations_applied,
                        migrations_total,
                        ..
                    } => {
                        // The binary IS the new version on disk. `message`
                        // (built above from `Display`) never says "the
                        // running binary was left untouched" for this variant
                        // — it was replaced. The operator needs to know the
                        // exact state so they can decide whether to run
                        // `temps migrate` themselves before restarting.
                        error!(
                            from = %self.from_version,
                            to = %to_version,
                            error = %message,
                            "Binary swapped but migrations failed; schema may be partially migrated"
                        );
                        let attempt = SelfUpdateAttempt {
                            from_version: self.from_version.clone(),
                            to_version: Some(to_version),
                            status: SelfUpdateStatus::Failed,
                            started_at,
                            finished_at: Some(Utc::now()),
                            triggered_by_user_id: self.triggered_by_user_id,
                            error: Some(message.clone()),
                            previous_binary_path: backup_path,
                            migrations_applied,
                            migrations_total,
                        };
                        if let Err(e) = write_journal(&self.journal_path, &attempt) {
                            warn!("Could not persist failed self-update attempt: {}", e);
                        }
                        if let Ok(mut state) = self.state.write() {
                            // Clear live migration progress — it's now in the journal.
                            state.migrations_applied = None;
                            state.migrations_total = None;
                            state.current_migration_name = None;
                            state.phase = SelfUpdatePhase::Failed;
                            state.phase_error = Some(message);
                            state.last_attempt = Some(attempt);
                        }
                    }
                }
            }
        }
    }

    /// Download, verify, swap the binary and run database migrations.
    ///
    /// Everything up to and including `finalize_staged_binary` is the
    /// "pre-swap" zone: a failure there leaves the running binary untouched
    /// and is returned as `ExecuteError::PreSwap`. Once the binary is on
    /// disk, any failure is `ExecuteError::PostSwapMigration` — the operator
    /// is told exactly what state the install is in and what to do next.
    async fn execute(&self, started_at: chrono::DateTime<Utc>) -> Result<Applied, ExecuteError> {
        let (to_version, backup_path) = self
            .download_verify_swap()
            .await
            .map_err(ExecuteError::PreSwap)?;

        let backup_str = backup_path.as_ref().map(|p| p.display().to_string());

        // Run the new binary's migrator so the schema is up to date before
        // anything restarts. This MUST use the new binary (not in-process) so
        // it applies migrations compiled into the new version, not the old one.
        let (migrations_applied, migrations_total) =
            self.run_migration_step(&to_version, &backup_str).await?;

        // Decided here, right before the journal records it and the process
        // acts on it, so the journal and the exit status always agree.
        let plan = self.restart_plan().await;

        // Written BEFORE the exit: once the process is gone there is no second
        // chance to record what it was doing.
        let attempt = SelfUpdateAttempt {
            from_version: self.from_version.clone(),
            to_version: Some(to_version.clone()),
            // `Pending` means "we are about to exit, resolve this on the next
            // boot". In manual mode nothing exits, so the attempt is already
            // as finished as it can get until the operator restarts.
            status: match plan {
                RestartPlan::Exit(_) => SelfUpdateStatus::Pending,
                RestartPlan::Manual => SelfUpdateStatus::InstalledPendingRestart,
            },
            started_at,
            finished_at: match plan {
                RestartPlan::Exit(_) => None,
                RestartPlan::Manual => Some(Utc::now()),
            },
            triggered_by_user_id: self.triggered_by_user_id,
            error: None,
            previous_binary_path: backup_str,
            migrations_applied: Some(migrations_applied),
            migrations_total: Some(migrations_total),
        };
        write_journal(&self.journal_path, &attempt).map_err(ExecuteError::PreSwap)?;
        if let Ok(mut state) = self.state.write() {
            // Clear live migration progress now that it's recorded in the journal.
            state.migrations_applied = None;
            state.migrations_total = None;
            state.current_migration_name = None;
            state.last_attempt = Some(attempt);
        }

        Ok(Applied {
            to_version,
            backup_path,
            plan,
        })
    }

    /// How this update hands over, decided against the unit as it is now.
    ///
    /// The capability's restart mode was read at startup; the operator may
    /// have edited the unit and run `systemctl daemon-reload` since, and
    /// systemd applies the reloaded policy at the exit. A fresh reading that
    /// fails falls back to the startup one.
    async fn restart_plan(&self) -> RestartPlan {
        if self.restart_mode == SelfUpdateRestartMode::Manual {
            return RestartPlan::Manual;
        }
        let policy = if self.supervisor == SupervisorKind::Systemd {
            match tokio::task::spawn_blocking(read_systemd_restart_policy).await {
                Ok(Some(policy)) => Some(policy),
                Ok(None) => self.systemd_restart.clone(),
                Err(e) => {
                    warn!("Reading the unit's restart policy before exiting failed: {e}");
                    self.systemd_restart.clone()
                }
            }
        } else {
            None
        };
        let plan = automatic_restart_plan(self.supervisor, policy.as_ref());
        if let (RestartPlan::Manual, Some(policy)) = (plan, policy.as_ref()) {
            warn!(
                unit = %policy.unit,
                settings = %policy.describe(),
                "The unit no longer starts temps again after it exits; keeping the old \
                 version running until `{}`",
                policy.restart_command()
            );
        }
        plan
    }

    /// Everything from "resolve release" through "replace binary on disk".
    ///
    /// A failure at any point here leaves the running binary untouched and is
    /// safe to propagate as `PreSwap`. Returns `(to_version, backup_path)`.
    async fn download_verify_swap(&self) -> anyhow::Result<(String, Option<PathBuf>)> {
        let target = platform_target()?;

        let (release, verdict) = self.resolve_release().await?;
        let to_version = release.tag_name.clone();
        if to_version == self.from_version {
            return Err(anyhow::anyhow!(
                "Already running {} — nothing to update",
                self.from_version
            ));
        }
        if verdict == Some(UpdateVerdict::UpToDate) {
            return Err(anyhow::anyhow!(
                "Already running the same build as {to_version} ({}) — nothing to update",
                self.from_version
            ));
        }
        ensure_not_implicit_downgrade(verdict, self.channel, &self.from_version, &to_version)?;

        let tarball_name = format!("temps-{}.tar.gz", target);
        let asset = release
            .assets
            .iter()
            .find(|a| a.name == tarball_name)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Release {} publishes no asset for this platform ({}). Available: {}",
                    to_version,
                    target,
                    release
                        .assets
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;

        // An unsigned release is refused before the download, not after.
        ensure_signature_published(&release, &tarball_name, false)
            .map_err(|e| e.with_unsigned_remedy(&host_unsigned_remedy(&release.tag_name)))?;

        info!(
            to = %to_version,
            size_mb = format!("{:.1}", asset.size as f64 / 1_048_576.0),
            "Downloading release asset"
        );

        // Streamed through disk, exactly like `temps upgrade`: this runs
        // INSIDE the already-serving `temps serve` process, so buffering the
        // ~110 MB tarball and ~270 MB extracted binary in memory here is the
        // same swap-thrashing risk on a small host — arguably worse, since
        // the server is live and handling requests while it happens.
        let parent = self
            .binary_path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("Cannot determine the binary's directory"))?
            .to_path_buf();

        self.set_phase(SelfUpdatePhase::Downloading, None);
        let mut download_file = create_upgrade_temp_file(&parent, ".temps-selfupdate-dl.")?;
        let download_path = download_file.path().to_path_buf();
        let computed = download_asset_to_file(
            &asset.browser_download_url,
            download_file.as_file_mut(),
            &download_path,
        )
        .await?;

        self.set_phase(SelfUpdatePhase::Verifying, None);
        // Fail closed on a missing checksum, exactly like `temps upgrade` and
        // install.sh: never install bytes that could not be verified.
        let expected = fetch_expected_checksum(&release, &tarball_name).await?;
        verify_computed_checksum(&computed, &expected)?;
        // And on its Sigstore signature, pinned to the release workflow at
        // this tag. There is no opt-out from the console: an unsigned (old)
        // release can only be installed deliberately, from a shell, with
        // `temps upgrade --allow-unsigned`.
        verify_release_asset(
            &ReleaseTrustSource::PublicGood,
            &release,
            &tarball_name,
            &computed,
            false,
        )
        .await
        .map_err(|e| e.with_unsigned_remedy(&host_unsigned_remedy(&release.tag_name)))?;

        let mut staged_file = create_upgrade_temp_file(&parent, ".temps-selfupdate-bin.")?;
        let staged_path = staged_file.path().to_path_buf();
        extract_binary_from_tarball_file(
            download_file.as_file_mut(),
            &download_path,
            staged_file.as_file_mut(),
            &staged_path,
        )?;

        // Finish and close the writable handle before preflight. Unix refuses
        // to execute a file that is still open for writing (ETXTBSY on Linux;
        // macOS may terminate it), which made every streamed self-update fail
        // here before the live binary was swapped.
        let staged_path = seal_staged_binary(staged_file)?;
        preflight_staged_binary(staged_path.as_ref())?;

        // The Firecracker guest agent ships in the same tarball and has to
        // match the host's wire protocol, so refresh it alongside the binary.
        // Strictly best-effort: staging happens before the swap so a failure
        // is known up front, and neither it nor the install below can turn a
        // verified host update into a failed one.
        let staged_agent = match stage_vm_agent_from_tarball(
            download_file.as_file_mut(),
            &download_path,
            &self.binary_path,
        ) {
            Ok(staged) => staged,
            Err(e) => {
                warn!(
                    to = %to_version,
                    binary = %self.binary_path.display(),
                    error = %e,
                    "Could not stage the Firecracker guest agent from the release; the existing one was left untouched"
                );
                None
            }
        };

        // Last look before the swap: an install whose lock table is too small
        // for its chunk count gets the warning in the log and on the version
        // page. It does not stop the update; the migration's own error names
        // the fix if it does run out.
        refresh_lock_capacity_warning(&self.state, &self.database_url).await;

        self.set_phase(SelfUpdatePhase::Installing, None);
        // Keep the outgoing binary next to the new one so a release that boots
        // but misbehaves can be reverted with a single `mv`, without network.
        let backup_path = backup_current_binary(&self.binary_path)?;
        finalize_staged_binary(&self.binary_path, staged_path)?;

        if let Some(staged_agent) = staged_agent {
            let agent_path = staged_agent.dest().to_path_buf();
            match staged_agent.install() {
                Ok(path) => info!(
                    to = %to_version,
                    agent = %path.display(),
                    "Updated the Firecracker guest agent beside the binary; re-run `temps firecracker setup` to give new sandboxes the updated agent"
                ),
                Err(e) => warn!(
                    to = %to_version,
                    agent = %agent_path.display(),
                    error = %e,
                    "Host binary updated but the Firecracker guest agent could not be replaced; it is still the previous version"
                ),
            }
        }

        if let Some(reminder) = crate::commands::firecracker::launcher_refresh_reminder() {
            warn!(to = %to_version, "{reminder}");
        }

        Ok((to_version, backup_path))
    }

    /// Spawn `<new_binary> migrate --yes --progress-format=json`, stream its
    /// NDJSON stdout into the shared state for live polling, and return the
    /// applied/total migration counts on success.
    ///
    /// On any failure (launch error, non-zero exit) this returns
    /// `ExecuteError::PostSwapMigration` — the swap has already happened so the
    /// caller must NOT describe the error as "the running binary was untouched".
    async fn run_migration_step(
        &self,
        to_version: &str,
        backup_path: &Option<String>,
    ) -> Result<(u32, u32), ExecuteError> {
        use tokio::io::AsyncBufReadExt;

        self.set_phase(SelfUpdatePhase::Migrating, None);
        info!(
            to = %to_version,
            binary = %self.binary_path.display(),
            "Running database migrations with the new binary"
        );

        let post_swap_err = |error: String| ExecuteError::PostSwapMigration {
            to_version: to_version.to_string(),
            backup_path: backup_path.clone(),
            error,
            // Counts captured from state at the moment of failure.
            migrations_applied: self.state.read().ok().and_then(|s| s.migrations_applied),
            migrations_total: self.state.read().ok().and_then(|s| s.migrations_total),
        };

        let mut child = tokio::process::Command::new(&self.binary_path)
            .args(migrate_child_args(self.pre_migration_backup.as_deref()))
            // Explicit env set: if the parent received the DB URL as a
            // `--database-url` flag it is not in the environment, so a naive
            // child spawn would fail clap's required-arg check.
            .env("TEMPS_DATABASE_URL", &self.database_url)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| post_swap_err(format!("Failed to launch migrate subprocess: {e}")))?;

        let stdout = child.stdout.take().ok_or_else(|| {
            post_swap_err("migrate subprocess stdout was not captured".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            post_swap_err("migrate subprocess stderr was not captured".to_string())
        })?;

        // Drain stderr concurrently with stdout. If nothing reads it, a child
        // that writes more than the OS pipe buffer (64KB on Linux) to stderr
        // blocks on the write while we block reading stdout — a deadlock ends
        // an update that would otherwise have succeeded.
        //
        // Piped rather than inherited so this can be logged deliberately: the
        // child has `TEMPS_DATABASE_URL` in its environment, and a
        // connection-failure message from sqlx/libpq can embed the full DSN
        // (including the password). Piping does NOT by itself keep the
        // credential out of the parent's own log stream — `warn!` below IS
        // the parent's log stream, same as `Stdio::inherit()` would have
        // been, just structured instead of raw. `redact_dsn` is what
        // removes URL credentials and withholds ambiguous DSN diagnostics.
        let stderr_task = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    warn!(
                        target: "temps_cli::self_update::migrate_stderr",
                        "{}",
                        redact_dsn(&line)
                    );
                }
            }
        });

        let mut lines = tokio::io::BufReader::new(stdout).lines();
        let mut applied: u32 = 0;
        let mut total: u32 = 0;
        // The migration that failed and why, if any `finished` event reports
        // `success: false` — carried into the final error so the operator
        // sees the actual DB failure instead of just an exit code.
        let mut last_failure: Option<(String, String)> = None;

        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(event) = serde_json::from_str::<MigrateProgressLine>(&line) {
                match event.event.as_str() {
                    "started" => {
                        total = event.total;
                        if let Ok(mut state) = self.state.write() {
                            state.migrations_total = Some(total);
                            state.current_migration_name = Some(event.name.clone());
                        }
                        info!(
                            index = event.index,
                            total = event.total,
                            name = %event.name,
                            "Applying migration"
                        );
                    }
                    "finished" => {
                        // The failure also reaches the update result and logs via
                        // the structured progress stream.
                        let error = event.error.as_deref().map(redact_dsn);
                        if event.success {
                            applied += 1;
                        } else {
                            last_failure = Some((
                                event.name.clone(),
                                error
                                    .as_deref()
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| "no error detail reported".to_string()),
                            ));
                        }
                        if let Ok(mut state) = self.state.write() {
                            state.migrations_applied = Some(applied);
                            state.current_migration_name = None;
                        }
                        info!(
                            index = event.index,
                            total = event.total,
                            name = %event.name,
                            success = event.success,
                            error = error.as_deref().unwrap_or(""),
                            "Migration step finished"
                        );
                    }
                    "complete" => {
                        // Authoritative count from the child — use it if
                        // higher than our per-event counter (defensive).
                        if event.migrations_applied > applied {
                            applied = event.migrations_applied;
                            if let Ok(mut state) = self.state.write() {
                                state.migrations_applied = Some(applied);
                            }
                        }
                    }
                    "up_to_date" => {
                        // No migrations needed — counts stay at zero.
                        info!("Database already up to date; no migrations to apply");
                    }
                    _ => {}
                }
            }
        }

        let status = child
            .wait()
            .await
            .map_err(|e| post_swap_err(format!("Failed to wait for migrate subprocess: {e}")))?;
        // Exiting closes the child's stderr, so this drains any remaining
        // buffered lines and then returns; best-effort, a panicked drain task
        // must not fail an otherwise-successful migration.
        let _ = stderr_task.await;

        if !status.success() {
            let code = status.code().unwrap_or(-1);
            let error = match &last_failure {
                Some((name, detail)) => {
                    format!("migration '{name}' failed: {detail} (migrate exited with code {code})")
                }
                None => format!("migrate exited with code {code}"),
            };
            return Err(ExecuteError::PostSwapMigration {
                to_version: to_version.to_string(),
                backup_path: backup_path.clone(),
                error,
                migrations_applied: Some(applied),
                migrations_total: Some(total),
            });
        }

        info!(
            applied = applied,
            total = total,
            "Database migrations completed successfully"
        );
        Ok((applied, total))
    }

    /// The release to install: an explicit pin, or the newest one on the channel
    /// this install already tracks (inferred from the running version tag, the
    /// same rule the startup notifier uses). With it, unless the version was pinned, how the
    /// channel check ordered it against the running build.
    async fn resolve_release(&self) -> anyhow::Result<(GitHubRelease, Option<UpdateVerdict>)> {
        match &self.target_version {
            Some(version) => Ok((fetch_specific_release(version).await?, None)),
            None => {
                let check = check_release_channel(self.channel, &self.from_version).await?;
                Ok((check.release, Some(check.verdict)))
            }
        }
    }
}

/// Remove URL userinfo or suppress diagnostics with sensitive DSN options.
///
/// Defense in depth for the `migrate` child's stderr: that child has
/// `TEMPS_DATABASE_URL` in its environment, and a connection-failure message
/// from sqlx/libpq is not guaranteed never to embed the DSN (including the
/// password) in its `Display` output. Piping stderr into `warn!` instead of
/// inheriting it only changes WHERE the line goes, not whether it contains a
/// credential — this is what actually keeps one out of the log.
fn redact_dsn(line: &str) -> std::borrow::Cow<'_, str> {
    const WITHHELD: &str = "[database connection details redacted]";
    // libpq accepts spaces around '=' and quoted/escaped values. Do not
    // attempt to find the end of a password in arbitrary log text.
    if line.match_indices('=').any(|(i, _)| {
        let key = line[..i]
            .trim_end()
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .unwrap_or_default();
        [
            "password",
            "sslpassword",
            "passfile",
            "pgpassword",
            "pgpassfile",
        ]
        .iter()
        .any(|name| key.eq_ignore_ascii_case(name))
    }) {
        return std::borrow::Cow::Borrowed(WITHHELD);
    }
    if !line.contains("://") {
        return std::borrow::Cow::Borrowed(line);
    }
    let mut result = String::with_capacity(line.len());
    let mut rest = line;
    let mut redacted_any = false;
    while let Some(scheme_pos) = rest.find("://") {
        let (before, after_marker) = rest.split_at(scheme_pos + 3);
        // Query keys may be percent encoded. Suppress the whole diagnostic
        // even when URL parsing would fail, including malformed userinfo.
        let token = after_marker.split_whitespace().next().unwrap_or_default();
        if token.contains(['?', '#'])
            || token
                .split_once('/')
                .is_some_and(|(_, path)| path.contains('@'))
        {
            return std::borrow::Cow::Borrowed(WITHHELD);
        }
        result.push_str(before);
        // The userinfo component, if present, ends at the next '/' or
        // whitespace — scan only that span for a trailing '@'.
        let boundary = after_marker
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(after_marker.len());
        let candidate = &after_marker[..boundary];
        if let Some(at_pos) = candidate.rfind('@') {
            result.push_str("***@");
            redacted_any = true;
            rest = &after_marker[at_pos + 1..];
        } else {
            result.push_str(candidate);
            rest = &after_marker[boundary..];
        }
    }
    result.push_str(rest);
    if redacted_any {
        std::borrow::Cow::Owned(result)
    } else {
        std::borrow::Cow::Borrowed(line)
    }
}

/// Is this process running inside a container? Checked before anything else,
/// because a swapped binary there is silently discarded on the next recreate.
fn in_container() -> bool {
    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        return true;
    }
    // Fallback for runtimes that create neither marker file.
    std::fs::read_to_string("/proc/1/cgroup").is_ok_and(|cgroup| {
        cgroup.contains("/docker/")
            || cgroup.contains("/docker-")
            || cgroup.contains("containerd")
            || cgroup.contains("kubepods")
            || cgroup.contains("/lxc/")
    })
}

/// Identify what will restart this process after it exits.
///
/// Both signals are set by the supervisor itself in the child's environment,
/// so they cannot be faked by a wrong assumption about how temps was launched:
/// systemd exports `INVOCATION_ID`, launchd exports `XPC_SERVICE_NAME`.
fn detect_supervisor() -> SupervisorKind {
    if in_container() {
        return SupervisorKind::Container;
    }
    if std::env::var_os("INVOCATION_ID").is_some() && running_under_systemd_service() {
        return SupervisorKind::Systemd;
    }
    // launchd sets this for managed jobs; processes started from a terminal
    // inherit the literal "0", which means "not a launchd service".
    if std::env::var("XPC_SERVICE_NAME").is_ok_and(|v| v != "0") {
        return SupervisorKind::Launchd;
    }
    SupervisorKind::None
}

/// Corroborate `INVOCATION_ID` against the cgroup this process actually lives in.
///
/// `INVOCATION_ID` is inherited, so a shell started inside a unit — or anything
/// launched via `systemd-run` — carries it without being a restartable service.
/// Believing it there would make temps exit expecting a restart that never
/// comes, i.e. turn an update into an outage. A real service lives in a
/// `*.service` cgroup, so require that too. If the cgroup cannot be read (not
/// Linux, or an unusual mount), fall back to trusting the env var rather than
/// downgrading a legitimate systemd install to manual restarts.
fn running_under_systemd_service() -> bool {
    match std::fs::read_to_string("/proc/self/cgroup") {
        Ok(cgroup) => service_unit_from_cgroup(&cgroup).is_some(),
        Err(_) => true,
    }
}

/// The `*.service` unit a `/proc/self/cgroup` listing places this process in,
/// and the manager that runs it: a unit below a `user@<uid>.service` belongs
/// to that user's manager (`systemctl --user`).
fn service_unit_from_cgroup(cgroup: &str) -> Option<(String, SystemdScope)> {
    cgroup.lines().find_map(|line| {
        let path = line.splitn(3, ':').nth(2).unwrap_or(line);
        let mut components = path.rsplit('/');
        let unit = components
            .next()
            .filter(|unit| unit.ends_with(".service"))?;
        let scope = if components.any(|c| c.starts_with("user@") && c.ends_with(".service")) {
            SystemdScope::User
        } else {
            SystemdScope::System
        };
        Some((unit.to_string(), scope))
    })
}

/// Read the restart settings of the unit this process runs as, from the
/// manager that owns it.
///
/// `None` when the unit or its policy cannot be determined (no cgroup file,
/// no `systemctl`, a hung or failing call): the caller then keeps the
/// automatic restart, which the non-zero [`RESTART_EXIT_CODE`] makes safe for
/// both `Restart=always` and `Restart=on-failure`.
fn read_systemd_restart_policy() -> Option<SystemdRestartPolicy> {
    let cgroup = match std::fs::read_to_string("/proc/self/cgroup") {
        Ok(cgroup) => cgroup,
        Err(e) => {
            warn!("Could not read /proc/self/cgroup to find the systemd unit: {e}");
            return None;
        }
    };
    let (unit, scope) = service_unit_from_cgroup(&cgroup)?;
    let parsed = systemctl_show_restart(&unit, scope).and_then(|stdout| {
        parse_restart_properties(&stdout)
            .ok_or_else(|| format!("systemctl show {unit} printed no Restart= value"))
    });
    match parsed {
        Ok(properties) => Some(SystemdRestartPolicy {
            unit,
            scope,
            restart: properties.restart,
            success_exit_status: properties.success_exit_status,
            prevent_exit_status: properties.prevent_exit_status,
            force_exit_status: properties.force_exit_status,
        }),
        Err(reason) => {
            warn!(unit = %unit, "Could not read the unit's restart settings: {reason}");
            None
        }
    }
}

/// The unit properties that decide whether systemd restarts it after an exit.
const RESTART_PROPERTIES: &str =
    "--property=Restart,SuccessExitStatus,RestartPreventExitStatus,RestartForceExitStatus";

/// `systemctl [--user] show <unit>` for [`RESTART_PROPERTIES`], bounded by
/// [`SYSTEMCTL_SHOW_TIMEOUT`] so a stuck D-Bus cannot hold up startup or an
/// update's exit.
fn systemctl_show_restart(unit: &str, scope: SystemdScope) -> Result<String, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut command = Command::new("systemctl");
    if scope == SystemdScope::User {
        command.arg("--user");
    }
    let mut child = command
        .args(["show", unit, RESTART_PROPERTIES])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not run systemctl show {unit}: {e}"))?;
    let deadline = std::time::Instant::now() + SYSTEMCTL_SHOW_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "systemctl show {unit} did not answer within {} s",
                    SYSTEMCTL_SHOW_TIMEOUT.as_secs()
                ));
            }
            Err(e) => return Err(format!("waiting for systemctl show {unit} failed: {e}")),
        }
    };
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_string(&mut stdout)
            .map_err(|e| format!("reading systemctl show {unit} output failed: {e}"))?;
    }
    if !status.success() {
        return Err(format!("systemctl show {unit} exited with {status}"));
    }
    Ok(stdout)
}

/// What `systemctl show` printed for [`RESTART_PROPERTIES`].
#[derive(Debug, Default, PartialEq, Eq)]
struct RestartProperties {
    restart: String,
    success_exit_status: Vec<i32>,
    prevent_exit_status: Vec<i32>,
    force_exit_status: Vec<i32>,
}

/// Parse the `Key=value` lines of `systemctl show`. `None` without a
/// non-empty `Restart=`. The exit-status lists hold numeric statuses followed
/// by signal names; signals never match an exit status, so only the numbers
/// are kept.
fn parse_restart_properties(stdout: &str) -> Option<RestartProperties> {
    let mut properties = RestartProperties::default();
    for line in stdout.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let codes = || -> Vec<i32> {
            value
                .split_whitespace()
                .filter_map(|token| token.parse().ok())
                .collect()
        };
        match key.trim() {
            "Restart" => properties.restart = value.trim().to_string(),
            "SuccessExitStatus" => properties.success_exit_status = codes(),
            "RestartPreventExitStatus" => properties.prevent_exit_status = codes(),
            "RestartForceExitStatus" => properties.force_exit_status = codes(),
            _ => {}
        }
    }
    (!properties.restart.is_empty()).then_some(properties)
}

/// Arguments for the `temps migrate` child of an update. With
/// `pre_migration_backup` (the data dir of a `temps serve
/// --pre-migration-backup`), the child takes the backup into that same data
/// dir.
pub(crate) fn migrate_child_args(pre_migration_backup: Option<&Path>) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        "migrate".into(),
        "--yes".into(),
        "--progress-format=json".into(),
    ];
    if let Some(data_dir) = pre_migration_backup {
        args.push(crate::commands::schema_upgrade::BACKUP_FLAG.into());
        args.push("--data-dir".into());
        args.push(data_dir.as_os_str().to_owned());
    }
    args
}

/// Copy the current binary aside as `<binary>.bak`, returning where it went.
///
/// A copy (not a rename) so the target is never momentarily absent — if the
/// process dies between the two steps, the install is still intact. Best
/// effort: failing to keep a backup must not block an otherwise valid update,
/// since the release remains downloadable.
/// Decide `attempt` from whether the public listeners answered.
fn record_listener_outcome(
    attempt: &mut SelfUpdateAttempt,
    outcome: Result<(), Vec<String>>,
    binary_path: &Path,
    deadline: std::time::Duration,
) {
    attempt.finished_at = Some(Utc::now());
    let target = attempt
        .to_version
        .clone()
        .unwrap_or_else(|| "?".to_string());
    match outcome {
        Ok(()) => {
            attempt.status = SelfUpdateStatus::Succeeded;
            info!(
                from = %attempt.from_version,
                to = %target,
                "Self-update completed: the new version serves its public ports"
            );
        }
        Err(refused) => {
            attempt.status = SelfUpdateStatus::Failed;
            let rollback = match &attempt.previous_binary_path {
                Some(previous) => format!(
                    " To go back to the previous version, run `sudo mv {} {}` and restart \
                     Temps.",
                    shell_quote(previous),
                    shell_quote(&binary_path.display().to_string())
                ),
                None => String::new(),
            };
            attempt.error = Some(format!(
                "Restarted on {target}, but its proxy was not serving {} {} s after it \
                 first started, so applications are unreachable. Its log names the cause: a \
                 bind error means another program holds the port.{rollback}",
                refused.join(", "),
                deadline.as_secs()
            ));
            error!(
                from = %attempt.from_version,
                to = %target,
                refused = ?refused,
                "Self-update failed: the new version does not serve its public ports"
            );
        }
    }
}

/// `value` as one shell word: as it is when it needs no quoting, otherwise in
/// single quotes, so a path with a space can be pasted into a command.
fn shell_quote(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c));
    if plain {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

fn backup_current_binary(binary_path: &Path) -> anyhow::Result<Option<PathBuf>> {
    let backup_path = binary_path.with_extension("bak");
    match std::fs::copy(binary_path, &backup_path) {
        Ok(_) => {
            info!(
                "Previous binary kept at {} — restore it with `mv {} {}` if the new version misbehaves",
                backup_path.display(),
                backup_path.display(),
                binary_path.display()
            );
            Ok(Some(backup_path))
        }
        Err(e) => {
            warn!(
                "Could not keep a backup of the current binary at {}: {}",
                backup_path.display(),
                e
            );
            Ok(None)
        }
    }
}

fn read_journal(path: &Path) -> anyhow::Result<Option<SelfUpdateAttempt>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("Failed to read {}: {}", path.display(), e))?;
    let attempt = serde_json::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("Failed to parse {}: {}", path.display(), e))?;
    Ok(Some(attempt))
}

fn write_journal(path: &Path, attempt: &SelfUpdateAttempt) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("Failed to create {}: {}", parent.display(), e))?;
    }
    let json = serde_json::to_string_pretty(attempt)
        .map_err(|e| anyhow::anyhow!("Failed to serialize the update journal: {}", e))?;
    std::fs::write(path, json)
        .map_err(|e| anyhow::anyhow!("Failed to write {}: {}", path.display(), e))
}

#[cfg(test)]
mod tests;
