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
//! its own, only nftables tables it knows by name, and only files the agent
//! writes in its data directory.
//!
//! A machine that also runs the control plane (`temps serve`) shares the
//! mesh interface and its keys, the mesh lockdown table, the overlay network
//! and the firewalld zone with it. There `leave` removes only what is the
//! agent's alone and says what it left for the control plane. The control
//! plane's own tables (`*_cp`) are never touched.
//!
//! The agent is stopped first: if it cannot be, nothing else is removed, so
//! a running agent never loses its network. `agent.json` goes last, and only
//! once everything before it was removed, so a run that stopped partway can
//! be repeated and still finds the overlay name the worker used.

use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;

/// The label Temps puts on the overlay Docker network it creates.
const OVERLAY_NETWORK_LABEL: &str = "sh.temps.network";

/// The agent's config, removed last (see the module docs).
const AGENT_CONFIG: &str = "agent.json";

/// Files the agent and `temps join` write in the data directory that only
/// the agent uses.
const AGENT_FILES: &[&str] = &[
    "node.key.pem",
    "node.cert.pem",
    "cluster-ca.pem",
    "netpol-boot-guard.nft",
    "netpol-last-policy.json",
    "shield.json",
    "labels-status.json",
    temps_node_agent::node_removed::MARKER_FILE,
];

/// Directories in the data directory a control plane on the same machine
/// also uses: the mesh key, and the resolver's state.
const SHARED_DIRS: &[&str] = &["wireguard", "dns"];

/// nftables tables only the agent creates: its internal proxy redirect and
/// its network policy boot guard.
const AGENT_TABLES: &[&str] = &[
    temps_node_agent::internal_redirect::TABLE,
    "temps_netpol_boot_guard",
];

/// nftables tables a control plane on the same machine creates too: the
/// mesh lockdown, the metadata egress block, and workload network policy
/// (`temps_netpol`, `temps_netpol_<suffix>`).
const SHARED_TABLES: &[&str] = &["temps_mesh", "temps_metadata"];

/// What a control plane on the same machine is detected by.
const CONTROL_PLANE_TABLE: &str = temps_node_agent::internal_redirect::CONTROL_PLANE_TABLE;

/// Why a shared item is left on a machine that also runs the control plane.
const USED_BY_CONTROL_PLANE: &str = "the Temps control plane on this machine uses it";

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
    /// Something the control plane on this machine also uses, left as it is.
    Shared(Box<LeaveStep>),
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
            Self::Shared(step) => write!(f, "{step}"),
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
    /// Left on purpose, for the reason given.
    Kept(String),
    Failed(String),
}

/// What [`run_plan`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LeaveReport {
    /// Steps that failed.
    pub failed: usize,
    /// Steps never tried because the agent could not be stopped.
    pub not_attempted: usize,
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

/// The tables in `nft list tables` output, as (family, name).
fn nft_tables(listing: &str) -> impl Iterator<Item = (&str, &str)> {
    listing.lines().filter_map(|line| {
        let mut words = line.split_whitespace();
        match (words.next(), words.next(), words.next()) {
            (Some("table"), Some(family), Some(name)) => Some((family, name)),
            _ => None,
        }
    })
}

/// Whether `name` is a workload network policy table (`temps_netpol`,
/// `temps_netpol_<suffix>`), which the agent and a control plane both
/// create. The agent's boot guard is its own.
fn is_netpol_table(name: &str) -> bool {
    name != "temps_netpol_boot_guard"
        && (name == "temps_netpol" || name.starts_with("temps_netpol_"))
}

/// The agent's tables in `nft list tables` output, as (family, name, shared
/// with a control plane). Only tables known by name; never a control
/// plane's (`*_cp`).
pub fn agent_nft_tables(listing: &str) -> Vec<(String, String, bool)> {
    nft_tables(listing)
        .filter(|(_, name)| !name.ends_with("_cp"))
        .filter_map(|(family, name)| {
            let shared = if AGENT_TABLES.contains(&name) {
                false
            } else if SHARED_TABLES.contains(&name) || is_netpol_table(name) {
                true
            } else {
                return None;
            };
            Some((family.to_string(), name.to_string(), shared))
        })
        .collect()
}

