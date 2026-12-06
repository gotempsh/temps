// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Configuration types — pure data, no kernel calls.
//!
//! These types are shared between the control plane (which allocates them
//! and ships them over the wire) and the worker-side [`crate::NetworkManager`]
//! (which consumes them to drive the kernel data plane).

use ipnet::Ipv4Net;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use uuid::Uuid;

use crate::NetworkError;

/// How traffic is carried between worker nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// VXLAN encapsulation over UDP. Universal — works through cloud
    /// firewalls, multi-AZ, and across DCs as long as the chosen UDP port is
    /// reachable. Adds ~50 bytes of overhead per packet, so the bridge MTU
    /// should be the underlay MTU minus 50.
    Vxlan {
        /// VXLAN Network Identifier. All nodes in a Temps cluster must use
        /// the same VNI to be on the same overlay.
        vni: u32,
        /// UDP destination port. The IANA-assigned VXLAN port is 4789.
        port: u16,
    },

    /// No encapsulation — kernel routes compute CIDRs natively over the underlay.
    /// Only works when every node has a route to every other node's compute CIDR
    /// (typically: same L2 segment or a cloud private network where you
    /// disable source/dest checks).
    Native,
}

/// The VXLAN network ID every cluster used before ADR 062, and the one a
/// node uses when its control plane sends none.
pub const DEFAULT_VXLAN_VNI: u32 = 42;

/// The IANA-assigned VXLAN UDP port.
pub const DEFAULT_VXLAN_PORT: u16 = 4789;

/// VNIs are 24-bit.
pub const MAX_VXLAN_VNI: u32 = 0x00FF_FFFF;

/// Lowest VNI handed to a cluster at random (ADR 062): small values are the
/// ones other tools and hand-made overlays pick.
pub const MIN_RANDOM_VXLAN_VNI: u32 = 4096;

/// A random VXLAN network ID for a cluster (ADR 062), in
/// `MIN_RANDOM_VXLAN_VNI..=MAX_VXLAN_VNI` and never `avoid`.
pub fn random_vxlan_vni(avoid: u32) -> u32 {
    let span = u128::from(MAX_VXLAN_VNI - MIN_RANDOM_VXLAN_VNI + 1);
    loop {
        // A v4 UUID carries 122 random bits from the OS generator.
        let random = Uuid::new_v4().as_u128();
        let vni = MIN_RANDOM_VXLAN_VNI + (random % span) as u32;
        if vni != avoid && vni != DEFAULT_VXLAN_VNI {
            return vni;
        }
    }
}

/// The lowest VXLAN UDP port accepted from the control plane. The mesh
/// firewall admits the overlay's port from every mesh peer, so a privileged
/// port (DNS on 53, say) would expose a host service to them.
pub const MIN_VXLAN_PORT: u16 = 1024;

/// Check a VXLAN network ID and port received from elsewhere: the VNI is
/// 24-bit and non-zero, and the port is unprivileged.
pub fn validate_vxlan(vni: u32, port: u16) -> crate::Result<()> {
    if vni == 0 || vni > MAX_VXLAN_VNI {
        return Err(NetworkError::InvalidConfig {
            reason: format!("VXLAN network ID {vni} is outside 1..={MAX_VXLAN_VNI}"),
        });
    }
    if port < MIN_VXLAN_PORT {
        return Err(NetworkError::InvalidConfig {
            reason: format!(
                "VXLAN UDP port {port} is below {MIN_VXLAN_PORT}: the mesh firewall would admit a \
                 privileged port from every mesh peer"
            ),
        });
    }
    Ok(())
}

impl Transport {
    /// The default VXLAN transport: network ID 42 on UDP 4789.
    pub const DEFAULT_VXLAN: Self = Self::Vxlan {
        vni: DEFAULT_VXLAN_VNI,
        port: DEFAULT_VXLAN_PORT,
    };

