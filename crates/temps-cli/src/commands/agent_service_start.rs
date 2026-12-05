// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether `temps-agent.service` is actually running after a start.
//!
//! `systemctl restart` of a `Type=simple` unit returns as soon as systemd has
//! forked, before the program is even executed: a unit whose binary systemd
//! cannot run (`status=203/EXEC`, e.g. an SELinux label it may not execute)
//! "starts" successfully and then loops through `Restart=on-failure`. So the
//! install and the restart after a join watch the unit for a few seconds and
//! report why it is down, with its last log lines, instead of trusting the
//! exit code. The host is reached only through [`UnitHost`], so every verdict
//! and message is tested without systemd.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::agent_service_binary::{self as binary, BinaryLabel, SelinuxMode};

/// The `systemctl show` properties [`UnitStatus::parse`] reads.
pub(super) const STATUS_PROPERTIES: [&str; 6] = [
    "ActiveState",
    "SubState",
    "Result",
    "NRestarts",
    "ExecMainCode",
    "ExecMainStatus",
];

/// systemd's exit status when it could not execute the unit's program.
const EXIT_EXEC: i32 = 203;
/// `ExecMainCode` for a main process that exited (`CLD_EXITED`), as opposed
/// to one killed by a signal, whose `ExecMainStatus` is the signal number.
const CLD_EXITED: i32 = 1;
/// How many journal lines a failure shows.
pub(super) const JOURNAL_LINES: usize = 20;

/// A unit's state, from `systemctl show -p <STATUS_PROPERTIES>`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct UnitStatus {
    pub active_state: String,
    pub sub_state: String,
    pub result: String,
    pub n_restarts: Option<u32>,
    pub exec_main_code: Option<i32>,
    pub exec_main_status: Option<i32>,
}

impl UnitStatus {
    pub(super) fn parse(show: &str) -> Self {
        let mut status = Self::default();
        for line in show.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "ActiveState" => status.active_state = value.to_string(),
                "SubState" => status.sub_state = value.to_string(),
                "Result" => status.result = value.to_string(),
                // `[not set]` on systemd versions that do not track it.
                "NRestarts" => status.n_restarts = value.parse().ok(),
                "ExecMainCode" => status.exec_main_code = value.parse().ok(),
                "ExecMainStatus" => status.exec_main_status = value.parse().ok(),
                _ => {}
            }
        }
        status
    }

    /// Up and running its main process. `active (exited)` is not: with
    /// `RemainAfterExit=yes` a unit whose process ended stays active.
    pub(super) fn is_running(&self) -> bool {
        self.active_state == "active" && self.sub_state == "running"
    }

    /// Down, or waiting to be restarted after its process died.
    fn has_failed(&self) -> bool {
        matches!(
            self.active_state.as_str(),
            "failed" | "inactive" | "deactivating"
        ) || self.sub_state == "auto-restart"
    }

    /// systemd could not execute the program (`status=203/EXEC`).
    pub(super) fn exec_failed(&self) -> bool {
        self.exec_main_status == Some(EXIT_EXEC)
            && self.exec_main_code.is_none_or(|code| code == CLD_EXITED)
    }

    fn restarts(&self) -> u32 {
        self.n_restarts.unwrap_or(0)
    }

    /// The state as one line, for messages.
    pub(super) fn summary(&self) -> String {
        let mut summary = format!(
            "{} ({})",
            or_unknown(&self.active_state),
            or_unknown(&self.sub_state)
        );
        if !self.result.is_empty() && self.result != "success" {
            summary.push_str(&format!(", result {}", self.result));
        }
        if self.exec_failed() {
            summary.push_str(", main process status=203/EXEC");
        } else if let (Some(code), Some(status)) = (self.exec_main_code, self.exec_main_status) {
            if code == CLD_EXITED && status != 0 {
                summary.push_str(&format!(", main process exited with status {status}"));
            } else if code != CLD_EXITED && code != 0 {
                summary.push_str(&format!(", main process killed by signal {status}"));
            }
        }
        if self.restarts() > 0 {
            summary.push_str(&format!(", restarted {} time(s)", self.restarts()));
        }
        summary
    }
}

fn or_unknown(value: &str) -> &str {
    if value.is_empty() {
        "unknown"
    } else {
        value
    }
}

/// The host operations the start check needs.
pub(super) trait UnitHost {
    /// `systemctl show <unit> -p <STATUS_PROPERTIES>`.
    fn status(&self, unit: &str) -> Result<String, String>;
    /// The unit's last `lines` journal lines.
    fn journal_tail(&self, unit: &str, lines: usize) -> Result<String, String>;
    fn binary_label(&self, binary: &Path) -> BinaryLabel;
    fn sleep(&self, duration: Duration);
}

