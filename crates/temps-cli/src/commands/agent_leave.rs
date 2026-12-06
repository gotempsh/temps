// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps agent leave`: undo what `temps join` and the agent set up on a
//! worker (F-node-7).
//!
//! `temps agent service uninstall` removes the systemd units only. A worker
//! that leaves for good also has its WireGuard mesh interface, the overlay's
//! Linux bridge and VXLAN device, the `temps_*` nftables tables, the overlay
//! Docker network, the firewalld zone, and the agent's keys and config in its
//! data directory. `leave` removes each of them and says what it removed,
//! what was not there, and what it could not remove.
//!
//! It never touches containers: workloads still running on the machine are
//! the operator's to stop. It removes only Docker networks Temps labelled as
//! its own, and only files the agent writes in its data directory.

use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;

/// The label Temps puts on the overlay Docker network it creates.
const OVERLAY_NETWORK_LABEL: &str = "sh.temps.network";

/// Files and directories the agent and `temps join` write in the data
/// directory.
const AGENT_FILES: &[&str] = &[
    "agent.json",
    "node.key.pem",
    "node.cert.pem",
    "cluster-ca.pem",
    "wireguard",
    "dns",
    "netpol-boot-guard.nft",
    "netpol-last-policy.json",
    "shield.json",
    "labels-status.json",
    temps_node_agent::node_removed::MARKER_FILE,
];

/// Remove everything joining set up on this machine
#[derive(Args, Debug, Clone)]
pub struct LeaveArgs {
    /// Directory holding agent.json (default: TEMPS_DATA_DIR or ~/.temps)
    #[arg(long)]
    pub data_dir: Option<PathBuf>,
    /// Print what would be removed without changing the machine
    #[arg(long)]
    pub dry_run: bool,
}

/// One thing `leave` removes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaveStep {
    /// The agent's systemd units (agent, network policy boot guard, standby
    /// resolver).
    AgentService,
    /// A Docker network, removed only when Temps labelled it as its own.
    DockerNetwork(String),
    /// A network interface (`ip link delete`).
    Interface(String),
    /// An nftables table, as `family name`.
    NftTable { family: String, name: String },
    /// The firewalld zone the mesh opened.
    FirewalldZone(String),
    /// A file or directory in the data directory.
    Path(PathBuf),
}

impl std::fmt::Display for LeaveStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AgentService => write!(f, "the temps-agent systemd service"),
            Self::DockerNetwork(name) => write!(f, "Docker network '{name}'"),
            Self::Interface(name) => write!(f, "network interface '{name}'"),
            Self::NftTable { family, name } => write!(f, "nftables table {family} {name}"),
            Self::FirewalldZone(zone) => write!(f, "firewalld zone '{zone}'"),
            Self::Path(path) => write!(f, "{}", path.display()),
        }
    }
}

/// What happened to one [`LeaveStep`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    Removed,
    /// It was not there.
    Absent,
    /// It is there but is not Temps' to remove (a Docker network without the
    /// Temps label).
    NotOurs,
    Failed(String),
}

/// The machine operations `leave` needs, so the plan and its reporting are
/// testable without a host to change.
pub trait LeaveHost {
    fn uninstall_service(&mut self) -> StepOutcome;
    /// `nft list tables` output, or `None` without nftables.
    fn nft_tables(&mut self) -> Option<String>;
    fn remove(&mut self, step: &LeaveStep) -> StepOutcome;
}

/// The overlay name the worker used: what `agent.json` recorded, or the
/// default.
fn overlay_names(data_dir: &Path) -> temps_network::overlay_name::OverlayNames {
    let recorded = std::fs::read(data_dir.join("agent.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|config| {
            config
                .get("overlay_network_name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        });
    recorded
        .and_then(|name| temps_network::overlay_name::OverlayNames::new(&name).ok())
        .unwrap_or_default()
}

/// The `temps_*` tables in `nft list tables` output, as (family, name).
pub fn temps_nft_tables(listing: &str) -> Vec<(String, String)> {
    listing
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some("table"), Some(family), Some(name)) if name.starts_with("temps_") => {
                    Some((family.to_string(), name.to_string()))
                }
                _ => None,
            }
        })
        .collect()
}

