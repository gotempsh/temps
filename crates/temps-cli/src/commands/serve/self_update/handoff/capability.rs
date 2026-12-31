// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether an update may hand its public listening sockets to a successor
//! instead of closing them (ADR-130), decided from facts about this process
//! and reported in the capability before the operator clicks.
//!
//! The decision is a pure function of [`HandoffFacts`] so every branch is a
//! unit test: the probes that gather those facts (systemd, `/proc`) are not
//! reproducible in a test, and getting the decision wrong costs an outage —
//! either a handoff attempted where it cannot work, or a restart taken where
//! it was never needed.

use temps_core::{SelfUpdateHandoffBlocker, SelfUpdatePath, SelfUpdateRestartMode, SupervisorKind};

use super::MAX_SOCKET_PATH_BYTES;

/// Memory the successor needs beyond this process's own resident set before a
/// handoff is attempted.
///
/// During the handoff both processes are resident: the successor loads the
/// same pools, plugins and routing tables, so it converges on roughly the
/// same resident set. The margin on top is for the peak while the successor
/// is still loading (allocator churn, the route-table snapshot built twice)
/// on the 1 vCPU / 2 GB target, where going into swap would make the proxy
/// miss the drain deadline and drop the very requests the handoff exists to
/// protect.
pub(crate) const HANDOFF_MEMORY_MARGIN_BYTES: u64 = 256 * 1024 * 1024;

/// What `systemctl show` says about the unit running this process, as far as
/// a `MAINPID=` notification is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SystemdNotify {
    /// The unit's `Type=` (`notify`, `simple`, `exec`, ...).
    pub(crate) service_type: String,
    /// The unit's `NotifyAccess=` (`none`, `main`, `exec`, `all`).
    pub(crate) notify_access: String,
    /// Whether `NOTIFY_SOCKET` is in this process's environment, i.e. whether
    /// systemd is listening for notifications at all.
    pub(crate) notify_socket: bool,
}

impl SystemdNotify {
    /// Whether systemd would act on `MAINPID=<successor>` from this process.
    ///
    /// All three have to hold. `Type=notify` is what makes systemd track the
    /// unit by notifications rather than by the forked PID; `NotifyAccess`
    /// must admit the main process (`main` or `all` — `exec` admits control
    /// processes, `none` nothing); and `NOTIFY_SOCKET` must be set, or there
    /// is nowhere to send it even if the unit says it would be read.
    pub(crate) fn accepts_main_pid(&self) -> bool {
        self.notify_socket
            && self.service_type.eq_ignore_ascii_case("notify")
            && ["main", "all"]
                .iter()
                .any(|access| self.notify_access.eq_ignore_ascii_case(access))
    }
}

/// `MemAvailable` and this process's resident set, both in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MemoryHeadroom {
    pub(crate) available_bytes: u64,
    pub(crate) resident_bytes: u64,
}

impl MemoryHeadroom {
    /// Whether a second process of this size fits in what is still available.
    pub(crate) fn fits_a_successor(&self) -> bool {
        self.available_bytes
            >= self
                .resident_bytes
                .saturating_add(HANDOFF_MEMORY_MARGIN_BYTES)
    }
}

/// Everything about this process that decides the update path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandoffFacts {
    /// This process binds the public ports itself (`--role=all`), so it has
    /// listening sockets to hand over.
    pub(crate) serves_public_ports: bool,
    /// `--role=console`: the public ports belong to another process, which an
    /// update of this one leaves alone.
    pub(crate) console_only: bool,
    /// Pingora's `SCM_RIGHTS` socket transfer exists on Linux only.
    pub(crate) linux: bool,
    pub(crate) supervisor: SupervisorKind,
    /// What the unit declares, when systemd runs this process. `None` under
    /// any other supervisor, and when `systemctl show` could not be read.
    pub(crate) notify: Option<SystemdNotify>,
    /// `None` when `/proc` could not be read: treated as "does not fit",
    /// because an unmeasured host is exactly the small one this guards.
    pub(crate) memory: Option<MemoryHeadroom>,
    /// Whether the handoff's unix sockets, which live under the data
    /// directory, have addresses short enough to bind.
    pub(crate) socket_paths_fit: bool,
}

/// The chosen path, the one obstacle to the handoff, and why — ready to be
/// copied into the capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandoffDecision {
    pub(crate) path: SelfUpdatePath,
    pub(crate) blocker: Option<SelfUpdateHandoffBlocker>,
    pub(crate) reason: String,
}

