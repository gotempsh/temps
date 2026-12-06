// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Unicast forwarding over the VXLAN overlay: a frame for a container on
//! another node goes to that node only.
//!
//! The VXLAN device runs with learning off, so a destination MAC it has no
//! forwarding entry for falls back to the all-zero entries, one per peer, and
//! is copied to every peer. When the host routed a peer's subnet straight
//! onto the bridge, every frame to a remote container carried that
//! container's MAC, which no node knew, so each one went to all peers: N-1
//! times the egress, and every node received every other node's container
//! traffic.
//!
//! Each node's subnet is routed instead (every node has a subnet of its own,
//! and containers already route peer subnets through their gateway):
//!
//! * a node's bridge carries a MAC derived from its subnet ([`bridge_mac`]),
//!   so every node knows every peer's gateway MAC without asking;
//! * the route to a peer's subnet goes through that peer's gateway (the
//!   first host of its subnet), so every frame a node sends towards a peer
//!   is addressed to the peer's bridge MAC, never to a remote container;
//! * the VXLAN device has a static entry sending that MAC to the peer's
//!   underlay address only, and the bridge a static entry sending it to the
//!   VXLAN port only, so it is neither replicated across peers nor flooded to
//!   local containers.
//!
//! * the bridge does not flood unknown unicast out of the VXLAN port
//!   ([`stop_unknown_unicast_flood`]): with every remote destination pinned,
//!   an unknown MAC can only be a local workload that has gone.
//!
//! The fixed bridge MAC also keeps a node's gateway stable. Left unset, a
//! Linux bridge takes the lowest MAC among its ports, a container's veth, and
//! changes it when that container goes: every container on the node then
//! keeps sending to a MAC nothing answers until its ARP entry expires, tens of
//! seconds without a gateway. [`bridge_mac_update`] sets it once, on new and
//! existing bridges alike, and never again.
//!
//! The receiving node routes the packet from its bridge to the container.
//! The all-zero entries stay for broadcast: ARP for a peer's gateway, once
//! per peer and neighbour lifetime, and the traffic of a peer still running
//! a version that routes onto the bridge during a rolling upgrade.
//!
//! The state is O(peers) per node, three forwarding entries and one route
//! each, and changes only when a peer joins, leaves or moves. Containers
//! starting, stopping or moving between nodes change nothing here: their
//! addresses belong to their node's subnet. The plans are `ip`/`bridge`
//! command lines, so the exact commands production runs are what the
//! real-kernel test applies.

use crate::config::Peer;
use ipnet::Ipv4Net;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use uuid::Uuid;

#[cfg(test)]
mod kernel_tests;

/// Destination MAC of the VXLAN device's per-peer broadcast entries.
pub const FLOOD_MAC: &str = "00:00:00:00:00:00";

/// First two octets of every overlay bridge MAC: locally administered,
/// unicast (`0x02`), then `0x74` ("t") so the address is recognisable in
/// `ip link` and `bridge fdb` output.
const BRIDGE_MAC_PREFIX: [u8; 2] = [0x02, 0x74];

/// An Ethernet address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MacAddr(pub [u8; 6]);

impl fmt::Display for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

/// The MAC of the overlay bridge of the node that owns `cidr`.
///
/// Derived from the subnet's network address, which is unique per node in a
/// cluster, so two nodes never share it and every node computes a peer's
/// without asking it.
pub fn bridge_mac(cidr: Ipv4Net) -> MacAddr {
    let [a, b, c, d] = cidr.network().octets();
    MacAddr([BRIDGE_MAC_PREFIX[0], BRIDGE_MAC_PREFIX[1], a, b, c, d])
}

/// The gateway (bridge) address of the node that owns `cidr`: its first
/// host, as the allocator assigns it.
pub fn gateway(cidr: Ipv4Net) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(cidr.network()).saturating_add(1))
}

/// Which binary a [`KernelCommand`] runs. Both come with iproute2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    Ip,
    Bridge,
}

impl Program {
    pub fn as_str(self) -> &'static str {
        match self {
            Program::Ip => "ip",
            Program::Bridge => "bridge",
        }
    }
}