    /// Recommended bridge MTU for this transport, given an underlay MTU.
    pub fn bridge_mtu(&self, underlay_mtu: u32) -> u32 {
        match self {
            // VXLAN header (8) + outer UDP (8) + outer IPv4 (20) + outer Ethernet (14) = 50.
            // We don't subtract the inner Ethernet because the bridge sees the inner frame.
            Transport::Vxlan { .. } => underlay_mtu.saturating_sub(50),
            Transport::Native => underlay_mtu,
        }
    }
}

/// Resources allocated to a single node by the control-plane allocator.
///
/// This is the per-node configuration the control plane hands the worker on
/// startup or when the cluster reconfigures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeAlloc {
    /// Which node this allocation is for. Used for logging/telemetry only —
    /// the kernel layer does not care.
    pub node_id: Uuid,
    /// CIDR this node uses for container IPs. Other nodes route this CIDR
    /// to us via the transport.
    pub compute_cidr: Ipv4Net,
    /// Address the node should assign to its bridge: the first host of
    /// `compute_cidr`, which is what the allocator assigns and what
    /// [`NetworkConfig::validate_with`] requires over VXLAN. There peers
    /// route this node's subnet through that address without being told it
    /// (`crate::overlay_unicast`), and `Peer` does not carry it.
    pub bridge_address: IpAddr,
    /// Address other nodes use to reach this one over the underlay. For
    /// Hetzner private networks this is the private IP; for public-internet
    /// deployments it is the routable public IP.
    pub underlay_address: IpAddr,
}

/// One peer node, as seen from the local node's perspective.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub node_id: Uuid,
    pub compute_cidr: Ipv4Net,
    pub underlay_address: IpAddr,
}

/// Cluster-wide network configuration. One row in the `network_config`
/// table when this lands behind the control plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkConfig {
    /// Name of the Linux bridge to create on each node. Defaults to
    /// `br-temps0` to make it obvious in `ip link` output.
    pub bridge_name: String,
    /// Name of the Docker bridge network that owns the bridge. Defaults to
    /// `temps0`.
    pub docker_network_name: String,
    /// Transport mode for cross-node traffic.
    pub transport: Transport,
    /// MTU of the underlay network. Defaults to 1500 (standard Ethernet).
    /// Agents replace this default with the selected interface's actual MTU
    /// before constructing the manager.
    pub underlay_mtu: u32,
    /// Name of the underlay network device VXLAN should use as its parent
    /// (e.g. `eth0`, `enp1s0`, `bond0`). Ignored for [`Transport::Native`].
    pub underlay_dev: String,
    /// Name of the VXLAN device. Defaults to `vxlan-temps0`.
    pub vxlan_dev_name: String,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            bridge_name: crate::OverlayNames::default().bridge,
            docker_network_name: crate::OverlayNames::default().docker_network,
            transport: Transport::DEFAULT_VXLAN,
            underlay_mtu: 1500,
            underlay_dev: "eth0".into(),
            vxlan_dev_name: crate::OverlayNames::default().vxlan,
        }
    }
}

/// Validate an interface name against the allowlist `^[a-zA-Z0-9._@:-]{1,15}$`.
///
/// This is the exact set the Linux kernel permits minus characters that could
/// break nft or iptables script literals (notably `"`, which terminates an
/// nft string literal, and whitespace/`/`, which the kernel never allows
/// anyway). Validation here is the single gate for all three device-name
/// fields; render call sites do not need to re-check.
fn validate_interface_name(name: &str, field: &str) -> crate::Result<()> {
    if name.is_empty() {
        return Err(NetworkError::InvalidConfig {
            reason: format!("{field} must not be empty"),
        });
    }
    // Linux IFNAMSIZ is 16 bytes including the trailing NUL, so the
    // human-visible cap is 15. Catch this here rather than letting netlink
    // fail with a less obvious error.
    if name.len() > 15 {
        return Err(NetworkError::InvalidConfig {
            reason: format!(
                "{field} '{}' exceeds the 15-character interface-name limit",
                name
            ),
        });
    }
    // Allow only characters safe for nft/iptables script interpolation.
    let all_safe = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b':' | b'-'));
    if !all_safe {
        return Err(NetworkError::InvalidConfig {
            reason: format!(
                "{field} '{}' contains characters not allowed in nft/iptables scripts; \
                 interface names must match [a-zA-Z0-9._@:-]",
                name
            ),
        });
    }
    Ok(())
}

