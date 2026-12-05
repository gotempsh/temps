// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The worker agent section of `temps doctor`: shown when the Temps-managed
//! `temps-agent.service` is installed. It flags a binary SELinux will not
//! let systemd execute (the unit then fails with `status=203/EXEC` on every
//! start) and a unit that is not running. Facts are read first and judged by
//! [`assess`], which is pure so every verdict is tested.

use std::path::{Path, PathBuf};

use super::CheckResult;
use crate::commands::agent_service::{
    unit_binary, unit_data_dir, MANAGED_MARKER, SERVICE_NAME, UNIT_PATH,
};
use crate::commands::agent_service_binary::{
    self as service_binary, executability, BinaryLabel, Executability, SelinuxMode,
};
use crate::commands::agent_service_start::{exec_failure_hint, UnitHost, UnitStatus};

/// Everything the section judges, gathered from the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Facts {
    /// What the unit's `ExecStart=` runs, when it can be read.
    pub binary: Option<PathBuf>,
    /// The unit's `TEMPS_DATA_DIR`, which a reinstall must keep.
    pub data_dir: Option<PathBuf>,
    pub binary_exists: bool,
    pub label: BinaryLabel,
    /// The unit's state, or why it could not be read.
    pub status: Result<UnitStatus, String>,
}

/// The installed unit's text, or `None` when no Temps-managed agent unit is
/// installed here (the section is then left out).
pub(super) fn installed_unit() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    std::fs::read_to_string(UNIT_PATH)
        .ok()
        .filter(|unit| unit.lines().any(|line| line == MANAGED_MARKER))
}

pub(super) fn gather(unit: &str, host: &impl UnitHost) -> Facts {
    let binary = unit_binary(unit);
    let (binary_exists, label) = match &binary {
        Some(binary) => (binary.is_file(), host.binary_label(binary)),
        None => (
            false,
            BinaryLabel {
                mode: SelinuxMode::Disabled,
                context: None,
            },
        ),
    };
    Facts {
        binary,
        data_dir: unit_data_dir(unit),
        binary_exists,
        label,
        status: host
            .status(SERVICE_NAME)
            .map(|show| UnitStatus::parse(&show)),
    }
}

pub(super) fn assess(facts: &Facts) -> Vec<(&'static str, CheckResult)> {
    vec![
        ("Agent binary", binary_result(facts)),
        ("Agent service", service_result(facts)),
    ]
}

fn binary_result(facts: &Facts) -> CheckResult {
    let Some(binary) = &facts.binary else {
        return CheckResult::Fail(format!(
            "{UNIT_PATH} has no ExecStart Temps can read; reinstall it with `sudo temps agent \
             service install`"
        ));
    };
    let shown = binary.display();
    if !facts.binary_exists {
        return CheckResult::Fail(format!(
            "{UNIT_PATH} runs {shown}, which does not exist; reinstall it with `sudo temps agent \
             service install`"
        ));
    }
    let label = &facts.label;
    match (label.mode, label.kind()) {
        (SelinuxMode::Disabled, _) => CheckResult::Pass(format!("{shown} (no SELinux)")),
        (SelinuxMode::Enforcing, Some(kind))
            if executability(kind) == Executability::NotExecutable =>
        {
            CheckResult::Fail(format!(
                "{shown} is labelled {}, which systemd may not execute while SELinux is \
                 enforcing: the agent fails with status=203/EXEC.\n         fix: {}",
                label.context.as_deref().unwrap_or(kind),
                service_binary::relocation_fix(binary, facts.data_dir.as_deref())
            ))
        }
        (SelinuxMode::Permissive, Some(kind))
            if executability(kind) == Executability::NotExecutable =>
        {
            CheckResult::Warn(format!(
                "{shown} is labelled {kind}; SELinux is permissive now, but once it enforces \
                 systemd may not execute it.\n         fix: {}",
                service_binary::relocation_fix(binary, facts.data_dir.as_deref())
            ))
        }
        (mode, Some(kind)) if executability(kind) == Executability::Executable => {
            CheckResult::Pass(format!("{shown} (SELinux {}: {kind})", mode_name(mode)))
        }
        (mode, kind) => CheckResult::Info(format!(
            "{shown} is labelled {} (SELinux {}); the service state below shows whether \
             systemd can execute it",
            kind.unwrap_or("unknown"),
            mode_name(mode)
        )),
    }
}