/// One `ip` or `bridge` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelCommand {
    pub program: Program,
    pub args: Vec<String>,
    /// A delete whose object is already gone has done its job: the command
    /// succeeds when the kernel answers that it does not exist.
    pub absent_ok: bool,
}

impl KernelCommand {
    fn new(program: Program, args: &[&str]) -> Self {
        Self {
            program,
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            absent_ok: false,
        }
    }

    fn delete(program: Program, args: &[&str]) -> Self {
        Self {
            absent_ok: true,
            ..Self::new(program, args)
        }
    }

    /// Whether `stderr` from a failed run of this command only says the
    /// object it deletes is already gone.
    pub fn failure_is_absence(&self, stderr: &str) -> bool {
        self.absent_ok
            && ["No such", "Cannot find", "not found", "does not exist"]
                .iter()
                .any(|needle| stderr.contains(needle))
    }
}

impl fmt::Display for KernelCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.program.as_str())?;
        for arg in &self.args {
            write!(f, " {arg}")?;
        }
        Ok(())
    }
}

/// The two overlay devices of a node.
#[derive(Debug, Clone, Copy)]
pub struct Devices<'a> {
    pub bridge: &'a str,
    pub vxlan: &'a str,
}

/// Give the bridge of the node that owns `local_cidr` its derived MAC.
pub fn set_bridge_mac(devices: Devices<'_>, local_cidr: Ipv4Net) -> KernelCommand {
    let mac = bridge_mac(local_cidr).to_string();
    KernelCommand::new(
        Program::Ip,
        &["link", "set", "dev", devices.bridge, "address", &mac],
    )
}

/// [`set_bridge_mac`] when the bridge's MAC, as `/sys/class/net/<bridge>/address`
/// reads it, is not the derived one yet; `None` when it already is, so a
/// restart does not announce an unchanged address.
pub fn bridge_mac_update(
    devices: Devices<'_>,
    local_cidr: Ipv4Net,
    current: &str,
) -> Option<KernelCommand> {
    let wanted = bridge_mac(local_cidr).to_string();
    (!current.trim().eq_ignore_ascii_case(&wanted)).then(|| set_bridge_mac(devices, local_cidr))
}

/// The sysctl that makes the kernel announce a new bridge MAC with a
/// gratuitous ARP, so local containers' cached gateway entries follow the
/// change at once instead of failing until they expire.
pub fn arp_notify_path(bridge: &str) -> String {
    format!("/proc/sys/net/ipv4/conf/{bridge}/arp_notify")
}

/// The broadcast entry sending flooded frames to `underlay`.
pub fn flood_entry(vxlan: &str, underlay: IpAddr) -> KernelCommand {
    let underlay = underlay.to_string();
    KernelCommand::new(
        Program::Bridge,
        &["fdb", "append", FLOOD_MAC, "dev", vxlan, "dst", &underlay],
    )
}

/// Remove the broadcast entry for `underlay`.
pub fn remove_flood_entry(vxlan: &str, underlay: IpAddr) -> KernelCommand {
    let underlay = underlay.to_string();
    KernelCommand::delete(
        Program::Bridge,
        &["fdb", "delete", FLOOD_MAC, "dev", vxlan, "dst", &underlay],
    )
}