impl NetworkConfig {
    /// The same config on the overlay named `names` (ADR 059): the Docker
    /// network, bridge and VXLAN device all follow the overlay network name.
    pub fn with_overlay_names(mut self, names: &crate::OverlayNames) -> Self {
        self.docker_network_name = names.docker_network.clone();
        self.bridge_name = names.bridge.clone();
        self.vxlan_dev_name = names.vxlan.clone();
        self
    }

    /// The host-side names this config uses.
    pub fn overlay_names(&self) -> crate::OverlayNames {
        crate::OverlayNames {
            docker_network: self.docker_network_name.clone(),
            bridge: self.bridge_name.clone(),
            vxlan: self.vxlan_dev_name.clone(),
        }
    }

    /// Validate the config in isolation (without considering peers).
    ///
    /// Per-peer validation lives in [`Self::validate_with`].
    pub fn validate(&self) -> crate::Result<()> {
        // validate_interface_name checks non-empty, <=15 chars, and the
        // allowlist [a-zA-Z0-9._@:-]. The allowlist closes the structural
        // gap where a '"' in an interface name would terminate an nft string
        // literal when the name is interpolated unescaped.
        validate_interface_name(&self.bridge_name, "bridge_name")?;
        validate_interface_name(&self.vxlan_dev_name, "vxlan_dev_name")?;

        if self.docker_network_name.is_empty() {
            return Err(NetworkError::InvalidConfig {
                reason: "docker_network_name must not be empty".into(),
            });
        }
        let minimum_underlay_mtu = match self.transport {
            Transport::Vxlan { .. } => 1330,
            Transport::Native => 1280,
        };
        if self.underlay_mtu < minimum_underlay_mtu {
            return Err(NetworkError::InvalidConfig {
                reason: format!(
                    "underlay_mtu {} is below the minimum {} required by {:?}",
                    self.underlay_mtu, minimum_underlay_mtu, self.transport
                ),
            });
        }
        if let Transport::Vxlan { port, .. } = self.transport {
            if port == 0 {
                return Err(NetworkError::InvalidConfig {
                    reason: "vxlan port must not be zero".into(),
                });
            }
            // Covers empty, too-long, and unsafe characters in one call.
            validate_interface_name(&self.underlay_dev, "underlay_dev")?;
        }
        Ok(())
    }

