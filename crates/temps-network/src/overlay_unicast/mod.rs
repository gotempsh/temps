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
//!   ([`set_unknown_unicast_flood`]): with every remote destination pinned,
//!   an unknown MAC can only be a local workload that has gone.
//!
//! Clusters upgrade one node at a time, so each peer gets the routed layout
//! only once it is seen to have it: its gateway resolves, in this node's ARP
//! table, to the MAC derived from its subnet ([`observe_routed`]). A peer
//! still on an earlier version keeps the layout it expects, its subnet routed
//! straight onto the bridge ([`PeerLayout::Bridged`]), and unknown unicast
//! keeps flooding while any peer is in that state, so no connection to an
//! earlier node breaks mid-upgrade. When that peer upgrades, its new bridge
//! MAC is announced with a gratuitous ARP, the next reconcile sees it, and
//! its route moves to its gateway. A peer whose gateway has not been resolved
//! yet is sent a packet so it will be ([`gateways_to_resolve`]).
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
//! each, and changes only when a peer joins, leaves, moves or is first seen
//! routed. Reading the ARP table each reconcile is one file read. Containers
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

/// How this node routes a peer's subnet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerLayout {
    /// Through the peer's gateway, so frames carry the peer's bridge MAC and
    /// reach it alone. Only for a peer confirmed to have that MAC.
    Routed,
    /// Straight onto the bridge, as before this layout existed: this node
    /// resolves the peer's containers itself and frames carry their MACs.
    /// Kept for a peer that has not been seen with its derived bridge MAC,
    /// such as one still running an earlier version during an upgrade.
    Bridged,
}

/// The layout for `peer` given the peers confirmed routed.
pub fn layout_of(routed: &HashSet<Uuid>, peer: &Peer) -> PeerLayout {
    if routed.contains(&peer.node_id) {
        PeerLayout::Routed
    } else {
        PeerLayout::Bridged
    }
}

/// Whether every one of `peers` is confirmed routed, which is when unknown
/// unicast no longer needs to reach the VXLAN port.
pub fn all_routed(routed: &HashSet<Uuid>, peers: &[Peer]) -> bool {
    peers.iter().all(|peer| routed.contains(&peer.node_id))
}

/// The route to `peer`'s subnet in `layout`. `local_source` is this node's
/// bridge address, the source of packets the host itself sends to the peer.
pub fn peer_route(
    devices: Devices<'_>,
    local_source: Option<Ipv4Addr>,
    peer: &Peer,
    layout: PeerLayout,
) -> KernelCommand {
    let cidr = route_destination(peer.compute_cidr);
    let via = gateway(peer.compute_cidr).to_string();
    let mut route = vec!["route", "replace", &cidr];
    if layout == PeerLayout::Routed {
        route.extend(["via", &via]);
    }
    route.extend(["dev", devices.bridge]);
    if layout == PeerLayout::Routed {
        route.push("onlink");
    }
    let source = local_source.map(|address| address.to_string());
    if let Some(source) = source.as_deref() {
        route.extend(["src", source]);
    }
    KernelCommand::new(Program::Ip, &route)
}

