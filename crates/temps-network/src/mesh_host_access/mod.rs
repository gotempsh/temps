// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Host-firewall access for the WireGuard mesh.
//!
//! The mesh lockdown (`table inet temps_mesh`, see
//! [`crate::mesh::render_lockdown`]) accepts on [`MESH_INTERFACE`] exactly
//! the traffic a member needs and drops the rest. Its accept is not final,
//! though: every nftables base chain on the `input` hook sees the packet, and
//! a drop in any of them wins. A host firewall that drops inbound traffic by
//! default therefore still drops what the lockdown let through:
//!
//! * ufw (`INPUT` policy DROP on stock Debian and Ubuntu images) runs in the
//!   `ip filter` table through `iptables-nft`;
//! * firewalld (on by default on Rocky and other RHEL rebuilds) keeps its
//!   own `inet firewalld` table and rejects whatever the zone of the arriving
//!   interface does not allow.
//!
//! What arrives over the mesh addressed to the host itself (so through
//! `INPUT`) is exactly what the lockdown accepts, derived here as
//! [`MeshPath`]s by [`inbound_paths`]:
//!
//! * **VXLAN** (UDP, the configured port, [`crate::DEFAULT_VXLAN_PORT`] by
//!   default), on every member, from the mesh pool: the overlay runs over the
//!   mesh, so without it container-to-container traffic between nodes is
//!   lost.
//! * **The node API** (TCP, `network_config.node_api_port`), on the control
//!   plane, from the mesh pool: workers register, heartbeat and fetch their
//!   network over it (ADR 048 D3).
//! * **The agent API** (TCP, the agent's port, 3100 by default), on a worker
//!   that serves it on its mesh address, from the control plane's mesh
//!   address only: how the control plane manages the worker.
//!
//! Connections to published container ports (the control plane's proxy and
//! health checks, a highly available Postgres cluster's members calling its
//! monitor on the control plane's mesh address) are DNAT'd by Docker and take
//! the `FORWARD` path, which Docker opens itself ahead of ufw's chains and,
//! under firewalld, through its own `docker` zone and policy. Those are left
//! to Docker. Replies to connections the host opened match the firewall's
//! own established-state rule. Echo requests (the doctor's MTU and overlay
//! probes) are accepted by both firewalls' stock rules.
//!
//! [`MeshAccessGuard`] keeps the paths open, scoped to traffic arriving on
//! [`MESH_INTERFACE`], from the path's source, addressed to this host's mesh
//! address:
//!
//! * as `INPUT` rules tagged [`MESH_ACCESS_MARKER`] on every iptables backend
//!   that filters (see [`iptables`]), next to the resolver's rules
//!   ([`crate::resolver_access`]), so ufw hosts work;
//! * as the firewalld zone [`FIREWALLD_ZONE`] bound to [`MESH_INTERFACE`],
//!   holding one rich rule per path (see [`firewalld`]), when firewalld runs.
//!
//! When the mesh is turned off both are removed ([`remove`]), also by a start
//! after that. A node that was never on the mesh has nothing to remove, and
//! its firewall is not read. Every shell-out goes through [`FirewallHost`], so
//! the reconcile is tested without a kernel.

// The planning logic is exercised by tests everywhere but only applied on Linux.
#![cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "the firewall shell-outs are Linux-only; the planning logic is still compiled and \
                  tested on every platform"
    )
)]

pub mod firewalld;
pub mod iptables;
#[cfg(target_os = "linux")]
mod system;

use std::net::Ipv4Addr;
use std::path::Path;
use std::time::{Duration, Instant};

use ipnet::Ipv4Net;
use tracing::{info, warn};

use crate::error::NetworkError;
use crate::mesh::{MeshLockdown, MESH_INTERFACE};

/// The exact `--comment` on the iptables rules this module writes.
pub const MESH_ACCESS_MARKER: &str = "temps-mesh-access-v1";

/// Prefix shared by every version of [`MESH_ACCESS_MARKER`]: a rule carrying
/// it with another version is from an older (or newer) rule set and is
/// replaced.
pub const MESH_ACCESS_PREFIX: &str = "temps-mesh-access-";

/// The firewalld zone this module owns and binds [`MESH_INTERFACE`] to.
pub const FIREWALLD_ZONE: &str = "temps-mesh";

/// How long a reconcile result is trusted before the firewall is read again.
/// Bounds how long a firewall reload can leave the mesh paths closed.
pub const MESH_ACCESS_RECHECK: Duration = Duration::from_secs(30);

