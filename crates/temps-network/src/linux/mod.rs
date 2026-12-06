// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Linux kernel data-plane orchestration.
//!
//! This module is only compiled on Linux. It composes the lower-level
//! primitives (bridge, vxlan, route, firewall) into the public lifecycle
//! operations [`bootstrap`], [`reconcile_peers`], and [`teardown`] that
//! [`crate::NetworkManager`] calls into.

use crate::config::{NetworkConfig, NodeAlloc, Peer, Transport};
use crate::diff::{PeerDiff, RouteDiff};
use crate::error::NetworkError;
use crate::overlay_unicast;
use std::collections::HashSet;
use std::net::IpAddr;
use tracing::{debug, info, warn};
use uuid::Uuid;

pub mod bridge;
pub mod firewall;
pub mod inspect;
pub mod route;
pub mod sysctl;
pub mod unicast;
pub mod vxlan;

/// Full bring-up: ip_forward, bridge, transport device, peer FDB, routes,
/// firewall rules. Idempotent. `seen` are the peers whose entries the kernel
/// may still hold (those recorded, and any an apply that failed part-way may
/// have written): whatever of them is not in `peers` is removed. Returns the
/// peers laid out routed: those `previously` routed, updated by what this
/// node's ARP table shows ([`observe_layout`]).
pub async fn bootstrap(
    config: &NetworkConfig,
    alloc: &NodeAlloc,
    seen: &[Peer],
    peers: &[Peer],
    previously: &HashSet<Uuid>,
) -> crate::Result<HashSet<Uuid>> {
    sysctl::enable_ip_forward()?;

    let (handle, _conn) = open_handle().await?;

    bridge::ensure(&handle, &config.bridge_name, alloc, config).await?;
    // The firewall first: its forwarding rule admits routed overlay traffic,
    // and the MAC pinned next is what tells peers this node takes it. Pinned
    // first, a peer could switch to routing while the rule of an earlier
    // version (bridged frames only) still drops new connections, for as long
    // as the rest of bootstrap takes, or until the next one if it fails.
    firewall::install_baseline(config, alloc, peers).await?;
    // A fixed MAC, on every transport: left to the kernel, the bridge's MAC
    // follows its lowest-numbered port and changes when that container goes,
    // cutting every container on the node off from its gateway.
    unicast::ensure_bridge_mac(overlay_devices(config), alloc.compute_cidr).await?;

    let routed = match config.transport {
        Transport::Vxlan { vni, port } => {
            let routed = observe_layout(config, peers, previously).await;
            // Per peer: the broadcast entry, the unicast entries for its
            // bridge MAC and its route. Rewritten in full on every
            // bootstrap, so a VXLAN device just replaced gets them back,
            // after removing what any `seen` peer no longer wanted left.
            // See `crate::overlay_unicast`.
            let plan = overlay_unicast::repair(
                overlay_devices(config),
                local_source(alloc),
                seen,
                peers,
                &routed,
            );
            let ensured = vxlan::ensure(
                &handle,
                &config.vxlan_dev_name,
                &config.underlay_dev,
                alloc.underlay_address,
                vni,
                port,
                config.transport.bridge_mtu(config.underlay_mtu),
            )
            .await;
            restore_layout_on_failure(ensured, || unicast::apply(&plan)).await?;
            vxlan::enslave_to_bridge(&handle, &config.vxlan_dev_name, &config.bridge_name).await?;
            unicast::apply(&plan).await?;
            routed
        }
        Transport::Native => {
            // Packets flow over the underlay directly: each peer's subnet is
            // routed to its underlay address. As in `repair_peers`, a stale
            // route goes first: it may point at an old underlay address.
            for peer in seen.iter().filter(|peer| !peers.contains(peer)) {
                route::remove(&handle, peer.compute_cidr).await?;
            }
            for peer in peers {
                route::add_via_gateway(&handle, peer.compute_cidr, peer.underlay_address).await?;
            }
            HashSet::new()
        }
    };

    info!(
        bridge = %config.bridge_name,
        cidr = %alloc.compute_cidr,
        peers = peers.len(),
        routed = routed.len(),
        "linux network bootstrap complete"
    );
    Ok(routed)
}

