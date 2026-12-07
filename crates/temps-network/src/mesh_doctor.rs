// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Mesh doctor (ADR 048 D9): what is wrong with this host's end of the
//! WireGuard mesh, and what fixes it.
//!
//! The caller says what the host should look like ([`Expected`]: from the
//! node's last network snapshot, or the control plane's database);
//! [`observe`] reads the host; [`diagnose`] turns both into checks, each
//! failing one with the action that fixes it. The rules live in
//! [`diagnose`] so they are testable without a kernel.
//!
//! The host firewall is judged by probing the paths that must cross it
//! (see [`crate::mesh_host_access`]), never by reading its configuration: a
//! rule can be present and still lose to another table's drop. A path this
//! host cannot probe is reported as not checked, never as passing.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::mesh::{
    LockdownState, MeshInterfaceState, MeshKey, MeshLockdown, LIVE_HANDSHAKE, MESH_INTERFACE,
};
use crate::mesh_host_access::{MeshPath, MeshPathKind, Protocol};

/// Which kind of host is being diagnosed; decides what "restart" means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRole {
    Node,
    ControlPlane,
}

impl HostRole {
    fn service(self) -> &'static str {
        match self {
            Self::Node => "temps agent",
            Self::ControlPlane => "temps serve",
        }
    }
}

/// This host's end of the mesh as the cluster knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub role: HostRole,
    /// The key the cluster has for this host.
    pub public_key: String,
    pub address: Ipv4Addr,
    pub prefix_len: u8,
    pub listen_port: u16,
    /// Where other members dial this host; `None` when they cannot.
    pub endpoint: Option<SocketAddr>,
    pub peers: Vec<ExpectedPeer>,
    pub lockdown: MeshLockdown,
    /// Members whose mesh paths this host probes, whether it reaches them
    /// directly or through the hub.
    pub probe_targets: Vec<ProbeTarget>,
}

/// A member whose mesh paths this host can probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget {
    pub name: String,
    /// Its mesh address.
    pub address: Ipv4Addr,
    /// An address on its overlay bridge, reached through VXLAN over the
    /// mesh: `None` when either end has no VXLAN overlay.
    pub overlay_gateway: Option<Ipv4Addr>,
    /// Where this host calls its agent API over the mesh (only the control
    /// plane does): `None` when it does not.
    pub agent_api: Option<SocketAddr>,
    /// The cluster has marked the member offline: its paths are not probed,
    /// since nothing on this host would make them answer.
    pub offline: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedPeer {
    pub name: String,
    pub public_key: String,
    /// Where this host dials the peer; `None` when the peer dials in.
    pub endpoint: Option<SocketAddr>,
    pub address: Ipv4Addr,
    /// When the peer is the mesh hub: the members this host reaches through
    /// it.
    pub relayed: Vec<Ipv4Addr>,
    /// The cluster has marked the peer offline (only the control plane
    /// knows): a down tunnel to it is reported as the peer being offline,
    /// not as a firewall or hub problem on this host.
    pub offline: bool,
}

/// Whether something else holds the mesh port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortProbe {
    Free,
    InUse,
    Unknown(String),
}

/// What [`observe`] (and the caller, for the node API) found on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    /// Public key of this host's key file; `None` when there is none.
    pub key_file: Result<Option<String>, String>,
    pub interface: Result<Option<MeshInterfaceState>, String>,
    /// Probed only when the interface is missing.
    pub port: Option<PortProbe>,
    pub lockdown: Result<LockdownState, String>,
    /// A full-size, unfragmentable packet to the named peer: `None` when
    /// no peer had a live handshake to probe.
    pub mtu_probe: Option<(String, Result<(), String>)>,
    pub node_api: Option<NodeApiProbe>,
    /// The mesh paths probed from this host, one per peer and path.
    pub paths: Vec<PathProbe>,
}

/// One mesh path to a peer, and what probing it found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathProbe {
    pub peer: String,
    /// The path on the peer's side: what its firewall must let in.
    pub path: MeshPath,
    pub outcome: ProbeOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// It answered; says what.
    Reached(String),
    /// Nothing answered (timed out, or rejected on the way): a firewall
    /// drops it.
    Blocked(String),
    /// The peer's host answered that nothing listens there.
    Refused(String),
    /// The probe could not run; says why. Says nothing about the path.
    NotRun(String),
}

/// Whether the control plane's node API answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeApiProbe {
    /// What was dialed, for the output.
    pub target: String,
    /// `Ok(what answered)` or why nothing did.
    pub result: Result<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Info,
    /// The path exists but this host cannot probe it: never a pass.
    NotChecked,
}

/// One finding: a state, plus the action that fixes it when it fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MeshCheck {
    pub label: String,
    pub status: CheckStatus,
    pub detail: String,
    pub fix: Option<String>,
}

impl MeshCheck {
    fn new(label: impl Into<String>, status: CheckStatus, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status,
            detail: detail.into(),
            fix: None,
        }
    }

    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

/// Read this host's end of the mesh. `key_dir` holds the host's key file.
pub async fn observe(expected: &Expected, key_dir: &Path) -> Observed {
    let dir = key_dir.to_path_buf();
    let key_file = tokio::task::spawn_blocking(move || MeshKey::load(&dir))
        .await
        .map_err(|error| error.to_string())
        .and_then(|loaded| loaded.map_err(|error| error.to_string()))
        .map(|key| key.map(|key| key.public_key().to_string()));
    let interface = tokio::task::spawn_blocking(crate::mesh::interface_state)
        .await
        .map_err(|error| error.to_string())
        .and_then(|state| state.map_err(|error| error.to_string()));
    let port = match &interface {
        Ok(None) => Some(
            match tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, expected.listen_port)).await {
                Ok(_) => PortProbe::Free,
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => PortProbe::InUse,
                Err(error) => PortProbe::Unknown(error.to_string()),
            },
        ),
        _ => None,
    };
    let lockdown = crate::mesh::lockdown_state(&expected.lockdown)
        .await
        .map_err(|error| error.to_string());
    let mtu_probe = match &interface {
        Ok(Some(state)) => match live_peer(expected, state, SystemTime::now()) {
            Some(peer) => Some((peer.name.clone(), probe_mtu(peer.address, state.mtu).await)),
            None => None,
        },
        _ => None,
    };
    let paths = match &interface {
        Ok(Some(state)) => probe_paths(expected, state, SystemTime::now()).await,
        _ => Vec::new(),
    };
    Observed {
        key_file,
        interface,
        port,
        lockdown,
        mtu_probe,
        node_api: None,
        paths,
    }
}

