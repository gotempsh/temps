// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps agent leave`: undo what `temps join` and the agent set up on a
//! worker (F-node-7).
//!
//! `temps agent service uninstall` removes the systemd units only. A worker
//! that leaves for good also has its WireGuard mesh interface, the overlay's
//! Linux bridge and VXLAN device, the `temps_*` nftables tables, the overlay
//! Docker network, the mesh's iptables rules and firewalld zone, and the
//! agent's keys and config in its data directory. `leave` removes each of them
//! and says what it removed, what was not there, and what it could not remove.
//!
//! It never touches containers: workloads still running on the machine are
//! the operator's to stop. It removes only Docker networks Temps labelled as
//! its own, only nftables tables it knows by name, and only files the agent
//! writes in its data directory.
//!
//! A machine that also runs the control plane (`temps serve`) shares the
//! mesh interface and its keys, the mesh lockdown table, the overlay network
//! and the mesh's firewall rules with it. There `leave` removes only what is the
//! agent's alone and says what it left for the control plane. The control
//! plane's own tables (`*_cp`) are never touched.
//!
//! The agent is stopped and disabled first: if it cannot be, nothing else is
//! removed, so a running agent never loses its network. The agent's unit
//! files and then `agent.json` go last, and only once everything before them
//! was removed, so a run that stopped partway can be repeated and still
//! finds the data directory (in the unit) and the overlay name (in
//! `agent.json`) the worker used. Every retry it prints names that data
//! directory when it is not the default.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use clap::Args;

use super::process_lock::LockState;

/// The label Temps puts on the overlay Docker network it creates.
const OVERLAY_NETWORK_LABEL: &str = temps_network::docker::NETWORK_OWNER_LABEL;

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
    super::join_staged_token::STAGED_TOKEN_FILE,
    // Not the lock files (`agent.lock`, `join.lock`): one unlinked while
    // held would let another process lock a new file at the same path.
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
const SHARED_TABLES: &[&str] = &[MESH_LOCKDOWN_TABLE, "temps_metadata"];

/// The mesh lockdown: mesh peers reach only the ports Temps opens. It stays
/// as long as the mesh interface does.
const MESH_LOCKDOWN_TABLE: &str = "temps_mesh";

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
    /// The agent's systemd service: stopped and disabled, its unit files
    /// kept until
    /// [`LeaveStep::AgentUnit`].
    AgentService,
    /// The agent's unit files, removed once everything but `agent.json` is
    /// gone: the unit records the data directory a retry needs.
    AgentUnit,
    /// The worker's standby DNS resolver (`temps-dns-standby`), stopped
    /// once no agent runs: a root agent started by hand starts it without
    /// the agent's unit, and it would keep answering from the state this
    /// removes.
    StandbyResolver,
    /// A Docker network, removed only when Temps labelled it as its own.
    DockerNetwork(String),
    /// A network interface (`ip link delete`).
    Interface(String),
    /// An interface of the overlay Docker network `network` (its VXLAN
    /// device and the bridge it is pinned to): removed only once that
    /// network is gone, or the containers still attached to it would lose
    /// their network.
    OverlayInterface { name: String, network: String },
    /// An nftables table, as `family name`.
    NftTable { family: String, name: String },
    /// The agent's nftables tables, when `nft list tables` failed: which
    /// are there is not known, so this step fails with the reason and
    /// `agent.json` is kept for a retry.
    UnlistedNftTables(String),
    /// The iptables rules the mesh opened. No later start removes them: the
    /// mesh key, which says there may be some, goes too.
    MeshInputRules,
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
            Self::AgentUnit => write!(f, "the temps-agent systemd unit files"),
            Self::StandbyResolver => {
                write!(f, "the standby DNS resolver (temps-dns-standby)")
            }
            Self::DockerNetwork(name) => write!(f, "Docker network '{name}'"),
            Self::Interface(name) | Self::OverlayInterface { name, .. } => {
                write!(f, "network interface '{name}'")
            }
            Self::NftTable { family, name } => write!(f, "nftables table {family} {name}"),
            Self::UnlistedNftTables(_) => write!(f, "the agent's nftables tables"),
            Self::MeshInputRules => write!(f, "the WireGuard mesh's iptables rules"),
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
    /// Steps never tried because the agent or the standby resolver could
    /// not be stopped.
    pub not_attempted: usize,
}

/// The machine operations `leave` needs, so the plan and its reporting are
/// testable without a host to change.
pub trait LeaveHost {
    /// Stop and disable the agent's service, keeping its unit files.
    fn stop_service(&mut self) -> StepOutcome;
    /// The agent still running on this machine, described, if one is:
    /// checked after its service is removed, whatever that step reported.
    fn running_agent(&mut self) -> Option<String>;
    /// Hold the agent's lock until `leave` ends, once no agent runs, so
    /// none starts from the config it is removing. Why it could not, if
    /// it could not.
    fn claim_agent(&mut self) -> Result<(), String>;
    /// `nft list tables` output, `Ok(None)` without nftables, or why the
    /// listing failed.
    fn nft_tables(&mut self) -> Result<Option<String>, String>;
    fn remove(&mut self, step: &LeaveStep) -> StepOutcome;
}

/// The overlay network `agent.json` in `data_dir` records: `Ok(None)` when
/// there is no `agent.json`, or it names none (a worker from before the
/// name could be chosen, on the default). A config that cannot be read,
/// is not JSON, or names an invalid overlay is an error: the default would
/// be a guess, and `leave` could then clean the wrong overlay up and
/// remove the only record of the right one.
fn recorded_overlay(
    data_dir: &Path,
) -> Result<Option<temps_network::overlay_name::OverlayNames>, String> {
    let path = data_dir.join(AGENT_CONFIG);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    };
    let config: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} is not valid JSON: {error}", path.display()))?;
    match config.get("overlay_network_name") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(name)) => {
            temps_network::overlay_name::OverlayNames::new(name)
                .map(Some)
                .map_err(|error| {
                    format!(
                        "{} names overlay network '{name}', which is not valid: {error}",
                        path.display()
                    )
                })
        }
        Some(other) => Err(format!(
            "overlay_network_name in {} is not a name: {other}",
            path.display()
        )),
    }
}