/// Everything that makes `peer` reachable from this node, forwarding entries
/// before the route so the first packet routed to the peer already has a
/// unicast path. Every command replaces what it finds, so it also repairs and
/// moves (a new underlay address). `local_source` is this node's bridge
/// address, the source of packets the host itself sends to the peer.
pub fn install_peer(
    devices: Devices<'_>,
    local_source: Option<Ipv4Addr>,
    peer: &Peer,
) -> Vec<KernelCommand> {
    let mac = bridge_mac(peer.compute_cidr).to_string();
    let underlay = peer.underlay_address.to_string();
    let cidr = route_destination(peer.compute_cidr);
    let via = gateway(peer.compute_cidr).to_string();
    let mut route = vec![
        "route",
        "replace",
        &cidr,
        "via",
        &via,
        "dev",
        devices.bridge,
        "onlink",
    ];
    let source = local_source.map(|address| address.to_string());
    if let Some(source) = source.as_deref() {
        route.extend(["src", source]);
    }
    vec![
        flood_entry(devices.vxlan, peer.underlay_address),
        KernelCommand::new(
            Program::Bridge,
            &[
                "fdb",
                "replace",
                &mac,
                "dev",
                devices.vxlan,
                "dst",
                &underlay,
                "self",
                "permanent",
            ],
        ),
        KernelCommand::new(
            Program::Bridge,
            &[
                "fdb",
                "replace",
                &mac,
                "dev",
                devices.vxlan,
                "master",
                "static",
            ],
        ),
        KernelCommand::new(Program::Ip, &route),
    ]
}

/// The route destination for `cidr`, host bits cleared: the kernel refuses
/// a route whose destination has any.
fn route_destination(cidr: Ipv4Net) -> String {
    cidr.trunc().to_string()
}

/// The route and unicast entries [`install_peer`] wrote for `peer`, route
/// first so nothing is routed towards entries that are going away. The
/// broadcast entry is keyed by underlay address, which another peer may
/// share, so [`remove_peer`] and the plans decide about it separately.
fn remove_peer_entries(devices: Devices<'_>, peer: &Peer) -> Vec<KernelCommand> {
    let mac = bridge_mac(peer.compute_cidr).to_string();
    let cidr = route_destination(peer.compute_cidr);
    vec![
        KernelCommand::delete(Program::Ip, &["route", "del", &cidr, "dev", devices.bridge]),
        KernelCommand::delete(
            Program::Bridge,
            &["fdb", "delete", &mac, "dev", devices.vxlan, "master"],
        ),
        KernelCommand::delete(
            Program::Bridge,
            &["fdb", "delete", &mac, "dev", devices.vxlan, "self"],
        ),
    ]
}

/// Everything [`install_peer`] wrote for `peer`, assuming no other peer
/// shares its underlay address.
pub fn remove_peer(devices: Devices<'_>, peer: &Peer) -> Vec<KernelCommand> {
    let mut commands = remove_peer_entries(devices, peer);
    commands.push(remove_flood_entry(devices.vxlan, peer.underlay_address));
    commands
}

/// Removals for the peers in `stale`, whose state is to go, against the
/// peers in `desired`, whose state stays or is installed afterwards. A
/// broadcast entry goes only when no desired peer uses its underlay address.
fn removals<'p>(
    devices: Devices<'_>,
    stale: impl IntoIterator<Item = (&'p Peer, StaleState)>,
    desired: &[Peer],
) -> Vec<KernelCommand> {
    let kept_underlays: HashSet<IpAddr> = desired.iter().map(|p| p.underlay_address).collect();
    let mut dropped_underlays: HashSet<IpAddr> = HashSet::new();
    let mut commands = Vec::new();
    for (peer, state) in stale {
        if state == StaleState::Everything {
            commands.extend(remove_peer_entries(devices, peer));
        }
        if !kept_underlays.contains(&peer.underlay_address)
            && dropped_underlays.insert(peer.underlay_address)
        {
            commands.push(remove_flood_entry(devices.vxlan, peer.underlay_address));
        }
    }
    commands
}

/// What of a stale peer's state has to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaleState {
    /// Route and unicast entries too: the peer left or its subnet changed.
    Everything,
    /// Only its broadcast entry: same subnet, so the same MAC and route,
    /// which the install that follows points at the new underlay address.
    BroadcastOnly,
}

/// Stop the bridge flooding unknown unicast out of the VXLAN port.
///
/// Every frame this node sends to a peer is addressed to the peer's bridge
/// MAC, which has a static entry, so a destination the bridge does not know
/// is local: a workload that just left, whose address the host still has a
/// neighbour entry for. Flooded to the VXLAN device, that frame would be
/// copied to every peer. Broadcast (ARP) still floods.
pub fn stop_unknown_unicast_flood(devices: Devices<'_>) -> KernelCommand {
    KernelCommand::new(
        Program::Bridge,
        &["link", "set", "dev", devices.vxlan, "flood", "off"],
    )
}