/// Whether `nft list tables` output shows a control plane on this machine.
pub fn lists_control_plane_table(listing: &str) -> bool {
    nft_tables(listing).any(|(_, name)| name == CONTROL_PLANE_TABLE)
}

/// Everything to do, in order: the agent first so nothing puts things back,
/// the Docker network before the bridge it is pinned to, the files after,
/// and `agent.json` last. With a control plane on this machine
/// (`control_plane_here`, or its table in `nft_listing`), what it shares is
/// left.
pub fn leave_plan(
    data_dir: &Path,
    nft_listing: Option<&str>,
    control_plane_here: bool,
) -> Vec<LeaveStep> {
    let listing = nft_listing.unwrap_or_default();
    let control_plane_here = control_plane_here || lists_control_plane_table(listing);
    let shared = |step: LeaveStep| {
        if control_plane_here {
            LeaveStep::Shared(Box::new(step))
        } else {
            step
        }
    };
    let overlay = overlay_names(data_dir);
    let mut steps = vec![
        LeaveStep::AgentService,
        shared(LeaveStep::DockerNetwork(overlay.docker_network)),
        shared(LeaveStep::Interface(overlay.vxlan)),
        shared(LeaveStep::Interface(overlay.bridge)),
        shared(LeaveStep::Interface(
            temps_wireguard::mesh::MESH_INTERFACE.to_string(),
        )),
    ];
    steps.extend(
        agent_nft_tables(listing)
            .into_iter()
            .map(|(family, name, is_shared)| {
                let table = LeaveStep::NftTable { family, name };
                if is_shared {
                    shared(table)
                } else {
                    table
                }
            }),
    );
    steps.push(shared(LeaveStep::FirewalldZone(
        temps_network::mesh_host_access::FIREWALLD_ZONE.to_string(),
    )));
    steps.extend(
        AGENT_FILES
            .iter()
            .map(|file| LeaveStep::Path(data_dir.join(file))),
    );
    steps.extend(
        SHARED_DIRS
            .iter()
            .map(|dir| shared(LeaveStep::Path(data_dir.join(dir)))),
    );
    steps.push(LeaveStep::Path(data_dir.join(AGENT_CONFIG)));
    steps
}

fn is_agent_config(step: &LeaveStep) -> bool {
    matches!(step, LeaveStep::Path(path) if path.file_name().is_some_and(|name| name == AGENT_CONFIG))
}