/// Decide how an update would put the new binary into service.
///
/// `restart_mode` is the existing supervisor decision and still governs the
/// fallback: a host nothing would relaunch installs the binary and keeps
/// serving the old one, exactly as before this existed.
pub(crate) fn decide(facts: &HandoffFacts, restart_mode: SelfUpdateRestartMode) -> HandoffDecision {
    match handoff_blocker(facts) {
        None => HandoffDecision {
            path: SelfUpdatePath::SocketHandoff,
            blocker: None,
            reason: "The new version will take over ports 80/443 from this process over a \
                     socket handoff, so applications stay reachable throughout the update."
                .to_string(),
        },
        Some((blocker, why)) => {
            let (path, consequence) = match restart_mode {
                SelfUpdateRestartMode::Automatic if facts.console_only => (
                    SelfUpdatePath::Restart,
                    "Temps will exit once the binary is replaced and the supervisor will start \
                     it again on the new version; the public ports stay open in `temps proxy` for \
                     that restart.",
                ),
                SelfUpdateRestartMode::Automatic => (
                    SelfUpdatePath::Restart,
                    "Temps will exit once the binary is replaced and the supervisor will start \
                     it again on the new version; the public ports are closed for that restart.",
                ),
                SelfUpdateRestartMode::Manual => (
                    SelfUpdatePath::Install,
                    "The binary will be replaced and Temps will keep serving the current \
                     version until you restart it.",
                ),
            };
            HandoffDecision {
                path,
                blocker: Some(blocker),
                reason: format!("{why} {consequence}"),
            }
        }
    }
}