/// When replacing the VXLAN device fails, `vxlan::ensure` puts the previous
/// device back with its broadcast entries only. Write the unicast layout
/// onto it too (`restore`) before reporting the failure, so the node does not
/// fall back to flooding until the next bootstrap succeeds.
async fn restore_layout_on_failure<T, F, Fut>(
    ensured: crate::Result<T>,
    restore: F,
) -> crate::Result<T>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = crate::Result<()>>,
{
    let error = match ensured {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    if let Err(restore_error) = restore().await {
        warn!(
            error = %restore_error,
            "could not restore the unicast layout on the previous VXLAN device"
        );
    }
    Err(error)
}

/// The peers to lay out routed: `previously`, updated by what this node's ARP
/// table shows ([`overlay_unicast::observe_routed`]). Peers not routed whose
/// gateway is not resolved yet are sent a datagram so the kernel resolves it
/// for the next call. Native transport has no layouts: empty. Never fails:
/// an unreadable table keeps `previously`.
pub async fn observe_layout(
    config: &NetworkConfig,
    peers: &[Peer],
    previously: &HashSet<Uuid>,
) -> HashSet<Uuid> {
    if !matches!(config.transport, Transport::Vxlan { .. }) {
        return HashSet::new();
    }
    let table = match unicast::read_arp_table().await {
        Ok(table) => table,
        Err(error) => {
            warn!(%error, "could not read the ARP table; peer layouts left as they were");
            return peers
                .iter()
                .filter(|peer| previously.contains(&peer.node_id))
                .map(|peer| peer.node_id)
                .collect();
        }
    };
    let routed = overlay_unicast::observe_routed(&table, &config.bridge_name, peers, previously);
    let unresolved =
        overlay_unicast::gateways_to_resolve(&table, &config.bridge_name, peers, &routed);
    unicast::resolve_gateways(&unresolved).await;
    routed
}

/// Apply peer changes idempotently. Returns true when the kernel state
/// changed.
pub async fn reconcile_peers(
    config: &NetworkConfig,
    alloc: &NodeAlloc,
    (current, routed_before): (&[Peer], &HashSet<Uuid>),
    (desired, routed_after): (&[Peer], &HashSet<Uuid>),
) -> crate::Result<bool> {
    let peer_diff = PeerDiff::compute(current, desired);
    let route_diff = RouteDiff::compute(current, desired);

    if peer_diff.is_noop() && route_diff.is_noop() && routed_before == routed_after {
        // Do not rewrite nftables every five seconds in production. The
        // generation marker lets us cheaply detect a flushed/replaced owned
        // table and atomically restore it only when drift occurred.
        if !firewall::baseline_is_current(config, alloc, desired).await? {
            firewall::install_baseline(config, alloc, desired).await?;
            info!("reconcile_peers repaired firewall drift");
        } else {
            debug!("reconcile_peers: nothing to do");
        }
        return Ok(false);
    }

    match config.transport {
        Transport::Vxlan { .. } => {
            unicast::apply(&overlay_unicast::reconcile(
                overlay_devices(config),
                local_source(alloc),
                (current, routed_before),
                (desired, routed_after),
            ))
            .await?;
        }
        Transport::Native => {
            let (handle, _conn) = open_handle().await?;
            for cidr in &route_diff.to_remove {
                route::remove(&handle, *cidr).await?;
            }
            for cidr in &route_diff.to_add {
                let gateway = desired
                    .iter()
                    .find(|p| p.compute_cidr == *cidr)
                    .map(|p| p.underlay_address)
                    .ok_or(NetworkError::InvalidConfig {
                        reason: format!("route diff added cidr {} with no matching peer", cidr),
                    })?;
                route::add_via_gateway(&handle, *cidr, gateway).await?;
            }
        }
    }

    firewall::install_baseline(config, alloc, desired).await?;

    info!(
        added = peer_diff.to_add.len(),
        removed = peer_diff.fdb_to_remove.len(),
        replaced = peer_diff.to_replace.len(),
        routes_added = route_diff.to_add.len(),
        routes_removed = route_diff.to_remove.len(),
        "reconcile_peers applied"
    );
    Ok(true)
}

/// Bring the kernel to `desired` after an apply that failed part-way, when
/// which of the entries of the peers in `seen` are written is unknown.
/// Removes what any `seen` peer not wanted as it is may have left, then
/// writes every desired peer in full, then the firewall. Idempotent.
pub async fn repair_peers(
    config: &NetworkConfig,
    alloc: &NodeAlloc,
    seen: &[Peer],
    desired: &[Peer],
    routed: &HashSet<Uuid>,
) -> crate::Result<()> {
    match config.transport {
        Transport::Vxlan { .. } => {
            unicast::apply(&overlay_unicast::repair(
                overlay_devices(config),
                local_source(alloc),
                seen,
                desired,
                routed,
            ))
            .await?;
        }
        Transport::Native => {
            let (handle, _conn) = open_handle().await?;
            // A stale route may point at an old underlay address, which an
            // add would keep (it exists): remove it first.
            for peer in seen.iter().filter(|peer| !desired.contains(peer)) {
                route::remove(&handle, peer.compute_cidr).await?;
            }
            for peer in desired {
                route::add_via_gateway(&handle, peer.compute_cidr, peer.underlay_address).await?;
            }
        }
    }
    firewall::install_baseline(config, alloc, desired).await?;
    info!(
        seen = seen.len(),
        desired = desired.len(),
        "repaired peer state after a partial apply"
    );
    Ok(())
}

/// The bridge and VXLAN device names the unicast plans address.
fn overlay_devices(config: &NetworkConfig) -> overlay_unicast::Devices<'_> {
    overlay_unicast::Devices {
        bridge: &config.bridge_name,
        vxlan: &config.vxlan_dev_name,
    }
}