/// Everything that makes `peer` reachable from this node, forwarding entries
/// before the route so the first packet routed to the peer already has a
/// unicast path. Every command replaces what it finds, so it also repairs and
/// moves (a new underlay address). The unicast entries are written in either
/// layout: they are unused until the peer is routed, and ready when it is.
pub fn install_peer(
    devices: Devices<'_>,
    local_source: Option<Ipv4Addr>,
    peer: &Peer,
    layout: PeerLayout,
) -> Vec<KernelCommand> {
    let mac = bridge_mac(peer.compute_cidr).to_string();
    let underlay = peer.underlay_address.to_string();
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
        peer_route(devices, local_source, peer, layout),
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

/// Whether the bridge floods unknown unicast out of the VXLAN port.
///
/// Off once every peer is routed: every frame this node then sends to a peer
/// is addressed to the peer's bridge MAC, which has a static entry, so a
/// destination the bridge does not know is local, such as a workload that
/// just left whose address the host still has a neighbour entry for.
/// Flooded to the VXLAN device, that frame would be copied to every peer.
/// On while any peer is bridged: frames to that peer's containers carry MACs
/// the bridge only learns, and they must still get out when the learned
/// entry has expired. Broadcast (ARP) floods either way.
pub fn set_unknown_unicast_flood(devices: Devices<'_>, on: bool) -> KernelCommand {
    KernelCommand::new(
        Program::Bridge,
        &[
            "link",
            "set",
            "dev",
            devices.vxlan,
            "flood",
            if on { "on" } else { "off" },
        ],
    )
}

/// The commands that bring a fresh or restarted node to `peers`, each in the
/// layout `routed` gives it. Flooding is turned on before anything else when
/// a peer is bridged, and off only after every route is in place.
pub fn bootstrap(
    devices: Devices<'_>,
    local_source: Option<Ipv4Addr>,
    peers: &[Peer],
    routed: &HashSet<Uuid>,
) -> Vec<KernelCommand> {
    let flood_off = all_routed(routed, peers);
    let mut commands = Vec::new();
    if !flood_off {
        commands.push(set_unknown_unicast_flood(devices, true));
    }
    for peer in peers {
        commands.extend(install_peer(
            devices,
            local_source,
            peer,
            layout_of(routed, peer),
        ));
    }
    if flood_off {
        commands.push(set_unknown_unicast_flood(devices, false));
    }
    commands
}

/// The commands that move a node from peer set `current`, laid out by
/// `routed_before`, to `desired`, laid out by `routed_after`.
///
/// Every removal runs before any install, so a subnet that changes hands in
/// one snapshot (handed from a departed peer to a new one, or swapped between
/// two peers) is removed from its old owner first and stays routed to its new
/// one. An unchanged peer whose layout changed gets its route rewritten;
/// one whose layout did not produces nothing.
///
/// Each of `current` and `desired` names a node once: peers are matched by
/// node ID, and a repeated one would have its entries removed and not put
/// back. [`crate::config::NetworkConfig::validate_with`] rejects such a list.
pub fn reconcile(
    devices: Devices<'_>,
    local_source: Option<Ipv4Addr>,
    (current, routed_before): (&[Peer], &HashSet<Uuid>),
    (desired, routed_after): (&[Peer], &HashSet<Uuid>),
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
    let mut installs: Vec<&Peer> = Vec::new();
    let mut relayouts: Vec<&Peer> = Vec::new();
    for want in desired {
        if current_by_id.get(&want.node_id) != Some(&want) {
            installs.push(want);
        } else if layout_of(routed_before, want) != layout_of(routed_after, want) {
            relayouts.push(want);
        }
    }
    stale.sort_by_key(|(peer, _)| peer.node_id);
    installs.sort_by_key(|peer| peer.node_id);
    relayouts.sort_by_key(|peer| peer.node_id);

    let flood_was_off = all_routed(routed_before, current);
    let flood_off = all_routed(routed_after, desired);
    let mut commands = Vec::new();
    if flood_was_off && !flood_off {
        commands.push(set_unknown_unicast_flood(devices, true));
    }
    commands.extend(removals(devices, stale, desired));
    for peer in installs {
        commands.extend(install_peer(
            devices,
            local_source,
            peer,
            layout_of(routed_after, peer),
        ));
    }
    for peer in relayouts {
        commands.push(peer_route(
            devices,
            local_source,
            peer,
            layout_of(routed_after, peer),
        ));
    }
    if !flood_was_off && flood_off {
        commands.push(set_unknown_unicast_flood(devices, false));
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
    routed: &HashSet<Uuid>,
) -> Vec<KernelCommand> {
    let mut stale: Vec<&Peer> = seen.iter().filter(|peer| !desired.contains(peer)).collect();
    stale.sort_by_key(|peer| (peer.node_id, peer.compute_cidr, peer.underlay_address));
    stale.dedup();
    let mut commands = removals(
        devices,
        stale.into_iter().map(|peer| (peer, StaleState::Everything)),
        desired,
    );
    commands.extend(bootstrap(devices, local_source, desired, routed));
    commands
}

/// A peer's gateway as this node's ARP table (`/proc/net/arp`) shows it on
/// the overlay bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GatewaySighting {
    /// Resolved to the MAC derived from the peer's subnet: the peer runs the
    /// routed layout.
    Derived,
    /// Resolved to another MAC: the peer's bridge MAC is still the kernel's
    /// pick, so it runs an earlier version.
    Other,
    /// Not resolved (no entry, or resolution not complete).
    Unknown,
}

fn sighting(arp_table: &str, bridge: &str, peer: &Peer) -> GatewaySighting {
    let gateway = gateway(peer.compute_cidr).to_string();
    let derived = bridge_mac(peer.compute_cidr).to_string();
    for line in arp_table.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [address, _hw_type, flags, mac, _mask, device] = fields[..] else {
            continue;
        };
        if address != gateway || device != bridge {
            continue;
        }
        // ATF_COM: the entry holds a resolved address.
        let complete = u32::from_str_radix(flags.trim_start_matches("0x"), 16)
            .is_ok_and(|flags| flags & 0x2 != 0);
        if !complete {
            return GatewaySighting::Unknown;
        }
        return if mac.eq_ignore_ascii_case(&derived) {
            GatewaySighting::Derived
        } else {
            GatewaySighting::Other
        };
    }
    GatewaySighting::Unknown
}