/// How long a path probe waits for an answer.
const PATH_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Whether `peer` has a live handshake on `state`.
fn is_live(state: &MeshInterfaceState, peer: &ExpectedPeer, now: SystemTime) -> bool {
    state
        .peers
        .iter()
        .find(|held| held.public_key == peer.public_key)
        .and_then(|held| held.last_handshake)
        .and_then(|at| now.duration_since(at).ok())
        .is_some_and(|age| age < LIVE_HANDSHAKE)
}

/// How many path probes run at once: bounds the processes and sockets the
/// doctor opens on a large cluster.
const PATH_PROBE_CONCURRENCY: usize = 8;

/// The peer carrying traffic to `address`: the member itself when it is a
/// direct peer, otherwise the hub that relays for it.
fn carrier(expected: &Expected, address: Ipv4Addr) -> Option<&ExpectedPeer> {
    expected
        .peers
        .iter()
        .find(|peer| peer.address == address)
        .or_else(|| {
            expected
                .peers
                .iter()
                .find(|peer| peer.relayed.contains(&address))
        })
}

/// The paths from this host that it can probe: VXLAN to every member with
/// an overlay, and (on the control plane) each worker's agent API.
pub fn paths_to_probe(expected: &Expected) -> Vec<(&ProbeTarget, MeshPath)> {
    let mesh = expected.lockdown.mesh.trunc();
    let mut paths = Vec::new();
    for target in &expected.probe_targets {
        if target.overlay_gateway.is_some() {
            paths.push((
                target,
                MeshPath {
                    kind: MeshPathKind::Vxlan,
                    protocol: Protocol::Udp,
                    port: expected.lockdown.vxlan_port,
                    source: mesh,
                    destination: target.address,
                },
            ));
        }
        if let Some(api) = target.agent_api {
            paths.push((
                target,
                MeshPath {
                    kind: MeshPathKind::AgentApi,
                    protocol: Protocol::Tcp,
                    port: api.port(),
                    source: ipnet::Ipv4Net::from(expected.address),
                    destination: target.address,
                },
            ));
        }
    }
    paths
}

/// Probe [`paths_to_probe`], at most [`PATH_PROBE_CONCURRENCY`] at a time.
/// A member whose tunnel (or whose hub's tunnel) is down is not probed: its
/// peer check already fails, and a probe would blame the firewall.
async fn probe_paths(
    expected: &Expected,
    state: &MeshInterfaceState,
    now: SystemTime,
) -> Vec<PathProbe> {
    use futures::StreamExt;
    let probes = paths_to_probe(expected).into_iter().map(|(target, path)| {
        let carrier = carrier(expected, target.address);
        let live = carrier.map(|peer| is_live(state, peer, now));
        async move {
            let outcome = match (live, carrier) {
                _ if target.offline => ProbeOutcome::NotRun(format!(
                    "{} is offline; its paths are checked again once its agent reports",
                    target.name
                )),
                (Some(false), Some(peer)) if peer.offline => ProbeOutcome::NotRun(format!(
                    "{} is offline, so the tunnel to it is down",
                    peer.name
                )),
                (None, _) | (_, None) => ProbeOutcome::NotRun(format!(
                    "{} is not among this host's mesh peers, directly or through the hub",
                    target.name
                )),
                (Some(false), Some(peer)) => ProbeOutcome::NotRun(format!(
                    "the tunnel to {} is down; fix its peer check first",
                    peer.name
                )),
                (Some(true), Some(_)) => match path.kind {
                    MeshPathKind::Vxlan => match target.overlay_gateway {
                        Some(gateway) => probe_overlay(gateway).await,
                        None => ProbeOutcome::NotRun("no overlay address".to_string()),
                    },
                    MeshPathKind::AgentApi | MeshPathKind::NodeApi => match target.agent_api {
                        Some(api) => probe_tcp(api).await,
                        None => ProbeOutcome::NotRun("no agent API address".to_string()),
                    },
                },
            };
            PathProbe {
                peer: target.name.clone(),
                path,
                outcome,
            }
        }
    });
    futures::stream::iter(probes)
        .buffered(PATH_PROBE_CONCURRENCY)
        .collect()
        .await
}

/// An echo request to an address on the peer's overlay bridge: it leaves
/// through this host's VXLAN device, crosses the mesh as VXLAN to the
/// peer's port, and its reply comes back the same way. An answer proves
/// VXLAN passes both host firewalls.
async fn probe_overlay(gateway: Ipv4Addr) -> ProbeOutcome {
    match ping(gateway, None).await {
        Ok(()) => ProbeOutcome::Reached(format!("{gateway} answered over the overlay")),
        Err(error) if error.starts_with("could not run ping") => ProbeOutcome::NotRun(error),
        Err(error) => ProbeOutcome::Blocked(format!("{gateway} did not answer: {error}")),
    }
}

/// Open a TCP connection, and close it: whether the peer's firewall lets
/// this host in. A reset is an answer from the peer's host (nothing
/// listens); silence or an ICMP rejection is a firewall.
async fn probe_tcp(target: SocketAddr) -> ProbeOutcome {
    match tokio::time::timeout(PATH_PROBE_TIMEOUT, tokio::net::TcpStream::connect(target)).await {
        Ok(Ok(_)) => ProbeOutcome::Reached(format!("{target} accepted a connection")),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
            ProbeOutcome::Refused(format!("{target} refused the connection"))
        }
        Ok(Err(error)) => ProbeOutcome::Blocked(format!("{target}: {error}")),
        Err(_) => ProbeOutcome::Blocked(format!(
            "{target} did not answer within {}s",
            PATH_PROBE_TIMEOUT.as_secs()
        )),
    }
}

/// The first expected peer with a live handshake.
fn live_peer<'a>(
    expected: &'a Expected,
    state: &MeshInterfaceState,
    now: SystemTime,
) -> Option<&'a ExpectedPeer> {
    expected.peers.iter().find(|peer| is_live(state, peer, now))
}

