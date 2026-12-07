// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Restarting what runs the upgraded binary.
//!
//! `temps upgrade` replaces the binary on disk; a running `temps serve` or
//! `temps agent` keeps running the old one until it restarts. Without saying
//! so, an operator who upgraded a worker reasonably believes it runs the new
//! version. So after the swap the upgrade finds the active systemd units
//! whose `ExecStart` is this binary, and restarts them with `--restart`,
//! offers to at a terminal, or says exactly which command to run.

use std::path::Path;

/// The units Temps installs that run its binary.
const CANDIDATE_UNITS: [&str; 2] = ["temps.service", "temps-agent.service"];

/// What to do about the units running the old binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RestartAction {
    /// Nothing runs it under systemd.
    Nothing,
    /// Restart these now (`--restart`, or the operator said yes).
    Restart(Vec<String>),
    /// Ask at the terminal whether to restart these.
    Ask(Vec<String>),
    /// Say these need a restart, and how.
    Tell(Vec<String>),
}

/// The action for `units` running the old binary: `--restart` restarts them,
/// `--no-restart` and a non-interactive run only say so, otherwise ask.
pub(super) fn restart_action(
    units: Vec<String>,
    restart: bool,
    no_restart: bool,
    interactive: bool,
) -> RestartAction {
    if units.is_empty() {
        RestartAction::Nothing
    } else if restart {
        RestartAction::Restart(units)
    } else if no_restart || !interactive {
        RestartAction::Tell(units)
    } else {
        RestartAction::Ask(units)
    }
}

/// `sudo systemctl restart a b`.
pub(super) fn restart_command(units: &[String]) -> String {
    format!("sudo systemctl restart {}", units.join(" "))
}

/// Whether `systemctl show -p ActiveState -p ExecStart` output describes an
/// active unit whose program is `binary`.
fn runs_binary(show: &str, binary: &Path) -> bool {
    let mut active = false;
    let mut program = None;
    for line in show.lines() {
        if let Some(state) = line.strip_prefix("ActiveState=") {
            active = matches!(state.trim(), "active" | "reloading" | "activating");
        } else if let Some(exec) = line.strip_prefix("ExecStart=") {
            // `{ path=/usr/local/bin/temps ; argv[]=... }`
            program = exec
                .split(';')
                .find_map(|field| {
                    field
                        .trim()
                        .trim_start_matches('{')
                        .trim()
                        .strip_prefix("path=")
                })
                .map(|path| path.trim().to_string());
        }
    }
    let Some(program) = program else {
        return false;
    };
    let same = |a: &Path, b: &Path| {
        a == b
            || std::fs::canonicalize(a)
                .ok()
                .zip(std::fs::canonicalize(b).ok())
                .is_some_and(|(a, b)| a == b)
    };
    active && same(Path::new(&program), binary)
}

/// The active Temps units on this machine whose program is `binary`.
pub(super) fn units_running(binary: &Path) -> Vec<String> {
    if !cfg!(target_os = "linux") || !Path::new("/run/systemd/system").is_dir() {
        return Vec::new();
    }
    CANDIDATE_UNITS
        .iter()
        .filter(|unit| {
            crate::commands::agent_service::systemctl_query(&[
                "show",
                "-p",
                "ActiveState",
                "-p",
                "ExecStart",
                unit,
            ])
            .is_ok_and(|shown| runs_binary(&shown, binary))
        })
        .map(|unit| unit.to_string())
        .collect()
}