/// The real host: `systemctl`, `journalctl` and SELinux, each bounded.
pub(super) struct SystemHost;

impl UnitHost for SystemHost {
    fn status(&self, unit: &str) -> Result<String, String> {
        let mut args = vec!["show", unit];
        for property in STATUS_PROPERTIES {
            args.extend(["-p", property]);
        }
        super::agent_service::systemctl_sample(&args)
    }

    fn journal_tail(&self, unit: &str, lines: usize) -> Result<String, String> {
        let program = ["/usr/bin/journalctl", "/bin/journalctl"]
            .into_iter()
            .find(|candidate| Path::new(candidate).is_file())
            .ok_or_else(|| "journalctl is not in /usr/bin or /bin".to_string())?;
        let mut command = std::process::Command::new(program);
        command.args([
            "-u",
            unit,
            "-n",
            &lines.to_string(),
            "--no-pager",
            "-o",
            "short",
        ]);
        match temps_wireguard::vm::output_within(command, None, Duration::from_secs(10)) {
            Ok(Some(output)) if output.status.success() => {
                Ok(String::from_utf8_lossy(&output.stdout).into_owned())
            }
            Ok(Some(output)) => Err(format!(
                "journalctl failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            Ok(None) => Err("journalctl did not finish within 10s".to_string()),
            Err(error) => Err(format!("could not run journalctl: {error}")),
        }
    }

    fn binary_label(&self, binary: &Path) -> BinaryLabel {
        binary::probe_label(binary)
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// A unit seen down after a start, with what explains it.
#[derive(Debug)]
pub(super) struct NotRunning {
    pub unit: String,
    pub binary: PathBuf,
    /// The data directory the unit runs the agent with, for the fix.
    pub data_dir: Option<PathBuf>,
    pub status: UnitStatus,
    pub label: BinaryLabel,
    /// Its last log lines, or why they could not be read.
    pub journal: Result<String, String>,
}

/// Why the unit is not running after a start.
#[derive(Debug, thiserror::Error)]
pub(super) enum StartError {
    #[error("{}", render_not_running(.0))]
    NotRunning(Box<NotRunning>),
    #[error(
        "{unit} was started, but its state could not be read to confirm it is running: \
         {reason}. Check it with `systemctl status {unit}`"
    )]
    Unreadable { unit: String, reason: String },
}

/// Watch `unit`, which runs `binary` with `data_dir`, for `window` after a
/// start: every `interval` it must not have failed, be waiting to restart,
/// or have restarted, and at the end it must be running. A sample without
/// the unit's state is unreadable, never a pass.
pub(super) fn verify_started(
    host: &impl UnitHost,
    unit: &str,
    binary: &Path,
    data_dir: Option<&Path>,
    window: Duration,
    interval: Duration,
) -> Result<UnitStatus, StartError> {
    let interval = interval.max(Duration::from_millis(1));
    let samples = (window.as_millis() / interval.as_millis()).max(1) + 1;
    let mut baseline = None;
    let mut last = UnitStatus::default();
    for sample in 0..samples {
        if sample > 0 {
            host.sleep(interval);
        }
        let show = host.status(unit).map_err(|reason| StartError::Unreadable {
            unit: unit.to_string(),
            reason,
        })?;
        last = UnitStatus::parse(&show);
        if last.active_state.is_empty() || last.sub_state.is_empty() {
            return Err(StartError::Unreadable {
                unit: unit.to_string(),
                reason: format!("`systemctl show` returned no ActiveState or SubState: {show:?}"),
            });
        }
        let baseline = *baseline.get_or_insert(last.restarts());
        if last.has_failed() || last.restarts() > baseline {
            return Err(not_running(host, unit, binary, data_dir, last));
        }
    }
    if !last.is_running() {
        return Err(not_running(host, unit, binary, data_dir, last));
    }
    Ok(last)
}

fn not_running(
    host: &impl UnitHost,
    unit: &str,
    binary: &Path,
    data_dir: Option<&Path>,
    status: UnitStatus,
) -> StartError {
    StartError::NotRunning(Box::new(NotRunning {
        unit: unit.to_string(),
        binary: binary.to_path_buf(),
        data_dir: data_dir.map(Path::to_path_buf),
        label: host.binary_label(binary),
        journal: host.journal_tail(unit, JOURNAL_LINES),
        status,
    }))
}

/// Why `binary`, run with `data_dir`, could not be executed, and the fix,
/// for a 203/EXEC.
pub(super) fn exec_failure_hint(
    binary: &Path,
    data_dir: Option<&Path>,
    label: &BinaryLabel,
) -> String {
    let shown = binary.display();
    let fix = binary::relocation_fix(binary, data_dir);
    // Already where it should be: only its label can be wrong.
    let at_system_path = binary == Path::new(binary::SYSTEM_BINARY);
    if label.blocks_systemd() {
        let context = label.context.as_deref().unwrap_or_default();
        let kind = label.kind().unwrap_or_default();
        let remedy = if at_system_path {
            "Restore its default label and restart the service"
        } else {
            "Copy it to a system path and point the service there"
        };
        return format!(
            "systemd could not execute {shown} (status=203/EXEC): SELinux is enforcing and the \
             binary is labelled {context}. systemd may not execute {kind} files, which is what \
             files under /root and /home get. {remedy}:\n  {fix}"
        );
    }
    if label.mode == SelinuxMode::Enforcing {
        let context = label.context.as_deref().unwrap_or("an unknown label");
        let remedy = if at_system_path {
            "Restoring its default label fixes a label systemd may not execute".to_string()
        } else {
            format!(
                "Installing it to {} fixes a label systemd may not execute",
                binary::SYSTEM_BINARY
            )
        };
        return format!(
            "systemd could not execute {shown} (status=203/EXEC). SELinux is enforcing and the \
             binary is labelled {context}: look for a denial with `ausearch -m avc -ts recent`. \
             Also check that it exists, is executable and is built for this CPU. {remedy}:\n  \
             {fix}"
        );
    }
    format!(
        "systemd could not execute {shown} (status=203/EXEC): check that it exists, is \
         executable (mode 0755), is built for this CPU, and is not on a filesystem mounted \
         noexec"
    )
}

fn render_not_running(failure: &NotRunning) -> String {
    let NotRunning {
        unit,
        binary,
        data_dir,
        status,
        label,
        journal,
    } = failure;
    let mut message = format!("{unit} is not running: {}.", status.summary());
    if status.exec_failed() {
        message.push('\n');
        message.push_str(&exec_failure_hint(binary, data_dir.as_deref(), label));
    } else {
        message.push_str(" The agent exits on its own; its log lines below say why.");
    }
    message.push_str(&format!(
        "\nLast log lines (journalctl -u {unit} -n {JOURNAL_LINES}):"
    ));
    match journal {
        Ok(lines) if !lines.trim().is_empty() => {
            for line in lines.lines() {
                message.push_str("\n  ");
                message.push_str(line);
            }
        }
        Ok(_) => message.push_str("\n  (none)"),
        Err(reason) => message.push_str(&format!("\n  (could not read them: {reason})")),
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const RUNNING: &str = "ActiveState=active\nSubState=running\nResult=success\nNRestarts=0\n\
                           ExecMainCode=0\nExecMainStatus=0\n";
    const EXEC_LOOP: &str = "ActiveState=activating\nSubState=auto-restart\nResult=exit-code\n\
                             NRestarts=1\nExecMainCode=1\nExecMainStatus=203\n";

    struct FakeHost {
        samples: RefCell<Vec<Result<String, String>>>,
        label: BinaryLabel,
        slept: RefCell<Duration>,
    }

    impl FakeHost {
        fn new(samples: &[&str], label: BinaryLabel) -> Self {
            Self {
                samples: RefCell::new(samples.iter().rev().map(|s| Ok(s.to_string())).collect()),
                label,
                slept: RefCell::new(Duration::ZERO),
            }
        }
    }

    impl UnitHost for FakeHost {
        fn status(&self, _unit: &str) -> Result<String, String> {
            let mut samples = self.samples.borrow_mut();
            // The last sample repeats once the script runs out.
            if samples.len() > 1 {
                samples.pop().unwrap()
            } else {
                samples.last().cloned().unwrap()
            }
        }
        fn journal_tail(&self, unit: &str, _lines: usize) -> Result<String, String> {
            Ok(format!(
                "systemd[1]: {unit}: Failed to execute /root/.temps/bin/temps: Permission \
                 denied\nsystemd[1]: {unit}: Main process exited, code=exited, \
                 status=203/EXEC\n"
            ))
        }
        fn binary_label(&self, _binary: &Path) -> BinaryLabel {
            self.label.clone()
        }
        fn sleep(&self, duration: Duration) {
            *self.slept.borrow_mut() += duration;
        }
    }

    fn enforcing_home() -> BinaryLabel {
        BinaryLabel {
            mode: SelinuxMode::Enforcing,
            context: Some("unconfined_u:object_r:admin_home_t:s0".to_string()),
        }
    }

    fn no_selinux() -> BinaryLabel {
        BinaryLabel {
            mode: SelinuxMode::Disabled,
            context: None,
        }
    }

    const WINDOW: Duration = Duration::from_secs(4);
    const INTERVAL: Duration = Duration::from_millis(500);
    const UNIT: &str = "temps-agent.service";

    #[test]
    fn systemctl_show_output_is_parsed() {
        let status = UnitStatus::parse(EXEC_LOOP);
        assert_eq!(
            status,
            UnitStatus {
                active_state: "activating".into(),
                sub_state: "auto-restart".into(),
                result: "exit-code".into(),
                n_restarts: Some(1),
                exec_main_code: Some(1),
                exec_main_status: Some(203),
            }
        );
        assert!(status.exec_failed());
        assert!(status.has_failed());
        assert!(!status.is_running());

        let running = UnitStatus::parse(RUNNING);
        assert!(running.is_running() && !running.has_failed() && !running.exec_failed());
    }

    #[test]
    fn unset_and_unknown_properties_parse_to_nothing() {
        let status = UnitStatus::parse(
            "NRestarts=[not set]\nExecMainStatus=\nUnrelated=1\nno equals sign\n",
        );
        assert_eq!(status.n_restarts, None);
        assert_eq!(status.exec_main_status, None);
        assert_eq!(status.active_state, "");
        assert_eq!(status.summary(), "unknown (unknown)");
    }

    #[test]
    fn a_killed_process_is_not_an_exec_failure() {
        // Signal numbers never reach 203, but the code says what it is.
        let status = UnitStatus::parse("ExecMainCode=2\nExecMainStatus=203\n");
        assert!(!status.exec_failed());
    }

    #[test]
    fn a_unit_that_stays_up_passes_after_the_whole_window() {
        let host = FakeHost::new(&[RUNNING], no_selinux());
        let status = verify_started(
            &host,
            UNIT,
            Path::new("/usr/local/bin/temps"),
            None,
            WINDOW,
            INTERVAL,
        )
        .unwrap();
        assert!(status.is_running());
        assert_eq!(*host.slept.borrow(), WINDOW);
    }

    #[test]
    fn an_exec_failure_is_caught_on_the_first_sample() {
        let host = FakeHost::new(&[EXEC_LOOP], enforcing_home());
        let error = verify_started(
            &host,
            UNIT,
            Path::new("/root/.temps/bin/temps"),
            Some(Path::new("/root/.temps")),
            WINDOW,
            INTERVAL,
        )
        .unwrap_err();
        assert!(matches!(error, StartError::NotRunning(_)), "{error}");
        assert_eq!(*host.slept.borrow(), Duration::ZERO);
    }

    #[test]
    fn a_restart_during_the_window_fails_even_if_it_looks_up_again() {
        let restarted = RUNNING.replace("NRestarts=0", "NRestarts=1");
        let host = FakeHost::new(&[RUNNING, RUNNING, &restarted], no_selinux());
        let error = verify_started(
            &host,
            UNIT,
            Path::new("/usr/local/bin/temps"),
            None,
            WINDOW,
            INTERVAL,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("restarted 1 time(s)"), "{error}");
        assert!(error.contains("log lines below say why"), "{error}");
    }

    #[test]
    fn a_unit_that_never_becomes_active_fails_at_the_end() {
        let starting = "ActiveState=activating\nSubState=start\nNRestarts=0\n";
        let host = FakeHost::new(&[starting], no_selinux());
        let error = verify_started(
            &host,
            UNIT,
            Path::new("/usr/local/bin/temps"),
            None,
            WINDOW,
            INTERVAL,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.starts_with("temps-agent.service is not running: activating (start)"),
            "{error}"
        );
    }

    #[test]
    fn an_unreadable_state_is_an_error_not_a_success() {
        let host = FakeHost {
            samples: RefCell::new(vec![Err("systemctl timed out".to_string())]),
            label: no_selinux(),
            slept: RefCell::new(Duration::ZERO),
        };
        let error = verify_started(
            &host,
            UNIT,
            Path::new("/usr/local/bin/temps"),
            None,
            WINDOW,
            INTERVAL,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("could not be read"), "{error}");
        assert!(error.contains("systemctl timed out"), "{error}");
    }

    #[test]
    fn the_exec_failure_on_selinux_names_the_label_and_the_fix() {
        let host = FakeHost::new(&[EXEC_LOOP], enforcing_home());
        let error = verify_started(
            &host,
            UNIT,
            Path::new("/root/.temps/bin/temps"),
            Some(Path::new("/root/.temps")),
            WINDOW,
            INTERVAL,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.starts_with(
                "temps-agent.service is not running: activating (auto-restart), result \
                 exit-code, main process status=203/EXEC, restarted 1 time(s)."
            ),
            "{error}"
        );
        assert!(error.contains("SELinux is enforcing"), "{error}");
        assert!(
            error.contains("unconfined_u:object_r:admin_home_t:s0"),
            "{error}"
        );
        assert!(
            error.contains(
                "sudo install -m 0755 /root/.temps/bin/temps /usr/local/bin/temps && sudo \
                 /usr/local/bin/temps agent service install --binary /usr/local/bin/temps \
                 --data-dir /root/.temps"
            ),
            "{error}"
        );
        assert!(
            error.contains("Last log lines (journalctl -u temps-agent.service -n 20):"),
            "{error}"
        );
        assert!(
            error.contains("\n  systemd[1]: temps-agent.service: Main process exited"),
            "{error}"
        );
    }

    #[test]
    fn the_exec_failure_without_selinux_names_the_other_causes() {
        let hint = exec_failure_hint(Path::new("/srv/temps"), None, &no_selinux());
        assert!(hint.contains("status=203/EXEC"), "{hint}");
        assert!(hint.contains("noexec"), "{hint}");
        assert!(!hint.contains("SELinux"), "{hint}");
    }

    #[test]
    fn an_unknown_label_on_an_enforcing_host_points_at_the_audit_log() {
        let label = BinaryLabel {
            mode: SelinuxMode::Enforcing,
            context: Some("system_u:object_r:var_lib_t:s0".to_string()),
        };
        let hint = exec_failure_hint(Path::new("/var/lib/temps/temps"), None, &label);
        assert!(hint.contains("ausearch -m avc"), "{hint}");
        assert!(hint.contains("var_lib_t"), "{hint}");
    }

    #[test]
    fn an_active_unit_whose_process_exited_is_not_running() {
        // `RemainAfterExit=yes` in a drop-in keeps a unit active after its
        // process ends: there is no agent.
        let exited = RUNNING.replace("SubState=running", "SubState=exited");
        let host = FakeHost::new(&[&exited], no_selinux());
        let error = verify_started(
            &host,
            UNIT,
            Path::new("/usr/local/bin/temps"),
            None,
            WINDOW,
            INTERVAL,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.starts_with("temps-agent.service is not running: active (exited)"),
            "{error}"
        );
    }

    #[test]
    fn a_sample_without_the_unit_state_is_unreadable() {
        for show in ["", "ActiveState=active\nNRestarts=0\n"] {
            let host = FakeHost::new(&[RUNNING, show], no_selinux());
            let error = verify_started(
                &host,
                UNIT,
                Path::new("/usr/local/bin/temps"),
                None,
                WINDOW,
                INTERVAL,
            )
            .unwrap_err();
            assert!(
                matches!(&error, StartError::Unreadable { reason, .. }
                    if reason.contains("no ActiveState or SubState")),
                "{error}"
            );
        }
    }

    #[test]
    fn the_exec_failure_of_the_system_binary_relabels_it_rather_than_copying_it_onto_itself() {
        let hint = exec_failure_hint(
            Path::new(binary::SYSTEM_BINARY),
            Some(Path::new("/root/.temps")),
            &enforcing_home(),
        );
        assert!(hint.contains("Restore its default label"), "{hint}");
        assert!(
            hint.contains("sudo restorecon -v /usr/local/bin/temps"),
            "{hint}"
        );
        assert!(!hint.contains("sudo install -m 0755"), "{hint}");
    }

    #[test]
    fn an_unreadable_journal_is_said_so() {
        let message = render_not_running(&NotRunning {
            unit: UNIT.to_string(),
            binary: PathBuf::from("/usr/local/bin/temps"),
            data_dir: None,
            status: UnitStatus::parse("ActiveState=failed\nSubState=failed\nResult=exit-code\n"),
            label: no_selinux(),
            journal: Err("journalctl is not in /usr/bin or /bin".to_string()),
        });
        assert!(
            message.contains("failed (failed), result exit-code"),
            "{message}"
        );
        assert!(
            message.contains("(could not read them: journalctl is not in"),
            "{message}"
        );
    }
}