/// Everything to remove, in order: the agent first so nothing puts things
/// back, the Docker network before the bridge it is pinned to, the files
/// last.
pub fn leave_plan(data_dir: &Path, nft_listing: Option<&str>) -> Vec<LeaveStep> {
    let overlay = overlay_names(data_dir);
    let mut steps = vec![
        LeaveStep::AgentService,
        LeaveStep::DockerNetwork(overlay.docker_network),
        LeaveStep::Interface(overlay.vxlan),
        LeaveStep::Interface(overlay.bridge),
        LeaveStep::Interface(temps_wireguard::mesh::MESH_INTERFACE.to_string()),
    ];
    steps.extend(
        temps_nft_tables(nft_listing.unwrap_or_default())
            .into_iter()
            .map(|(family, name)| LeaveStep::NftTable { family, name }),
    );
    steps.push(LeaveStep::FirewalldZone(
        temps_network::mesh_host_access::FIREWALLD_ZONE.to_string(),
    ));
    steps.extend(
        AGENT_FILES
            .iter()
            .map(|file| LeaveStep::Path(data_dir.join(file))),
    );
    steps
}

/// Run `steps` on `host`, saying what happened to each. Returns how many
/// failed.
pub fn run_plan(
    host: &mut dyn LeaveHost,
    steps: &[LeaveStep],
    out: &mut dyn std::io::Write,
) -> usize {
    let mut failed = 0;
    for step in steps {
        let outcome = match step {
            LeaveStep::AgentService => host.uninstall_service(),
            other => host.remove(other),
        };
        let line = match &outcome {
            StepOutcome::Removed => format!("Removed {step}."),
            StepOutcome::Absent => format!("No {step} to remove."),
            StepOutcome::NotOurs => format!("Left {step}: Temps did not create it."),
            StepOutcome::Failed(reason) => {
                failed += 1;
                format!("Could not remove {step}: {reason}")
            }
        };
        tracing::info!(step = %step, outcome = ?outcome, "temps agent leave");
        let _ = writeln!(out, "{line}");
    }
    failed
}

impl LeaveArgs {
    pub fn execute(&self) -> anyhow::Result<()> {
        if !cfg!(target_os = "linux") {
            anyhow::bail!(
                "`temps agent leave` is for a Linux worker. On a Mac worker run \
                 `temps agent service uninstall --remove-mesh`."
            );
        }
        let data_dir = self
            .data_dir
            .clone()
            .unwrap_or_else(super::agent::agent_data_dir);
        let mut host = SystemHost;
        let listing = host.nft_tables();
        let steps = leave_plan(&data_dir, listing.as_deref());
        if self.dry_run {
            println!("`temps agent leave` would remove, in order:");
            for step in &steps {
                println!("  - {step}");
            }
            return Ok(());
        }
        super::agent_service::require_root()?;
        let failed = run_plan(&mut host, &steps, &mut std::io::stdout());
        if failed > 0 {
            anyhow::bail!(
                "{failed} item(s) could not be removed; see above, fix the cause and run \
                 `sudo temps agent leave` again"
            );
        }
        println!(
            "This machine has left the cluster. If its node still exists on the control plane, \
             remove it there (Worker Nodes, or DELETE /internal/nodes/{{id}}?force=true)."
        );
        Ok(())
    }
}

/// [`LeaveHost`] on this machine, through `systemctl`, `docker`, `ip`,
/// `nft` and `firewall-cmd`.
struct SystemHost;

/// Run `program args`; `Ok(stdout)` on success, the error output otherwise.
fn run(program: &str, args: &[&str]) -> Result<String, String> {
    match Command::new(program).args(args).output() {
        Ok(output) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(output) => Err(String::from_utf8_lossy(&output.stderr).trim().to_string()),
        Err(error) => Err(format!("could not run {program}: {error}")),
    }
}