fn service_result(facts: &Facts) -> CheckResult {
    let status = match &facts.status {
        Ok(status) => status,
        Err(reason) => {
            return CheckResult::Warn(format!(
                "could not read the state of {SERVICE_NAME}: {reason}"
            ))
        }
    };
    let logs = format!("sudo journalctl -u {SERVICE_NAME} -n 50 --no-pager");
    if status.exec_failed() {
        let binary = facts
            .binary
            .as_deref()
            .unwrap_or(Path::new("the agent binary"));
        return CheckResult::Fail(format!(
            "{}: {}",
            status.summary(),
            exec_failure_hint(binary, facts.data_dir.as_deref(), &facts.label)
        ));
    }
    if status.is_running() {
        return match status.n_restarts {
            Some(restarts) if restarts > 0 => CheckResult::Warn(format!(
                "running, but systemd restarted it {restarts} time(s) since it was started; \
                 see why with `{logs}`"
            )),
            _ => CheckResult::Pass("running".to_string()),
        };
    }
    if status.active_state == "inactive" && status.result == "success" {
        return CheckResult::Warn(format!(
            "stopped; start it with `sudo systemctl enable --now {SERVICE_NAME}`"
        ));
    }
    CheckResult::Fail(format!(
        "not running: {}; see why with `{logs}`",
        status.summary()
    ))
}

