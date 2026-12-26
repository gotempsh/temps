// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps doctor mesh` (ADR 048 D9): this host's end of the WireGuard mesh,
//! each failing check with the action that fixes it. A node (it has
//! `agent.json`) is checked against its last network snapshot; the control
//! plane against its database.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use clap::Args;
use colored::Colorize;
use temps_deployer::control_plane_reach::{connect_from_container, ContainerConnect};
use temps_network::mesh_doctor::{self, CheckStatus, MeshCheck, NodeApiProbe};

use super::{CheckResult, DiagnosticReport};

/// Check this host's end of the WireGuard mesh
#[derive(Args, Debug, Clone)]
pub struct MeshDoctorArgs {
    /// Print the checks as JSON
    #[arg(long)]
    pub json: bool,
}

/// Which host was checked, and what was found.
pub(super) struct MeshDiagnosis {
    pub host: String,
    pub checks: Vec<MeshCheck>,
}

/// `database_url` is the resolver's answer: the URL, or why none was found.
pub(super) async fn run(
    args: &MeshDoctorArgs,
    database_url: Result<&str, String>,
    data_dir: &Path,
) -> anyhow::Result<()> {
    let diagnosis = diagnose_this_host(database_url, data_dir).await?;
    let failed = diagnosis
        .checks
        .iter()
        .filter(|check| check.status == CheckStatus::Fail)
        .count();
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "host": diagnosis.host,
                "checks": diagnosis.checks,
            }))?
        );
    } else {
        println!();
        println!(
            "{}",
            format!("  Mesh doctor: {}", diagnosis.host)
                .bright_white()
                .bold()
        );
        println!();
        let mut report = DiagnosticReport::new();
        add_to_report(&diagnosis.checks, &mut report);
        report.print();
        report.print_summary();
        println!();
    }
    if failed > 0 {
        anyhow::bail!("{failed} mesh check(s) failed");
    }
    Ok(())
}

pub(super) fn add_to_report(checks: &[MeshCheck], report: &mut DiagnosticReport) {
    for check in checks {
        let message = match &check.fix {
            Some(fix) => format!("{}\n         fix: {fix}", check.detail),
            None => check.detail.clone(),
        };
        report.add(
            check.label.clone(),
            match check.status {
                CheckStatus::Pass => CheckResult::Pass(message),
                CheckStatus::Warn => CheckResult::Warn(message),
                CheckStatus::Fail => CheckResult::Fail(message),
                // Never a pass: shown with the reason it was not checked.
                CheckStatus::Info | CheckStatus::NotChecked => CheckResult::Info(message),
            },
        );
    }
}

async fn diagnose_this_host(
    database_url: Result<&str, String>,
    data_dir: &Path,
) -> anyhow::Result<MeshDiagnosis> {
    let agent_config = crate::commands::agent::agent_data_dir().join("agent.json");
    if agent_config.is_file() {
        return diagnose_node(&agent_config).await;
    }
    let database_url = match database_url {
        Ok(database_url) => database_url,
        Err(not_found) => anyhow::bail!(
            "This host is neither a node ({} does not exist) nor a control plane with a \
             database it can reach. On a node, run this as the user that ran `temps join`.\n{}",
            agent_config.display(),
            not_found
        ),
    };
    let db = sea_orm::Database::connect(temps_database::connect_options(database_url))
        .await
        .map_err(|error| anyhow::anyhow!("could not connect to the database: {error}"))?;
    Ok(MeshDiagnosis {
        host: "control plane".to_string(),
        checks: control_plane_checks(&db, data_dir).await,
    })
}

async fn diagnose_node(agent_config: &PathBuf) -> anyhow::Result<MeshDiagnosis> {
    let contents = std::fs::read_to_string(agent_config)?;
    let config: temps_node_agent::AgentConfig = serde_json::from_str(&contents)
        .map_err(|error| anyhow::anyhow!("{} is unreadable: {error}", agent_config.display()))?;
    let host = format!("node {}", config.node_name);
    let mut checks = match temps_node_agent::network_sync::mesh_doctor_expectations(&config) {
        Ok(Some(expected)) => {
            let mut observed = mesh_doctor::observe(&expected, &config.mesh_key_dir).await;
            observed.node_api =
                Some(temps_node_agent::network_sync::probe_control_plane(&config).await);
            mesh_doctor::diagnose(&expected, &observed, SystemTime::now())
        }
        Ok(None) => vec![MeshCheck {
            label: "Mesh".into(),
            status: CheckStatus::Info,
            detail: "the cluster's WireGuard mesh is off: this node reaches the control plane \
                     and the other nodes on a private network"
                .into(),
            fix: None,
        }],
        Err(reason) => vec![MeshCheck {
            label: "Mesh settings".into(),
            status: CheckStatus::Fail,
            detail: reason,
            fix: Some(
                "Start (or restart) `temps agent`: it fetches the mesh settings from the \
                 control plane and brings this node's end up. If it cannot reach the control \
                 plane, its log says why."
                    .into(),
            ),
        }],
    };
    if let Some(check) = internal_proxy_from_containers(&config).await {
        checks.push(check);
    }
    Ok(MeshDiagnosis { host, checks })
}

