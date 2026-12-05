// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps doctor docker-pools`: how many networks Docker can still create,
//! and with `--fix` Temps' address pool in `daemon.json`. Docker is only
//! restarted with `--restart-docker` or a yes on the terminal.

use std::path::{Path, PathBuf};

use clap::Args;
use colored::Colorize;

use super::{CheckResult, DiagnosticReport};
use crate::commands::docker_pools::{self as pools, DockerPoolState, EnsureOptions, TEMPS_POOL};

/// Check Docker's address pools, and add Temps' pool with --fix
#[derive(Args, Debug, Clone)]
pub struct DockerPoolsDoctorArgs {
    /// Add Temps' address pool (10.204.0.0/14 in /24 networks, room for 1024)
    /// to Docker's daemon.json when Docker runs on its built-in pools,
    /// keeping every other setting and a copy of the file. Docker applies it
    /// only when it restarts
    #[arg(long)]
    pub fix: bool,

    /// With --fix: write daemon.json without asking first. Docker is still
    /// restarted only with --restart-docker or a yes on the terminal
    #[arg(long, requires = "fix")]
    pub yes: bool,

    /// With --fix: restart Docker to apply the pool now. Every container on
    /// this host stops; those with a restart policy start again, those
    /// without one stay stopped until started
    #[arg(long, requires = "fix")]
    pub restart_docker: bool,
}

/// The "Address pools" line of the Docker section in `temps doctor`.
pub(super) async fn check(docker: &bollard::Docker, report: &mut DiagnosticReport) {
    let result = match pools::inspect(docker).await {
        Ok(state) => pool_result(&state, pending_path(&state).await.as_deref()),
        Err(reason) => CheckResult::Warn(format!("Could not check: {reason}")),
    };
    report.add("Address pools", result);
}

/// The `daemon.json` of the Docker systemd runs (when it holds the socket
/// checked) when that file already sets the pool but Docker has not applied
/// it yet (it has not restarted since).
async fn pending_path(state: &DockerPoolState) -> Option<PathBuf> {
    if state.explicit || !cfg!(target_os = "linux") {
        return None;
    }
    let endpoint = crate::docker_context::docker_endpoint();
    let socket = endpoint.host.strip_prefix("unix://")?;
    let daemon = pools::system_daemon().await.ok()?;
    if !daemon.listens_on(Path::new(socket)).unwrap_or(false) {
        return None;
    }
    pools::file_sets_pools(&daemon.config).then_some(daemon.config)
}

fn pool_result(state: &DockerPoolState, pending: Option<&Path>) -> CheckResult {
    if state.explicit && state.configured.is_empty() {
        return CheckResult::Warn(format!(
            "Docker's `default-address-pools` lists only IPv6 pools, so how many IPv4 networks it \
             can create cannot be told. Add an IPv4 pool to it, such as {TEMPS_POOL}"
        ));
    }
    let assessment = pools::assess(&state.configured, &state.subnets, state.rootless);
    if assessment.healthy() {
        CheckResult::Pass(assessment.message(None))
    } else {
        CheckResult::Warn(assessment.message(pending))
    }
}

pub(super) async fn run(args: &DockerPoolsDoctorArgs) -> anyhow::Result<()> {
    let endpoint = crate::docker_context::docker_endpoint();
    let docker = bollard::Docker::connect_with_defaults().map_err(|error| {
        anyhow::anyhow!("cannot connect to Docker at {}: {error}", endpoint.host)
    })?;
    let state = pools::inspect(&docker)
        .await
        .map_err(|reason| anyhow::anyhow!("{reason} (Docker at {})", endpoint.host))?;
    let pending = pending_path(&state).await;

    println!();
    println!("{}", "  Docker address pools".bright_white().bold());
    println!();
    let mut report = DiagnosticReport::new();
    report.add("Address pools", pool_result(&state, pending.as_deref()));
    report.print();
    println!();

    if !args.fix {
        return Ok(());
    }
    if state.explicit {
        println!("  Docker already sets `default-address-pools`; nothing to change.");
        return Ok(());
    }
    if state.rootless {
        anyhow::bail!(
            "this is rootless Docker, which reads its own ~/.config/docker/daemon.json; add \
             `default-address-pools` there and run `systemctl --user restart docker`"
        );
    }
    // Only the daemon systemd runs as docker.service, behind the socket
    // just checked, is configured and restarted.
    let socket = endpoint.host.strip_prefix("unix://").ok_or_else(|| {
        anyhow::anyhow!(
            "Docker at {} is not on this machine; run the fix on the Docker host",
            endpoint.host
        )
    })?;
    let daemon = pools::system_daemon()
        .await
        .map_err(|reason| anyhow::anyhow!("{reason}; --fix only configures that daemon"))?;
    if !daemon.listens_on(Path::new(socket)).map_err(|reason| {
        anyhow::anyhow!("{reason}; --fix needs to know which daemon it changes")
    })? {
        anyhow::bail!(
            "Docker at {} is not the daemon systemd runs as docker.service (pid {}); --fix only \
             configures that one",
            endpoint.host,
            daemon.pid
        );
    }
    let interactive = pools::stdin_is_terminal();
    if pending.is_none() {
        println!("{}", fix_explanation(&daemon.config));
        println!();
        if !args.yes {
            if !interactive {
                anyhow::bail!(
                    "--fix changes the Docker daemon configuration and there is no terminal to \
                     confirm it on; pass --yes to write it (Docker is restarted only with \
                     --restart-docker)"
                );
            }
            if !pools::ask("  Write it?") {
                println!("  Nothing was changed.");
                return Ok(());
            }
        }
    }
    let ensured = pools::ensure(
        EnsureOptions {
            restart_requested: args.restart_docker,
            restart_unasked_when_empty: false,
            interactive,
        },
        &|| pools::ask(&format!("  {}", pools::RESTART_QUESTION)),
    )
    .await?;
    println!("  {}", ensured.describe());
    Ok(())
}