fn mode_name(mode: SelinuxMode) -> &'static str {
    match mode {
        SelinuxMode::Disabled => "disabled",
        SelinuxMode::Permissive => "permissive",
        SelinuxMode::Enforcing => "enforcing",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(binary: &str, mode: SelinuxMode, context: Option<&str>, show: &str) -> Facts {
        Facts {
            binary: Some(PathBuf::from(binary)),
            data_dir: Some(PathBuf::from("/srv/temps worker")),
            binary_exists: true,
            label: BinaryLabel {
                mode,
                context: context.map(str::to_string),
            },
            status: Ok(UnitStatus::parse(show)),
        }
    }

    const RUNNING: &str = "ActiveState=active\nSubState=running\nResult=success\nNRestarts=0\n";
    const EXEC_LOOP: &str = "ActiveState=activating\nSubState=auto-restart\nResult=exit-code\n\
                             NRestarts=7\nExecMainCode=1\nExecMainStatus=203\n";
    const HOME_LABEL: &str = "unconfined_u:object_r:admin_home_t:s0";

    fn verdicts(facts: &Facts) -> (CheckResult, CheckResult) {
        let mut checks = assess(facts).into_iter().map(|(_, result)| result);
        (checks.next().unwrap(), checks.next().unwrap())
    }

    #[test]
    fn a_binary_selinux_will_not_let_systemd_run_fails_with_the_fix() {
        let (binary, service) = verdicts(&facts(
            "/root/.temps/bin/temps",
            SelinuxMode::Enforcing,
            Some(HOME_LABEL),
            EXEC_LOOP,
        ));
        let CheckResult::Fail(message) = binary else {
            panic!("expected a failure, got {binary:?}");
        };
        assert!(message.contains(HOME_LABEL), "{message}");
        assert!(message.contains("status=203/EXEC"), "{message}");
        assert!(
            message.contains("sudo install -m 0755 /root/.temps/bin/temps /usr/local/bin/temps"),
            "{message}"
        );
        // The reinstall keeps the unit's data directory.
        assert!(
            message.contains("--data-dir '/srv/temps worker'"),
            "{message}"
        );
        let CheckResult::Fail(message) = service else {
            panic!("expected a failure, got {service:?}");
        };
        assert!(message.contains("restarted 7 time(s)"), "{message}");
        assert!(message.contains("SELinux is enforcing"), "{message}");
    }

    #[test]
    fn a_system_binary_that_runs_passes() {
        let (binary, service) = verdicts(&facts(
            "/usr/local/bin/temps",
            SelinuxMode::Enforcing,
            Some("system_u:object_r:bin_t:s0"),
            RUNNING,
        ));
        assert!(
            matches!(&binary, CheckResult::Pass(m) if m.contains("bin_t")),
            "{binary:?}"
        );
        assert!(
            matches!(&service, CheckResult::Pass(m) if m == "running"),
            "{service:?}"
        );
    }

    #[test]
    fn a_home_label_on_a_permissive_host_is_a_warning() {
        let (binary, _) = verdicts(&facts(
            "/root/.temps/bin/temps",
            SelinuxMode::Permissive,
            Some(HOME_LABEL),
            RUNNING,
        ));
        assert!(
            matches!(&binary, CheckResult::Warn(m) if m.contains("permissive")),
            "{binary:?}"
        );
    }

    #[test]
    fn without_selinux_the_binary_passes() {
        let (binary, _) = verdicts(&facts(
            "/root/.temps/bin/temps",
            SelinuxMode::Disabled,
            None,
            RUNNING,
        ));
        assert!(
            matches!(&binary, CheckResult::Pass(m) if m.contains("no SELinux")),
            "{binary:?}"
        );
    }

    #[test]
    fn a_missing_binary_fails() {
        let mut missing = facts("/usr/local/bin/temps", SelinuxMode::Disabled, None, RUNNING);
        missing.binary_exists = false;
        let (binary, _) = verdicts(&missing);
        assert!(
            matches!(&binary, CheckResult::Fail(m) if m.contains("does not exist")),
            "{binary:?}"
        );
    }

    #[test]
    fn a_running_unit_that_restarted_is_a_warning() {
        let restarted = RUNNING.replace("NRestarts=0", "NRestarts=3");
        let (_, service) = verdicts(&facts(
            "/usr/local/bin/temps",
            SelinuxMode::Disabled,
            None,
            &restarted,
        ));
        assert!(
            matches!(&service, CheckResult::Warn(m) if m.contains("3 time(s)")),
            "{service:?}"
        );
    }

    #[test]
    fn a_stopped_unit_says_how_to_start_it_and_a_failed_one_where_to_look() {
        let stopped = "ActiveState=inactive\nSubState=dead\nResult=success\n";
        let (_, service) = verdicts(&facts(
            "/usr/local/bin/temps",
            SelinuxMode::Disabled,
            None,
            stopped,
        ));
        assert!(
            matches!(&service, CheckResult::Warn(m) if m.contains("enable --now")),
            "{service:?}"
        );

        let failed = "ActiveState=failed\nSubState=failed\nResult=exit-code\nExecMainCode=1\n\
                      ExecMainStatus=1\n";
        let (_, service) = verdicts(&facts(
            "/usr/local/bin/temps",
            SelinuxMode::Disabled,
            None,
            failed,
        ));
        assert!(
            matches!(&service, CheckResult::Fail(m) if m.contains("exited with status 1") && m.contains("journalctl")),
            "{service:?}"
        );
    }

    #[test]
    fn an_unreadable_state_is_a_warning() {
        let mut unreadable = facts("/usr/local/bin/temps", SelinuxMode::Disabled, None, RUNNING);
        unreadable.status = Err("systemctl is not in /usr/bin or /bin".to_string());
        let (_, service) = verdicts(&unreadable);
        assert!(
            matches!(&service, CheckResult::Warn(m) if m.contains("systemctl is not")),
            "{service:?}"
        );
    }

    #[test]
    fn the_unit_binary_is_read_from_the_installed_unit() {
        struct Host;
        impl UnitHost for Host {
            fn status(&self, _unit: &str) -> Result<String, String> {
                Ok(RUNNING.to_string())
            }
            fn journal_tail(&self, _unit: &str, _lines: usize) -> Result<String, String> {
                Ok(String::new())
            }
            fn binary_label(&self, _binary: &Path) -> BinaryLabel {
                BinaryLabel {
                    mode: SelinuxMode::Enforcing,
                    context: Some(HOME_LABEL.to_string()),
                }
            }
            fn sleep(&self, _duration: std::time::Duration) {}
        }
        let unit = format!(
            "{MANAGED_MARKER}\n[Service]\nEnvironment=\"TEMPS_DATA_DIR=/srv/worker\"\n\
             ExecStart=\"/root/.temps/bin/temps\" agent\n"
        );
        let facts = gather(&unit, &Host);
        assert_eq!(facts.binary, Some(PathBuf::from("/root/.temps/bin/temps")));
        assert_eq!(facts.data_dir, Some(PathBuf::from("/srv/worker")));
        assert!(facts.label.blocks_systemd());
        assert!(facts.status.unwrap().is_running());
    }
}