/// Carry out `action`, reading a yes/no from `answer` when it asks.
pub(super) fn apply(
    action: RestartAction,
    answer: impl FnOnce() -> std::io::Result<String>,
    restart: impl FnOnce(&[String]) -> Result<(), String>,
) -> anyhow::Result<()> {
    let units = match action {
        RestartAction::Nothing => return Ok(()),
        RestartAction::Tell(units) => {
            println!();
            println!(
                "  {} still run the previous version. Restart to run the new one:",
                units.join(" and ")
            );
            println!("    {}", restart_command(&units));
            return Ok(());
        }
        RestartAction::Ask(units) => {
            println!();
            print!(
                "  {} still run the previous version. Restart now? [Y/n] ",
                units.join(" and ")
            );
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            let reply = answer()?;
            if !matches!(reply.trim().to_ascii_lowercase().as_str(), "" | "y" | "yes") {
                println!(
                    "  Not restarted. To run the new version: {}",
                    restart_command(&units)
                );
                return Ok(());
            }
            units
        }
        RestartAction::Restart(units) => units,
    };
    match restart(&units) {
        Ok(()) => {
            println!("  Restarted {}.", units.join(" and "));
            Ok(())
        }
        Err(reason) => anyhow::bail!(
            "the upgrade is installed, but restarting {} failed: {reason}. Run `{}` to finish",
            units.join(" and "),
            restart_command(&units)
        ),
    }
}

/// `systemctl restart` the units, bounded by
/// [`crate::commands::agent_service::UNIT_CHANGE_TIMEOUT`]: a restart still
/// running then is stopped and reported.
pub(super) fn systemctl_restart(units: &[String]) -> Result<(), String> {
    let mut args = vec!["restart"];
    args.extend(units.iter().map(String::as_str));
    crate::commands::agent_service::systemctl_output(
        &args,
        crate::commands::agent_service::UNIT_CHANGE_TIMEOUT,
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn the_flags_and_the_terminal_decide_what_happens() {
        let agent = units(&["temps-agent.service"]);
        assert_eq!(
            restart_action(Vec::new(), true, false, true),
            RestartAction::Nothing
        );
        assert_eq!(
            restart_action(agent.clone(), true, false, false),
            RestartAction::Restart(agent.clone())
        );
        assert_eq!(
            restart_action(agent.clone(), false, true, true),
            RestartAction::Tell(agent.clone())
        );
        assert_eq!(
            restart_action(agent.clone(), false, false, false),
            RestartAction::Tell(agent.clone())
        );
        assert_eq!(
            restart_action(agent.clone(), false, false, true),
            RestartAction::Ask(agent)
        );
    }

    #[test]
    fn only_an_active_unit_running_this_binary_counts() {
        let binary = Path::new("/usr/local/bin/temps");
        let show = "ActiveState=active\nExecStart={ path=/usr/local/bin/temps ; \
                    argv[]=/usr/local/bin/temps agent ; ignore_errors=no ; start_time=[n/a] }\n";
        assert!(runs_binary(show, binary));
        assert!(!runs_binary(&show.replace("=active", "=inactive"), binary));
        assert!(!runs_binary(show, Path::new("/opt/other/temps")));
        assert!(!runs_binary("ActiveState=active\nExecStart=\n", binary));
    }

    #[test]
    fn an_answered_yes_restarts_and_a_no_says_how() {
        let agent = units(&["temps-agent.service"]);
        let mut restarted = Vec::new();
        apply(
            RestartAction::Ask(agent.clone()),
            || Ok("\n".to_string()),
            |units| {
                restarted.extend_from_slice(units);
                Ok(())
            },
        )
        .expect("restarted");
        assert_eq!(restarted, agent);

        apply(
            RestartAction::Ask(agent.clone()),
            || Ok("n\n".to_string()),
            |_| panic!("a no restarts nothing"),
        )
        .expect("not restarted");

        apply(
            RestartAction::Tell(agent.clone()),
            || panic!("never asks"),
            |_| panic!("telling restarts nothing"),
        )
        .expect("told");
    }

    #[test]
    fn a_failed_restart_says_the_upgrade_is_in_and_how_to_finish() {
        let error = apply(
            RestartAction::Restart(units(&["temps.service", "temps-agent.service"])),
            || panic!("never asks"),
            |_| Err("unit is masked".to_string()),
        )
        .expect_err("fails");
        let message = error.to_string();
        assert!(message.contains("the upgrade is installed"), "{message}");
        assert!(message.contains("unit is masked"), "{message}");
        assert!(
            message.contains("sudo systemctl restart temps.service temps-agent.service"),
            "{message}"
        );
    }
}