/// Every iptables binary that may hold a filtering `INPUT` chain: the
/// alternatives' choice, and both backends explicitly (the same list as the
/// overlay's `DOCKER-USER` handling uses).
pub(crate) const IPTABLES_BACKENDS: [&str; 3] = ["iptables", "iptables-nft", "iptables-legacy"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    Udp,
    Tcp,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Udp => "udp",
            Self::Tcp => "tcp",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "udp" => Some(Self::Udp),
            "tcp" => Some(Self::Tcp),
            _ => None,
        }
    }
}

/// Why a path must cross the mesh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeshPathKind {
    /// The overlay's VXLAN, between every pair of members.
    Vxlan,
    /// Workers calling the control plane's node API.
    NodeApi,
    /// The control plane calling a worker's agent API.
    AgentApi,
}

impl MeshPathKind {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Vxlan => "the overlay's VXLAN (container traffic between nodes)",
            Self::NodeApi => "the control plane's node API",
            Self::AgentApi => "the agent API (the control plane managing this node)",
        }
    }
}

/// One kind of traffic that must reach a host over the mesh: `protocol` to
/// `port` of `destination`, from `source`, arriving on [`MESH_INTERFACE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MeshPath {
    pub kind: MeshPathKind,
    pub protocol: Protocol,
    pub port: u16,
    pub source: Ipv4Net,
    pub destination: Ipv4Addr,
}

impl MeshPath {
    /// What to run by hand on the host at [`Self::destination`] to open this
    /// path, for each firewall Temps meets: ufw, firewalld, and a plain
    /// nftables ruleset. Shown verbatim by the doctor.
    pub fn manual_commands(&self) -> String {
        let protocol = self.protocol.as_str();
        let port = self.port;
        let source = self.source;
        let destination = self.destination;
        format!(
            "with ufw: `sudo ufw allow in on {MESH_INTERFACE} from {source} to {destination} \
             port {port} proto {protocol}`; with firewalld: `sudo firewall-cmd --permanent \
             --zone=\"$(firewall-cmd --get-zone-of-interface={MESH_INTERFACE})\" \
             --add-rich-rule='{rule}' && sudo firewall-cmd --reload`; with an nftables \
             ruleset: `sudo nft insert rule inet filter input iifname \"{MESH_INTERFACE}\" ip \
             saddr {source} ip daddr {destination} {protocol} dport {port} accept`",
            rule = firewalld::render_rich_rule(self),
        )
    }

    /// One line for logs and doctor output: `UDP 4789 from 10.201.0.0/16`.
    pub fn summary(&self) -> String {
        format!(
            "{} {} on {MESH_INTERFACE} from {} to {}",
            self.protocol.as_str().to_ascii_uppercase(),
            self.port,
            self.source,
            self.destination
        )
    }
}

/// The paths that must reach the host at `address` over the mesh, from the
/// lockdown it runs under: the lockdown's `input` accepts, one for one.
pub fn inbound_paths(address: Ipv4Addr, lockdown: &MeshLockdown) -> Vec<MeshPath> {
    let mesh = lockdown.mesh.trunc();
    let mut paths = vec![MeshPath {
        kind: MeshPathKind::Vxlan,
        protocol: Protocol::Udp,
        port: lockdown.vxlan_port,
        source: mesh,
        destination: address,
    }];
    if let Some(port) = lockdown.node_api_port {
        paths.push(MeshPath {
            kind: MeshPathKind::NodeApi,
            protocol: Protocol::Tcp,
            port,
            source: mesh,
            destination: address,
        });
    }
    if let Some(api) = lockdown.agent_api {
        paths.push(MeshPath {
            kind: MeshPathKind::AgentApi,
            protocol: Protocol::Tcp,
            port: api.port,
            source: Ipv4Net::from(api.from),
            destination: address,
        });
    }
    paths
}

/// What this host's firewall must let through over the mesh.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MeshHostAccess {
    address: Ipv4Addr,
    paths: Vec<MeshPath>,
    /// The host is the mesh hub: firewalld must forward within the zone.
    relay: bool,
}