/// The source of packets this host sends to a peer's subnet: its bridge
/// address, the gateway its containers use, which the peer routes back.
fn local_source(alloc: &NodeAlloc) -> Option<std::net::Ipv4Addr> {
    match alloc.bridge_address {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(_) => None,
    }
}

/// Tear down everything bootstrap created. Idempotent: each step succeeds
/// silently when the resource is already gone.
pub async fn teardown(config: &NetworkConfig) -> crate::Result<()> {
    let (handle, _conn) = open_handle().await?;

    // Order matters: firewall first (no orphan rules referencing missing
    // chains), then transport device, then bridge, then sysctl is left
    // alone (other software may rely on it).
    firewall::remove_baseline(config).await?;

    if let Transport::Vxlan { .. } = config.transport {
        vxlan::remove(&handle, &config.vxlan_dev_name).await?;
    }
    bridge::remove(&handle, &config.bridge_name).await?;

    info!(bridge = %config.bridge_name, "linux network torn down");
    Ok(())
}

/// Release the parts of an overlay that a renamed overlay on this host needs
/// for itself: the VXLAN device, which holds the cluster's VNI and UDP port,
/// and the peer routes through the old bridge, which would shadow the new
/// bridge's. The bridge and its Docker network stay, with whatever containers
/// are attached; they keep local connectivity until they are redeployed onto
/// the new overlay. Idempotent.
pub async fn release_transport(
    config: &NetworkConfig,
    peer_cidrs: &[ipnet::Ipv4Net],
) -> crate::Result<()> {
    let (handle, _conn) = open_handle().await?;
    for cidr in peer_cidrs {
        route::remove_via_dev(&handle, *cidr, &config.bridge_name).await?;
    }
    if let Transport::Vxlan { .. } = config.transport {
        vxlan::remove(&handle, &config.vxlan_dev_name).await?;
    }
    info!(
        bridge = %config.bridge_name,
        vxlan = %config.vxlan_dev_name,
        routes = peer_cidrs.len(),
        "released the previous overlay's VXLAN device and peer routes"
    );
    Ok(())
}

/// Auto-detect the underlay device from the host's IPv4 default route. See
/// [`route::default_route_device`] for why this replaces a hardcoded
/// `eth0` guess.
pub async fn detect_underlay_device() -> crate::Result<String> {
    let (handle, _conn) = open_handle().await?;
    route::default_route_device(&handle).await
}

/// Read the MTU advertised by the selected underlay link. The agent uses
/// this as the upper bound for its overlay instead of assuming Ethernet's
/// usual 1500-byte MTU; VLANs, WireGuard, and provider private networks often
/// expose a smaller value.
pub async fn detect_underlay_mtu(device: &str) -> crate::Result<u32> {
    let (handle, _conn) = open_handle().await?;
    bridge::link_mtu_by_name(&handle, device)
        .await?
        .ok_or_else(|| NetworkError::UnderlayMtuDetection {
            device: device.to_string(),
            reason: "interface does not exist or did not publish an MTU".to_string(),
        })
}