/// Send one `mtu`-byte packet with Don't Fragment set to `address` over the
/// mesh (`ping -M do`).
async fn probe_mtu(address: Ipv4Addr, mtu: u32) -> Result<(), String> {
    // 20 bytes of IPv4 header and 8 of ICMP ride inside the MTU.
    ping(address, Some(mtu.saturating_sub(28))).await
}

/// One echo request to `address`, unfragmentable at `payload` bytes when
/// given.
async fn ping(address: Ipv4Addr, payload: Option<u32>) -> Result<(), String> {
    let mut command = tokio::process::Command::new("ping");
    command.args(["-c", "1", "-W", "2"]);
    if let Some(payload) = payload {
        command.args(["-M", "do", "-s", &payload.to_string()]);
    }
    let output = command
        .arg(address.to_string())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("could not run ping: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        Err(stderr
            .lines()
            .chain(stdout.lines())
            .find(|line| !line.trim().is_empty())
            .unwrap_or("no reply")
            .trim()
            .to_string())
    }
}

/// The checks for `expected` against `observed`, in the order an operator
/// should work through them.
pub fn diagnose(expected: &Expected, observed: &Observed, now: SystemTime) -> Vec<MeshCheck> {
    use CheckStatus::*;
    let service = expected.role.service();
    let restart = format!("Restart `{service}`: it rebuilds this host's end of the mesh.");
    let mut checks = Vec::new();

    checks.push(match &observed.key_file {
        Ok(Some(key)) if *key == expected.public_key => {
            MeshCheck::new("Mesh key", Pass, format!("public key {key}"))
        }
        Ok(Some(key)) => MeshCheck::new(
            "Mesh key",
            Fail,
            format!(
                "this host's key file holds {key}, but the cluster knows it by {}",
                expected.public_key
            ),
        )
        .fix(format!(
            "Restart `{service}` so it registers the key it holds. If the key file was copied \
             from another machine, delete it first; a new one is generated."
        )),
        Ok(None) => MeshCheck::new("Mesh key", Fail, "this host has no mesh key file").fix(
            match expected.role {
                HostRole::Node => format!("Restart `{service}`: it creates one and registers it."),
                HostRole::ControlPlane => restart.clone(),
            },
        ),
        Err(error) => MeshCheck::new("Mesh key", Fail, error.clone())
            .fix("Delete the unreadable key file and restart; a new key is generated."),
    });

    let expected_address = format!("{}/{}", expected.address, expected.prefix_len);
    let interface = match &observed.interface {
        Ok(Some(state)) => Some(state),
        Ok(None) => {
            let mut check = MeshCheck::new(
                "Interface",
                Fail,
                format!("{MESH_INTERFACE} does not exist"),
            )
            .fix(format!(
                "Start `{service}`; it creates {MESH_INTERFACE}. It needs Linux 5.6+ (or the \
                 wireguard kernel module) and root or CAP_NET_ADMIN."
            ));
            if observed.port == Some(PortProbe::InUse) {
                check.detail = format!(
                    "{MESH_INTERFACE} does not exist, and another process holds UDP {}",
                    expected.listen_port
                );
                check.fix = Some(format!(
                    "Find it with `ss -ulpn 'sport = :{port}'` and stop it (a pairing command \
                     still waiting holds it too), then start `{service}`.",
                    port = expected.listen_port
                ));
            }
            checks.push(check);
            None
        }
        Err(error) => {
            checks.push(
                MeshCheck::new(
                    "Interface",
                    Fail,
                    format!("could not read {MESH_INTERFACE}: {error}"),
                )
                .fix("Run this as root."),
            );
            None
        }
    };

    if let Some(state) = interface {
        let mut wrong = Vec::new();
        if state.public_key.as_deref() != Some(expected.public_key.as_str()) {
            wrong.push("its key is not the one the cluster knows".to_string());
        }
        if state.addresses != [expected_address.clone()] {
            wrong.push(format!(
                "its address is {} instead of {expected_address}",
                if state.addresses.is_empty() {
                    "unset".to_string()
                } else {
                    state.addresses.join(", ")
                }
            ));
        }
        if state.listen_port != expected.listen_port {
            wrong.push(format!(
                "it listens on UDP {} instead of {}",
                state.listen_port, expected.listen_port
            ));
        }
        if !state.up {
            wrong.push("it is down".to_string());
        }
        checks.push(if wrong.is_empty() {
            MeshCheck::new(
                "Interface",
                Pass,
                format!(
                    "{MESH_INTERFACE} up at {expected_address}, UDP {}, MTU {}",
                    state.listen_port, state.mtu
                ),
            )
        } else {
            MeshCheck::new(
                "Interface",
                Fail,
                format!("{MESH_INTERFACE}: {}", wrong.join("; ")),
            )
            .fix(restart.clone())
        });

        for peer in &expected.peers {
            checks.push(peer_check(expected, state, peer, now, &restart));
        }
        let unknown = state
            .peers
            .iter()
            .filter(|held| {
                !expected
                    .peers
                    .iter()
                    .any(|peer| peer.public_key == held.public_key)
            })
            .count();
        if unknown > 0 {
            checks.push(MeshCheck::new(
                "Peers",
                Info,
                format!(
                    "{unknown} peer(s) on {MESH_INTERFACE} are not in this host's last view of \
                     the cluster; `{service}` removes them on its next sync if they left"
                ),
            ));
        }

        checks.push(match &observed.mtu_probe {
            Some((peer, Ok(()))) => MeshCheck::new(
                "MTU",
                Pass,
                format!("{}-byte packets reach {peer} unfragmented", state.mtu),
            ),
            Some((peer, Err(error))) if error.starts_with("could not run ping") => MeshCheck::new(
                "MTU",
                Info,
                format!(
                    "not probed ({error}); {MESH_INTERFACE} uses MTU {}",
                    state.mtu
                ),
            )
            .fix(format!(
                "Install ping (iputils) to probe the path to {peer}."
            )),
            Some((peer, Err(error))) => MeshCheck::new(
                "MTU",
                Fail,
                format!(
                    "a {}-byte packet did not reach {peer} unfragmented: {error}",
                    state.mtu
                ),
            )
            .fix(
                "Something on the path carries smaller packets (a VPN, PPPoE, a tunnel). Set the \
                 underlay MTU (`temps join --underlay-mtu`, or `temps agent --underlay-mtu`) to \
                 what the path carries; the mesh subtracts WireGuard's overhead.",
            ),
            None => MeshCheck::new(
                "MTU",
                Info,
                format!(
                    "not probed: no peer has a live handshake; {MESH_INTERFACE} uses MTU {}",
                    state.mtu
                ),
            ),
        });
    }

    // The lockdown's own state. Whether the host firewall lets the mesh
    // through is not read here but probed below.
    checks.push(match &observed.lockdown {
        Ok(LockdownState::Current) => MeshCheck::new(
            LOCKDOWN_LABEL,
            Pass,
            "the mesh lockdown (nftables table inet temps_mesh) is current",
        ),
        Ok(LockdownState::Outdated) => MeshCheck::new(
            LOCKDOWN_LABEL,
            Warn,
            "the mesh lockdown is installed for other settings or an older version",
        )
        .fix(restart.clone()),
        Ok(LockdownState::Missing) => MeshCheck::new(
            LOCKDOWN_LABEL,
            Fail,
            "the mesh lockdown (nftables table inet temps_mesh) is missing: every peer can reach \
             anything this host listens on",
        )
        .fix(restart.clone()),
        Err(error) => MeshCheck::new(LOCKDOWN_LABEL, Warn, format!("could not inspect: {error}"))
            .fix("Run this as root on a host with nftables (`nft`)."),
    });

    if interface.is_some() {
        checks.extend(path_checks(expected, observed));
    }

    if let Some(probe) = &observed.node_api {
        checks.push(match &probe.result {
            Ok(answer) => MeshCheck::new(
                "Control plane",
                Pass,
                format!("{} answered ({answer})", probe.target),
            ),
            Err(error) => {
                let fix = match expected.role {
                    HostRole::Node => match node_api_over_mesh(expected, &probe.target) {
                        Some(path) if looks_blocked(error) => format!(
                            "If the control plane's handshake above fails, fix that first. \
                             Otherwise the control plane's host firewall drops {} ({}): on the \
                             control plane, {}. {}.",
                            path.summary(),
                            path.kind.describe(),
                            path.manual_commands(),
                            installs_itself()
                        ),
                        _ => format!(
                            "If the control plane's handshake above fails, fix that first. \
                             Otherwise the control plane is not serving {}: upgrade it and check \
                             its logs for \"node API\".",
                            probe.target
                        ),
                    },
                    HostRole::ControlPlane => format!(
                        "`temps serve` serves the node API once its end of the mesh is up; check \
                         its logs for \"node API\" (another process may hold {}).",
                        probe.target
                    ),
                };
                MeshCheck::new(
                    "Control plane",
                    Fail,
                    format!("{} did not answer: {error}", probe.target),
                )
                .fix(fix)
            }
        });
    }

    checks
}