/// The peers to route, from this node's ARP table (`/proc/net/arp`).
///
/// A peer advertises the routed layout by the MAC on its bridge: it is the
/// one derived from its subnet only once the peer runs a version that sets
/// it, and with it the static entries and routing that layout needs. A peer
/// whose gateway resolves to that MAC is routed; one whose gateway resolves
/// to another (a downgrade, or never upgraded) is not; one with no resolved
/// entry keeps what `previously` says, so an entry the kernel has aged out
/// does not flip a peer back.
pub fn observe_routed(
    arp_table: &str,
    bridge: &str,
    peers: &[Peer],
    previously: &HashSet<Uuid>,
) -> HashSet<Uuid> {
    peers
        .iter()
        .filter(|peer| match sighting(arp_table, bridge, peer) {
            GatewaySighting::Derived => true,
            GatewaySighting::Other => false,
            GatewaySighting::Unknown => previously.contains(&peer.node_id),
        })
        .map(|peer| peer.node_id)
        .collect()
}

/// The routed confirmations of `routed` (made against the peers in
/// `previous`) that still hold for `peers`: those of peers whose subnet, and
/// so whose gateway, is unchanged. A peer that comes back with another
/// subnet is a gateway this node has not seen answer yet, possibly from a
/// node on an earlier version, so it starts bridged (with unknown unicast
/// flooding to it) until its new gateway answers with the derived MAC.
/// A peer whose underlay address alone changed keeps its confirmation: the
/// layout is the node's version, which a move does not change.
pub fn confirmations_to_carry(
    previous: &[Peer],
    routed: &HashSet<Uuid>,
    peers: &[Peer],
) -> HashSet<Uuid> {
    let previous_subnets: HashMap<Uuid, Ipv4Net> = previous
        .iter()
        .map(|peer| (peer.node_id, peer.compute_cidr))
        .collect();
    peers
        .iter()
        .filter(|peer| routed.contains(&peer.node_id))
        .filter(|peer| previous_subnets.get(&peer.node_id) == Some(&peer.compute_cidr))
        .map(|peer| peer.node_id)
        .collect()
}