/// The overlay name the worker used: what `agent.json` recorded, or the
/// default. `execute` refuses first when the record cannot be read
/// ([`recorded_overlay`]).
fn overlay_names(data_dir: &Path) -> temps_network::overlay_name::OverlayNames {
    recorded_overlay(data_dir)
        .ok()
        .flatten()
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
/// then the unit files, and `agent.json` last. With a control plane on this machine
/// (`control_plane_here`, or its table in `nft_listing`), what it shares is
/// left.
pub fn leave_plan(
    data_dir: &Path,
    nft_listing: Result<Option<&str>, &str>,
    control_plane_here: bool,
) -> Vec<LeaveStep> {
    let unlisted = nft_listing.err();
    let listing = nft_listing.ok().flatten().unwrap_or_default();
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
        shared(LeaveStep::DockerNetwork(overlay.docker_network.clone())),
        shared(LeaveStep::OverlayInterface {
            name: overlay.vxlan,
            network: overlay.docker_network.clone(),
        }),
        shared(LeaveStep::OverlayInterface {
            name: overlay.bridge,
            network: overlay.docker_network,
        }),
        shared(LeaveStep::Interface(
            temps_wireguard::mesh::MESH_INTERFACE.to_string(),
        )),
        LeaveStep::StandbyResolver,
    ];
    if let Some(reason) = unlisted {
        steps.push(LeaveStep::UnlistedNftTables(reason.to_string()));
    }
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
    steps.push(shared(LeaveStep::MeshInputRules));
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
    steps.push(LeaveStep::AgentUnit);
    steps.push(LeaveStep::Path(data_dir.join(AGENT_CONFIG)));
    steps
}

fn is_agent_config(step: &LeaveStep) -> bool {
    matches!(step, LeaveStep::Path(path) if path.file_name().is_some_and(|name| name == AGENT_CONFIG))
}