const LOCKDOWN_LABEL: &str = "Mesh lockdown";

/// Whether a failed connection reads as a firewall dropping or rejecting it
/// (no answer, or an ICMP rejection), as opposed to an answer from the far
/// end (a reset, a TLS or certificate failure, an HTTP error), which no
/// firewall rule fixes.
fn looks_blocked(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "timed out",
        "timeout",
        "no route to host",
        "host is unreachable",
        "network is unreachable",
        "unreachable",
    ]
    .iter()
    .any(|sign| error.contains(sign))
}

/// What Temps adds to the host firewall itself, for fixes.
fn installs_itself() -> String {
    format!(
        "`temps agent` (and `temps serve` on the control plane) adds these rules itself on \
         ufw/iptables and firewalld hosts (iptables comment {}, firewalld zone {}); if they are \
         missing, its log says why",
        crate::mesh_host_access::MESH_ACCESS_MARKER,
        crate::mesh_host_access::FIREWALLD_ZONE
    )
}

/// The node API path on the control plane, when this node calls `target`
/// over the mesh (a URL or `ip:port` on the control plane's mesh address).
fn node_api_over_mesh(expected: &Expected, target: &str) -> Option<MeshPath> {
    let authority = target
        .split_once("://")
        .map_or(target, |(_, rest)| rest)
        .split('/')
        .next()?;
    let socket: SocketAddr = authority.parse().ok()?;
    let std::net::IpAddr::V4(address) = socket.ip() else {
        return None;
    };
    let mesh = expected.lockdown.mesh.trunc();
    mesh.contains(&address).then_some(MeshPath {
        kind: MeshPathKind::NodeApi,
        protocol: Protocol::Tcp,
        port: socket.port(),
        source: mesh,
        destination: address,
    })
}

/// One check per probed path, plus what this host cannot probe.
fn path_checks(expected: &Expected, observed: &Observed) -> Vec<MeshCheck> {
    use CheckStatus::*;
    let mut checks: Vec<MeshCheck> = observed
        .paths
        .iter()
        .map(|probe| path_check(expected, probe))
        .collect();
    let mesh = expected.lockdown.mesh.trunc();
    if !observed
        .paths
        .iter()
        .any(|probe| probe.path.kind == MeshPathKind::Vxlan)
    {
        checks.push(MeshCheck::new(
            "VXLAN",
            NotChecked,
            format!(
                "not checked: no peer's overlay can be reached from here (this host or its \
                 peers have no VXLAN overlay yet, or the cluster routes natively). VXLAN needs \
                 UDP {} allowed on {MESH_INTERFACE} on every member",
                expected.lockdown.vxlan_port
            ),
        ));
    }
    match expected.role {
        HostRole::Node => {
            if let Some(api) = expected.lockdown.agent_api {
                let path = MeshPath {
                    kind: MeshPathKind::AgentApi,
                    protocol: Protocol::Tcp,
                    port: api.port,
                    source: ipnet::Ipv4Net::from(api.from),
                    destination: expected.address,
                };
                checks.push(MeshCheck::new(
                    "Agent API from the control plane",
                    NotChecked,
                    format!(
                        "not checked from this host: a connection from here never crosses \
                         {MESH_INTERFACE}. Run `temps doctor mesh` on the control plane: it \
                         connects to {} over the mesh",
                        path.summary()
                    ),
                ));
            }
        }
        HostRole::ControlPlane => {
            if let Some(port) = expected.lockdown.node_api_port {
                let path = MeshPath {
                    kind: MeshPathKind::NodeApi,
                    protocol: Protocol::Tcp,
                    port,
                    source: mesh,
                    destination: expected.address,
                };
                checks.push(MeshCheck::new(
                    "Node API from nodes",
                    NotChecked,
                    format!(
                        "not checked from this host: a connection from here never crosses \
                         {MESH_INTERFACE}. Run `temps doctor mesh` on a node: it calls the node \
                         API, {}, over the mesh",
                        path.summary()
                    ),
                ));
            }
        }
    }
    checks
}