/// Whether `program` can be run at all.
fn available(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

impl LeaveHost for SystemHost {
    fn uninstall_service(&mut self) -> StepOutcome {
        match super::agent_service::uninstall_quietly() {
            Ok(true) => StepOutcome::Removed,
            Ok(false) => StepOutcome::Absent,
            Err(error) => StepOutcome::Failed(error.to_string()),
        }
    }

    fn nft_tables(&mut self) -> Option<String> {
        run("nft", &["list", "tables"]).ok()
    }

    fn remove(&mut self, step: &LeaveStep) -> StepOutcome {
        match step {
            LeaveStep::AgentService => self.uninstall_service(),
            LeaveStep::DockerNetwork(name) => {
                if !available("docker") {
                    return StepOutcome::Absent;
                }
                let label = format!("{{{{index .Labels \"{OVERLAY_NETWORK_LABEL}\"}}}}");
                match run("docker", &["network", "inspect", "-f", &label, name]) {
                    Err(_) => StepOutcome::Absent,
                    Ok(owner) if owner.trim().is_empty() || owner.trim() == "<no value>" => {
                        StepOutcome::NotOurs
                    }
                    Ok(_) => match run("docker", &["network", "rm", name]) {
                        Ok(_) => StepOutcome::Removed,
                        Err(reason) => StepOutcome::Failed(format!(
                            "{reason} (stop the containers still attached to it first)"
                        )),
                    },
                }
            }
            LeaveStep::Interface(name) => {
                if run("ip", &["link", "show", name]).is_err() {
                    return StepOutcome::Absent;
                }
                match run("ip", &["link", "delete", name]) {
                    Ok(_) => StepOutcome::Removed,
                    Err(reason) => StepOutcome::Failed(reason),
                }
            }
            LeaveStep::NftTable { family, name } => {
                match run("nft", &["delete", "table", family, name]) {
                    Ok(_) => StepOutcome::Removed,
                    Err(reason) => StepOutcome::Failed(reason),
                }
            }
            LeaveStep::FirewalldZone(zone) => {
                if !available("firewall-cmd") {
                    return StepOutcome::Absent;
                }
                let zones =
                    run("firewall-cmd", &["--permanent", "--get-zones"]).unwrap_or_default();
                if !zones.split_whitespace().any(|z| z == zone) {
                    return StepOutcome::Absent;
                }
                let deleted = format!("--delete-zone={zone}");
                match run("firewall-cmd", &["--permanent", &deleted])
                    .and_then(|_| run("firewall-cmd", &["--reload"]))
                {
                    Ok(_) => StepOutcome::Removed,
                    Err(reason) => StepOutcome::Failed(reason),
                }
            }
            LeaveStep::Path(path) => remove_path(path),
        }
    }
}

fn remove_path(path: &Path) -> StepOutcome {
    let removed = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match removed {
        Ok(()) => StepOutcome::Removed,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => StepOutcome::Absent,
        Err(error) => StepOutcome::Failed(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NFT_LISTING: &str = "table inet filter\n\
                               table inet temps_mesh\n\
                               table ip temps_internal_proxy\n\
                               table ip nat\n\
                               table inet temps_netpol_boot_guard\n";

    #[test]
    fn only_temps_tables_are_taken_from_the_listing() {
        assert_eq!(
            temps_nft_tables(NFT_LISTING),
            vec![
                ("inet".to_string(), "temps_mesh".to_string()),
                ("ip".to_string(), "temps_internal_proxy".to_string()),
                ("inet".to_string(), "temps_netpol_boot_guard".to_string()),
            ]
        );
        assert!(temps_nft_tables("").is_empty());
    }

    /// The plan stops the agent first, removes the Docker network before
    /// the bridge it is pinned to, and the files last, for the overlay name
    /// the worker recorded.
    #[test]
    fn the_plan_follows_the_recorded_overlay_and_removes_the_agent_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("agent.json"),
            r#"{"overlay_network_name":"tnet1"}"#,
        )
        .expect("agent.json");

        let steps = leave_plan(dir.path(), Some(NFT_LISTING));

        assert_eq!(steps[0], LeaveStep::AgentService);
        assert_eq!(steps[1], LeaveStep::DockerNetwork("tnet1".to_string()));
        assert_eq!(steps[2], LeaveStep::Interface("vxlan-tnet1".to_string()));
        assert_eq!(steps[3], LeaveStep::Interface("br-tnet1".to_string()));
        assert_eq!(steps[4], LeaveStep::Interface("temps-wg0".to_string()));
        assert!(steps.contains(&LeaveStep::NftTable {
            family: "inet".to_string(),
            name: "temps_mesh".to_string()
        }));
        assert!(!steps.iter().any(|s| matches!(
            s,
            LeaveStep::NftTable { name, .. } if name == "filter" || name == "nat"
        )));
        assert!(steps.contains(&LeaveStep::FirewalldZone("temps-mesh".to_string())));
        assert_eq!(
            steps.last(),
            Some(&LeaveStep::Path(
                dir.path().join(temps_node_agent::node_removed::MARKER_FILE)
            ))
        );
        assert!(steps.contains(&LeaveStep::Path(dir.path().join("node.key.pem"))));
        assert!(steps.contains(&LeaveStep::Path(dir.path().join("wireguard"))));
    }

    #[test]
    fn without_a_recorded_overlay_the_default_names_are_used() {
        let dir = tempfile::tempdir().expect("tempdir");
        let steps = leave_plan(dir.path(), None);
        assert_eq!(steps[1], LeaveStep::DockerNetwork("temps0".to_string()));
        assert_eq!(steps[3], LeaveStep::Interface("br-temps0".to_string()));
        assert!(!steps
            .iter()
            .any(|s| matches!(s, LeaveStep::NftTable { .. })));
    }

    #[derive(Default)]
    struct FakeHost {
        done: Vec<String>,
        fail: Option<String>,
    }

    impl LeaveHost for FakeHost {
        fn uninstall_service(&mut self) -> StepOutcome {
            self.done.push("service".to_string());
            StepOutcome::Removed
        }
        fn nft_tables(&mut self) -> Option<String> {
            None
        }
        fn remove(&mut self, step: &LeaveStep) -> StepOutcome {
            let name = step.to_string();
            self.done.push(name.clone());
            match step {
                LeaveStep::DockerNetwork(_) => StepOutcome::NotOurs,
                LeaveStep::Interface(interface) if self.fail.as_deref() == Some(interface) => {
                    StepOutcome::Failed("Operation not permitted".to_string())
                }
                LeaveStep::Path(_) => StepOutcome::Absent,
                _ => StepOutcome::Removed,
            }
        }
    }

    /// Every step is reported, a failure does not stop the rest, and the
    /// failures are counted.
    #[test]
    fn every_step_is_reported_and_failures_counted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let steps = leave_plan(dir.path(), Some(NFT_LISTING));
        let mut host = FakeHost {
            fail: Some("br-temps0".to_string()),
            ..FakeHost::default()
        };
        let mut out = Vec::new();

        let failed = run_plan(&mut host, &steps, &mut out);

        assert_eq!(failed, 1);
        assert_eq!(host.done.len(), steps.len(), "every step ran");
        let report = String::from_utf8(out).expect("utf-8");
        assert!(report.contains("Removed the temps-agent systemd service."));
        assert!(report.contains("Left Docker network 'temps0': Temps did not create it."));
        assert!(report
            .contains("Could not remove network interface 'br-temps0': Operation not permitted"));
        assert!(report.contains("Removed network interface 'temps-wg0'."));
        assert!(report.contains("Removed nftables table inet temps_mesh."));
        assert!(report.contains("No "), "{report}");
    }

    #[test]
    fn a_path_that_is_gone_is_reported_absent_and_a_directory_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            remove_path(&dir.path().join("nothing")),
            StepOutcome::Absent
        );
        let keys = dir.path().join("wireguard");
        std::fs::create_dir(&keys).expect("dir");
        std::fs::write(keys.join("private.key"), "secret").expect("key");
        assert_eq!(remove_path(&keys), StepOutcome::Removed);
        assert!(!keys.exists());
    }
}