    /// Validate the config in the context of an allocation and peer list.
    pub fn validate_with(&self, alloc: &NodeAlloc, peers: &[Peer]) -> crate::Result<()> {
        self.validate()?;

        // The bridge address must live inside the node's own compute CIDR, otherwise
        // containers won't be able to reach their default gateway.
        let bridge_v4 = match alloc.bridge_address {
            IpAddr::V4(v4) => v4,
            IpAddr::V6(_) => {
                return Err(NetworkError::InvalidConfig {
                    reason: "ipv6 bridge addresses are not yet supported".into(),
                })
            }
        };
        if !alloc.compute_cidr.contains(&bridge_v4) {
            return Err(NetworkError::InvalidConfig {
                reason: format!(
                    "bridge_address {} is not inside compute_cidr {}",
                    alloc.bridge_address, alloc.compute_cidr
                ),
            });
        }
        // Over VXLAN every peer routes this subnet through its first host,
        // the address the allocator always assigns
        // (`allocator::bridge_address_for`); a bridge on any other address
        // would leave this node unreachable. Native transport routes the
        // subnet to the underlay address, so the bridge may sit anywhere.
        let first_host = crate::overlay_unicast::gateway(alloc.compute_cidr);
        if matches!(self.transport, Transport::Vxlan { .. }) && bridge_v4 != first_host {
            return Err(NetworkError::InvalidConfig {
                reason: format!(
                    "bridge_address {} must be the first host of compute_cidr {} ({}): \
                     peers route the subnet through that address",
                    alloc.bridge_address, alloc.compute_cidr, first_host
                ),
            });
        }

        // A node appears once: its entries are keyed by node ID, so a second
        // entry would make one of them unreachable or remove the other.
        let mut node_ids = std::collections::HashSet::with_capacity(peers.len());
        for peer in peers {
            if !node_ids.insert(peer.node_id) {
                return Err(NetworkError::InvalidPeer {
                    node_id: peer.node_id,
                    reason: "peer list contains this node more than once".into(),
                });
            }
        }

        // No peer may overlap our own CIDR.
        for peer in peers {
            if cidrs_overlap(&peer.compute_cidr, &alloc.compute_cidr) {
                return Err(NetworkError::InvalidPeer {
                    node_id: peer.node_id,
                    reason: format!(
                        "peer compute_cidr {} overlaps local compute_cidr {}",
                        peer.compute_cidr, alloc.compute_cidr
                    ),
                });
            }
            if peer.node_id == alloc.node_id {
                return Err(NetworkError::InvalidPeer {
                    node_id: peer.node_id,
                    reason: "peer list contains the local node — strip self-entries on the control plane".into(),
                });
            }
        }

        // No two peers may share a CIDR.
        for (i, a) in peers.iter().enumerate() {
            for b in &peers[i + 1..] {
                if cidrs_overlap(&a.compute_cidr, &b.compute_cidr) {
                    return Err(NetworkError::InvalidPeer {
                        node_id: b.node_id,
                        reason: format!(
                            "peer compute_cidr {} overlaps another peer's compute_cidr {}",
                            b.compute_cidr, a.compute_cidr
                        ),
                    });
                }
            }
        }

        Ok(())
    }
}