/// Run `steps` on `host`, saying what happened to each. If the agent cannot
/// be stopped, or is still running afterwards, or the standby resolver is
/// not confirmed stopped, nothing after that step is tried; an
/// overlay Docker network that could not be removed keeps its interfaces;
/// `agent.json` and the unit files are kept when anything before them
/// failed. `retry` is the command that runs `leave` again for this data
/// directory, quoted in what it prints.
pub fn run_plan(
    host: &mut dyn LeaveHost,
    steps: &[LeaveStep],
    retry: &str,
    out: &mut dyn std::io::Write,
) -> LeaveReport {
    let mut report = LeaveReport::default();
    let mut networks_left: Vec<&str> = Vec::new();
    // The mesh interface stays: so does the table keeping its peers off
    // this host's other ports.
    let mut mesh_left = false;
    for (index, step) in steps.iter().enumerate() {
        let outcome = match step {
            LeaveStep::AgentService => {
                let outcome = host.stop_service();
                let stopped = matches!(outcome, StepOutcome::Removed | StepOutcome::Absent);
                let running = stopped
                    .then(|| host.running_agent().or_else(|| host.claim_agent().err()))
                    .flatten();
                match running {
                    Some(running) => StepOutcome::Failed(format!(
                        "the agent may still be running ({running}); stop it (`sudo systemctl \
                         stop temps-agent`, or end that process) and run `{retry}` again"
                    )),
                    None => outcome,
                }
            }
            LeaveStep::Shared(_) => StepOutcome::Kept(USED_BY_CONTROL_PLANE.to_string()),
            LeaveStep::UnlistedNftTables(reason) => {
                StepOutcome::Failed(format!("`nft list tables` failed: {reason}"))
            }
            // The overlay's VXLAN device runs over the mesh: a network that
            // stays keeps it.
            LeaveStep::Interface(name)
                if name == temps_wireguard::mesh::MESH_INTERFACE && !networks_left.is_empty() =>
            {
                StepOutcome::Kept(format!(
                    "Docker network '{}' is still there and its VXLAN device runs over it; \
                     once that network is gone, remove it with `sudo ip link delete {name}`",
                    networks_left.join("', '")
                ))
            }
            LeaveStep::NftTable { family, name } if name == MESH_LOCKDOWN_TABLE && mesh_left => {
                StepOutcome::Kept(format!(
                    "it keeps mesh peers off this host's other ports (SSH included) while \
                     {MESH} stays; remove it with `sudo nft delete table {family} {name}` once \
                     {MESH} is gone",
                    MESH = temps_wireguard::mesh::MESH_INTERFACE
                ))
            }
            // What stays on the mesh keeps the traffic they let in.
            LeaveStep::MeshInputRules | LeaveStep::FirewalldZone(_) if mesh_left => {
                StepOutcome::Kept(format!(
                    "{MESH} is still there and overlay traffic comes in over it; once {MESH} is \
                     gone, run `{retry}` again",
                    MESH = temps_wireguard::mesh::MESH_INTERFACE
                ))
            }
            LeaveStep::OverlayInterface { network, .. }
                if networks_left.contains(&network.as_str()) =>
            {
                StepOutcome::Kept(format!(
                    "Docker network '{network}' is still there and uses it; its containers \
                     would lose their network"
                ))
            }
            config if is_agent_config(config) && report.failed > 0 => StepOutcome::Kept(format!(
                "something above was not removed, and it records this worker's overlay network \
                 name for the next `{retry}`"
            )),
            LeaveStep::AgentUnit if report.failed > 0 => StepOutcome::Kept(format!(
                "something above was not removed, and the unit records this worker's data \
                 directory for the next `{retry}` (the service stays stopped and disabled)"
            )),
            other => host.remove(other),
        };
        if matches!(step, LeaveStep::Interface(name) if name == temps_wireguard::mesh::MESH_INTERFACE)
            && !matches!(outcome, StepOutcome::Removed | StepOutcome::Absent)
        {
            mesh_left = true;
        }
        // A network that is still there (not removed, Temps' or not) keeps
        // the interfaces it is pinned to.
        if let LeaveStep::DockerNetwork(network) = step {
            if !matches!(outcome, StepOutcome::Removed | StepOutcome::Absent) {
                networks_left.push(network);
            }
        }
        let line = match &outcome {
            StepOutcome::Removed if *step == LeaveStep::AgentService => {
                format!("Stopped and disabled {step}.")
            }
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
        // Something that may still run keeps what it runs on: the agent its
        // network, the standby resolver its socket, lock and zone in `dns/`.
        let still_running = match step {
            LeaveStep::AgentService => Some("the agent may still be running"),
            LeaveStep::StandbyResolver => Some("the standby DNS resolver may still be running"),
            _ => None,
        };
        if let (Some(still_running), StepOutcome::Failed(_)) = (still_running, &outcome) {
            let rest = &steps[index + 1..];
            report.not_attempted = rest.len();
            let _ = writeln!(
                out,
                "Stopped: {still_running}, so nothing else was removed and it keeps what it \
                 uses. Left untouched:"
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
        let data_dir = leave_data_dir(
            self.data_dir.as_deref(),
            super::agent_service::installed_unit_data_dir(),
            super::agent::agent_data_dir,
        )
        .map_err(anyhow::Error::msg)?;
        let retry = retry_command(&data_dir, &super::agent::agent_data_dir());
        // A run that changes the machine takes the join lock before it
        // reads `agent.json`: no join for this data directory runs
        // meanwhile, so none saves another overlay name after the plan is
        // made or waits on a registration whose staged token this removes.
        // Held until `leave` ends. A dry run changes nothing and takes none.
        let (data_dir, data_dir_missing, _join_lock) = if self.dry_run {
            (data_dir, false, None)
        } else {
            super::agent_service::require_root()?;
            // Root removes what is in this directory: no other user may be
            // able to swap it, a directory on the way to it, or a link
            // leading to it. From here on `leave` works on the real
            // directory, every component of which only root controls.
            match prepare_data_dir(&data_dir, &SystemPaths)? {
                Err(why) => anyhow::bail!(
                    "Refusing to clean up {dir} as root: {why}, so another user could swap \
                     files under this root process. Nothing was changed. Make it root's alone \
                     (`sudo chown -R root:root {dir} && sudo chmod -R go-w {dir}`, with no \
                     directory on the way writable by others, and any symbolic link on the way \
                     root's), then run `{retry}` again.",
                    dir = data_dir.display()
                ),
                Ok(prepared) => {
                    if prepared.missing.is_none() && prepared.real != data_dir {
                        println!(
                            "{} leads to {}: cleaning that up.",
                            data_dir.display(),
                            prepared.real.display()
                        );
                    }
                    let created = prepared.missing.is_some();
                    let locked = lock_data_dir(prepared, &retry, |_| {})?;
                    match &locked.missing {
                        Some(missing) => println!(
                            "Data directory {} not found ({} does not exist): nothing in it to \
                             remove. Created {} empty, for root only, to hold the join lock \
                             while `leave` runs, so no `temps join` starts meanwhile.",
                            data_dir.display(),
                            missing.display(),
                            locked.real.display()
                        ),
                        None if created => println!(
                            "A `temps join` wrote to {} before `leave` took its lock: cleaning \
                             up what it wrote.",
                            locked.real.display()
                        ),
                        None => {}
                    }
                    (locked.real, locked.missing.is_some(), Some(locked.lock))
                }
            }
        };
        if let Err(reason) = recorded_overlay(&data_dir) {
            anyhow::bail!(
                "{reason}. It records this worker's overlay network, so nothing was changed: \
                 fix or restore it (or remove it if this worker used the default overlay \
                 network, temps0) and run `{retry}` again"
            );
        }
        let mut host = SystemHost::new(data_dir.clone());
        let listing = host.nft_tables();
        let control_plane = control_plane_on_this_machine();
        if let ControlPlane::Unknown(reason) = &control_plane {
            println!(
                "Could not tell whether a Temps control plane runs on this machine ({reason}), \
                 so what the two would share is left."
            );
        }
        let mut steps = leave_plan(
            &data_dir,
            listing
                .as_ref()
                .map(Option::as_deref)
                .map_err(String::as_str),
            control_plane != ControlPlane::Absent,
        );
        if data_dir_missing {
            steps = without_data_dir(steps);
        }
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
        let report = run_plan(&mut host, &steps, &retry, &mut std::io::stdout());
        if report.not_attempted > 0 {
            anyhow::bail!(
                "something still running could not be stopped (see above), so nothing after it \
                 was removed; fix the cause and run `{retry}` again"
            );
        }
        if report.failed > 0 {
            anyhow::bail!(
                "{} item(s) could not be removed; see above, fix the cause and run `{retry}` \
                 again",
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

/// [`leave_plan`] without the steps in the data directory: it does not
/// exist, so there is nothing in it to remove.
fn without_data_dir(steps: Vec<LeaveStep>) -> Vec<LeaveStep> {
    steps
        .into_iter()
        .filter(|step| {
            !matches!(step, LeaveStep::Path(_))
                && !matches!(step, LeaveStep::Shared(shared) if matches!(**shared, LeaveStep::Path(_)))
        })
        .collect()
}

/// One entry on the way to the data directory, as `lstat` sees it: never
/// following a link.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PathEntry {
    Missing,
    Link {
        target: PathBuf,
        owner: u32,
    },
    /// A directory, and why it is not root's alone if it is not.
    Directory {
        untrusted: Option<String>,
    },
    /// Anything else (a file, a socket).
    Other,
}

/// What [`trusted_data_dir`] asks of the filesystem, so the rule is
/// testable with root-owned paths a test cannot create.
trait PathFacts {
    /// `path` as `lstat` sees it.
    fn entry(&self, path: &Path) -> std::io::Result<PathEntry>;
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf>;
    /// Why `dir` (canonical) or a directory above it is not root's alone.
    fn not_root_controlled(&self, dir: &Path) -> anyhow::Result<Option<String>>;
    /// Create `dir` and what is missing above it, for root only.
    fn create_dir(&self, dir: &Path) -> std::io::Result<()>;
}

/// [`PathFacts`] on this machine.
struct SystemPaths;

impl PathFacts for SystemPaths {
    fn entry(&self, path: &Path) -> std::io::Result<PathEntry> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PathEntry::Missing)
            }
            Err(error) => return Err(error),
        };
        #[cfg(unix)]
        let (uid, gid, mode) = {
            use std::os::unix::fs::MetadataExt;
            (metadata.uid(), metadata.gid(), metadata.mode())
        };
        #[cfg(not(unix))]
        let (uid, gid, mode) = (0, 0, 0o755);
        let kind = metadata.file_type();
        Ok(if kind.is_symlink() {
            PathEntry::Link {
                target: std::fs::read_link(path)?,
                owner: uid,
            }
        } else if kind.is_dir() {
            PathEntry::Directory {
                untrusted: super::agent_service::entry_not_root_controlled(path, uid, gid, mode),
            }
        } else {
            PathEntry::Other
        })
    }

    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }

    fn not_root_controlled(&self, dir: &Path) -> anyhow::Result<Option<String>> {
        super::agent_service::not_root_controlled(dir)
    }

    fn create_dir(&self, dir: &Path) -> std::io::Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)
    }
}