const INTERNAL_PROXY_LABEL: &str = "Internal names from containers";
const INTERNAL_PROXY_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// What a container on this node's overlay network gets when it calls the
/// internal proxy, the way `<environment>.<project>.temps.local` calls do:
/// from inside its network namespace, to port 80 of the bridge address, so
/// through the nftables redirect and the host's `INPUT` chain. The agent's
/// own view of the proxy (a listening socket) passes on a host whose
/// firewall drops every such call. `None` when this node has no overlay
/// allocation yet: there is nothing to call.
async fn internal_proxy_from_containers(
    config: &temps_node_agent::AgentConfig,
) -> Option<MeshCheck> {
    let target = match temps_node_agent::network_sync::internal_proxy_target(config) {
        Ok(Some(target)) => target,
        Ok(None) => return None,
        Err(reason) => {
            return Some(internal_proxy_check(
                None,
                ProxyProbe::NotRun(format!("this node's overlay is unknown: {reason}")),
            ))
        }
    };
    let probe = match bollard::Docker::connect_with_local_defaults() {
        Err(error) => ProxyProbe::NotRun(format!("cannot connect to Docker: {error}")),
        Ok(docker) => {
            let docker = temps_core::DockerHandle::available(std::sync::Arc::new(docker));
            match connect_from_container(
                &docker,
                &target.docker_network,
                &[target.address],
                INTERNAL_PROXY_PROBE_TIMEOUT,
            )
            .await
            {
                ContainerConnect::Connected { container } => ProxyProbe::Reached { container },
                ContainerConnect::Failed { container, error } => {
                    ProxyProbe::Refused { container, error }
                }
                ContainerConnect::NoContainer => ProxyProbe::NoContainer,
                ContainerConnect::Unverified { container, reason } => ProxyProbe::NotRun(format!(
                    "cannot probe from container {container}: {reason}. Run `sudo temps doctor mesh`"
                )),
            }
        }
    };
    Some(internal_proxy_check(Some(&target), probe))
}

/// What the probe from a container found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProxyProbe {
    Reached {
        container: String,
    },
    Refused {
        container: String,
        error: String,
    },
    /// No container runs on the overlay network to probe from.
    NoContainer,
    /// The probe could not run; says why.
    NotRun(String),
}

fn internal_proxy_check(
    target: Option<&temps_node_agent::network_sync::InternalProxyTarget>,
    probe: ProxyProbe,
) -> MeshCheck {
    let at = target
        .map(|target| {
            format!(
                "{} on Docker network {}",
                target.address, target.docker_network
            )
        })
        .unwrap_or_else(|| "this node's bridge".to_string());
    let (status, detail, fix) = match probe {
        ProxyProbe::Reached { container } => (
            CheckStatus::Pass,
            format!("container {container} reaches the internal proxy at {at}"),
            None,
        ),
        ProxyProbe::Refused { container, error } => {
            let ip = target.map(|target| target.address.ip().to_string());
            (
                CheckStatus::Fail,
                format!(
                    "container {container} cannot reach the internal proxy at {at} ({error}): \
                     calls to <environment>.<project>.temps.local from containers here fail \
                     even though their names resolve"
                ),
                Some(format!(
                    "A host firewall that drops inbound traffic (ufw, firewalld, an nftables \
                     ruleset) is the usual cause. Calls to port 80 of {bridge} are redirected to \
                     port {port} of the same address, so allow TCP port {port} arriving on this \
                     node's overlay bridge to {bridge}; with ufw: `sudo ufw allow in on <bridge> \
                     to {bridge} port {port} proto tcp`. `temps agent` adds this rule itself \
                     where iptables filters INPUT; if it is missing, its log says why. Also check \
                     that the agent's internal routing is up on the node's DNS page.",
                    bridge = ip.as_deref().unwrap_or("the bridge address"),
                    port = temps_network::resolver_access::INTERNAL_PROXY_PORT,
                )),
            )
        }
        ProxyProbe::NoContainer => (
            CheckStatus::Info,
            format!(
                "not checked: no running container on this node's overlay network to call {at} \
                 from"
            ),
            None,
        ),
        ProxyProbe::NotRun(reason) => (CheckStatus::Warn, format!("not checked: {reason}"), None),
    };
    MeshCheck {
        label: INTERNAL_PROXY_LABEL.into(),
        status,
        detail,
        fix,
    }
}