/// Run `steps` on `host`, saying what happened to each. If the agent cannot
/// be stopped nothing else is tried; `agent.json` is kept when anything
/// before it failed.
pub fn run_plan(
    host: &mut dyn LeaveHost,
    steps: &[LeaveStep],
    out: &mut dyn std::io::Write,
) -> LeaveReport {
    let mut report = LeaveReport::default();
    for (index, step) in steps.iter().enumerate() {
        let outcome = match step {
            LeaveStep::AgentService => host.uninstall_service(),
            LeaveStep::Shared(_) => StepOutcome::Kept(USED_BY_CONTROL_PLANE.to_string()),
            config if is_agent_config(config) && report.failed > 0 => StepOutcome::Kept(
                "something above was not removed, and it records this worker's overlay network \
                 name for the next `sudo temps agent leave`"
                    .to_string(),
            ),
            other => host.remove(other),
        };
        let line = match &outcome {
            StepOutcome::Removed => format!("Removed {step}."),
            StepOutcome::Absent => format!("No {step} to remove."),
            StepOutcome::NotOurs => format!("Left {step}: Temps did not create it."),
            StepOutcome::Kept(reason) => format!("Left {step}: {reason}."),
            StepOutcome::Failed(reason) => {
                report.failed += 1;
                format!("Could not remove {step}: {reason}")
            }
        };
        tracing::info!(step = %step, outcome = ?outcome, "temps agent leave");
        let _ = writeln!(out, "{line}");
        if *step == LeaveStep::AgentService && matches!(outcome, StepOutcome::Failed(_)) {
            let rest = &steps[index + 1..];
            report.not_attempted = rest.len();
            let _ = writeln!(
                out,
                "Stopped: the agent may still be running, so nothing else was removed and it \
                 keeps its network. Left untouched:"
            );
            for untouched in rest {
                let _ = writeln!(out, "  - {untouched}");
            }
            break;
        }
    }
    report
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
        let steps = leave_plan(
            &data_dir,
            listing.as_deref(),
            control_plane_unit_installed(),
        );
        if self.dry_run {
            println!("`temps agent leave` would, in order:");
            for step in &steps {
                match step {
                    LeaveStep::Shared(_) => println!("  - leave {step}: {USED_BY_CONTROL_PLANE}"),
                    _ => println!("  - remove {step}"),
                }
            }
            return Ok(());
        }
        super::agent_service::require_root()?;
        let report = run_plan(&mut host, &steps, &mut std::io::stdout());
        if report.not_attempted > 0 {
            anyhow::bail!(
                "the temps-agent service could not be stopped, so nothing else was removed; fix \
                 the cause above and run `sudo temps agent leave` again"
            );
        }
        if report.failed > 0 {
            anyhow::bail!(
                "{} item(s) could not be removed; see above, fix the cause and run \
                 `sudo temps agent leave` again",
                report.failed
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

/// Whether the control plane's systemd unit (`temps.service`) is installed
/// on this machine.
fn control_plane_unit_installed() -> bool {
    run("systemctl", &["cat", "temps.service"]).is_ok()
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
            LeaveStep::Shared(_) => StepOutcome::Kept(USED_BY_CONTROL_PLANE.to_string()),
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
                               table inet temps_netpol_boot_guard\n\
                               table inet temps_netpol\n\
                               table inet temps_unknown_future\n";

    /// The same machine also runs the control plane: its redirect table is
    /// listed beside the agent's.
    const CO_LOCATED_LISTING: &str = "table ip temps_internal_proxy\n\
                                      table ip temps_internal_proxy_cp\n\
                                      table inet temps_mesh\n\
                                      table inet temps_netpol_boot_guard\n";

    fn table(family: &str, name: &str) -> LeaveStep {
        LeaveStep::NftTable {
            family: family.to_string(),
            name: name.to_string(),
        }
    }

    #[test]
    fn only_tables_known_by_name_are_taken_and_never_a_control_plane_s() {
        assert_eq!(
            agent_nft_tables(NFT_LISTING),
            vec![
                ("inet".to_string(), "temps_mesh".to_string(), true),
                ("ip".to_string(), "temps_internal_proxy".to_string(), false),
                (
                    "inet".to_string(),
                    "temps_netpol_boot_guard".to_string(),
                    false
                ),
                ("inet".to_string(), "temps_netpol".to_string(), true),
            ]
        );
        let co_located = agent_nft_tables(CO_LOCATED_LISTING);
        assert!(
            co_located
                .iter()
                .all(|(_, name, _)| name != "temps_internal_proxy_cp"),
            "{co_located:?}"
        );
        assert!(agent_nft_tables("").is_empty());
        assert!(lists_control_plane_table(CO_LOCATED_LISTING));
        assert!(!lists_control_plane_table(NFT_LISTING));
    }

    /// The plan stops the agent first, removes the Docker network before
    /// the bridge it is pinned to, the files after, and `agent.json` last,
    /// for the overlay name the worker recorded.
    #[test]
    fn the_plan_follows_the_recorded_overlay_and_removes_the_config_last() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("agent.json"),
            r#"{"overlay_network_name":"tnet1"}"#,
        )
        .expect("agent.json");

        let steps = leave_plan(dir.path(), Some(NFT_LISTING), false);

        assert_eq!(steps[0], LeaveStep::AgentService);
        assert_eq!(steps[1], LeaveStep::DockerNetwork("tnet1".to_string()));
        assert_eq!(steps[2], LeaveStep::Interface("vxlan-tnet1".to_string()));
        assert_eq!(steps[3], LeaveStep::Interface("br-tnet1".to_string()));
        assert_eq!(steps[4], LeaveStep::Interface("temps-wg0".to_string()));
        assert!(steps.contains(&table("inet", "temps_mesh")));
        assert!(steps.contains(&table("ip", "temps_internal_proxy")));
        assert!(!steps.iter().any(|s| matches!(
            s,
            LeaveStep::NftTable { name, .. }
                if name == "filter" || name == "nat" || name == "temps_unknown_future"
        )));
        assert!(steps.contains(&LeaveStep::FirewalldZone("temps-mesh".to_string())));
        assert!(steps.contains(&LeaveStep::Path(dir.path().join("node.key.pem"))));
        assert!(steps.contains(&LeaveStep::Path(dir.path().join("wireguard"))));
        assert_eq!(
            steps.last(),
            Some(&LeaveStep::Path(dir.path().join("agent.json")))
        );
        assert!(!steps.iter().any(|s| matches!(s, LeaveStep::Shared(_))));
    }

    #[test]
    fn without_a_recorded_overlay_the_default_names_are_used() {
        let dir = tempfile::tempdir().expect("tempdir");
        let steps = leave_plan(dir.path(), None, false);
        assert_eq!(steps[1], LeaveStep::DockerNetwork("temps0".to_string()));
        assert_eq!(steps[3], LeaveStep::Interface("br-temps0".to_string()));
        assert!(!steps
            .iter()
            .any(|s| matches!(s, LeaveStep::NftTable { .. })));
    }

    /// On a machine that also runs `temps serve`, only what is the agent's
    /// alone is removed: the mesh, its keys, the lockdown table, the
    /// overlay and the firewalld zone are left for the control plane, and
    /// its own table is never in the plan.
    #[test]
    fn a_co_located_control_plane_keeps_everything_it_shares() {
        let dir = tempfile::tempdir().expect("tempdir");
        for detected_by_unit in [false, true] {
            let listing = if detected_by_unit {
                NFT_LISTING
            } else {
                CO_LOCATED_LISTING
            };
            let steps = leave_plan(dir.path(), Some(listing), detected_by_unit);

            let shared = |step: LeaveStep| LeaveStep::Shared(Box::new(step));
            assert!(steps.contains(&shared(LeaveStep::Interface("temps-wg0".to_string()))));
            assert!(steps.contains(&shared(LeaveStep::DockerNetwork("temps0".to_string()))));
            assert!(steps.contains(&shared(table("inet", "temps_mesh"))));
            assert!(steps.contains(&shared(LeaveStep::FirewalldZone("temps-mesh".to_string()))));
            assert!(steps.contains(&shared(LeaveStep::Path(dir.path().join("wireguard")))));
            // The agent's own are still removed.
            assert!(steps.contains(&table("ip", "temps_internal_proxy")));
            assert!(steps.contains(&table("inet", "temps_netpol_boot_guard")));
            assert!(steps.contains(&LeaveStep::Path(dir.path().join("node.key.pem"))));
            assert!(
                !steps.iter().any(|s| s.to_string().contains("_cp")),
                "{steps:?}"
            );
        }
    }

    /// A host that records what was asked of it and really removes files.
    #[derive(Default)]
    struct FakeHost {
        done: Vec<String>,
        fail_interface: Option<String>,
        fail_network: bool,
        fail_service: bool,
    }

    impl LeaveHost for FakeHost {
        fn uninstall_service(&mut self) -> StepOutcome {
            self.done.push("service".to_string());
            if self.fail_service {
                StepOutcome::Failed("unit is not Temps' own".to_string())
            } else {
                StepOutcome::Removed
            }
        }
        fn nft_tables(&mut self) -> Option<String> {
            None
        }
        fn remove(&mut self, step: &LeaveStep) -> StepOutcome {
            self.done.push(step.to_string());
            match step {
                LeaveStep::DockerNetwork(_) if self.fail_network => {
                    StepOutcome::Failed("network has active endpoints".to_string())
                }
                LeaveStep::DockerNetwork(_) => StepOutcome::NotOurs,
                LeaveStep::Interface(interface)
                    if self.fail_interface.as_deref() == Some(interface) =>
                {
                    StepOutcome::Failed("Operation not permitted".to_string())
                }
                LeaveStep::Path(path) => remove_path(path),
                _ => StepOutcome::Removed,
            }
        }
    }

    /// Every step is reported, a failure after the agent stopped does not
    /// stop the rest, and the failures are counted.
    #[test]
    fn every_step_is_reported_and_failures_counted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let steps = leave_plan(dir.path(), Some(NFT_LISTING), false);
        let mut host = FakeHost {
            fail_interface: Some("br-temps0".to_string()),
            ..FakeHost::default()
        };
        let mut out = Vec::new();

        let report = run_plan(&mut host, &steps, &mut out);

        assert_eq!(
            report,
            LeaveReport {
                failed: 1,
                not_attempted: 0
            }
        );
        let report = String::from_utf8(out).expect("utf-8");
        assert!(report.contains("Removed the temps-agent systemd service."));
        assert!(report.contains("Left Docker network 'temps0': Temps did not create it."));
        assert!(report
            .contains("Could not remove network interface 'br-temps0': Operation not permitted"));
        assert!(report.contains("Removed network interface 'temps-wg0'."));
        assert!(report.contains("Removed nftables table inet temps_mesh."));
        assert!(report.contains("No "), "{report}");
    }

    /// An agent that cannot be stopped keeps everything: removing its
    /// network under it would leave it running without one.
    #[test]
    fn an_agent_that_cannot_be_stopped_stops_the_plan() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("agent.json"), "{}").expect("agent.json");
        let steps = leave_plan(dir.path(), Some(NFT_LISTING), false);
        let mut host = FakeHost {
            fail_service: true,
            ..FakeHost::default()
        };
        let mut out = Vec::new();

        let report = run_plan(&mut host, &steps, &mut out);

        assert_eq!(report.failed, 1);
        assert_eq!(report.not_attempted, steps.len() - 1);
        assert_eq!(host.done, vec!["service".to_string()], "nothing else ran");
        assert!(dir.path().join("agent.json").exists());
        let report = String::from_utf8(out).expect("utf-8");
        assert!(report.contains("unit is not Temps' own"), "{report}");
        assert!(report.contains("nothing else was removed"), "{report}");
        assert!(
            report.contains("  - network interface 'temps-wg0'"),
            "{report}"
        );
    }

    /// A run that fails partway keeps `agent.json`, so the next run still
    /// removes the worker's own overlay network rather than the default.
    #[test]
    fn a_retry_after_a_failure_still_knows_the_custom_overlay() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("agent.json"),
            r#"{"overlay_network_name":"tnet1"}"#,
        )
        .expect("agent.json");
        std::fs::write(dir.path().join("node.key.pem"), "key").expect("key");

        let steps = leave_plan(dir.path(), None, false);
        let mut host = FakeHost {
            fail_network: true,
            ..FakeHost::default()
        };
        let mut out = Vec::new();
        let report = run_plan(&mut host, &steps, &mut out);

        assert_eq!(report.failed, 1);
        assert!(dir.path().join("agent.json").exists(), "kept for the retry");
        assert!(!dir.path().join("node.key.pem").exists());
        let printed = String::from_utf8(out).expect("utf-8");
        assert!(
            printed.contains("Could not remove Docker network 'tnet1'"),
            "{printed}"
        );
        assert!(printed.contains("agent.json: something above"), "{printed}");

        let retry = leave_plan(dir.path(), None, false);
        assert_eq!(retry[1], LeaveStep::DockerNetwork("tnet1".to_string()));
        let mut host = FakeHost::default();
        let report = run_plan(&mut host, &retry, &mut Vec::new());
        assert_eq!(report, LeaveReport::default());
        assert!(
            !dir.path().join("agent.json").exists(),
            "removed once all else is"
        );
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