/// The commands that bring a fresh or restarted node to `peers`.
pub fn bootstrap(
    devices: Devices<'_>,
    local_source: Option<Ipv4Addr>,
    peers: &[Peer],
) -> Vec<KernelCommand> {
    std::iter::once(stop_unknown_unicast_flood(devices))
        .chain(
            peers
                .iter()
                .flat_map(|peer| install_peer(devices, local_source, peer)),
        )
        .collect()
}

/// The commands that move a node from peer set `current` to `desired`.
///
/// Every removal runs before any install, so a subnet that changes hands in
/// one snapshot (handed from a departed peer to a new one, or swapped between
/// two peers) is removed from its old owner first and stays routed to its new
/// one. Unchanged peers produce nothing.
pub fn reconcile(
    devices: Devices<'_>,
    local_source: Option<Ipv4Addr>,
    current: &[Peer],
    desired: &[Peer],
) -> Vec<KernelCommand> {
    let current_by_id: HashMap<Uuid, &Peer> = current.iter().map(|p| (p.node_id, p)).collect();
    let desired_by_id: HashMap<Uuid, &Peer> = desired.iter().map(|p| (p.node_id, p)).collect();

    let mut stale: Vec<(&Peer, StaleState)> = current
        .iter()
        .filter_map(|have| match desired_by_id.get(&have.node_id) {
            None => Some((have, StaleState::Everything)),
            Some(want) if want.compute_cidr != have.compute_cidr => {
                Some((have, StaleState::Everything))
            }
            Some(want) if want.underlay_address != have.underlay_address => {
                Some((have, StaleState::BroadcastOnly))
            }
            Some(_) => None,
        })
        .collect();
    let mut installs: Vec<&Peer> = desired
        .iter()
        .filter(|want| current_by_id.get(&want.node_id) != Some(want))
        .collect();
    stale.sort_by_key(|(peer, _)| peer.node_id);
    installs.sort_by_key(|peer| peer.node_id);

    let mut commands = removals(devices, stale, desired);
    for peer in installs {
        commands.extend(install_peer(devices, local_source, peer));
    }
    commands
}