/// How many symbolic links [`trusted_data_dir`] follows in all before it
/// gives up, as the kernel does (`ELOOP`).
const MAX_LINKS: usize = 40;

/// What [`trusted_data_dir`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DataDir {
    /// The real directory, every component of which only root controls.
    Real(PathBuf),
    /// The data directory does not exist: `missing`, on the way to it (a
    /// link's target included), is not there, so there is nothing to
    /// clean. `real` is where it would be: `missing` and the plain names
    /// left after it, every directory above `missing` root's alone.
    Missing { missing: PathBuf, real: PathBuf },
}

/// The data directory `leave` works on, once [`prepare_data_dir`] checked
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Prepared {
    /// The real directory, every component of which only root controls.
    real: PathBuf,
    /// The first path on the way that did not exist, when `real` had to be
    /// created to hold the join lock (there is nothing in it to remove).
    missing: Option<PathBuf>,
}

/// The data directory `leave` works on, its join lock held.
struct LockedDataDir {
    real: PathBuf,
    /// Set while the directory `leave` created still holds nothing but lock
    /// files: there is nothing in it to remove.
    missing: Option<PathBuf>,
    lock: std::fs::File,
}

/// Take the join lock in `prepared`'s directory, then decide under it
/// whether there is anything to clean up there. A directory `leave` just
/// created counts as missing only while it holds nothing but lock files: a
/// `temps join` that wrote to it before the lock was taken (`before_lock`
/// stands for that gap in tests) left something to remove.
fn lock_data_dir(
    prepared: Prepared,
    retry: &str,
    before_lock: impl FnOnce(&Path),
) -> anyhow::Result<LockedDataDir> {
    before_lock(&prepared.real);
    let lock = hold_join_lock(&prepared.real, retry)?;
    let missing = match prepared.missing {
        Some(missing) if holds_only_locks(&prepared.real)? => Some(missing),
        _ => None,
    };
    Ok(LockedDataDir {
        real: prepared.real,
        missing,
        lock,
    })
}