/// The control plane's end, from its database; also run by `temps doctor`.
pub(super) async fn control_plane_checks(
    db: &sea_orm::DatabaseConnection,
    data_dir: &Path,
) -> Vec<MeshCheck> {
    let settings = match temps_network::mesh::load_settings(db).await {
        Ok(settings) => settings,
        Err(error) => {
            return vec![MeshCheck {
                label: "Mesh settings".into(),
                status: CheckStatus::Fail,
                detail: format!("could not read them: {error}"),
                fix: Some("Run `temps migrate`, then try again.".into()),
            }]
        }
    };
    let Some(settings) = settings else {
        return vec![MeshCheck {
            label: "Mesh".into(),
            status: CheckStatus::Info,
            detail: "off: nodes must reach this server and each other on a private network".into(),
            fix: Some(
                "To add nodes over the internet, turn it on from Worker Nodes, or run \
                 `sudo temps network setup-multi-node --wireguard`."
                    .into(),
            ),
        }];
    };
    let expected = match temps_network::control_plane::mesh_doctor_expectations(db).await {
        Ok(Some(expected)) => expected,
        Ok(None) => {
            return vec![MeshCheck {
                label: "Mesh".into(),
                status: CheckStatus::Fail,
                detail: "on, but this server has not brought its end up".into(),
                fix: Some(
                    "Restart `temps serve` and check its logs for \"WireGuard mesh\": it needs \
                     Linux kernel WireGuard and root or CAP_NET_ADMIN."
                        .into(),
                ),
            }]
        }
        Err(error) => {
            return vec![MeshCheck {
                label: "Mesh settings".into(),
                status: CheckStatus::Fail,
                detail: format!("could not read them: {error}"),
                fix: None,
            }]
        }
    };
    let mut observed =
        mesh_doctor::observe(&expected, &temps_network::mesh::key_dir(data_dir)).await;
    let node_api = SocketAddr::new(expected.address.into(), settings.node_api_port);
    observed.node_api = Some(NodeApiProbe {
        target: format!("node API on {node_api}"),
        result: match tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::TcpStream::connect(node_api),
        )
        .await
        {
            Ok(Ok(_)) => Ok("listening".to_string()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("timed out".to_string()),
        },
    });
    mesh_doctor::diagnose(&expected, &observed, SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> temps_node_agent::network_sync::InternalProxyTarget {
        temps_node_agent::network_sync::InternalProxyTarget {
            docker_network: "temps0".into(),
            address: "172.20.5.1:80".parse().unwrap(),
        }
    }

    /// The F-app-2 failure: names resolve, calls time out. The doctor must
    /// fail, not pass, and say which port to open.
    #[test]
    fn a_firewalled_proxy_fails_with_the_port_to_open() {
        let check = internal_proxy_check(
            Some(&target()),
            ProxyProbe::Refused {
                container: "app-1".into(),
                error: "connection to 172.20.5.1:80 did not open: timed out".into(),
            },
        );
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(check.detail.contains("172.20.5.1:80"), "{}", check.detail);
        let fix = check.fix.unwrap();
        assert!(fix.contains("TCP port 591"), "{fix}");
        assert!(fix.contains("172.20.5.1"), "{fix}");
    }

    #[test]
    fn a_reachable_proxy_passes() {
        let check = internal_proxy_check(
            Some(&target()),
            ProxyProbe::Reached {
                container: "app-1".into(),
            },
        );
        assert_eq!(check.status, CheckStatus::Pass);
        assert_eq!(check.fix, None);
    }

    /// A probe that could not run says nothing about the proxy: never a
    /// pass, never a failure.
    #[test]
    fn a_probe_that_could_not_run_is_neither_pass_nor_fail() {
        let not_run = internal_proxy_check(
            Some(&target()),
            ProxyProbe::NotRun("cannot enter the network namespace".into()),
        );
        assert_eq!(not_run.status, CheckStatus::Warn);
        let nothing = internal_proxy_check(Some(&target()), ProxyProbe::NoContainer);
        assert_eq!(nothing.status, CheckStatus::Info);
    }
}