impl MeshHostAccess {
    /// Validate before anything becomes a firewall argument: the address
    /// and every source sit in the mesh pool, and no port is zero, so a bad
    /// value can never widen a rule.
    pub fn new(address: Ipv4Addr, lockdown: &MeshLockdown) -> Result<Self, NetworkError> {
        let mesh = lockdown.mesh.trunc();
        if !mesh.contains(&address) {
            return Err(NetworkError::InvalidConfig {
                reason: format!(
                    "mesh host firewall: this host's mesh address {address} is outside the mesh \
                     pool {mesh}"
                ),
            });
        }
        let paths = inbound_paths(address, lockdown);
        for path in &paths {
            if path.port == 0 {
                return Err(NetworkError::InvalidConfig {
                    reason: format!(
                        "mesh host firewall: port 0 for {} on {address}",
                        path.kind.describe()
                    ),
                });
            }
            if !mesh.contains(&path.source) {
                return Err(NetworkError::InvalidConfig {
                    reason: format!(
                        "mesh host firewall: source {} for {} is outside the mesh pool {mesh}",
                        path.source,
                        path.kind.describe()
                    ),
                });
            }
        }
        Ok(Self {
            address,
            paths,
            relay: lockdown.relay,
        })
    }

    pub fn address(&self) -> Ipv4Addr {
        self.address
    }

    pub fn paths(&self) -> &[MeshPath] {
        &self.paths
    }

    pub fn relay(&self) -> bool {
        self.relay
    }

    /// Every path, for a log line.
    pub fn describe(&self) -> String {
        self.paths
            .iter()
            .map(MeshPath::summary)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Why a firewall command did not give a usable answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FirewallCommandError {
    #[error("`{command}` exited with status {code:?}: {stderr}")]
    Exited {
        command: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error("`{command}`: {program} is not installed")]
    NotInstalled {
        command: String,
        program: &'static str,
    },
    #[error("`{command}` could not be started: {reason}")]
    Spawn { command: String, reason: String },
    #[error("`{command}` did not finish within {seconds}s")]
    TimedOut { command: String, seconds: u64 },
    /// The command ran and reported a failure in its own words (the shared
    /// iptables helpers return their reason as text).
    #[error("`{command}` failed: {reason}")]
    Rejected { command: String, reason: String },
    #[error("`{command}` printed output this version cannot read: {reason}")]
    UnreadableOutput { command: String, reason: String },
}

/// What `<backend> -S INPUT` returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainListing {
    Present(String),
    /// The backend is not installed, or has no `INPUT` chain.
    Absent,
    Failed(FirewallCommandError),
}

/// How a `firewall-cmd` invocation ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    Exited {
        code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    /// The binary is not installed.
    Missing,
    /// It could not be started or did not finish in time.
    Failed(FirewallCommandError),
}

impl CommandOutcome {
    /// Standard output of a successful run of `firewall-cmd <what>`, or why
    /// there is none.
    pub(crate) fn success(self, what: &str) -> Result<String, FirewallCommandError> {
        let command = format!("firewall-cmd {what}");
        match self {
            Self::Exited {
                code: Some(0),
                stdout,
                ..
            } => Ok(stdout),
            Self::Exited { code, stderr, .. } => Err(FirewallCommandError::Exited {
                command,
                code,
                stderr: stderr.trim().to_string(),
            }),
            Self::Missing => Err(FirewallCommandError::NotInstalled {
                command,
                program: "firewall-cmd",
            }),
            Self::Failed(error) => Err(error),
        }
    }
}