/// Two CIDRs overlap iff one contains the other's network address.
pub(crate) fn cidrs_overlap(a: &Ipv4Net, b: &Ipv4Net) -> bool {
    a.contains(&b.network()) || b.contains(&a.network())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::str::FromStr;

    #[test]
    fn a_random_network_id_is_large_24_bit_and_avoids_the_given_one() {
        for _ in 0..1000 {
            let vni = random_vxlan_vni(5000);
            assert!((MIN_RANDOM_VXLAN_VNI..=MAX_VXLAN_VNI).contains(&vni));
            assert_ne!(vni, 5000);
            assert_ne!(vni, DEFAULT_VXLAN_VNI);
        }
    }

    #[test]
    fn received_network_ids_and_ports_are_checked() {
        assert!(validate_vxlan(42, 4789).is_ok());
        assert!(validate_vxlan(MAX_VXLAN_VNI, MIN_VXLAN_PORT).is_ok());
        assert!(
            validate_vxlan(42, 53).is_err(),
            "a privileged port is refused"
        );
        assert!(validate_vxlan(0, 4789).is_err());
        assert!(validate_vxlan(MAX_VXLAN_VNI + 1, 4789).is_err());
        assert!(validate_vxlan(42, 0).is_err());
    }

    fn alloc(cidr: &str, bridge: &str) -> NodeAlloc {
        NodeAlloc {
            node_id: Uuid::nil(),
            compute_cidr: Ipv4Net::from_str(cidr).unwrap(),
            bridge_address: IpAddr::V4(Ipv4Addr::from_str(bridge).unwrap()),
            underlay_address: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        }
    }

    fn peer(node_id: u128, cidr: &str, underlay: &str) -> Peer {
        Peer {
            node_id: Uuid::from_u128(node_id),
            compute_cidr: Ipv4Net::from_str(cidr).unwrap(),
            underlay_address: IpAddr::V4(Ipv4Addr::from_str(underlay).unwrap()),
        }
    }

    #[test]
    fn vxlan_mtu_subtracts_overhead() {
        let t = Transport::Vxlan { vni: 1, port: 4789 };
        assert_eq!(t.bridge_mtu(1500), 1450);
    }

    #[test]
    fn native_mtu_is_underlay_mtu() {
        assert_eq!(Transport::Native.bridge_mtu(1500), 1500);
    }

    #[test]
    fn config_validates_default() {
        NetworkConfig::default().validate().unwrap();
    }

    #[test]
    fn config_rejects_long_iface_name() {
        let c = NetworkConfig {
            bridge_name: "this-is-too-long-for-linux".into(),
            ..NetworkConfig::default()
        };
        let err = c.validate().unwrap_err();
        assert!(matches!(err, NetworkError::InvalidConfig { .. }));
    }

    #[test]
    fn config_rejects_bridge_name_with_double_quote() {
        // '"' is permitted by the Linux kernel but terminates an nft string
        // literal when interpolated unescaped inside iifname "...".
        let c = NetworkConfig {
            bridge_name: "br-\"bad".into(),
            ..NetworkConfig::default()
        };
        assert!(matches!(
            c.validate().unwrap_err(),
            NetworkError::InvalidConfig { .. }
        ));
    }

    #[test]
    fn config_rejects_underlay_dev_with_space() {
        let c = NetworkConfig {
            underlay_dev: "eth 0".into(),
            ..NetworkConfig::default()
        };
        assert!(matches!(
            c.validate().unwrap_err(),
            NetworkError::InvalidConfig { .. }
        ));
    }

    #[test]
    fn config_rejects_vxlan_dev_name_with_slash() {
        let c = NetworkConfig {
            vxlan_dev_name: "vxlan/bad".into(),
            ..NetworkConfig::default()
        };
        assert!(matches!(
            c.validate().unwrap_err(),
            NetworkError::InvalidConfig { .. }
        ));
    }

    #[test]
    fn config_accepts_valid_interface_name_chars() {
        // All character classes in the allowlist [a-zA-Z0-9._@:-] in one name.
        let c = NetworkConfig {
            bridge_name: "br0._@:-".into(),
            ..NetworkConfig::default()
        };
        c.validate().unwrap();
    }

    #[test]
    fn config_rejects_low_mtu() {
        let c = NetworkConfig {
            underlay_mtu: 1000,
            ..NetworkConfig::default()
        };
        assert!(matches!(
            c.validate().unwrap_err(),
            NetworkError::InvalidConfig { .. }
        ));
    }

    #[test]
    fn vxlan_rejects_mtu_that_leaves_an_overlay_below_ipv6_minimum() {
        let c = NetworkConfig {
            underlay_mtu: 1329,
            ..NetworkConfig::default()
        };
        assert!(matches!(
            c.validate().unwrap_err(),
            NetworkError::InvalidConfig { .. }
        ));
    }

    #[test]
    fn vxlan_accepts_minimum_mtu_with_encapsulation_overhead() {
        let c = NetworkConfig {
            underlay_mtu: 1330,
            ..NetworkConfig::default()
        };
        c.validate().unwrap();
        assert_eq!(c.transport.bridge_mtu(c.underlay_mtu), 1280);
    }

    #[test]
    fn validate_with_rejects_a_bridge_off_the_first_host() {
        let cfg = NetworkConfig::default();
        let a = alloc("172.20.5.0/24", "172.20.5.254");
        let err = cfg.validate_with(&a, &[]).unwrap_err();
        assert!(
            err.to_string()
                .contains("must be the first host of compute_cidr 172.20.5.0/24 (172.20.5.1)"),
            "{err}"
        );
        cfg.validate_with(&alloc("172.20.5.0/24", "172.20.5.1"), &[])
            .unwrap();
    }

    #[test]
    fn validate_with_accepts_any_bridge_host_for_native_transport() {
        let cfg = NetworkConfig {
            transport: Transport::Native,
            ..NetworkConfig::default()
        };
        cfg.validate_with(&alloc("172.20.5.0/24", "172.20.5.254"), &[])
            .unwrap();
    }

    #[test]
    fn validate_with_rejects_a_peer_listed_twice() {
        let cfg = NetworkConfig::default();
        let a = alloc("172.20.5.0/24", "172.20.5.1");
        let first = peer(2, "172.20.6.0/24", "10.0.0.2");
        let again = Peer {
            compute_cidr: "172.20.7.0/24".parse().unwrap(),
            underlay_address: "10.0.0.3".parse().unwrap(),
            ..first.clone()
        };
        let err = cfg.validate_with(&a, &[first, again]).unwrap_err();
        assert!(
            matches!(&err, NetworkError::InvalidPeer { node_id, .. } if *node_id == uuid::Uuid::from_u128(2)),
            "{err}"
        );
        assert!(err.to_string().contains("more than once"), "{err}");
    }

    #[test]
    fn validate_with_rejects_bridge_outside_cidr() {
        let cfg = NetworkConfig::default();
        let a = alloc("172.20.5.0/24", "172.20.6.1");
        assert!(matches!(
            cfg.validate_with(&a, &[]).unwrap_err(),
            NetworkError::InvalidConfig { .. }
        ));
    }

    #[test]
    fn validate_with_rejects_overlapping_peer_cidr() {
        let cfg = NetworkConfig::default();
        let a = alloc("172.20.5.0/24", "172.20.5.1");
        let p = peer(2, "172.20.5.128/25", "10.0.0.2");
        assert!(matches!(
            cfg.validate_with(&a, &[p]).unwrap_err(),
            NetworkError::InvalidPeer { .. }
        ));
    }

    #[test]
    fn validate_with_rejects_self_peer() {
        let cfg = NetworkConfig::default();
        let a = alloc("172.20.5.0/24", "172.20.5.1");
        let mut p = peer(0, "172.20.6.0/24", "10.0.0.2");
        p.node_id = a.node_id;
        assert!(matches!(
            cfg.validate_with(&a, &[p]).unwrap_err(),
            NetworkError::InvalidPeer { .. }
        ));
    }

    #[test]
    fn validate_with_rejects_duplicate_peer_cidrs() {
        let cfg = NetworkConfig::default();
        let a = alloc("172.20.5.0/24", "172.20.5.1");
        let p1 = peer(2, "172.20.6.0/24", "10.0.0.2");
        let p2 = peer(3, "172.20.6.0/24", "10.0.0.3");
        assert!(matches!(
            cfg.validate_with(&a, &[p1, p2]).unwrap_err(),
            NetworkError::InvalidPeer { .. }
        ));
    }

    #[test]
    fn validate_with_accepts_disjoint_peers() {
        let cfg = NetworkConfig::default();
        let a = alloc("172.20.5.0/24", "172.20.5.1");
        let peers = vec![
            peer(2, "172.20.6.0/24", "10.0.0.2"),
            peer(3, "172.20.7.0/24", "10.0.0.3"),
        ];
        cfg.validate_with(&a, &peers).unwrap();
    }

    #[test]
    fn cidrs_overlap_detects_subset() {
        let a = Ipv4Net::from_str("172.20.0.0/16").unwrap();
        let b = Ipv4Net::from_str("172.20.5.0/24").unwrap();
        assert!(cidrs_overlap(&a, &b));
        assert!(cidrs_overlap(&b, &a));
    }

    #[test]
    fn cidrs_overlap_detects_disjoint() {
        let a = Ipv4Net::from_str("172.20.5.0/24").unwrap();
        let b = Ipv4Net::from_str("172.20.6.0/24").unwrap();
        assert!(!cidrs_overlap(&a, &b));
    }

    #[test]
    fn config_roundtrips_through_json() {
        let c = NetworkConfig::default();
        let s = serde_json::to_string(&c).unwrap();
        let back: NetworkConfig = serde_json::from_str(&s).unwrap();
        assert_eq!(c, back);
    }
}