fn path_check(expected: &Expected, probe: &PathProbe) -> MeshCheck {
    use CheckStatus::*;
    let label = match probe.path.kind {
        MeshPathKind::Vxlan => format!("VXLAN to {}", probe.peer),
        MeshPathKind::AgentApi => format!("Agent API on {}", probe.peer),
        MeshPathKind::NodeApi => format!("Node API on {}", probe.peer),
    };
    let path = &probe.path;
    match &probe.outcome {
        ProbeOutcome::Reached(answer) => {
            MeshCheck::new(label, Pass, format!("{}: {answer}", path.summary()))
        }
        ProbeOutcome::NotRun(reason) => MeshCheck::new(
            label,
            NotChecked,
            format!("not checked ({}): {reason}", path.summary()),
        ),
        ProbeOutcome::Refused(answer) => MeshCheck::new(
            label,
            Fail,
            format!(
                "{answer}: the firewalls let it through, but nothing listens on {}",
                path.summary()
            ),
        )
        .fix(format!(
            "Check that `temps agent` runs on {} and serves its API on the mesh (its log says \
             \"mesh\").",
            probe.peer
        )),
        ProbeOutcome::Blocked(error) => {
            let fix = match path.kind {
                MeshPathKind::Vxlan => {
                    let own = MeshPath {
                        destination: expected.address,
                        ..*path
                    };
                    format!(
                        "VXLAN must be allowed arriving on {MESH_INTERFACE} on both hosts: UDP \
                         {port}. On {peer}: {theirs}. On this host: {ours}. {itself}.",
                        port = path.port,
                        peer = probe.peer,
                        theirs = path.manual_commands(),
                        ours = own.manual_commands(),
                        itself = installs_itself(),
                    )
                }
                MeshPathKind::AgentApi | MeshPathKind::NodeApi => format!(
                    "{}'s host firewall drops {}: on {}, {}. {}.",
                    probe.peer,
                    path.summary(),
                    probe.peer,
                    path.manual_commands(),
                    installs_itself(),
                ),
            };
            MeshCheck::new(
                label,
                Fail,
                format!(
                    "{} ({}) is blocked: {error}",
                    path.summary(),
                    path.kind.describe()
                ),
            )
            .fix(fix)
        }
    }
}

fn peer_check(
    expected: &Expected,
    state: &MeshInterfaceState,
    peer: &ExpectedPeer,
    now: SystemTime,
    restart: &str,
) -> MeshCheck {
    use CheckStatus::*;
    let label = format!("Peer {}", peer.name);
    let Some(held) = state
        .peers
        .iter()
        .find(|held| held.public_key == peer.public_key)
    else {
        return MeshCheck::new(label, Fail, format!("not configured on {MESH_INTERFACE}"))
            .fix(restart.to_string());
    };
    let via = held
        .endpoint
        .map(|endpoint| format!(" via {endpoint}"))
        .unwrap_or_default();
    let age = held
        .last_handshake
        .map(|at| now.duration_since(at).unwrap_or(Duration::ZERO));
    match age {
        Some(age) if age < LIVE_HANDSHAKE => {
            MeshCheck::new(label, Pass, format!("handshake {} ago{via}", describe(age)))
        }
        // A node that is down: nothing on this host (firewall, endpoint,
        // hub) brings its tunnel back, so no fix is suggested.
        _ if peer.offline => MeshCheck::new(
            label,
            Info,
            format!(
                "peer offline: the cluster has marked {} offline{}, so its tunnel is down \
                 until its agent reports again",
                peer.name,
                age.map(|age| format!(" (last handshake {} ago)", describe(age)))
                    .unwrap_or_default()
            ),
        ),
        Some(age) => MeshCheck::new(
            label,
            Warn,
            format!(
                "last handshake {} ago{via}; the tunnel is down",
                describe(age)
            ),
        )
        .fix(path_fix(expected, peer)),
        None => MeshCheck::new(label, Fail, "never handshook").fix(path_fix(expected, peer)),
    }
}

/// What to open so this host and `peer` can reach each other: at least one
/// of them must be dialable, and the dialed one's port open to the other.
fn path_fix(expected: &Expected, peer: &ExpectedPeer) -> String {
    let port = expected.listen_port;
    match (expected.endpoint, peer.endpoint) {
        (_, Some(peer_endpoint)) => format!(
            "This host dials {name} at {peer_endpoint}: allow UDP {peer_port} inbound on {name} \
             (its provider's firewall and host firewall) and outbound from here. If {peer_endpoint} \
             is not {name}'s public address, correct it with `temps agent --wg-endpoint` on {name}.",
            name = peer.name,
            peer_port = peer_endpoint.port()
        ),
        (Some(own), None) => format!(
            "{name} dials this host at {own}: allow UDP {port} inbound here (provider firewall \
             and host firewall).",
            name = peer.name
        ),
        (None, None) => format!(
            "Neither this host nor {name} has an address the other can dial. Give one a \
             reachable endpoint: `temps agent --wg-endpoint <public ip:{port}>` on a node, or \
             `--private-address` on the control plane.",
            name = peer.name
        ),
    }
}