/// What `--fix` is about to do, said before it does it.
fn fix_explanation(path: &Path) -> String {
    format!(
        "  This adds `default-address-pools` ({TEMPS_POOL}, room for {} networks) to {}, keeping \
         every other setting and a copy of the current file.\n  Docker reads it only when it \
         restarts. {}\n  Docker is not restarted unless you confirm it next or pass \
         --restart-docker. Existing networks keep their subnets; only new networks use the pool.",
        TEMPS_POOL.capacity(),
        path.display(),
        pools::RESTART_EFFECT
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(configured: Vec<pools::AddressPool>, subnets: &[&str]) -> DockerPoolState {
        DockerPoolState {
            explicit: !configured.is_empty(),
            configured,
            containers: Some(4),
            rootless: false,
            subnets: subnets.iter().map(|cidr| cidr.parse().unwrap()).collect(),
        }
    }

    #[test]
    fn built_in_pools_are_a_warning_with_the_fix() {
        let result = pool_result(&state(vec![], &["172.17.0.0/16"]), None);
        let CheckResult::Warn(message) = result else {
            panic!("expected a warning, got {result:?}");
        };
        assert!(
            message.contains("room for up to 30 more networks of 31"),
            "{message}"
        );
        assert!(message.contains("docker-pools --fix"), "{message}");
    }

    #[test]
    fn the_temps_pool_passes() {
        let result = pool_result(&state(vec![TEMPS_POOL], &["10.204.0.0/24"]), None);
        let CheckResult::Pass(message) = result else {
            panic!("expected a pass, got {result:?}");
        };
        assert_eq!(
            message,
            "room for up to 1023 more networks of 1024 (1 in use)"
        );
    }

    #[test]
    fn a_pool_waiting_for_a_restart_says_so() {
        let result = pool_result(
            &state(vec![], &[]),
            Some(Path::new("/etc/docker/daemon.json")),
        );
        let CheckResult::Warn(message) = result else {
            panic!("expected a warning, got {result:?}");
        };
        assert!(message.contains("applies it when it restarts"), "{message}");
        assert!(!message.contains("--fix"), "{message}");
    }

    #[test]
    fn an_ipv6_only_pool_list_is_not_taken_for_the_built_in_pools() {
        let mut ipv6_only = state(vec![], &[]);
        ipv6_only.explicit = true;
        let result = pool_result(&ipv6_only, None);
        let CheckResult::Warn(message) = result else {
            panic!("expected a warning, got {result:?}");
        };
        assert!(message.contains("only IPv6 pools"), "{message}");
        assert!(!message.contains("built-in"), "{message}");
    }

    #[test]
    fn the_fix_warns_before_writing() {
        let text = fix_explanation(Path::new("/etc/docker/daemon.json"));
        assert!(text.contains("stops every container"), "{text}");
        assert!(text.contains("not restarted unless you confirm"), "{text}");
        assert!(
            text.contains("Existing networks keep their subnets"),
            "{text}"
        );
    }

    #[test]
    fn restart_and_yes_need_fix() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: DockerPoolsDoctorArgs,
        }
        use clap::Parser;
        assert!(Cli::try_parse_from(["doctor", "--restart-docker"]).is_err());
        assert!(Cli::try_parse_from(["doctor", "--yes"]).is_err());
        let cli = Cli::try_parse_from(["doctor", "--fix", "--restart-docker"]).unwrap();
        assert!(cli.args.fix && cli.args.restart_docker && !cli.args.yes);
    }
}