/// Whether `dir` holds nothing but the agent's and join's lock files.
fn holds_only_locks(dir: &Path) -> anyhow::Result<bool> {
    let entries = std::fs::read_dir(dir)
        .map_err(|error| anyhow::anyhow!("could not list {}: {error}", dir.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| anyhow::anyhow!("could not list {}: {error}", dir.display()))?;
        let name = entry.file_name();
        if name != super::process_lock::JOIN_LOCK_FILE
            && name != super::process_lock::AGENT_LOCK_FILE
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// [`trusted_data_dir`], and a data directory that does not exist created
/// empty, for root only, under its checked parent and checked again: the
/// join lock in it keeps a `temps join` from starting while `leave` removes
/// the service and network a join would set up.
fn prepare_data_dir(
    data_dir: &Path,
    facts: &dyn PathFacts,
) -> anyhow::Result<Result<Prepared, String>> {
    let (missing, real) = match trusted_data_dir(data_dir, facts)? {
        Err(why) => return Ok(Err(why)),
        Ok(DataDir::Real(real)) => {
            return Ok(Ok(Prepared {
                real,
                missing: None,
            }))
        }
        Ok(DataDir::Missing { missing, real }) => (missing, real),
    };
    facts
        .create_dir(&real)
        .map_err(|error| anyhow::anyhow!("could not create {}: {error}", real.display()))?;
    match trusted_data_dir(&real, facts)? {
        Ok(DataDir::Real(checked)) if checked == real => Ok(Ok(Prepared {
            real,
            missing: Some(missing),
        })),
        Ok(_) => Ok(Err(format!(
            "{} is not where it was created",
            real.display()
        ))),
        Err(why) => Ok(Err(why)),
    }
}

/// `path`'s components, each as its own path: a trailing separator or a
/// `.` leaves none.
fn components_of(path: &Path) -> std::collections::VecDeque<PathBuf> {
    path.components()
        .map(|component| PathBuf::from(component.as_os_str()))
        .collect()
}

/// The real directory root may clean up for `data_dir`, or why it may not.
///
/// The path is walked once, component by component (`Path::components`, so
/// a trailing separator or `.` never hides a link), never following a link
/// without checking it: every directory reached must be root's alone, and
/// every symbolic link root's, in a directory already checked; its target
/// is walked the same way, for at most [`MAX_LINKS`] links in all. A `..`,
/// in the path or a link's target, is refused: it would make what was
/// checked differ from where the path leads. A data directory moved onto a
/// bigger volume through root's link is fine. Something missing on the way
/// means there is no data directory to clean. The walk's end is then
/// canonicalized and checked again with every directory above it, and only
/// that path is used.
fn trusted_data_dir(
    data_dir: &Path,
    facts: &dyn PathFacts,
) -> anyhow::Result<Result<DataDir, String>> {
    let absolute = std::path::absolute(data_dir)
        .map_err(|error| anyhow::anyhow!("could not resolve {}: {error}", data_dir.display()))?;
    if absolute
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        return Ok(Err(format!(
            "{} goes back up with `..`; give the data directory without it",
            absolute.display()
        )));
    }
    // What is left to walk, one component per entry.
    let mut pending: std::collections::VecDeque<PathBuf> = components_of(&absolute);
    let mut walked = PathBuf::new();
    let mut links = 0;
    let check = |path: &Path| -> anyhow::Result<PathEntry> {
        facts
            .entry(path)
            .map_err(|error| anyhow::anyhow!("could not check {}: {error}", path.display()))
    };
    while let Some(item) = pending.pop_front() {
        let Some(component) = item.components().next() else {
            continue;
        };
        let next = match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                walked = item.clone();
                walked.clone()
            }
            std::path::Component::CurDir => continue,
            std::path::Component::ParentDir => {
                return Ok(Err(format!(
                    "the path to it goes back up with `..` after {}; give the data directory \
                     without `..`, and make every link on the way point straight at its target",
                    walked.display()
                )))
            }
            std::path::Component::Normal(name) => walked.join(name),
        };
        match check(&next)? {
            PathEntry::Missing => {
                // Only plain names may follow: a `..` from a link's target
                // would lead elsewhere once `next` exists.
                let mut real = next.clone();
                for item in pending {
                    match item.components().next() {
                        Some(std::path::Component::Normal(name)) => real.push(name),
                        Some(std::path::Component::CurDir) | None => {}
                        Some(_) => {
                            return Ok(Err(format!(
                                "a symbolic link on the way leads past the missing {} with \
                                 `..`; make it point straight at its target",
                                next.display()
                            )))
                        }
                    }
                }
                return Ok(Ok(DataDir::Missing {
                    missing: next,
                    real,
                }));
            }
            PathEntry::Other if pending.is_empty() => {
                return Ok(Err(format!("{} is not a directory", next.display())))
            }
            PathEntry::Other => {
                return Ok(Err(format!(
                    "{} is on the way to it and is not a directory",
                    next.display()
                )))
            }
            PathEntry::Directory {
                untrusted: Some(why),
            } => return Ok(Err(why)),
            PathEntry::Directory { untrusted: None } => walked = next,
            PathEntry::Link { target, owner } => {
                links += 1;
                if links > MAX_LINKS {
                    return Ok(Err(format!(
                        "the path to it goes through more than {MAX_LINKS} symbolic links"
                    )));
                }
                if owner != 0 {
                    return Ok(Err(format!(
                        "{} is a symbolic link owned by uid {owner}, not root",
                        next.display()
                    )));
                }
                // Its directory, `walked`, was checked when reached. The
                // walk goes on from the target (from `/` when absolute).
                for component in components_of(&target).into_iter().rev() {
                    pending.push_front(component);
                }
            }
        }
    }
    let canonical = facts
        .canonicalize(&walked)
        .map_err(|error| anyhow::anyhow!("could not resolve {}: {error}", walked.display()))?;
    if canonical != walked {
        return Ok(Err(format!(
            "{} changed while it was checked (it now leads to {})",
            walked.display(),
            canonical.display()
        )));
    }
    if let Some(why) = facts.not_root_controlled(&canonical)? {
        return Ok(Err(why));
    }
    Ok(Ok(DataDir::Real(canonical)))
}

/// Take `temps join`'s lock for `data_dir`, refusing while a join holds it.
fn hold_join_lock(data_dir: &Path, retry: &str) -> anyhow::Result<std::fs::File> {
    let join_lock = data_dir.join(super::process_lock::JOIN_LOCK_FILE);
    super::process_lock::hold(&join_lock)
        .map_err(|error| {
            anyhow::anyhow!(
                "could not take {} ({error}); nothing was changed",
                join_lock.display()
            )
        })?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "a `temps join` for {} is running (it holds {}); nothing was changed. Let it \
                 finish, then run `{retry}` again",
                data_dir.display(),
                join_lock.display()
            )
        })
}

/// The data directory `leave` cleans: the one the installed agent unit
/// runs with (`TEMPS_DATA_DIR` in it), so a bare `sudo temps agent leave`
/// finds the worker's real `agent.json`. An explicit `--data-dir` that
/// differs from the unit's stops it before anything changes.
fn leave_data_dir(
    explicit: Option<&Path>,
    unit: Option<PathBuf>,
    default: impl FnOnce() -> PathBuf,
) -> Result<PathBuf, String> {
    match (explicit, unit) {
        (Some(explicit), Some(unit)) if explicit != unit => Err(format!(
            "--data-dir {} is not the data directory the installed temps-agent service runs \
             with ({}); nothing was changed. Run `sudo temps agent leave --data-dir {}`, or \
             without --data-dir",
            explicit.display(),
            unit.display(),
            unit.display()
        )),
        (Some(explicit), _) => Ok(explicit.to_path_buf()),
        (None, Some(unit)) => Ok(unit),
        (None, None) => Ok(default()),
    }
}

/// The command that runs `leave` again for `data_dir`: with `--data-dir`
/// whenever it is not `default`, the directory a bare run would use.
fn retry_command(data_dir: &Path, default: &Path) -> String {
    if data_dir == default {
        "sudo temps agent leave".to_string()
    } else {
        format!(
            "sudo temps agent leave --data-dir {}",
            super::agent_service::shell_quoted(data_dir)
        )
    }
}