/// The commands that bring a node to `desired` from a state nobody knows
/// exactly: an apply that failed part-way, leaving some of the entries of
/// the peers in `seen` (everything the node held or was moving to) written
/// and others not. Removes what any `seen` peer that is not wanted as it is
/// may have left, then installs every desired peer in full.
pub fn repair(
    devices: Devices<'_>,
    local_source: Option<Ipv4Addr>,
    seen: &[Peer],
    desired: &[Peer],
) -> Vec<KernelCommand> {
    let mut stale: Vec<&Peer> = seen.iter().filter(|peer| !desired.contains(peer)).collect();
    stale.sort_by_key(|peer| (peer.node_id, peer.compute_cidr, peer.underlay_address));
    stale.dedup();
    let mut commands = removals(
        devices,
        stale.into_iter().map(|peer| (peer, StaleState::Everything)),
        desired,
    );
    commands.extend(bootstrap(devices, local_source, desired));
    commands
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    const DEVICES: Devices<'static> = Devices {
        bridge: "br-temps0",
        vxlan: "vxlan-temps0",
    };

    fn peer(id: u128, cidr: &str, underlay: &str) -> Peer {
        Peer {
            node_id: Uuid::from_u128(id),
            compute_cidr: Ipv4Net::from_str(cidr).unwrap(),
            underlay_address: IpAddr::from_str(underlay).unwrap(),
        }
    }

    fn lines(commands: &[KernelCommand]) -> Vec<String> {
        commands.iter().map(ToString::to_string).collect()
    }

    fn source() -> Option<Ipv4Addr> {
        Some(Ipv4Addr::new(10, 244, 1, 1))
    }

    #[test]
    fn bridge_macs_are_unicast_locally_administered_and_distinct_per_subnet() {
        let a = bridge_mac("10.244.1.0/24".parse().unwrap());
        let b = bridge_mac("10.244.2.0/24".parse().unwrap());
        assert_eq!(a.to_string(), "02:74:0a:f4:01:00");
        assert_ne!(a, b);
        assert_eq!(a.0[0] & 0x01, 0, "multicast bit must be clear");
        assert_eq!(a.0[0] & 0x02, 0x02, "locally administered bit must be set");
        // The subnet, not an address inside it, decides the MAC.
        assert_eq!(bridge_mac("10.244.1.77/24".parse().unwrap()), a);
    }

    #[test]
    fn the_bridge_mac_is_set_only_when_it_differs() {
        let cidr: Ipv4Net = "10.244.1.0/24".parse().unwrap();
        assert_eq!(
            bridge_mac_update(DEVICES, cidr, "6a:1f:00:aa:bb:cc\n").map(|c| c.to_string()),
            Some("ip link set dev br-temps0 address 02:74:0a:f4:01:00".to_string())
        );
        assert_eq!(
            bridge_mac_update(DEVICES, cidr, "02:74:0A:F4:01:00\n"),
            None
        );
    }

    #[test]
    fn the_gateway_is_the_first_host_of_the_subnet() {
        assert_eq!(
            gateway("10.244.3.0/24".parse().unwrap()),
            Ipv4Addr::new(10, 244, 3, 1)
        );
    }

    #[test]
    fn installing_a_peer_routes_its_subnet_through_its_gateway_and_pins_its_mac() {
        let p = peer(2, "10.244.2.0/24", "192.0.2.12");
        assert_eq!(
            lines(&install_peer(DEVICES, source(), &p)),
            vec![
                "bridge fdb append 00:00:00:00:00:00 dev vxlan-temps0 dst 192.0.2.12",
                "bridge fdb replace 02:74:0a:f4:02:00 dev vxlan-temps0 dst 192.0.2.12 self permanent",
                "bridge fdb replace 02:74:0a:f4:02:00 dev vxlan-temps0 master static",
                "ip route replace 10.244.2.0/24 via 10.244.2.1 dev br-temps0 onlink src 10.244.1.1",
            ]
        );
    }

    #[test]
    fn a_route_without_a_local_source_omits_src() {
        let p = peer(2, "10.244.2.0/24", "192.0.2.12");
        let route = install_peer(DEVICES, None, &p).pop().unwrap().to_string();
        assert_eq!(
            route,
            "ip route replace 10.244.2.0/24 via 10.244.2.1 dev br-temps0 onlink"
        );
    }

    #[test]
    fn removing_a_peer_drops_its_route_before_its_entries_and_tolerates_absence() {
        let p = peer(2, "10.244.2.0/24", "192.0.2.12");
        let commands = remove_peer(DEVICES, &p);
        assert_eq!(
            lines(&commands),
            vec![
                "ip route del 10.244.2.0/24 dev br-temps0",
                "bridge fdb delete 02:74:0a:f4:02:00 dev vxlan-temps0 master",
                "bridge fdb delete 02:74:0a:f4:02:00 dev vxlan-temps0 self",
                "bridge fdb delete 00:00:00:00:00:00 dev vxlan-temps0 dst 192.0.2.12",
            ]
        );
        assert!(commands.iter().all(|c| c.absent_ok));
        assert!(commands[0].failure_is_absence("RTNETLINK answers: No such process"));
        assert!(!commands[0].failure_is_absence("RTNETLINK answers: Operation not permitted"));
    }

    #[test]
    fn installs_never_treat_failure_as_success() {
        let p = peer(2, "10.244.2.0/24", "192.0.2.12");
        for command in install_peer(DEVICES, source(), &p) {
            assert!(!command.failure_is_absence("No such device"), "{command}");
        }
    }

    #[test]
    fn bootstrap_stops_unknown_unicast_flooding_and_installs_every_peer() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        let commands = bootstrap(DEVICES, source(), &[a.clone(), b.clone()]);
        assert_eq!(
            commands[0].to_string(),
            "bridge link set dev vxlan-temps0 flood off"
        );
        let mut expected = vec![stop_unknown_unicast_flood(DEVICES)];
        expected.extend(install_peer(DEVICES, source(), &a));
        expected.extend(install_peer(DEVICES, source(), &b));
        assert_eq!(commands, expected);
    }

    #[test]
    fn an_unchanged_peer_set_needs_no_commands() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        assert!(reconcile(
            DEVICES,
            source(),
            std::slice::from_ref(&a),
            std::slice::from_ref(&a)
        )
        .is_empty());
    }

    #[test]
    fn reconcile_adds_a_new_peer() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        assert_eq!(
            reconcile(
                DEVICES,
                source(),
                std::slice::from_ref(&a),
                &[a.clone(), b.clone()]
            ),
            install_peer(DEVICES, source(), &b)
        );
    }

    #[test]
    fn reconcile_removes_a_departed_peer() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        assert_eq!(
            reconcile(DEVICES, source(), &[a.clone(), b.clone()], &[a]),
            remove_peer(DEVICES, &b)
        );
    }

    #[test]
    fn a_peer_that_moves_to_a_new_underlay_keeps_its_mac_and_drops_its_old_flood_entry() {
        let have = peer(2, "10.244.2.0/24", "192.0.2.12");
        let want = peer(2, "10.244.2.0/24", "192.0.2.99");
        let mut expected = vec![remove_flood_entry(DEVICES.vxlan, have.underlay_address)];
        expected.extend(install_peer(DEVICES, source(), &want));
        assert_eq!(reconcile(DEVICES, source(), &[have], &[want]), expected);
    }

    #[test]
    fn a_peer_with_a_new_subnet_is_removed_then_installed_keeping_its_broadcast_entry() {
        let have = peer(2, "10.244.2.0/24", "192.0.2.12");
        let want = peer(2, "10.244.9.0/24", "192.0.2.12");
        let mut expected = remove_peer_entries(DEVICES, &have);
        expected.extend(install_peer(DEVICES, source(), &want));
        assert_eq!(reconcile(DEVICES, source(), &[have], &[want]), expected);
    }

    #[test]
    fn a_subnet_handed_to_a_new_peer_is_removed_before_it_is_installed() {
        let gone = peer(2, "10.244.2.0/24", "192.0.2.12");
        let new = peer(7, "10.244.2.0/24", "192.0.2.17");
        let mut expected = remove_peer(DEVICES, &gone);
        expected.extend(install_peer(DEVICES, source(), &new));
        assert_eq!(reconcile(DEVICES, source(), &[gone], &[new]), expected);
    }

    #[test]
    fn peers_swapping_subnets_are_both_removed_before_either_is_installed() {
        let a_have = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b_have = peer(3, "10.244.3.0/24", "192.0.2.13");
        let a_want = peer(2, "10.244.3.0/24", "192.0.2.12");
        let b_want = peer(3, "10.244.2.0/24", "192.0.2.13");
        let commands = reconcile(
            DEVICES,
            source(),
            &[a_have.clone(), b_have.clone()],
            &[a_want.clone(), b_want.clone()],
        );
        let mut expected = remove_peer_entries(DEVICES, &a_have);
        expected.extend(remove_peer_entries(DEVICES, &b_have));
        expected.extend(install_peer(DEVICES, source(), &a_want));
        expected.extend(install_peer(DEVICES, source(), &b_want));
        assert_eq!(commands, expected);
        // The last thing written for each subnet is its new owner's route.
        let last_route = |cidr: &str| {
            lines(&commands)
                .into_iter()
                .rev()
                .find(|line| {
                    line.starts_with(&format!("ip route replace {cidr} "))
                        || line.starts_with(&format!("ip route del {cidr} "))
                })
                .unwrap()
        };
        assert!(last_route("10.244.2.0/24").starts_with("ip route replace"));
        assert!(last_route("10.244.3.0/24").starts_with("ip route replace"));
    }

    #[test]
    fn a_broadcast_entry_shared_with_a_remaining_peer_is_kept() {
        let leaving = peer(2, "10.244.2.0/24", "192.0.2.12");
        let staying = peer(3, "10.244.3.0/24", "192.0.2.12");
        let commands = reconcile(
            DEVICES,
            source(),
            &[leaving.clone(), staying.clone()],
            std::slice::from_ref(&staying),
        );
        assert_eq!(commands, remove_peer_entries(DEVICES, &leaving));
        assert!(!lines(&commands)
            .iter()
            .any(|l| l.contains("00:00:00:00:00:00")));
    }

    #[test]
    fn a_moved_peer_keeps_a_broadcast_entry_another_peer_still_uses() {
        let have = peer(2, "10.244.2.0/24", "192.0.2.12");
        let want = peer(2, "10.244.2.0/24", "192.0.2.22");
        let other = peer(3, "10.244.3.0/24", "192.0.2.12");
        let commands = reconcile(
            DEVICES,
            source(),
            &[have, other.clone()],
            &[want.clone(), other],
        );
        assert_eq!(commands, install_peer(DEVICES, source(), &want));
    }

    #[test]
    fn two_departing_peers_sharing_an_underlay_remove_its_broadcast_entry_once() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.12");
        let commands = reconcile(DEVICES, source(), &[a.clone(), b.clone()], &[]);
        let mut expected = remove_peer_entries(DEVICES, &a);
        expected.push(remove_flood_entry(DEVICES.vxlan, a.underlay_address));
        expected.extend(remove_peer_entries(DEVICES, &b));
        assert_eq!(commands, expected);
    }

    #[test]
    fn route_destinations_have_their_host_bits_cleared() {
        let p = peer(2, "10.244.2.77/24", "192.0.2.12");
        let installed = lines(&install_peer(DEVICES, source(), &p));
        assert!(installed.contains(&"ip route replace 10.244.2.0/24 via 10.244.2.1 dev br-temps0 onlink src 10.244.1.1".to_string()), "{installed:?}");
        assert!(
            installed.iter().all(|l| !l.contains("10.244.2.77")),
            "{installed:?}"
        );
        let removed = lines(&remove_peer(DEVICES, &p));
        assert_eq!(removed[0], "ip route del 10.244.2.0/24 dev br-temps0");
        assert_eq!(
            bridge_mac(p.compute_cidr),
            bridge_mac("10.244.2.0/24".parse().unwrap())
        );
    }

    #[test]
    fn repair_removes_everything_a_failed_apply_may_have_left_and_reinstalls_the_desired_set() {
        let kept = peer(2, "10.244.2.0/24", "192.0.2.12");
        let half_added = peer(4, "10.244.4.0/24", "192.0.2.14");
        let half_moved = peer(3, "10.244.3.0/24", "192.0.2.23");
        let was = peer(3, "10.244.3.0/24", "192.0.2.13");
        // The node held `kept` and `was`, and failed moving to `kept`,
        // `half_moved` and `half_added`; the next snapshot is the old one.
        let seen = [
            kept.clone(),
            was.clone(),
            kept.clone(),
            half_moved.clone(),
            half_added.clone(),
        ];
        let desired = [kept.clone(), was.clone()];
        let commands = repair(DEVICES, source(), &seen, &desired);

        let mut expected = remove_peer_entries(DEVICES, &half_moved);
        expected.push(remove_flood_entry(
            DEVICES.vxlan,
            half_moved.underlay_address,
        ));
        expected.extend(remove_peer_entries(DEVICES, &half_added));
        expected.push(remove_flood_entry(
            DEVICES.vxlan,
            half_added.underlay_address,
        ));
        expected.extend(bootstrap(DEVICES, source(), &desired));
        assert_eq!(commands, expected);
    }

    #[test]
    fn reconcile_is_independent_of_input_order() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        let c = peer(4, "10.244.4.0/24", "192.0.2.14");
        assert_eq!(
            reconcile(
                DEVICES,
                source(),
                &[a.clone(), b.clone()],
                &[c.clone(), b.clone()]
            ),
            reconcile(DEVICES, source(), &[b.clone(), a], &[b, c]),
        );
    }
}