/// Every command this module runs on the host. The production
/// implementation shells out (Linux only); tests record and script.
#[async_trait::async_trait]
pub trait FirewallHost: Send + Sync {
    /// `<backend> -w 5 -S INPUT`.
    async fn list_input(&self, backend: &'static str) -> ChainListing;
    /// `<backend>-restore -w --noflush` with `batch` on stdin.
    async fn restore(&self, backend: &'static str, batch: &str)
        -> Result<(), FirewallCommandError>;
    /// `firewall-cmd <args>`.
    async fn firewall_cmd(&self, args: &[String]) -> CommandOutcome;
}

/// What a reconcile pass did on each firewall.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MeshAccessReport {
    /// iptables backends whose rules were (re)written this pass.
    pub changed: Vec<&'static str>,
    /// iptables backends whose rules were already in place.
    pub current: Vec<&'static str>,
    /// iptables backends whose chain could not be read or written.
    pub failed: Vec<(&'static str, FirewallCommandError)>,
    pub firewalld: firewalld::FirewalldOutcome,
}

impl MeshAccessReport {
    /// Everything that went wrong, formatted for one log line, or `None`.
    pub fn failure(&self) -> Option<String> {
        let mut reasons: Vec<String> = self
            .failed
            .iter()
            .map(|(backend, error)| format!("{backend}: {error}"))
            .collect();
        match &self.firewalld {
            firewalld::FirewalldOutcome::Failed(error) => {
                reasons.push(format!("firewalld: {error}"))
            }
            pending @ firewalld::FirewalldOutcome::ReloadPending { .. } => {
                reasons.push(format!("firewalld: {}", pending.describe()))
            }
            firewalld::FirewalldOutcome::NotInstalled
            | firewalld::FirewalldOutcome::Stopped
            | firewalld::FirewalldOutcome::Current
            | firewalld::FirewalldOutcome::Changed => {}
        }
        (!reasons.is_empty()).then(|| reasons.join("; "))
    }

    /// Whether anything was written this pass.
    pub fn changed_anything(&self) -> bool {
        !self.changed.is_empty() || self.firewalld == firewalld::FirewalldOutcome::Changed
    }

    /// Whether nothing is left to retry. A removal while firewalld is
    /// stopped is not settled: its saved zone could not be deleted and
    /// comes back when firewalld starts.
    pub fn settled(&self, removing: bool) -> bool {
        self.failure().is_none()
            && !(removing && self.firewalld == firewalld::FirewalldOutcome::Stopped)
    }
}

/// Bring every firewall on the host in line with `desired`; `None` removes
/// what this module installed. Never fails: each firewall's outcome is in
/// the report.
pub async fn reconcile_with(
    host: &dyn FirewallHost,
    desired: Option<&MeshHostAccess>,
) -> MeshAccessReport {
    let mut report = reconcile_iptables(host, desired).await;
    report.firewalld = firewalld::reconcile(host, desired).await;
    report
}

/// The iptables half of [`reconcile_with`].
async fn reconcile_iptables(
    host: &dyn FirewallHost,
    desired: Option<&MeshHostAccess>,
) -> MeshAccessReport {
    let mut report = MeshAccessReport::default();
    // Sequential on purpose: `iptables` is an alias of one of the others, so
    // the second listing sees what the first one wrote and is a no-op.
    for backend in IPTABLES_BACKENDS {
        let listing = match host.list_input(backend).await {
            ChainListing::Present(listing) => listing,
            ChainListing::Absent => continue,
            ChainListing::Failed(reason) => {
                report.failed.push((backend, reason));
                continue;
            }
        };
        match iptables::plan(&listing, desired) {
            iptables::Plan::Current => report.current.push(backend),
            iptables::Plan::NotFiltering => {}
            iptables::Plan::Rewrite(batch) => match host.restore(backend, &batch).await {
                Ok(()) => report.changed.push(backend),
                Err(reason) => report.failed.push((backend, reason)),
            },
        }
    }
    report
}

/// Keeps the mesh paths open across reboots and firewall reloads, and
/// removes them once after the mesh is turned off. Repeated calls on a fast
/// reconcile loop read the firewall at most every [`MESH_ACCESS_RECHECK`]
/// for unchanged access; a change is reconciled at once.
#[derive(Debug, Default)]
pub struct MeshAccessGuard {
    last: Option<Attempt>,
}

#[derive(Debug)]
struct Attempt {
    desired: Option<MeshHostAccess>,
    at: Instant,
    clean: bool,
}

impl MeshAccessGuard {
    pub const fn new() -> Self {
        Self { last: None }
    }

    fn due(&self, desired: Option<&MeshHostAccess>, now: Instant) -> bool {
        let Some(last) = &self.last else {
            return true;
        };
        if last.desired.as_ref() != desired {
            return true;
        }
        // Removed cleanly: nothing of ours is left to drift.
        if desired.is_none() && last.clean {
            return false;
        }
        now.saturating_duration_since(last.at) >= MESH_ACCESS_RECHECK
    }

    /// Reconcile through `host`. `None` when it was attempted recently and
    /// the firewall was not read.
    pub async fn ensure_with(
        &mut self,
        host: &dyn FirewallHost,
        desired: Option<&MeshHostAccess>,
    ) -> Option<MeshAccessReport> {
        if !self.due(desired, Instant::now()) {
            return None;
        }
        let report = reconcile_with(host, desired).await;
        self.last = Some(Attempt {
            desired: desired.cloned(),
            at: Instant::now(),
            clean: report.settled(desired.is_none()),
        });
        Some(report)
    }

    /// The mesh is off: remove what was opened for it. A node without a mesh
    /// key in `mesh_key_dir` was never on the mesh ([`MeshKey::exists`]), so
    /// nothing was opened and its firewall is not touched.
    ///
    /// [`MeshKey::exists`]: temps_wireguard::mesh::MeshKey::exists
    pub async fn remove_with(
        &mut self,
        host: &dyn FirewallHost,
        mesh_key_dir: &Path,
    ) -> Option<MeshAccessReport> {
        if !temps_wireguard::mesh::MeshKey::exists(mesh_key_dir) {
            return None;
        }
        self.ensure_with(host, None).await
    }
}

/// Process-wide guard and the last failure logged, so a repeated failure is
/// logged once until it changes or clears.
static STATE: tokio::sync::Mutex<(MeshAccessGuard, Option<String>)> =
    tokio::sync::Mutex::const_new((MeshAccessGuard::new(), None));

/// Keep this host's firewall open for the mesh. Called on every mesh reconcile
/// tick of `temps serve` and `temps agent`; reads the firewall at most every
/// [`MESH_ACCESS_RECHECK`]. Failures are logged, never returned: these rules
/// only open paths the mesh lockdown already admits, so a host where they
/// cannot be written keeps its mesh and the doctor names what is blocked.
pub async fn ensure(desired: &MeshHostAccess) {
    #[cfg(target_os = "linux")]
    {
        let mut state = STATE.lock().await;
        let (guard, last_failure) = &mut *state;
        let Some(report) = guard
            .ensure_with(&system::SystemFirewall, Some(desired))
            .await
        else {
            return;
        };
        log_report(Some(desired), report, last_failure);
    }
    #[cfg(not(target_os = "linux"))]
    {
        // ufw and firewalld are Linux firewalls; the Docker app's VM that
        // carries the mesh on macOS has neither.
        let _ = (desired, &STATE);
    }
}

/// The mesh is off: take back what [`ensure`] opened, in this run or an
/// earlier one. A no-op once done, and on a node whose `mesh_key_dir` says it
/// was never on the mesh. Failures are logged like those of [`ensure`].
pub async fn remove(mesh_key_dir: &Path) {
    #[cfg(target_os = "linux")]
    {
        let mut state = STATE.lock().await;
        let (guard, last_failure) = &mut *state;
        let Some(report) = guard
            .remove_with(&system::SystemFirewall, mesh_key_dir)
            .await
        else {
            return;
        };
        log_report(None, report, last_failure);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (mesh_key_dir, &STATE);
    }
}

/// Remove the mesh's iptables rules now, for a node that leaves the cluster
/// and forgets its mesh key (`temps agent leave`): no later start would. Its
/// firewalld zone is that command's own step.
pub async fn remove_input_rules() -> MeshAccessReport {
    #[cfg(target_os = "linux")]
    {
        reconcile_iptables(&system::SystemFirewall, None).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        MeshAccessReport::default()
    }
}

fn log_report(
    desired: Option<&MeshHostAccess>,
    mut report: MeshAccessReport,
    last_failure: &mut Option<String>,
) {
    // Refused, or a removal that waits for firewalld to start.
    let unfinished = !report.settled(desired.is_none());
    report.failed = crate::iptables_user::tell_refusals(report.failed);
    if report.changed_anything() {
        match desired {
            Some(access) => info!(
                interface = MESH_INTERFACE,
                paths = %access.describe(),
                iptables = ?report.changed,
                firewalld = ?report.firewalld,
                "Allowed the WireGuard mesh through the host firewall"
            ),
            None => info!(
                interface = MESH_INTERFACE,
                iptables = ?report.changed,
                firewalld = ?report.firewalld,
                "Removed the WireGuard mesh's host firewall rules: the mesh is off"
            ),
        }
    }
    if !crate::iptables_user::note_failure(last_failure, report.failure(), unfinished) {
        return;
    }
    match (&*last_failure, desired) {
        (Some(reason), Some(access)) => warn!(
            interface = MESH_INTERFACE,
            reason = %reason,
            paths = %access.describe(),
            manual_rules = %access
                .paths()
                .iter()
                .map(MeshPath::manual_commands)
                .collect::<Vec<_>>()
                .join(" | "),
            "Could not open the WireGuard mesh in the host firewall; on a host whose firewall \
             drops inbound traffic, overlay traffic between nodes and the control plane's calls \
             over the mesh are dropped. `temps doctor mesh` probes each path"
        ),
        (Some(reason), None) => warn!(
            interface = MESH_INTERFACE,
            reason = %reason,
            "Could not remove the WireGuard mesh's host firewall rules after the mesh was \
             turned off; they only accept traffic on the mesh interface"
        ),
        (None, Some(_)) => info!(
            interface = MESH_INTERFACE,
            "The WireGuard mesh's host firewall rules are in place again"
        ),
        (None, None) => info!(
            interface = MESH_INTERFACE,
            "The WireGuard mesh is off and none of its host firewall rules are left; an earlier \
             attempt to remove them had failed"
        ),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;
    use crate::mesh::MeshAgentApi;

    /// Scripted shell-outs. `firewall-cmd` calls are keyed by their
    /// arguments joined with spaces; an unscripted `--state` is a host
    /// without firewalld, any other unscripted call succeeds silently and is
    /// recorded as a write.
    #[derive(Default)]
    pub(crate) struct FakeHost {
        firewalld: Mutex<HashMap<String, Result<String, i32>>>,
        listings: Mutex<HashMap<&'static str, ChainListing>>,
        restore_error: Mutex<Option<String>>,
        listed: Mutex<Vec<&'static str>>,
        pub(crate) calls: Mutex<Vec<String>>,
        pub(crate) restores: Mutex<Vec<(&'static str, String)>>,
    }

    impl FakeHost {
        pub(crate) fn script(&self, args: &str, result: Result<&str, i32>) {
            self.firewalld
                .lock()
                .unwrap()
                .insert(args.to_string(), result.map(str::to_string));
        }

        pub(crate) fn listing(&self, backend: &'static str, listing: ChainListing) {
            self.listings.lock().unwrap().insert(backend, listing);
        }

        /// The `firewall-cmd` calls nobody scripted: the writes.
        pub(crate) fn firewalld_writes(&self) -> Vec<String> {
            let scripted = self.firewalld.lock().unwrap();
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| !scripted.contains_key(*call))
                .cloned()
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl FirewallHost for FakeHost {
        async fn list_input(&self, backend: &'static str) -> ChainListing {
            self.listed.lock().unwrap().push(backend);
            self.listings
                .lock()
                .unwrap()
                .get(backend)
                .cloned()
                .unwrap_or(ChainListing::Absent)
        }

        async fn restore(
            &self,
            backend: &'static str,
            batch: &str,
        ) -> Result<(), FirewallCommandError> {
            self.restores
                .lock()
                .unwrap()
                .push((backend, batch.to_string()));
            match self.restore_error.lock().unwrap().clone() {
                Some(reason) => Err(FirewallCommandError::Rejected {
                    command: format!("{backend}-restore"),
                    reason,
                }),
                None => Ok(()),
            }
        }

        async fn firewall_cmd(&self, args: &[String]) -> CommandOutcome {
            let key = args.join(" ");
            self.calls.lock().unwrap().push(key.clone());
            match self.firewalld.lock().unwrap().get(&key) {
                Some(Ok(stdout)) => CommandOutcome::Exited {
                    code: Some(0),
                    stdout: stdout.clone(),
                    stderr: String::new(),
                },
                Some(Err(code)) => CommandOutcome::Exited {
                    code: Some(*code),
                    stdout: String::new(),
                    stderr: format!("scripted failure {code}"),
                },
                None if key == "--state" => CommandOutcome::Missing,
                None => CommandOutcome::Exited {
                    code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                },
            }
        }
    }

    pub(crate) fn worker_lockdown() -> MeshLockdown {
        MeshLockdown {
            vxlan_port: 4789,
            mesh: "10.201.0.0/16".parse().unwrap(),
            node_api_port: None,
            agent_api: Some(MeshAgentApi {
                from: "10.201.0.1".parse().unwrap(),
                port: 3100,
            }),
            relay: false,
        }
    }

    fn worker() -> MeshHostAccess {
        MeshHostAccess::new("10.201.0.5".parse().unwrap(), &worker_lockdown()).unwrap()
    }

    /// The paths are the lockdown's input accepts, one for one: VXLAN on
    /// every member, the node API on the control plane, the agent API on a
    /// worker that serves it on the mesh.
    #[test]
    fn the_paths_mirror_the_mesh_lockdown() {
        let worker = worker();
        let kinds: Vec<_> = worker.paths().iter().map(|path| path.kind).collect();
        assert_eq!(kinds, [MeshPathKind::Vxlan, MeshPathKind::AgentApi]);
        assert_eq!(worker.paths()[1].source.to_string(), "10.201.0.1/32");

        let control_plane = MeshHostAccess::new(
            "10.201.0.1".parse().unwrap(),
            &MeshLockdown {
                node_api_port: Some(8443),
                agent_api: None,
                ..worker_lockdown()
            },
        )
        .unwrap();
        let paths: Vec<_> = control_plane
            .paths()
            .iter()
            .map(|path| (path.kind, path.protocol, path.port))
            .collect();
        assert_eq!(
            paths,
            [
                (MeshPathKind::Vxlan, Protocol::Udp, 4789),
                (MeshPathKind::NodeApi, Protocol::Tcp, 8443)
            ]
        );
        assert!(control_plane
            .paths()
            .iter()
            .all(|path| path.source.to_string() == "10.201.0.0/16"
                && path.destination.to_string() == "10.201.0.1"));
    }

    #[test]
    fn values_that_would_widen_a_rule_are_refused() {
        let outside = MeshHostAccess::new("192.0.2.10".parse().unwrap(), &worker_lockdown());
        assert!(outside.unwrap_err().to_string().contains("192.0.2.10"));
        let zero = MeshHostAccess::new(
            "10.201.0.5".parse().unwrap(),
            &MeshLockdown {
                vxlan_port: 0,
                ..worker_lockdown()
            },
        );
        assert!(zero.unwrap_err().to_string().contains("port 0"));
        let foreign_source = MeshHostAccess::new(
            "10.201.0.5".parse().unwrap(),
            &MeshLockdown {
                agent_api: Some(MeshAgentApi {
                    from: "198.51.100.1".parse().unwrap(),
                    port: 3100,
                }),
                ..worker_lockdown()
            },
        );
        assert!(foreign_source
            .unwrap_err()
            .to_string()
            .contains("198.51.100.1"));
    }

    #[test]
    fn the_manual_commands_name_interface_port_and_source() {
        let agent = worker().paths()[1];
        let commands = agent.manual_commands();
        for fragment in [
            "sudo ufw allow in on temps-wg0 from 10.201.0.1/32 to 10.201.0.5 port 3100 proto tcp",
            "firewall-cmd --permanent",
            "port port=\"3100\" protocol=\"tcp\"",
            "iifname \"temps-wg0\" ip saddr 10.201.0.1/32 ip daddr 10.201.0.5 tcp dport 3100 accept",
        ] {
            assert!(commands.contains(fragment), "{fragment} not in {commands}");
        }
    }

    /// The ufw host: one backend filters INPUT, the others are absent or
    /// unused; only the filtering one is written, and firewalld is absent.
    #[tokio::test]
    async fn a_ufw_host_gets_the_rules_on_the_filtering_backend_only() {
        let host = FakeHost::default();
        host.listing(
            "iptables",
            ChainListing::Present("-P INPUT DROP\n-A INPUT -j ufw-before-logging-input\n".into()),
        );
        host.listing(
            "iptables-legacy",
            ChainListing::Present("-P INPUT ACCEPT\n".into()),
        );
        let report = reconcile_with(&host, Some(&worker())).await;
        assert_eq!(report.changed, ["iptables"]);
        assert_eq!(report.firewalld, firewalld::FirewalldOutcome::NotInstalled);
        assert_eq!(report.failure(), None);
        let restores = host.restores.lock().unwrap();
        assert_eq!(restores.len(), 1);
        assert!(restores[0].1.contains("--dport 4789"), "{}", restores[0].1);
    }

    #[tokio::test]
    async fn failures_are_reported_per_backend() {
        let host = FakeHost::default();
        host.listing(
            "iptables",
            ChainListing::Failed(FirewallCommandError::Exited {
                command: "iptables -w 5 -S INPUT".into(),
                code: Some(4),
                stderr: "locked".into(),
            }),
        );
        host.listing(
            "iptables-nft",
            ChainListing::Present("-P INPUT DROP\n".into()),
        );
        *host.restore_error.lock().unwrap() = Some("exit 4".into());
        let report = reconcile_with(&host, Some(&worker())).await;
        assert_eq!(
            report.failure().unwrap(),
            "iptables: `iptables -w 5 -S INPUT` exited with status Some(4): locked; \
             iptables-nft: `iptables-nft-restore` failed: exit 4"
        );
    }

    /// Mesh off while firewalld is stopped: its saved zone could not be
    /// deleted, so the removal is retried rather than recorded as done.
    #[tokio::test]
    async fn a_removal_while_firewalld_is_stopped_is_retried() {
        let host = FakeHost::default();
        host.script("--state", Err(252));
        let mut guard = MeshAccessGuard::new();
        let report = guard.ensure_with(&host, None).await.unwrap();
        assert_eq!(report.firewalld, firewalld::FirewalldOutcome::Stopped);
        assert!(!report.settled(true));
        assert!(guard.due(None, Instant::now() + MESH_ACCESS_RECHECK));
        // Opening with firewalld stopped is settled: there is nothing to open.
        assert!(report.settled(false));
    }

    /// What is remembered as the last failure decides what is logged: neither
    /// a refusal nor a removal that waits for firewalld ends it.
    #[test]
    fn a_failure_is_over_only_once_nothing_is_left_to_retry() {
        let rejected = |reason: &str| {
            vec![(
                "iptables-legacy",
                FirewallCommandError::Rejected {
                    command: "iptables-legacy -S INPUT".into(),
                    reason: reason.into(),
                },
            )]
        };
        let failed = |reason: &str| MeshAccessReport {
            failed: rejected(reason),
            ..Default::default()
        };
        let mut last = None;
        log_report(None, failed("busy"), &mut last);
        let busy = last.clone();
        assert!(busy
            .as_deref()
            .is_some_and(|reason| reason.contains("busy")));

        log_report(None, failed(crate::iptables_user::tests::LOCK), &mut last);
        assert_eq!(last, busy);
        let stopped = MeshAccessReport {
            firewalld: firewalld::FirewalldOutcome::Stopped,
            ..Default::default()
        };
        log_report(None, stopped, &mut last);
        assert_eq!(last, busy);
        log_report(None, MeshAccessReport::default(), &mut last);
        assert_eq!(last, None);
    }

    /// A host whose iptables cannot be read, on a node that was never on the
    /// mesh: nothing was opened, so nothing is asked and nothing can fail.
    #[tokio::test]
    async fn a_node_that_was_never_on_the_mesh_has_nothing_removed() {
        let host = FakeHost::default();
        host.listing(
            "iptables-legacy",
            ChainListing::Failed(FirewallCommandError::Rejected {
                command: "iptables-legacy -S INPUT".into(),
                reason: "can't open lock file /run/xtables.lock: Permission denied".into(),
            }),
        );
        let key_dir = tempfile::tempdir().unwrap();
        let mut guard = MeshAccessGuard::new();
        assert_eq!(guard.remove_with(&host, key_dir.path()).await, None);
        let missing = key_dir.path().join("never-created");
        assert_eq!(guard.remove_with(&host, &missing).await, None);
        assert!(host.listed.lock().unwrap().is_empty());
        assert!(host.calls.lock().unwrap().is_empty());
    }

    /// The mesh was turned off while Temps was stopped, or Temps stopped
    /// before it had removed the rules: the first pass of the next run finds
    /// the key an earlier one left, and removes them.
    #[tokio::test]
    async fn the_rules_of_an_earlier_run_are_removed_once_the_mesh_is_off() {
        let key_dir = tempfile::tempdir().unwrap();
        temps_wireguard::mesh::MeshKey::load_or_create(key_dir.path()).unwrap();
        let rule = "-A INPUT -s 10.201.0.0/16 -d 10.201.0.5/32 -i temps-wg0 -p udp -m udp --dport \
                    4789 -m comment --comment temps-mesh-access-v1 -j ACCEPT";
        let host = FakeHost::default();
        host.listing(
            "iptables",
            ChainListing::Present(format!("-P INPUT DROP\n{rule}\n")),
        );
        let mut guard = MeshAccessGuard::new();
        let report = guard.remove_with(&host, key_dir.path()).await.unwrap();
        assert_eq!(report.changed, ["iptables"]);
        let deletion = rule.replacen("-A", "-D", 1);
        assert_eq!(
            *host.restores.lock().unwrap(),
            [("iptables", format!("*filter\n{deletion}\nCOMMIT\n"))]
        );
        // Done: not read again on the next tick.
        assert_eq!(guard.remove_with(&host, key_dir.path()).await, None);
    }

    #[test]
    fn the_guard_rechecks_on_change_and_removes_once() {
        let now = Instant::now();
        let mut guard = MeshAccessGuard::new();
        assert!(guard.due(Some(&worker()), now));
        guard.last = Some(Attempt {
            desired: Some(worker()),
            at: now,
            clean: true,
        });
        assert!(!guard.due(Some(&worker()), now + Duration::from_secs(5)));
        assert!(guard.due(Some(&worker()), now + MESH_ACCESS_RECHECK));
        // Turning the mesh off is reconciled at once...
        assert!(guard.due(None, now));
        // ...and, once removed cleanly, never re-read.
        guard.last = Some(Attempt {
            desired: None,
            at: now,
            clean: true,
        });
        assert!(!guard.due(None, now + MESH_ACCESS_RECHECK * 10));
        // A removal that failed is retried.
        guard.last = Some(Attempt {
            desired: None,
            at: now,
            clean: false,
        });
        assert!(guard.due(None, now + MESH_ACCESS_RECHECK));
    }

    #[tokio::test]
    async fn the_guard_skips_a_recent_attempt() {
        let host = FakeHost::default();
        let mut guard = MeshAccessGuard::new();
        assert!(guard.ensure_with(&host, Some(&worker())).await.is_some());
        assert!(guard.ensure_with(&host, Some(&worker())).await.is_none());
        assert!(guard.ensure_with(&host, None).await.is_some());
        assert!(guard.ensure_with(&host, None).await.is_none());
    }
}