/// Whether a Temps control plane runs on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ControlPlane {
    Absent,
    Present,
    /// It could not be told, for the reason given: `leave` then keeps what
    /// the two share.
    Unknown(String),
}

/// A control plane here is its systemd unit, or a running `temps serve`
/// (one started by hand brings up the mesh without a unit, and without the
/// redirect table while cluster DNS is off).
fn control_plane_on_this_machine() -> ControlPlane {
    if control_plane_unit_installed() {
        return ControlPlane::Present;
    }
    match temps_processes() {
        Ok(processes)
            if processes
                .iter()
                .any(|p| is_serve_command(&p.args, p.same_binary)) =>
        {
            ControlPlane::Present
        }
        Ok(_) => ControlPlane::Absent,
        Err(reason) => ControlPlane::Unknown(reason),
    }
}

/// A process on this machine, as `leave` sees it.
struct HostProcess {
    pid: String,
    args: Vec<String>,
    /// Its executable is the binary running `leave`, whatever it is called.
    same_binary: bool,
}

/// The processes on this machine other than this one, from `/proc`.
fn temps_processes() -> Result<Vec<HostProcess>, String> {
    let own = std::process::id().to_string();
    let own_exe = std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::canonicalize(path).ok());
    let entries =
        std::fs::read_dir("/proc").map_err(|error| format!("could not list /proc: {error}"))?;
    Ok(entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().into_string().ok()?;
            if pid == own || !pid.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
            let args: Vec<String> = cmdline
                .split(|byte| *byte == 0)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect();
            let same_binary = own_exe.as_ref().is_some_and(|own_exe| {
                std::fs::read_link(entry.path().join("exe")).is_ok_and(|exe| {
                    let exe = exe.to_string_lossy();
                    Path::new(exe.trim_end_matches(" (deleted)")) == own_exe.as_path()
                })
            });
            Some(HostProcess {
                pid,
                args,
                same_binary,
            })
        })
        .collect())
}

/// [`LeaveHost`] on this machine, through `systemctl`, `docker`, `ip`,
/// `nft` and `firewall-cmd`.
struct SystemHost {
    /// The agent data directory, holding the running agent's lock.
    data_dir: PathBuf,
    /// The agent's lock, held from the moment no agent runs until `leave`
    /// ends ([`LeaveHost::claim_agent`]).
    agent_lock: Option<std::fs::File>,
}

impl SystemHost {
    fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            agent_lock: None,
        }
    }
}

/// How long `leave` waits for `program --version`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long it waits for a lookup or a small change (`docker network
/// inspect`, `ip`, `nft`, `systemctl is-active`).
const QUICK_TIMEOUT: Duration = Duration::from_secs(30);
/// How long it waits for a change that may take a while (`docker network
/// rm`, `firewall-cmd --reload`).
const SLOW_TIMEOUT: Duration = Duration::from_secs(60);

/// Run `program args` within `timeout`; `Ok(stdout)` on success, the error
/// output otherwise. A command still running at the deadline is killed and
/// reported by name, so `leave` never waits on a stuck daemon.
fn run(program: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut command = Command::new(program);
    command.args(args);
    bounded_output(command, &format!("{program} {}", args.join(" ")), timeout)
}

/// [`run`] for an already built `command`, shown as `rendered`.
fn bounded_output(command: Command, rendered: &str, timeout: Duration) -> Result<String, String> {
    match temps_wireguard::vm::output_within(command, None, timeout) {
        Ok(Some(output)) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(Some(output)) => Err(String::from_utf8_lossy(&output.stderr).trim().to_string()),
        Ok(None) => Err(format!(
            "`{}` did not finish within {}s and was stopped",
            rendered.trim(),
            timeout.as_secs()
        )),
        Err(error) => Err(format!("could not run `{}`: {error}", rendered.trim())),
    }
}

/// Whether the control plane's systemd unit (`temps.service`) is installed
/// on this machine.
fn control_plane_unit_installed() -> bool {
    run("systemctl", &["cat", "temps.service"], QUICK_TIMEOUT).is_ok()
}

/// Whether `program` is installed: `Ok(false)` only when there is no such
/// executable. A probe that timed out or failed is an error, never "not
/// installed": `leave` would otherwise report success with that tool's
/// state still on the machine.
fn installed(program: &str) -> Result<bool, String> {
    let mut command = Command::new(program);
    command.arg("--version");
    probe_outcome(
        program,
        temps_wireguard::vm::output_within(command, None, PROBE_TIMEOUT),
    )
}