/// Gateways of peers not routed yet whose address this node has not
/// resolved: sending them a packet makes the kernel resolve it, so the next
/// [`observe_routed`] can tell whether they run the routed layout.
pub fn gateways_to_resolve(
    arp_table: &str,
    bridge: &str,
    peers: &[Peer],
    routed: &HashSet<Uuid>,
) -> Vec<Ipv4Addr> {
    peers
        .iter()
        .filter(|peer| !routed.contains(&peer.node_id))
        .filter(|peer| sighting(arp_table, bridge, peer) == GatewaySighting::Unknown)
        .map(|peer| gateway(peer.compute_cidr))
        .collect()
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

    fn everyone(peers: &[Peer]) -> HashSet<Uuid> {
        peers.iter().map(|peer| peer.node_id).collect()
    }

    /// Reconcile with every peer routed before and after: the layout and
    /// the flooding stay as they are.
    fn rec(current: &[Peer], desired: &[Peer]) -> Vec<KernelCommand> {
        let all: HashSet<Uuid> = everyone(current)
            .union(&everyone(desired))
            .copied()
            .collect();
        reconcile(DEVICES, source(), (current, &all), (desired, &all))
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
            lines(&install_peer(DEVICES, source(), &p, PeerLayout::Routed)),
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
        let route = install_peer(DEVICES, None, &p, PeerLayout::Routed)
            .pop()
            .unwrap()
            .to_string();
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
        for command in install_peer(DEVICES, source(), &p, PeerLayout::Routed) {
            assert!(!command.failure_is_absence("No such device"), "{command}");
        }
    }

    #[test]
    fn bootstrap_with_every_peer_routed_stops_unknown_unicast_flooding_last() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        let peers = [a.clone(), b.clone()];
        let commands = bootstrap(DEVICES, source(), &peers, &everyone(&peers));
        let mut expected = install_peer(DEVICES, source(), &a, PeerLayout::Routed);
        expected.extend(install_peer(DEVICES, source(), &b, PeerLayout::Routed));
        expected.push(set_unknown_unicast_flood(DEVICES, false));
        assert_eq!(commands, expected);
        assert_eq!(
            commands.last().unwrap().to_string(),
            "bridge link set dev vxlan-temps0 flood off"
        );
    }

    #[test]
    fn bootstrap_keeps_flooding_and_the_bridged_route_for_a_peer_not_seen_routed() {
        let new = peer(2, "10.244.2.0/24", "192.0.2.12");
        let old = peer(3, "10.244.3.0/24", "192.0.2.13");
        let commands = bootstrap(
            DEVICES,
            source(),
            &[new.clone(), old.clone()],
            &everyone(std::slice::from_ref(&new)),
        );
        let mut expected = vec![set_unknown_unicast_flood(DEVICES, true)];
        expected.extend(install_peer(DEVICES, source(), &new, PeerLayout::Routed));
        expected.extend(install_peer(DEVICES, source(), &old, PeerLayout::Bridged));
        assert_eq!(commands, expected);
        assert_eq!(
            commands.last().unwrap().to_string(),
            "ip route replace 10.244.3.0/24 dev br-temps0 src 10.244.1.1",
            "the earlier version's route, unchanged"
        );
    }

    #[test]
    fn a_peer_seen_routed_gets_its_route_moved_and_flooding_stops_when_it_was_the_last() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        let peers = [a.clone(), b.clone()];
        let before = everyone(std::slice::from_ref(&a));
        let after = everyone(&peers);
        assert_eq!(
            lines(&reconcile(
                DEVICES,
                source(),
                (&peers, &before),
                (&peers, &after)
            )),
            vec![
                "ip route replace 10.244.3.0/24 via 10.244.3.1 dev br-temps0 onlink src 10.244.1.1",
                "bridge link set dev vxlan-temps0 flood off",
            ]
        );
        // A downgrade goes back the other way, flooding first.
        assert_eq!(
            lines(&reconcile(
                DEVICES,
                source(),
                (&peers, &after),
                (&peers, &before)
            )),
            vec![
                "bridge link set dev vxlan-temps0 flood on",
                "ip route replace 10.244.3.0/24 dev br-temps0 src 10.244.1.1",
            ]
        );
    }

    #[test]
    fn a_new_peer_not_seen_routed_turns_flooding_back_on_before_its_install() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        let routed = everyone(std::slice::from_ref(&a));
        let commands = reconcile(
            DEVICES,
            source(),
            (std::slice::from_ref(&a), &routed),
            (&[a.clone(), b.clone()], &routed),
        );
        let mut expected = vec![set_unknown_unicast_flood(DEVICES, true)];
        expected.extend(install_peer(DEVICES, source(), &b, PeerLayout::Bridged));
        assert_eq!(commands, expected);
    }

    const ARP_HEADER: &str =
        "IP address       HW type     Flags       HW address            Mask     Device\n";

    #[test]
    fn a_peer_is_routed_once_its_gateway_resolves_to_its_derived_mac() {
        let new = peer(2, "10.244.2.0/24", "192.0.2.12");
        let old = peer(3, "10.244.3.0/24", "192.0.2.13");
        let silent = peer(4, "10.244.4.0/24", "192.0.2.14");
        let elsewhere = peer(5, "10.244.5.0/24", "192.0.2.15");
        let pending = peer(6, "10.244.6.0/24", "192.0.2.16");
        let table = format!(
            "{ARP_HEADER}\
             10.244.2.1       0x1         0x2         02:74:0a:f4:02:00     *        br-temps0\n\
             10.244.3.1       0x1         0x2         6a:1f:00:aa:bb:cc     *        br-temps0\n\
             10.244.5.1       0x1         0x2         02:74:0a:f4:05:00     *        eth0\n\
             10.244.6.1       0x1         0x0         00:00:00:00:00:00     *        br-temps0\n"
        );
        let peers = [
            new.clone(),
            old.clone(),
            silent.clone(),
            elsewhere.clone(),
            pending.clone(),
        ];
        let routed = observe_routed(&table, "br-temps0", &peers, &HashSet::new());
        assert_eq!(routed, everyone(std::slice::from_ref(&new)));

        // No entry, or an unresolved one, keeps what was known; a resolved
        // entry with another MAC (a downgrade) does not.
        let previously = everyone(&peers);
        let routed = observe_routed(&table, "br-temps0", &peers, &previously);
        assert_eq!(
            routed,
            everyone(&[
                new.clone(),
                silent.clone(),
                elsewhere.clone(),
                pending.clone()
            ])
        );

        // Only unrouted peers without a resolved gateway are probed.
        assert_eq!(
            gateways_to_resolve(
                &table,
                "br-temps0",
                &peers,
                &everyone(std::slice::from_ref(&new))
            ),
            vec![
                Ipv4Addr::new(10, 244, 4, 1),
                Ipv4Addr::new(10, 244, 5, 1),
                Ipv4Addr::new(10, 244, 6, 1)
            ]
        );
    }

    #[test]
    fn a_confirmation_is_carried_only_for_an_unchanged_gateway() {
        let kept = peer(2, "10.244.2.0/24", "192.0.2.12");
        let moved = peer(3, "10.244.3.0/24", "192.0.2.13");
        let resubnetted = peer(4, "10.244.4.0/24", "192.0.2.14");
        let bridged = peer(5, "10.244.5.0/24", "192.0.2.15");
        let previous = [
            kept.clone(),
            moved.clone(),
            resubnetted.clone(),
            bridged.clone(),
        ];
        let routed = everyone(&[kept.clone(), moved.clone(), resubnetted.clone()]);

        let moved_now = peer(3, "10.244.3.0/24", "192.0.2.33");
        let resubnetted_now = peer(4, "10.244.9.0/24", "192.0.2.14");
        let newcomer = peer(6, "10.244.6.0/24", "192.0.2.16");
        let peers = [
            kept.clone(),
            moved_now.clone(),
            resubnetted_now.clone(),
            bridged.clone(),
            newcomer.clone(),
        ];
        let carried = confirmations_to_carry(&previous, &routed, &peers);
        assert_eq!(carried, everyone(&[kept.clone(), moved_now.clone()]));

        // With no ARP entry for the new gateway yet, the re-subnetted peer is
        // bridged, so unknown unicast keeps flooding to it, and its new
        // gateway is probed.
        let routed = observe_routed(ARP_HEADER, "br-temps0", &peers, &carried);
        assert_eq!(routed, everyone(&[kept, moved_now]));
        assert!(!all_routed(&routed, &peers));
        assert!(
            gateways_to_resolve(ARP_HEADER, "br-temps0", &peers, &routed)
                .contains(&Ipv4Addr::new(10, 244, 9, 1))
        );
    }

    #[test]
    fn an_unchanged_peer_set_needs_no_commands() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        assert!(rec(std::slice::from_ref(&a), std::slice::from_ref(&a)).is_empty());
    }

    #[test]
    fn reconcile_adds_a_new_peer() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        assert_eq!(
            rec(std::slice::from_ref(&a), &[a.clone(), b.clone()]),
            install_peer(DEVICES, source(), &b, PeerLayout::Routed)
        );
    }

    #[test]
    fn reconcile_removes_a_departed_peer() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        assert_eq!(rec(&[a.clone(), b.clone()], &[a]), remove_peer(DEVICES, &b));
    }

    #[test]
    fn a_peer_that_moves_to_a_new_underlay_keeps_its_mac_and_drops_its_old_flood_entry() {
        let have = peer(2, "10.244.2.0/24", "192.0.2.12");
        let want = peer(2, "10.244.2.0/24", "192.0.2.99");
        let mut expected = vec![remove_flood_entry(DEVICES.vxlan, have.underlay_address)];
        expected.extend(install_peer(DEVICES, source(), &want, PeerLayout::Routed));
        assert_eq!(rec(&[have], &[want]), expected);
    }

    #[test]
    fn a_peer_with_a_new_subnet_is_removed_then_installed_keeping_its_broadcast_entry() {
        let have = peer(2, "10.244.2.0/24", "192.0.2.12");
        let want = peer(2, "10.244.9.0/24", "192.0.2.12");
        let mut expected = remove_peer_entries(DEVICES, &have);
        expected.extend(install_peer(DEVICES, source(), &want, PeerLayout::Routed));
        assert_eq!(rec(&[have], &[want]), expected);
    }

    #[test]
    fn a_subnet_handed_to_a_new_peer_is_removed_before_it_is_installed() {
        let gone = peer(2, "10.244.2.0/24", "192.0.2.12");
        let new = peer(7, "10.244.2.0/24", "192.0.2.17");
        let mut expected = remove_peer(DEVICES, &gone);
        expected.extend(install_peer(DEVICES, source(), &new, PeerLayout::Routed));
        assert_eq!(rec(&[gone], &[new]), expected);
    }

    #[test]
    fn peers_swapping_subnets_are_both_removed_before_either_is_installed() {
        let a_have = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b_have = peer(3, "10.244.3.0/24", "192.0.2.13");
        let a_want = peer(2, "10.244.3.0/24", "192.0.2.12");
        let b_want = peer(3, "10.244.2.0/24", "192.0.2.13");
        let commands = rec(
            &[a_have.clone(), b_have.clone()],
            &[a_want.clone(), b_want.clone()],
        );
        let mut expected = remove_peer_entries(DEVICES, &a_have);
        expected.extend(remove_peer_entries(DEVICES, &b_have));
        expected.extend(install_peer(DEVICES, source(), &a_want, PeerLayout::Routed));
        expected.extend(install_peer(DEVICES, source(), &b_want, PeerLayout::Routed));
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
        let commands = rec(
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
        let commands = rec(&[have, other.clone()], &[want.clone(), other]);
        assert_eq!(
            commands,
            install_peer(DEVICES, source(), &want, PeerLayout::Routed)
        );
    }

    #[test]
    fn two_departing_peers_sharing_an_underlay_remove_its_broadcast_entry_once() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.12");
        let commands = rec(&[a.clone(), b.clone()], &[]);
        let mut expected = remove_peer_entries(DEVICES, &a);
        expected.push(remove_flood_entry(DEVICES.vxlan, a.underlay_address));
        expected.extend(remove_peer_entries(DEVICES, &b));
        assert_eq!(commands, expected);
    }

    #[test]
    fn route_destinations_have_their_host_bits_cleared() {
        let p = peer(2, "10.244.2.77/24", "192.0.2.12");
        let installed = lines(&install_peer(DEVICES, source(), &p, PeerLayout::Routed));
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
        let commands = repair(DEVICES, source(), &seen, &desired, &everyone(&desired));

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
        expected.extend(bootstrap(DEVICES, source(), &desired, &everyone(&desired)));
        assert_eq!(commands, expected);
    }

    #[test]
    fn reconcile_is_independent_of_input_order() {
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        let c = peer(4, "10.244.4.0/24", "192.0.2.14");
        assert_eq!(
            rec(&[a.clone(), b.clone()], &[c.clone(), b.clone()]),
            rec(&[b.clone(), a], &[b, c]),
        );
    }
}