/// Resolve the Linux interface that owns `address`. The kernel's own address
/// table (`getifaddrs`) is used deliberately: it handles VLAN, bond and
/// WireGuard interfaces uniformly, while default-route discovery selects the
/// public NIC on many hosts. Read in-process, so it needs no `ip` binary and
/// no capability.
pub async fn detect_device_for_address(address: IpAddr) -> crate::Result<String> {
    use nix::sys::socket::SockaddrLike;

    let entries = nix::ifaddrs::getifaddrs().map_err(|error| NetworkError::UnderlayDetection {
        reason: format!("listing interface addresses: {error}"),
    })?;
    for entry in entries {
        let Some(owned) = entry.address.as_ref() else {
            continue;
        };
        let owned: Option<IpAddr> = match owned.family() {
            Some(nix::sys::socket::AddressFamily::Inet) => {
                owned.as_sockaddr_in().map(|a| IpAddr::V4(a.ip()))
            }
            Some(nix::sys::socket::AddressFamily::Inet6) => {
                owned.as_sockaddr_in6().map(|a| IpAddr::V6(a.ip()))
            }
            _ => None,
        };
        if owned == Some(address) {
            return Ok(entry.interface_name);
        }
    }
    Err(NetworkError::UnderlayDetection {
        reason: format!("no interface owns configured address {address}"),
    })
}

/// Reject overlay subnets that would shadow an existing host/VLAN/VPN route.
///
/// `routed` is what this host actually routes on the overlay: its own subnet
/// and every peer's (ADR 056). A route elsewhere in the cluster pool is not a
/// collision; a route over one of these subnets, or one covering it such as
/// `10.0.0.0/8`, is. Routes owned by the configured Temps bridge/VXLAN are
/// accepted so an idempotent restart can reconcile a running overlay.
pub async fn preflight_compute_routes(
    config: &NetworkConfig,
    routed: &[ipnet::Ipv4Net],
) -> crate::Result<()> {
    if routed.is_empty() {
        return Ok(());
    }
    match route_overlapping(routed, &[&config.bridge_name, &config.vxlan_dev_name]).await? {
        Some((subnet, existing_cidr, device)) => Err(NetworkError::HostRouteCollision {
            subnet,
            existing_cidr,
            device,
        }),
        None => Ok(()),
    }
}

/// Reject a WireGuard mesh pool that would shadow an existing host route.
/// The mesh interface's own connected route is accepted, so a restart of an
/// already-running mesh passes.
pub async fn preflight_mesh_routes(pool: ipnet::Ipv4Net) -> crate::Result<()> {
    match route_overlapping(&[pool], &[crate::mesh::MESH_INTERFACE]).await? {
        Some((_, existing_cidr, device)) => Err(NetworkError::MeshRouteCollision {
            pool,
            existing_cidr,
            device,
        }),
        None => Ok(()),
    }
}

/// The first IPv4 route (any table) overlapping one of `targets` that is not
/// on one of `owned_devices`, with the target it overlaps.
///
/// The dump is streamed: each route is judged as it arrives and the walk stops
/// at the first collision, so memory does not grow with the host's route count
/// (a router or VPN concentrator can carry hundreds of thousands).
async fn route_overlapping(
    targets: &[ipnet::Ipv4Net],
    owned_devices: &[&str],
) -> crate::Result<Option<(ipnet::Ipv4Net, ipnet::Ipv4Net, String)>> {
    let mut found = None;
    walk_unicast_routes(
        |existing| {
            targets.iter().find_map(|target| {
                overlapping_prefix(*target, Some(existing.network()), existing.prefix_len())
                    .map(|_| *target)
            })
        },
        |target, existing, device| match unowned_collision(existing, device, owned_devices) {
            Some((existing, device)) => {
                found = Some((target, existing, device));
                false
            }
            None => true,
        },
    )
    .await?;
    Ok(found)
}

/// Every unicast route on a device not in `owned_devices` that could collide
/// with a compute pool (RFC 1918, not default, not /32), for the occupied
/// ranges a node reports (ADR 056). Stops collecting at a bound well above
/// what is stored, so a full routing table cannot grow memory.
pub async fn occupied_routes(
    owned_devices: &[&str],
) -> crate::Result<Vec<crate::occupied::OccupiedRange>> {
    const COLLECT_BOUND: usize = crate::occupied::MAX_OCCUPIED_RANGES * 16;
    let mut ranges = Vec::new();
    walk_unicast_routes(
        |existing| crate::occupied::is_reportable(&existing).then_some(existing),
        |_, existing, device| {
            if let Some((cidr, device)) = unowned_collision(existing, device, owned_devices) {
                ranges.push(crate::occupied::OccupiedRange::route(cidr, device));
            }
            ranges.len() < COLLECT_BOUND
        },
    )
    .await?;
    Ok(ranges)
}