/// [`installed`] from what running `program --version` returned.
fn probe_outcome(
    program: &str,
    probed: std::io::Result<Option<std::process::Output>>,
) -> Result<bool, String> {
    match probed {
        Ok(Some(output)) if output.status.success() => Ok(true),
        Ok(Some(output)) => Err(format!(
            "`{program} --version` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Ok(None) => Err(format!(
            "`{program} --version` did not finish within {}s and was stopped",
            PROBE_TIMEOUT.as_secs()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("could not run `{program} --version`: {error}")),
    }
}

/// Where the Docker engine on this machine listens. `leave` asks it, not
/// whatever `DOCKER_HOST` or a Docker context points at: only the local
/// engine's "no such network" means the local interfaces carry nothing.
const LOCAL_DOCKER_HOST: &str = "unix:///var/run/docker.sock";

/// `docker args`, addressed to the local engine ([`LOCAL_DOCKER_HOST`]).
fn local_docker(args: &[&str]) -> Command {
    let mut command = Command::new("docker");
    command
        .args(args)
        .env("DOCKER_HOST", LOCAL_DOCKER_HOST)
        .env_remove("DOCKER_CONTEXT");
    command
}

/// [`run`] for `docker args` on the local engine.
fn run_docker(args: &[&str], timeout: Duration) -> Result<String, String> {
    bounded_output(
        local_docker(args),
        &format!("docker {}", args.join(" ")),
        timeout,
    )
}

/// What `docker network inspect` said about the overlay network.
#[derive(Debug, PartialEq, Eq)]
enum NetworkLookup {
    /// Docker confirmed there is no such network.
    Absent,
    /// It exists without the Temps label.
    NotOurs,
    /// It exists and Temps created it.
    Ours,
    /// Docker could not answer (daemon down or unreachable, a timeout): the
    /// network may still be there, with containers on its bridge.
    Unknown(String),
}

/// [`NetworkLookup`] from `inspected`, the result of `docker network inspect
/// -f '{{json .Labels}}' <name>`. Only Docker's own "no such network" answer
/// makes it absent.
fn network_lookup(inspected: Result<String, String>) -> NetworkLookup {
    match inspected {
        Ok(labels) => {
            match serde_json::from_str::<Option<std::collections::BTreeMap<String, String>>>(
                labels.trim(),
            ) {
                // Only the producer's exact label value, decoded as stored,
                // is Temps' own: a same-named network labelled otherwise
                // stays, and so do its interfaces.
                Ok(labels) => match labels
                    .as_ref()
                    .and_then(|labels| labels.get(OVERLAY_NETWORK_LABEL))
                {
                    Some(owner) if temps_network::docker::owns_overlay_label(owner) => {
                        NetworkLookup::Ours
                    }
                    _ => NetworkLookup::NotOurs,
                },
                Err(error) => NetworkLookup::Unknown(format!(
                    "unexpected labels from `docker network inspect`: {error}"
                )),
            }
        }
        Err(reason) => {
            let lower = reason.to_ascii_lowercase();
            if lower.contains("no such network")
                || (lower.contains("network") && lower.contains("not found"))
            {
                NetworkLookup::Absent
            } else {
                NetworkLookup::Unknown(reason)
            }
        }
    }
}

/// What `nft delete table` did. A table already gone is absent, not a
/// failure: the plan lists tables before the agent is stopped, and stopping
/// it removes its redirect table. Only nft's own "No such file or
/// directory" (ENOENT) counts; every other error stays a failure.
fn nft_delete_outcome(deleted: Result<String, String>) -> StepOutcome {
    match deleted {
        Ok(_) => StepOutcome::Removed,
        Err(reason) if reason.contains("No such file or directory") => StepOutcome::Absent,
        Err(reason) => StepOutcome::Failed(reason),
    }
}

/// Whether `ip link show` failed because the interface does not exist.
fn interface_missing(reason: &str) -> bool {
    reason.contains("does not exist") || reason.contains("Cannot find device")
}

impl LeaveHost for SystemHost {
    fn stop_service(&mut self) -> StepOutcome {
        match super::agent_service::stop_for_leave() {
            Ok(true) => StepOutcome::Removed,
            Ok(false) => StepOutcome::Absent,
            Err(error) => StepOutcome::Failed(error.to_string()),
        }
    }

    fn running_agent(&mut self) -> Option<String> {
        if run(
            "systemctl",
            &["is-active", "--quiet", super::agent_service::SERVICE_NAME],
            QUICK_TIMEOUT,
        )
        .is_ok()
        {
            return Some(format!(
                "{} is still active",
                super::agent_service::SERVICE_NAME
            ));
        }
        // The lock a running agent holds in its data directory: the agent
        // whatever its binary is called or however it was started.
        let lock = self.data_dir.join(super::process_lock::AGENT_LOCK_FILE);
        match super::process_lock::probe(&lock) {
            LockState::Held { pid } => {
                return Some(match pid {
                    Some(pid) => format!("process {pid} holds {}", lock.display()),
                    None => format!("a process holds {}", lock.display()),
                })
            }
            LockState::Unknown(reason) => return Some(reason),
            LockState::Free | LockState::Missing => {}
        }
        // An agent from before the lock, or one started with another data
        // directory: the process list. If it cannot be read, assume one runs.
        match temps_processes() {
            Ok(processes) => processes.iter().find_map(|process| {
                is_agent_command(&process.args, process.same_binary)
                    .then(|| describe_process(&process.pid, &process.args))
            }),
            Err(reason) => Some(reason),
        }
    }

    fn claim_agent(&mut self) -> Result<(), String> {
        // Nothing to start an agent from, and no directory to create.
        if !self.data_dir.is_dir() {
            return Ok(());
        }
        let lock = self.data_dir.join(super::process_lock::AGENT_LOCK_FILE);
        match super::process_lock::hold(&lock) {
            Ok(Some(held)) => {
                self.agent_lock = Some(held);
                Ok(())
            }
            Ok(None) => Err(format!("a process took {} meanwhile", lock.display())),
            Err(error) => Err(format!(
                "could not take {} to keep an agent from starting: {error}",
                lock.display()
            )),
        }
    }

    fn nft_tables(&mut self) -> Result<Option<String>, String> {
        if !installed("nft")? {
            return Ok(None);
        }
        run("nft", &["list", "tables"], QUICK_TIMEOUT).map(Some)
    }

    fn remove(&mut self, step: &LeaveStep) -> StepOutcome {
        match step {
            LeaveStep::AgentService => self.stop_service(),
            LeaveStep::AgentUnit => match super::agent_service::remove_units_for_leave() {
                Ok(true) => StepOutcome::Removed,
                Ok(false) => StepOutcome::Absent,
                Err(error) => StepOutcome::Failed(error.to_string()),
            },
            LeaveStep::StandbyResolver => match super::agent_service::stop_standby_for_leave() {
                Ok(true) => StepOutcome::Removed,
                Ok(false) => StepOutcome::Absent,
                Err(error) => StepOutcome::Failed(error.to_string()),
            },
            LeaveStep::DockerNetwork(name) => {
                match installed("docker") {
                    Ok(true) => {}
                    Ok(false) => return StepOutcome::Absent,
                    Err(reason) => {
                        return StepOutcome::Failed(format!(
                            "could not tell whether Docker is installed: {reason}"
                        ))
                    }
                }
                let inspected = run_docker(
                    &["network", "inspect", "-f", "{{json .Labels}}", name],
                    QUICK_TIMEOUT,
                );
                match network_lookup(inspected) {
                    NetworkLookup::Absent => StepOutcome::Absent,
                    NetworkLookup::NotOurs => StepOutcome::NotOurs,
                    NetworkLookup::Unknown(reason) => StepOutcome::Failed(format!(
                        "could not check whether it is still there: {reason} (start Docker, or \
                         check that it answers)"
                    )),
                    NetworkLookup::Ours => {
                        match run_docker(&["network", "rm", name], SLOW_TIMEOUT) {
                            Ok(_) => StepOutcome::Removed,
                            Err(reason) => StepOutcome::Failed(format!(
                                "{reason} (stop the containers still attached to it first)"
                            )),
                        }
                    }
                }
            }
            LeaveStep::Interface(name) | LeaveStep::OverlayInterface { name, .. } => {
                match run("ip", &["link", "show", name], QUICK_TIMEOUT) {
                    Ok(_) => {}
                    Err(reason) if interface_missing(&reason) => return StepOutcome::Absent,
                    Err(reason) => {
                        return StepOutcome::Failed(format!(
                            "could not check whether it is still there: {reason}"
                        ))
                    }
                }
                match run("ip", &["link", "delete", name], QUICK_TIMEOUT) {
                    Ok(_) => StepOutcome::Removed,
                    Err(reason) => StepOutcome::Failed(reason),
                }
            }
            LeaveStep::NftTable { family, name } => nft_delete_outcome(run(
                "nft",
                &["delete", "table", family, name],
                QUICK_TIMEOUT,
            )),
            LeaveStep::MeshInputRules => {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        return StepOutcome::Failed(format!("could not start a runtime: {error}"))
                    }
                };
                let report =
                    runtime.block_on(temps_network::mesh_host_access::remove_input_rules());
                match report.failure() {
                    Some(reason) => StepOutcome::Failed(reason),
                    None if report.changed.is_empty() => StepOutcome::Absent,
                    None => StepOutcome::Removed,
                }
            }
            LeaveStep::FirewalldZone(zone) => {
                match installed("firewall-cmd") {
                    Ok(true) => {}
                    Ok(false) => return StepOutcome::Absent,
                    Err(reason) => {
                        return StepOutcome::Failed(format!(
                            "could not tell whether firewalld is installed: {reason}"
                        ))
                    }
                }
                let zones = match run(
                    "firewall-cmd",
                    &["--permanent", "--get-zones"],
                    QUICK_TIMEOUT,
                ) {
                    Ok(zones) => zones,
                    Err(reason) => {
                        return StepOutcome::Failed(format!(
                            "could not list the firewalld zones: {reason}"
                        ))
                    }
                };
                if !zones.split_whitespace().any(|z| z == zone) {
                    return StepOutcome::Absent;
                }
                let deleted = format!("--delete-zone={zone}");
                match run("firewall-cmd", &["--permanent", &deleted], QUICK_TIMEOUT)
                    .and_then(|_| run("firewall-cmd", &["--reload"], SLOW_TIMEOUT))
                {
                    Ok(_) => StepOutcome::Removed,
                    Err(reason) => StepOutcome::Failed(reason),
                }
            }
            LeaveStep::Path(path) => remove_path(path),
            LeaveStep::Shared(_) => StepOutcome::Kept(USED_BY_CONTROL_PLANE.to_string()),
            LeaveStep::UnlistedNftTables(reason) => {
                StepOutcome::Failed(format!("`nft list tables` failed: {reason}"))
            }
        }
    }
}