/// The first obstacle to a socket handoff, most fundamental first, with the
/// operator-facing sentence naming the specific thing that is in the way.
fn handoff_blocker(facts: &HandoffFacts) -> Option<(SelfUpdateHandoffBlocker, String)> {
    if !facts.serves_public_ports {
        return Some((
            SelfUpdateHandoffBlocker::NotServingPublicPorts,
            "This process runs the console only (`--role=console`), so it holds no public \
             listening socket to hand over — the sibling `temps proxy` does."
                .to_string(),
        ));
    }
    if !facts.linux {
        return Some((
            SelfUpdateHandoffBlocker::UnsupportedOs,
            "Handing listening sockets to another process uses `SCM_RIGHTS`, which Pingora \
             implements on Linux only."
                .to_string(),
        ));
    }
    match facts.supervisor {
        SupervisorKind::Systemd => {}
        SupervisorKind::Launchd => {
            return Some((
                SelfUpdateHandoffBlocker::SupervisorCannotFollow,
                "launchd tracks this service by the process it started and cannot be told that \
                 another PID is now the main one."
                    .to_string(),
            ))
        }
        SupervisorKind::Container => {
            return Some((
                SelfUpdateHandoffBlocker::SupervisorCannotFollow,
                "This server runs in a container, whose supervisor is the container runtime: \
                 there is no unit to move onto a second process."
                    .to_string(),
            ))
        }
        SupervisorKind::None => {
            return Some((
                SelfUpdateHandoffBlocker::SupervisorCannotFollow,
                "No process supervisor was detected, so nothing would adopt the second process \
                 the handoff starts."
                    .to_string(),
            ))
        }
    }
    match &facts.notify {
        None => {
            return Some((
                SelfUpdateHandoffBlocker::UnitNotNotify,
                "The systemd unit's `Type=` and `NotifyAccess=` could not be read, so Temps \
                 cannot tell whether systemd would follow the update onto a second process. \
                 Set `Type=notify` and `NotifyAccess=main` on the unit."
                    .to_string(),
            ))
        }
        Some(notify) if !notify.accepts_main_pid() => {
            return Some((
                SelfUpdateHandoffBlocker::UnitNotNotify,
                format!(
                    "The systemd unit has Type={} and NotifyAccess={}{}, so the \
                     `MAINPID=` notification that moves the unit onto the new process would be \
                     ignored. Set `Type=notify` and `NotifyAccess=main` on the unit \
                     (`systemctl daemon-reload` then restart Temps once).",
                    notify.service_type,
                    notify.notify_access,
                    if notify.notify_socket {
                        ""
                    } else {
                        ", and NOTIFY_SOCKET is not set in this process's environment"
                    }
                ),
            ))
        }
        Some(_) => {}
    }
    if !facts.socket_paths_fit {
        return Some((
            SelfUpdateHandoffBlocker::SocketPathTooLong,
            format!(
                "The handoff passes the listening sockets over unix sockets under the data \
                 directory, and a unix socket address holds at most {MAX_SOCKET_PATH_BYTES} \
                 bytes — the data directory here is nested too deeply for that. Move it \
                 (`--data-dir`/`TEMPS_DATA_DIR`) closer to the root."
            ),
        ));
    }
    match facts.memory {
        None => Some((
            SelfUpdateHandoffBlocker::InsufficientMemory,
            format!(
                "Available memory could not be read, so Temps cannot confirm that a second \
                 process fits alongside this one — the handoff needs about this process's own \
                 resident set plus {} MB.",
                HANDOFF_MEMORY_MARGIN_BYTES / (1024 * 1024)
            ),
        )),
        Some(memory) if !memory.fits_a_successor() => Some((
            SelfUpdateHandoffBlocker::InsufficientMemory,
            format!(
                "The handoff runs two Temps processes for a few seconds, which needs about \
                 {needed} MB on top of what is in use, and only {available} MB is available.",
                needed = (memory.resident_bytes + HANDOFF_MEMORY_MARGIN_BYTES) / (1024 * 1024),
                available = memory.available_bytes / (1024 * 1024),
            ),
        )),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1024 * 1024 * 1024;

    fn notify_unit() -> SystemdNotify {
        SystemdNotify {
            service_type: "notify".to_string(),
            notify_access: "main".to_string(),
            notify_socket: true,
        }
    }

    fn handoff_capable() -> HandoffFacts {
        HandoffFacts {
            serves_public_ports: true,
            console_only: false,
            linux: true,
            supervisor: SupervisorKind::Systemd,
            notify: Some(notify_unit()),
            memory: Some(MemoryHeadroom {
                available_bytes: 2 * GB,
                resident_bytes: 400 * 1024 * 1024,
            }),
            socket_paths_fit: true,
        }
    }

    #[test]
    fn a_role_all_systemd_notify_install_with_memory_hands_the_sockets_over() {
        let decision = decide(&handoff_capable(), SelfUpdateRestartMode::Automatic);
        assert_eq!(decision.path, SelfUpdatePath::SocketHandoff);
        assert_eq!(decision.blocker, None);
        assert!(
            decision.reason.contains("80/443"),
            "the reason must name the ports that keep serving: {}",
            decision.reason
        );
    }

    #[test]
    fn a_console_only_process_has_no_socket_to_hand_over() {
        let facts = HandoffFacts {
            serves_public_ports: false,
            console_only: true,
            ..handoff_capable()
        };
        let decision = decide(&facts, SelfUpdateRestartMode::Automatic);
        assert_eq!(decision.path, SelfUpdatePath::Restart);
        assert_eq!(
            decision.blocker,
            Some(SelfUpdateHandoffBlocker::NotServingPublicPorts)
        );
        assert!(decision.reason.contains("--role=console"));
        assert!(
            decision.reason.contains("the public ports stay open"),
            "{}",
            decision.reason
        );
    }

    #[test]
    fn the_socket_transfer_is_refused_off_linux() {
        let facts = HandoffFacts {
            linux: false,
            ..handoff_capable()
        };
        let decision = decide(&facts, SelfUpdateRestartMode::Automatic);
        assert_eq!(
            decision.blocker,
            Some(SelfUpdateHandoffBlocker::UnsupportedOs)
        );
    }

    #[test]
    fn only_systemd_can_be_told_the_main_process_moved() {
        for supervisor in [
            SupervisorKind::Launchd,
            SupervisorKind::Container,
            SupervisorKind::None,
        ] {
            let facts = HandoffFacts {
                supervisor,
                ..handoff_capable()
            };
            let decision = decide(&facts, supervisor.restart_mode());
            assert_eq!(
                decision.blocker,
                Some(SelfUpdateHandoffBlocker::SupervisorCannotFollow),
                "{supervisor:?} must not attempt a handoff"
            );
        }
    }

    #[test]
    fn a_container_still_only_installs_the_binary() {
        // The handoff is blocked AND nothing would restart it, so the path
        // must stay the install-only one rather than becoming a restart.
        let facts = HandoffFacts {
            supervisor: SupervisorKind::Container,
            ..handoff_capable()
        };
        let decision = decide(&facts, SelfUpdateRestartMode::Manual);
        assert_eq!(decision.path, SelfUpdatePath::Install);
        assert!(decision.reason.contains("keep serving the current version"));
    }

    #[test]
    fn a_unit_that_would_ignore_mainpid_falls_back_to_a_restart() {
        for (service_type, notify_access, socket) in [
            ("simple", "main", true),
            ("exec", "all", true),
            ("notify", "none", true),
            ("notify", "exec", true),
            // The unit says notify, but this process has nowhere to send it:
            // sending MAINPID= into the void would strand the unit on a PID
            // that is about to exit.
            ("notify", "main", false),
        ] {
            let facts = HandoffFacts {
                notify: Some(SystemdNotify {
                    service_type: service_type.to_string(),
                    notify_access: notify_access.to_string(),
                    notify_socket: socket,
                }),
                ..handoff_capable()
            };
            let decision = decide(&facts, SelfUpdateRestartMode::Automatic);
            assert_eq!(
                decision.blocker,
                Some(SelfUpdateHandoffBlocker::UnitNotNotify),
                "Type={service_type} NotifyAccess={notify_access} socket={socket}"
            );
            assert_eq!(decision.path, SelfUpdatePath::Restart);
        }
    }

    #[test]
    fn notify_access_all_is_accepted_and_case_is_ignored() {
        let facts = HandoffFacts {
            notify: Some(SystemdNotify {
                service_type: "Notify".to_string(),
                notify_access: "ALL".to_string(),
                notify_socket: true,
            }),
            ..handoff_capable()
        };
        assert_eq!(
            decide(&facts, SelfUpdateRestartMode::Automatic).path,
            SelfUpdatePath::SocketHandoff
        );
    }

    #[test]
    fn an_unreadable_unit_is_not_assumed_to_be_notify() {
        let facts = HandoffFacts {
            notify: None,
            ..handoff_capable()
        };
        let decision = decide(&facts, SelfUpdateRestartMode::Automatic);
        assert_eq!(
            decision.blocker,
            Some(SelfUpdateHandoffBlocker::UnitNotNotify)
        );
    }

    #[test]
    fn a_data_directory_too_deep_for_a_unix_socket_restarts_instead() {
        // `bind` on an over-long address fails with an errno that says
        // nothing about the data directory, so the handoff would be promised
        // and then abandoned on every attempt. Reported before the click,
        // with the flag that fixes it.
        let facts = HandoffFacts {
            socket_paths_fit: false,
            ..handoff_capable()
        };
        let decision = decide(&facts, SelfUpdateRestartMode::Automatic);
        assert_eq!(
            decision.blocker,
            Some(SelfUpdateHandoffBlocker::SocketPathTooLong)
        );
        assert_eq!(decision.path, SelfUpdatePath::Restart);
        assert!(
            decision.reason.contains("--data-dir"),
            "the reason must name what to change: {}",
            decision.reason
        );
    }

    #[test]
    fn a_host_without_room_for_a_second_process_restarts_instead() {
        let facts = HandoffFacts {
            memory: Some(MemoryHeadroom {
                // 1 vCPU / 2 GB target, mostly used: a second 600 MB process
                // plus the margin does not fit.
                available_bytes: 500 * 1024 * 1024,
                resident_bytes: 600 * 1024 * 1024,
            }),
            ..handoff_capable()
        };
        let decision = decide(&facts, SelfUpdateRestartMode::Automatic);
        assert_eq!(
            decision.blocker,
            Some(SelfUpdateHandoffBlocker::InsufficientMemory)
        );
        assert!(
            decision.reason.contains("500 MB is available"),
            "the reason must name the figures: {}",
            decision.reason
        );
    }

    #[test]
    fn an_unmeasurable_host_is_treated_as_too_small() {
        let facts = HandoffFacts {
            memory: None,
            ..handoff_capable()
        };
        assert_eq!(
            decide(&facts, SelfUpdateRestartMode::Automatic).blocker,
            Some(SelfUpdateHandoffBlocker::InsufficientMemory)
        );
    }

    #[test]
    fn the_margin_is_required_on_top_of_the_resident_set() {
        let resident_bytes = 400 * 1024 * 1024;
        let exactly_enough = MemoryHeadroom {
            available_bytes: resident_bytes + HANDOFF_MEMORY_MARGIN_BYTES,
            resident_bytes,
        };
        assert!(exactly_enough.fits_a_successor());
        let one_byte_short = MemoryHeadroom {
            available_bytes: exactly_enough.available_bytes - 1,
            ..exactly_enough
        };
        assert!(!one_byte_short.fits_a_successor());
    }

    #[test]
    fn the_most_fundamental_obstacle_is_reported_first() {
        // A console-only process off Linux with no supervisor and no memory
        // reports the role, not the four others: fixing the role is what
        // could ever make a handoff possible here.
        let facts = HandoffFacts {
            serves_public_ports: false,
            console_only: true,
            linux: false,
            supervisor: SupervisorKind::None,
            notify: None,
            memory: None,
            socket_paths_fit: false,
        };
        assert_eq!(
            decide(&facts, SelfUpdateRestartMode::Manual).blocker,
            Some(SelfUpdateHandoffBlocker::NotServingPublicPorts)
        );
    }
}