fn describe(age: Duration) -> String {
    let secs = age.as_secs();
    if secs < 120 {
        format!("{secs}s")
    } else if secs < 7200 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::MeshPeerStatus;

    fn key(byte: u8) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode([byte; 32])
    }

    fn expected() -> Expected {
        Expected {
            role: HostRole::Node,
            public_key: key(1),
            address: "10.201.0.5".parse().unwrap(),
            prefix_len: 24,
            listen_port: 51820,
            endpoint: Some("198.51.100.7:51820".parse().unwrap()),
            peers: vec![ExpectedPeer {
                name: "control-plane".into(),
                public_key: key(9),
                endpoint: None,
                address: "10.201.0.1".parse().unwrap(),
                relayed: Vec::new(),
                offline: false,
            }],
            lockdown: MeshLockdown {
                vxlan_port: 4789,
                mesh: "10.201.0.0/24".parse().unwrap(),
                node_api_port: None,
                agent_api: None,
                relay: false,
            },
            probe_targets: vec![ProbeTarget {
                name: "control-plane".into(),
                address: "10.201.0.1".parse().unwrap(),
                overlay_gateway: Some("172.20.0.1".parse().unwrap()),
                agent_api: None,
                offline: false,
            }],
        }
    }

    fn healthy(now: SystemTime) -> Observed {
        Observed {
            key_file: Ok(Some(key(1))),
            interface: Ok(Some(MeshInterfaceState {
                public_key: Some(key(1)),
                listen_port: 51820,
                addresses: vec!["10.201.0.5/24".into()],
                mtu: 1420,
                up: true,
                peers: vec![MeshPeerStatus {
                    public_key: key(9),
                    endpoint: Some("203.0.113.1:51820".parse().unwrap()),
                    last_handshake: Some(now - Duration::from_secs(20)),
                    rx_bytes: 1,
                    tx_bytes: 1,
                }],
            })),
            port: None,
            lockdown: Ok(LockdownState::Current),
            mtu_probe: Some(("control-plane".into(), Ok(()))),
            node_api: Some(NodeApiProbe {
                target: "https://10.201.0.1:51820".into(),
                result: Ok("HTTP 401".into()),
            }),
            paths: paths_to_probe(&expected())
                .into_iter()
                .map(|(peer, path)| PathProbe {
                    peer: peer.name.clone(),
                    path,
                    outcome: ProbeOutcome::Reached("172.20.0.1 answered over the overlay".into()),
                })
                .collect(),
        }
    }

    fn status_of<'a>(checks: &'a [MeshCheck], label: &str) -> &'a MeshCheck {
        checks
            .iter()
            .find(|check| check.label == label)
            .unwrap_or_else(|| panic!("no {label} check in {checks:?}"))
    }

    #[test]
    fn a_healthy_host_passes_every_check() {
        let now = SystemTime::now();
        let checks = diagnose(&expected(), &healthy(now), now);
        assert!(
            checks.iter().all(|check| check.status == CheckStatus::Pass),
            "{checks:#?}"
        );
        assert_eq!(checks.len(), 7);
        assert_eq!(
            status_of(&checks, "VXLAN to control-plane").detail,
            "UDP 4789 on temps-wg0 from 10.201.0.0/24 to 10.201.0.1: 172.20.0.1 answered over the \
             overlay"
        );
    }

    #[test]
    fn a_peer_that_dials_in_is_fixed_by_opening_this_hosts_port() {
        let now = SystemTime::now();
        let mut observed = healthy(now);
        if let Ok(Some(state)) = &mut observed.interface {
            state.peers[0].last_handshake = None;
        }
        observed.mtu_probe = None;
        let checks = diagnose(&expected(), &observed, now);
        let peer = status_of(&checks, "Peer control-plane");
        assert_eq!(peer.status, CheckStatus::Fail);
        let fix = peer.fix.as_deref().unwrap();
        assert!(
            fix.contains("allow UDP 51820 inbound here"),
            "the control plane dials this node: {fix}"
        );
        assert_eq!(status_of(&checks, "MTU").status, CheckStatus::Info);
    }

    #[test]
    fn a_peer_this_host_dials_is_fixed_on_the_peers_side() {
        let now = SystemTime::now();
        let mut expected = expected();
        expected.endpoint = None;
        expected.peers[0].endpoint = Some("203.0.113.1:51999".parse().unwrap());
        let mut observed = healthy(now);
        if let Ok(Some(state)) = &mut observed.interface {
            state.peers[0].last_handshake = Some(now - Duration::from_secs(600));
        }
        let checks = diagnose(&expected, &observed, now);
        let peer = status_of(&checks, "Peer control-plane");
        assert_eq!(peer.status, CheckStatus::Warn);
        assert!(peer.detail.contains("10m ago"), "{}", peer.detail);
        assert!(peer
            .fix
            .as_deref()
            .unwrap()
            .contains("allow UDP 51999 inbound on control-plane"));
    }

    /// The reported failure: with a worker powered off, the doctor on the
    /// control plane told the operator to open firewall ports and pick a
    /// hub for links to it. A peer the cluster marked offline is reported
    /// as such, with no fix, and its paths are not probed.
    #[tokio::test]
    async fn an_offline_peer_is_reported_offline_not_as_a_firewall_or_hub_problem() {
        let now = SystemTime::now();
        let mut expected = expected();
        expected.peers[0].offline = true;
        expected.probe_targets[0].offline = true;
        let mut observed = healthy(now);
        let state = match &mut observed.interface {
            Ok(Some(state)) => {
                state.peers[0].last_handshake = Some(now - Duration::from_secs(600));
                state.clone()
            }
            _ => unreachable!("the fixture has an interface"),
        };
        observed.paths = probe_paths(&expected, &state, now).await;
        assert!(
            observed
                .paths
                .iter()
                .all(|probe| matches!(&probe.outcome, ProbeOutcome::NotRun(why) if why.contains("offline"))),
            "{:?}",
            observed.paths
        );
        let checks = diagnose(&expected, &observed, now);
        let peer = status_of(&checks, "Peer control-plane");
        assert_eq!(peer.status, CheckStatus::Info);
        assert!(peer.detail.starts_with("peer offline"), "{}", peer.detail);
        assert!(peer.detail.contains("10m ago"), "{}", peer.detail);
        assert_eq!(peer.fix, None);
        assert!(
            !checks.iter().any(|check| check.status == CheckStatus::Fail),
            "{checks:?}"
        );

        // Back with a live handshake, it passes whatever its row says.
        let observed = healthy(now);
        let checks = diagnose(&expected, &observed, now);
        assert_eq!(
            status_of(&checks, "Peer control-plane").status,
            CheckStatus::Pass
        );
    }

    #[test]
    fn neither_end_dialable_says_so() {
        let now = SystemTime::now();
        let mut expected = expected();
        expected.endpoint = None;
        let mut observed = healthy(now);
        if let Ok(Some(state)) = &mut observed.interface {
            state.peers[0].last_handshake = None;
        }
        let checks = diagnose(&expected, &observed, now);
        assert!(status_of(&checks, "Peer control-plane")
            .fix
            .as_deref()
            .unwrap()
            .contains("Neither this host nor control-plane"));
    }

    #[test]
    fn a_missing_interface_names_what_holds_the_port() {
        let now = SystemTime::now();
        let mut observed = healthy(now);
        observed.interface = Ok(None);
        observed.port = Some(PortProbe::InUse);
        observed.mtu_probe = None;
        let checks = diagnose(&expected(), &observed, now);
        let interface = status_of(&checks, "Interface");
        assert_eq!(interface.status, CheckStatus::Fail);
        assert!(interface.detail.contains("another process holds UDP 51820"));
        assert!(!checks
            .iter()
            .any(|check| check.label.starts_with("Peer") || check.label == "MTU"));
    }

    #[test]
    fn a_misconfigured_interface_lists_every_difference() {
        let now = SystemTime::now();
        let mut observed = healthy(now);
        if let Ok(Some(state)) = &mut observed.interface {
            state.public_key = Some(key(2));
            state.addresses = vec!["10.201.0.9/24".into()];
            state.listen_port = 51821;
        }
        let checks = diagnose(&expected(), &observed, now);
        let interface = status_of(&checks, "Interface");
        assert_eq!(interface.status, CheckStatus::Fail);
        for fragment in ["its key", "10.201.0.9/24", "UDP 51821"] {
            assert!(interface.detail.contains(fragment), "{}", interface.detail);
        }
        assert!(interface.fix.as_deref().unwrap().contains("temps agent"));
    }

    #[test]
    fn a_copied_key_file_and_a_missing_firewall_fail_with_fixes() {
        let now = SystemTime::now();
        let mut expected = expected();
        expected.role = HostRole::ControlPlane;
        let mut observed = healthy(now);
        observed.key_file = Ok(Some(key(3)));
        observed.lockdown = Ok(LockdownState::Missing);
        observed.node_api = Some(NodeApiProbe {
            target: "10.201.0.1:51820".into(),
            result: Err("connection refused".into()),
        });
        let checks = diagnose(&expected, &observed, now);
        assert_eq!(status_of(&checks, "Mesh key").status, CheckStatus::Fail);
        let firewall = status_of(&checks, "Mesh lockdown");
        assert_eq!(firewall.status, CheckStatus::Fail);
        assert!(firewall.fix.as_deref().unwrap().contains("temps serve"));
        assert_eq!(
            status_of(&checks, "Control plane").status,
            CheckStatus::Fail
        );
    }

    #[test]
    fn an_mtu_black_hole_is_a_failure_with_the_setting_to_change() {
        let now = SystemTime::now();
        let mut observed = healthy(now);
        observed.mtu_probe = Some((
            "control-plane".into(),
            Err("ping: local error: message too long, mtu=1400".into()),
        ));
        let checks = diagnose(&expected(), &observed, now);
        let mtu = status_of(&checks, "MTU");
        assert_eq!(mtu.status, CheckStatus::Fail);
        assert!(mtu.fix.as_deref().unwrap().contains("--underlay-mtu"));
    }

    fn blocked(path: MeshPath, outcome: ProbeOutcome) -> Observed {
        let now = SystemTime::now();
        let mut observed = healthy(now);
        observed.paths = vec![PathProbe {
            peer: "worker-2".into(),
            path,
            outcome,
        }];
        observed
    }

    fn vxlan_path() -> MeshPath {
        paths_to_probe(&expected())[0].1
    }

    /// The reported bug: VXLAN dropped by a host firewall. The doctor fails
    /// with the port, the interface and the command for both ends, instead
    /// of passing because the lockdown table is in place.
    #[test]
    fn a_blocked_vxlan_path_fails_with_the_port_interface_and_command() {
        let now = SystemTime::now();
        let observed = blocked(
            vxlan_path(),
            ProbeOutcome::Blocked("172.20.0.1 did not answer: 100% packet loss".into()),
        );
        let checks = diagnose(&expected(), &observed, now);
        assert_eq!(
            status_of(&checks, "Mesh lockdown").status,
            CheckStatus::Pass
        );
        let vxlan = status_of(&checks, "VXLAN to worker-2");
        assert_eq!(vxlan.status, CheckStatus::Fail);
        assert!(
            vxlan.detail.contains("UDP 4789 on temps-wg0"),
            "{}",
            vxlan.detail
        );
        let fix = vxlan.fix.as_deref().unwrap();
        for fragment in [
            "sudo ufw allow in on temps-wg0 from 10.201.0.0/24 to 10.201.0.1 port 4789 proto udp",
            "sudo ufw allow in on temps-wg0 from 10.201.0.0/24 to 10.201.0.5 port 4789 proto udp",
            "firewall-cmd",
            "temps-mesh-access-v1",
        ] {
            assert!(fix.contains(fragment), "{fragment} not in {fix}");
        }
    }

    /// The control plane probes each worker's agent API over the mesh.
    #[test]
    fn a_blocked_agent_api_fails_with_the_workers_command() {
        let now = SystemTime::now();
        let mut expected = expected();
        expected.role = HostRole::ControlPlane;
        expected.address = "10.201.0.1".parse().unwrap();
        // A control plane's lockdown always carries its node API port.
        expected.lockdown.node_api_port = Some(8443);
        expected.peers = vec![ExpectedPeer {
            name: "worker-2".into(),
            public_key: key(9),
            endpoint: None,
            address: "10.201.0.5".parse().unwrap(),
            relayed: Vec::new(),
            offline: false,
        }];
        expected.probe_targets = vec![ProbeTarget {
            name: "worker-2".into(),
            address: "10.201.0.5".parse().unwrap(),
            overlay_gateway: None,
            agent_api: Some("10.201.0.5:3100".parse().unwrap()),
            offline: false,
        }];
        let paths = paths_to_probe(&expected);
        assert_eq!(paths.len(), 1);
        let path = paths[0].1;
        assert_eq!(path.kind, MeshPathKind::AgentApi);
        assert_eq!(path.source.to_string(), "10.201.0.1/32");

        let observed = blocked(
            path,
            ProbeOutcome::Blocked("10.201.0.5:3100 did not answer within 3s".into()),
        );
        let checks = diagnose(&expected, &observed, now);
        let agent = status_of(&checks, "Agent API on worker-2");
        assert_eq!(agent.status, CheckStatus::Fail);
        assert!(
            agent.detail.contains("TCP 3100 on temps-wg0"),
            "{}",
            agent.detail
        );
        assert!(agent.fix.as_deref().unwrap().contains(
            "sudo ufw allow in on temps-wg0 from 10.201.0.1/32 to 10.201.0.5 port 3100 proto tcp"
        ));

        let refused = blocked(path, ProbeOutcome::Refused("refused".into()));
        let checks = diagnose(&expected, &refused, now);
        let agent = status_of(&checks, "Agent API on worker-2");
        assert_eq!(agent.status, CheckStatus::Fail);
        assert!(agent.detail.contains("nothing listens"), "{}", agent.detail);

        let reached = blocked(path, ProbeOutcome::Reached("accepted".into()));
        let checks = diagnose(&expected, &reached, now);
        assert_eq!(
            status_of(&checks, "Agent API on worker-2").status,
            CheckStatus::Pass
        );
        // The node API is reached from nodes only: not checked here.
        let node_api = status_of(&checks, "Node API from nodes");
        assert_eq!(node_api.status, CheckStatus::NotChecked);
        assert!(
            node_api.detail.starts_with("not checked"),
            "{}",
            node_api.detail
        );
    }

    /// What this host cannot probe is reported as not checked, never as a
    /// pass: a worker cannot originate the control plane's call to its agent
    /// API, and a probe that could not run says nothing about the path.
    #[test]
    fn paths_that_cannot_be_probed_are_not_checked_never_passed() {
        let now = SystemTime::now();
        let mut expected = expected();
        expected.lockdown.agent_api = Some(crate::mesh::MeshAgentApi {
            from: "10.201.0.1".parse().unwrap(),
            port: 3100,
        });
        expected.probe_targets.clear();
        let mut observed = healthy(now);
        observed.paths.clear();
        let checks = diagnose(&expected, &observed, now);
        let agent = status_of(&checks, "Agent API from the control plane");
        assert_eq!(agent.status, CheckStatus::NotChecked);
        assert!(
            agent.detail.contains("TCP 3100 on temps-wg0"),
            "{}",
            agent.detail
        );
        assert!(
            agent.detail.contains("on the control plane"),
            "{}",
            agent.detail
        );
        let vxlan = status_of(&checks, "VXLAN");
        assert_eq!(vxlan.status, CheckStatus::NotChecked);
        assert!(vxlan.detail.contains("UDP 4789"), "{}", vxlan.detail);

        let not_run = blocked(
            vxlan_path(),
            ProbeOutcome::NotRun("could not run ping: not found".into()),
        );
        let checks = diagnose(&expected, &not_run, now);
        assert_eq!(
            status_of(&checks, "VXLAN to worker-2").status,
            CheckStatus::NotChecked
        );
    }

    /// A node that calls the node API on the control plane's mesh address
    /// and gets no answer is told which firewall rule the control plane
    /// needs; one that calls a public URL is not.
    #[test]
    fn an_unanswered_node_api_on_the_mesh_names_the_control_planes_rule() {
        let now = SystemTime::now();
        let mut observed = healthy(now);
        observed.node_api = Some(NodeApiProbe {
            target: "https://10.201.0.1:8443".into(),
            result: Err("timed out".into()),
        });
        let checks = diagnose(&expected(), &observed, now);
        let fix = status_of(&checks, "Control plane").fix.clone().unwrap();
        assert!(
            fix.contains("sudo ufw allow in on temps-wg0 from 10.201.0.0/24 to 10.201.0.1 port 8443 proto tcp"),
            "{fix}"
        );

        observed.node_api = Some(NodeApiProbe {
            target: "https://203.0.113.10".into(),
            result: Err("timed out".into()),
        });
        let checks = diagnose(&expected(), &observed, now);
        let fix = status_of(&checks, "Control plane").fix.clone().unwrap();
        assert!(!fix.contains("ufw"), "{fix}");
    }

    /// A member reached through the hub is still probed: whether its paths
    /// can be probed follows the hub's handshake. One that is no peer at all
    /// is not checked rather than dropped.
    #[test]
    fn a_relayed_member_is_carried_by_the_hub() {
        let mut expected = expected();
        expected.peers[0].relayed = vec!["10.201.0.9".parse().unwrap()];
        let hub = carrier(&expected, "10.201.0.9".parse().unwrap()).unwrap();
        assert_eq!(hub.name, "control-plane");
        let direct = carrier(&expected, "10.201.0.1".parse().unwrap()).unwrap();
        assert_eq!(direct.name, "control-plane");
        assert!(carrier(&expected, "10.201.0.77".parse().unwrap()).is_none());
    }

    #[tokio::test]
    async fn an_unknown_member_is_not_checked_and_never_probed() {
        let now = SystemTime::now();
        let mut expected = expected();
        expected.probe_targets[0].address = "10.201.0.77".parse().unwrap();
        let observed = healthy(now);
        let Ok(Some(state)) = &observed.interface else {
            panic!("healthy has an interface");
        };
        let probes = probe_paths(&expected, state, now).await;
        assert_eq!(probes.len(), 1);
        assert!(
            matches!(&probes[0].outcome, ProbeOutcome::NotRun(reason) if reason.contains("not among")),
            "{probes:?}"
        );
    }

    /// Only a timeout or an ICMP rejection points at a firewall: a TLS or
    /// certificate failure is an answer from the far end.
    #[test]
    fn tls_failures_do_not_get_firewall_advice() {
        let now = SystemTime::now();
        let mut observed = healthy(now);
        observed.node_api = Some(NodeApiProbe {
            target: "https://10.201.0.1:8443".into(),
            result: Err("invalid peer certificate: Expired".into()),
        });
        let checks = diagnose(&expected(), &observed, now);
        let fix = status_of(&checks, "Control plane").fix.clone().unwrap();
        assert!(!fix.contains("ufw"), "{fix}");
        for blocked in ["timed out", "No route to host (os error 113)"] {
            assert!(looks_blocked(blocked), "{blocked}");
        }
        assert!(!looks_blocked("connection refused"));
    }
}