/// `temps agent` subcommands that are not the agent itself.
const AGENT_SUBCOMMANDS: [&str; 7] = [
    "service",
    "ingress",
    "labels",
    "leave",
    "edge",
    "dns-standby",
    "help",
];

/// `process <pid> (<executable name>)`: never its arguments, which may hold
/// a `--token` or other secret.
fn describe_process(pid: &str, args: &[String]) -> String {
    let name = args
        .first()
        .and_then(|program| Path::new(program).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown executable".to_string());
    format!("process {pid} ({name})")
}

/// Whether `args`, a process's command line, runs a Temps binary: one whose
/// name starts with `temps`, or the very binary running `leave`
/// (`same_binary`) under any name.
fn is_temps_program(args: &[String], same_binary: bool) -> Option<&[String]> {
    let (program, rest) = args.split_first()?;
    let named_temps = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("temps"));
    (same_binary || named_temps).then_some(rest)
}

/// Whether `args` runs `temps serve`. A false match only keeps what a
/// control plane would share.
fn is_serve_command(args: &[String], same_binary: bool) -> bool {
    is_temps_program(args, same_binary).is_some_and(|rest| rest.iter().any(|arg| arg == "serve"))
}

/// Whether `args`, a process's command line, runs the node agent: a Temps
/// binary ([`is_temps_program`]) with `agent` and none of the agent's other
/// subcommands, as its systemd unit and a foreground run both start it.
fn is_agent_command(args: &[String], same_binary: bool) -> bool {
    let Some(rest) = is_temps_program(args, same_binary) else {
        return false;
    };
    let Some(position) = rest.iter().position(|arg| arg == "agent") else {
        return false;
    };
    !rest[position + 1..]
        .iter()
        .any(|arg| AGENT_SUBCOMMANDS.contains(&arg.as_str()))
}

/// Remove `path` without following a link: a link is removed as a link,
/// and a directory's contents are removed without following the links in
/// it (`remove_dir_all`).
fn remove_path(path: &Path) -> StepOutcome {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Ok(()) => StepOutcome::Removed,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => StepOutcome::Absent,
        Err(error) => StepOutcome::Failed(error.to_string()),
    }
}

#[cfg(test)]
mod tests;