/// Stream every IPv4 unicast route (all tables). `select` judges the prefix
/// first (default and /32 routes never reach it) and returns a tag for the
/// routes worth a device lookup; `visit` receives the tag, the prefix and the
/// device and returns whether to keep walking.
async fn walk_unicast_routes<T>(
    mut select: impl FnMut(ipnet::Ipv4Net) -> Option<T>,
    mut visit: impl FnMut(T, ipnet::Ipv4Net, Option<&str>) -> bool,
) -> crate::Result<()> {
    use futures::TryStreamExt;
    use netlink_packet_route::route::{RouteAddress, RouteAttribute, RouteType};
    use rtnetlink::RouteMessageBuilder;
    use std::net::Ipv4Addr;

    let (handle, _conn) = open_handle().await?;
    let listing_error = |error: rtnetlink::Error| NetworkError::UnderlayDetection {
        reason: format!("listing ipv4 routes: {error}"),
    };

    // Table 0 (unspecified) asks for every table, as `ip route show table all`
    // does; the builder's default is the main table alone.
    let mut routes = handle
        .route()
        .get(RouteMessageBuilder::<Ipv4Addr>::new().table_id(0).build())
        .execute();

    while let Some(message) = routes.try_next().await.map_err(listing_error)? {
        // Only connected/static unicast routes can shadow a subnet. `local`,
        // `broadcast`, `multicast`, `unreachable` and friends are not routes
        // a packet to the overlay would take.
        if message.header.kind != RouteType::Unicast {
            continue;
        }
        let destination = message.attributes.iter().find_map(|attr| match attr {
            RouteAttribute::Destination(RouteAddress::Inet(address)) => Some(*address),
            _ => None,
        });
        let Some(existing) = route_prefix(destination, message.header.destination_prefix_length)
        else {
            continue;
        };
        // Judge the prefix first: almost every route on a busy host cannot
        // matter, and those never cost a device-name lookup.
        let Some(tag) = select(existing) else {
            continue;
        };
        let device = match message.attributes.iter().find_map(|attr| match attr {
            RouteAttribute::Oif(index) => Some(*index),
            _ => None,
        }) {
            Some(index) => bridge::link_name_by_index(&handle, index)
                .await
                .unwrap_or(None),
            None => None,
        };
        if !visit(tag, existing, device.as_deref()) {
            break;
        }
    }

    Ok(())
}

/// A route's destination as a network, or `None` for default and host (/32)
/// routes, which are never reported.
fn route_prefix(destination: Option<std::net::Ipv4Addr>, prefix_len: u8) -> Option<ipnet::Ipv4Net> {
    let destination = destination?;
    if prefix_len == 0 || prefix_len >= 32 {
        return None;
    }
    ipnet::Ipv4Net::new(destination, prefix_len).ok()
}

/// The route's prefix as a network when it overlaps `pool`, else `None`.
///
/// Default routes and host (/32) routes are never reported. That is what the
/// `ip route show` text this replaced did in effect (`default` is not a CIDR,
/// and a /32 is printed as a bare address), and a restart of an existing node
/// must keep passing exactly the checks it passed before.
fn overlapping_prefix(
    pool: ipnet::Ipv4Net,
    destination: Option<std::net::Ipv4Addr>,
    prefix_len: u8,
) -> Option<ipnet::Ipv4Net> {
    let destination = destination?;
    if prefix_len == 0 || prefix_len >= 32 {
        return None;
    }
    let existing = ipnet::Ipv4Net::new(destination, prefix_len).ok()?;
    let overlaps = pool.contains(&existing.network())
        || pool.contains(&existing.broadcast())
        || existing.contains(&pool.network())
        || existing.contains(&pool.broadcast());
    overlaps.then_some(existing)
}

/// An overlapping route is a collision unless it is on a device the caller
/// owns. A route whose device cannot be resolved is still a collision.
fn unowned_collision(
    existing: ipnet::Ipv4Net,
    device: Option<&str>,
    owned_devices: &[&str],
) -> Option<(ipnet::Ipv4Net, String)> {
    let device = device.unwrap_or("unknown");
    if owned_devices.contains(&device) {
        None
    } else {
        Some((existing, device.to_owned()))
    }
}

/// Helper that opens an rtnetlink connection and spawns its background task
/// onto the current tokio runtime, returning a usable handle.
async fn open_handle() -> crate::Result<(rtnetlink::Handle, tokio::task::JoinHandle<()>)> {
    let (conn, handle, _msgs) = rtnetlink::new_connection().map_err(|e| NetworkError::Io {
        op: "rtnetlink::new_connection",
        path: "(socket)".into(),
        reason: e.to_string(),
    })?;
    let task = tokio::spawn(async move {
        conn.await;
    });
    Ok((handle, task))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    type TestRoute = (Option<Ipv4Addr>, u8, Option<String>);

    /// The streaming check applied to a fixed list of routes.
    fn first_collision(
        pool: ipnet::Ipv4Net,
        owned_devices: &[&str],
        routes: &[TestRoute],
    ) -> Option<(ipnet::Ipv4Net, String)> {
        first_routed_collision(&[pool], owned_devices, routes)
            .map(|(_, existing, device)| (existing, device))
    }

    /// The same check against several routed subnets, as the overlay
    /// preflight runs it.
    fn first_routed_collision(
        targets: &[ipnet::Ipv4Net],
        owned_devices: &[&str],
        routes: &[TestRoute],
    ) -> Option<(ipnet::Ipv4Net, ipnet::Ipv4Net, String)> {
        routes.iter().find_map(|(destination, prefix_len, device)| {
            let existing = route_prefix(*destination, *prefix_len)?;
            let target = targets.iter().find_map(|target| {
                overlapping_prefix(*target, Some(existing.network()), existing.prefix_len())
                    .map(|_| *target)
            })?;
            let (existing, device) = unowned_collision(existing, device.as_deref(), owned_devices)?;
            Some((target, existing, device))
        })
    }

    #[test]
    fn a_route_elsewhere_in_the_pool_does_not_collide_with_routed_subnets() {
        // ADR 056: the pool is 10.202.0.0/16, this node routes its own /24
        // and one peer's. A Compose network at 10.202.9.0/24 is irrelevant.
        let routed: [ipnet::Ipv4Net; 2] = [
            "10.202.0.0/24".parse().unwrap(),
            "10.202.1.0/24".parse().unwrap(),
        ];
        let routes = [route("10.202.9.0/24", "br-f6051ccc7abf")];
        assert_eq!(
            first_routed_collision(&routed, &["br-temps0"], &routes),
            None
        );
    }

    #[test]
    fn a_route_over_the_own_or_a_peer_subnet_collides() {
        let routed: [ipnet::Ipv4Net; 2] = [
            "10.202.0.0/24".parse().unwrap(),
            "10.202.1.0/24".parse().unwrap(),
        ];
        let own = [route("10.202.0.0/24", "br-compose")];
        assert_eq!(
            first_routed_collision(&routed, &["br-temps0"], &own),
            Some((routed[0], routed[0], "br-compose".to_owned()))
        );
        let peer = [route("10.202.1.128/25", "tun0")];
        assert_eq!(
            first_routed_collision(&routed, &["br-temps0"], &peer),
            Some((
                routed[1],
                "10.202.1.128/25".parse().unwrap(),
                "tun0".to_owned()
            ))
        );
    }

    #[test]
    fn a_covering_route_collides_with_routed_subnets() {
        let routed: [ipnet::Ipv4Net; 1] = ["10.202.0.0/24".parse().unwrap()];
        let routes = [route("10.0.0.0/8", "wg-corp")];
        assert_eq!(
            first_routed_collision(&routed, &["br-temps0"], &routes),
            Some((
                routed[0],
                "10.0.0.0/8".parse().unwrap(),
                "wg-corp".to_owned()
            ))
        );
    }

    fn route(cidr: &str, device: &str) -> (Option<Ipv4Addr>, u8, Option<String>) {
        let net: ipnet::Ipv4Net = cidr.parse().unwrap();
        (
            Some(net.network()),
            net.prefix_len(),
            Some(device.to_owned()),
        )
    }

    #[test]
    fn a_route_inside_the_pool_is_reported_with_its_device() {
        let pool: ipnet::Ipv4Net = "10.201.0.0/16".parse().unwrap();
        let routes = [
            route("192.168.1.0/24", "eth0"),
            route("10.201.4.0/24", "tun0"),
        ];
        assert_eq!(
            first_collision(pool, &[], &routes),
            Some(("10.201.4.0/24".parse().unwrap(), "tun0".to_owned()))
        );
    }

    #[test]
    fn a_route_that_contains_the_pool_is_reported() {
        let pool: ipnet::Ipv4Net = "10.201.0.0/16".parse().unwrap();
        let routes = [route("10.0.0.0/8", "wg-corp")];
        assert_eq!(
            first_collision(pool, &[], &routes),
            Some(("10.0.0.0/8".parse().unwrap(), "wg-corp".to_owned()))
        );
    }

    #[test]
    fn routes_on_owned_devices_are_accepted_so_a_restart_passes() {
        let pool: ipnet::Ipv4Net = "10.201.0.0/16".parse().unwrap();
        let routes = [route("10.201.0.0/16", "temps-wg0")];
        assert_eq!(first_collision(pool, &["temps-wg0"], &routes), None);
    }

    #[test]
    fn default_and_host_routes_do_not_count() {
        let pool: ipnet::Ipv4Net = "10.201.0.0/16".parse().unwrap();
        let routes = [
            (None, 0, Some("eth0".to_owned())),
            (Some(Ipv4Addr::UNSPECIFIED), 0, Some("eth0".to_owned())),
            (
                Some(Ipv4Addr::new(10, 201, 0, 7)),
                32,
                Some("tun0".to_owned()),
            ),
        ];
        assert_eq!(first_collision(pool, &[], &routes), None);
    }

    #[test]
    fn a_route_without_a_resolvable_device_is_still_a_collision() {
        let pool: ipnet::Ipv4Net = "10.201.0.0/16".parse().unwrap();
        let routes = [(Some(Ipv4Addr::new(10, 201, 0, 0)), 24, None)];
        assert_eq!(
            first_collision(pool, &["temps-wg0"], &routes),
            Some(("10.201.0.0/24".parse().unwrap(), "unknown".to_owned()))
        );
    }

    #[tokio::test]
    async fn loopback_owns_its_address() {
        assert_eq!(
            detect_device_for_address("127.0.0.1".parse().unwrap())
                .await
                .unwrap(),
            "lo"
        );
    }

    #[tokio::test]
    async fn an_unowned_address_is_reported_as_such() {
        let error = detect_device_for_address("203.0.113.77".parse().unwrap())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("203.0.113.77"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn listing_routes_needs_no_ip_binary() {
        // A pool no sane host routes: the dump must succeed and find nothing
        // overlapping, which also exercises the rtnetlink path end to end.
        let pool: ipnet::Ipv4Net = "240.77.0.0/24".parse().unwrap();
        assert_eq!(route_overlapping(&[pool], &[]).await.unwrap(), None);
        // The occupied-range walk must also succeed without the ip binary.
        occupied_routes(&[]).await.unwrap();
    }
}

#[cfg(test)]
mod layout_restore_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn a_failed_device_replacement_restores_the_layout_and_reports_the_failure() {
        let restored = AtomicUsize::new(0);
        let failure = NetworkError::Vxlan {
            device: "vxlan-temps0".into(),
            reason: "replacement refused".into(),
        };
        let result = restore_layout_on_failure(Err::<u32, _>(failure), || async {
            restored.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert_eq!(
            restored.load(Ordering::SeqCst),
            1,
            "the layout is written back"
        );
        assert!(
            matches!(result, Err(NetworkError::Vxlan { ref reason, .. }) if reason == "replacement refused"),
            "the original failure is reported: {result:?}"
        );

        // A restore that fails too still reports the original failure.
        let result = restore_layout_on_failure(
            Err::<u32, _>(NetworkError::Vxlan {
                device: "vxlan-temps0".into(),
                reason: "replacement refused".into(),
            }),
            || async {
                Err(NetworkError::OverlayCommand {
                    command: "bridge fdb replace".into(),
                    reason: "no device".into(),
                })
            },
        )
        .await;
        assert!(matches!(result, Err(NetworkError::Vxlan { .. })));
    }

    #[tokio::test]
    async fn a_successful_ensure_restores_nothing() {
        let restored = AtomicUsize::new(0);
        let index = restore_layout_on_failure(Ok(7u32), || async {
            restored.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(index, 7, "the device index is passed through");
        assert_eq!(restored.load(Ordering::SeqCst), 0);
    }
}
