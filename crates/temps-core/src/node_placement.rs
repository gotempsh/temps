// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Why a worker that is online cannot take deployments.
//!
//! One rule for every place that picks a node or shows one: both schedulers,
//! Compose placement, failover, the node API and registration. It reads only
//! what the node row already holds (its address and its last heartbeat).

use std::fmt;
use std::net::IpAddr;

use serde::Serialize;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// Share of the disk that must be free for a worker to take deployments, up
/// to [`MAX_REQUIRED_FREE_BYTES`]. An image pull, a container layer and its
/// logs need some room; below this the container runtime fails with "no space
/// left on device", or the app does, in ways that never name the disk.
const REQUIRED_FREE_PERCENT: u64 = 5;

/// Free space that is always enough, however large the disk is: 5% of a
/// multi-terabyte disk is plenty of room, not a full disk.
const MAX_REQUIRED_FREE_BYTES: u64 = 2 * GIB;

/// Root filesystems smaller than this say nothing about where containers are
/// stored: an image-based OS reports its read-only root as a few megabytes,
/// always 100% used. Read as "no disk data".
const MIN_MEANINGFUL_TOTAL_BYTES: u64 = GIB;

/// Why an online worker is passed over when placing a workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum NodePlacementBlock {
    /// The last heartbeat reported almost no free disk.
    DiskFull {
        free_bytes: u64,
        total_bytes: u64,
        required_free_bytes: u64,
    },
    /// App ports are never published on the address the node is reached at.
    AddressNotPrivate { address: String },
}

impl NodePlacementBlock {
    /// Stable code for clients.
    pub fn code(&self) -> &'static str {
        match self {
            NodePlacementBlock::DiskFull { .. } => "NodeDiskFull",
            NodePlacementBlock::AddressNotPrivate { .. } => "NodeAddressNotPrivate",
        }
    }
}

/// Phrased to follow the node's name: "'worker-2' has almost no free disk …".
impl fmt::Display for NodePlacementBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodePlacementBlock::DiskFull {
                free_bytes,
                total_bytes,
                required_free_bytes,
            } => write!(
                f,
                "has almost no free disk ({} free of {}; deployments need at least {}): free \
                 some space on it and it is used again after its next heartbeat",
                HumanBytes(*free_bytes),
                HumanBytes(*total_bytes),
                HumanBytes(*required_free_bytes)
            ),
            NodePlacementBlock::AddressNotPrivate { address } => write!(
                f,
                "is reached at '{address}', which is not a private address, and app ports are \
                 never published outside a private network: {PRIVATE_ADDRESS_REMEDY}"
            ),
        }
    }
}

/// How to give a worker an address Temps can publish app ports on.
pub const PRIVATE_ADDRESS_REMEDY: &str =
    "turn on the WireGuard mesh in Settings > Worker Nodes > Over the internet, or join the \
     worker again with --private-address set to its IP on a network it shares with the control \
     plane (10.x.x.x, 172.16-31.x.x, 192.168.x.x or an IPv6 unique local address)";

struct HumanBytes(u64);

impl fmt::Display for HumanBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 >= GIB {
            write!(f, "{:.1} GiB", self.0 as f64 / GIB as f64)
        } else {
            write!(f, "{} MiB", self.0 / MIB)
        }
    }
}

/// Free disk a worker with a disk of `total_bytes` needs to take deployments.
pub fn required_free_bytes(total_bytes: u64) -> u64 {
    (total_bytes / 100 * REQUIRED_FREE_PERCENT).min(MAX_REQUIRED_FREE_BYTES)
}

/// The disk block for a heartbeat `capacity` object (`disk_used_bytes`,
/// `disk_total_bytes`). A worker that reports no disk data stays eligible:
/// either key missing, or a total of `0`, which is what an agent that could
/// not read its disks sends.
pub fn disk_block(capacity: &serde_json::Value) -> Option<NodePlacementBlock> {
    let bytes = |key: &str| {
        capacity
            .get(key)
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| value as u64)
    };
    let used = bytes("disk_used_bytes")?;
    let total = bytes("disk_total_bytes")?;
    if total < MIN_MEANINGFUL_TOTAL_BYTES {
        return None;
    }
    let free = total.saturating_sub(used);
    let required = required_free_bytes(total);
    (free < required).then_some(NodePlacementBlock::DiskFull {
        free_bytes: free,
        total_bytes: total,
        required_free_bytes: required,
    })
}

/// Whether an app container's port may be published on `ip` on a worker:
/// private, unique-local, loopback or link-local, so never an address the
/// internet can reach. The deploy step refuses every other address; the
/// schedulers and registration apply the same rule so nothing is sent there
/// only to be refused.
pub fn is_publishable_worker_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback() || ip.is_unicast_link_local(),
    }
}

/// The address block for the address a node's workloads are published on
/// (`nodes::Model::data_address`: its mesh address when it has one and joined
/// with a public one). Like the deploy step, refuses what is not a bare IP.
pub fn address_block(data_address: &str) -> Option<NodePlacementBlock> {
    let publishable = data_address
        .parse::<IpAddr>()
        .is_ok_and(is_publishable_worker_ip);
    (!publishable).then(|| NodePlacementBlock::AddressNotPrivate {
        address: data_address.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn capacity(free: u64, total: u64) -> serde_json::Value {
        json!({ "disk_used_bytes": total - free, "disk_total_bytes": total })
    }

    #[test]
    fn a_worker_without_disk_data_is_never_blocked() {
        for capacity in [
            json!({}),
            serde_json::Value::Null,
            json!({ "cpu_percent": 4.0 }),
            json!({ "disk_used_bytes": 10 }),
            json!({ "disk_total_bytes": 10 * GIB }),
            // An agent that could not list its disks.
            json!({ "disk_used_bytes": 0, "disk_total_bytes": 0 }),
            json!({ "disk_used_bytes": "full", "disk_total_bytes": "full" }),
            json!({ "disk_used_bytes": -1, "disk_total_bytes": 10 * GIB }),
        ] {
            assert_eq!(disk_block(&capacity), None, "{capacity}");
        }
    }

    #[test]
    fn a_tiny_read_only_root_is_not_a_full_disk() {
        // A composefs root: a few megabytes, always 100% used.
        assert_eq!(disk_block(&capacity(0, 8 * MIB)), None);
    }

    #[test]
    fn the_threshold_is_five_percent_up_to_two_gib() {
        // 20 GiB disk: 1 GiB.
        assert_eq!(required_free_bytes(20 * GIB) / MIB, 1023);
        assert!(disk_block(&capacity(GIB - 2 * MIB, 20 * GIB)).is_some());
        assert_eq!(disk_block(&capacity(GIB, 20 * GIB)), None);
        // 4 TiB disk: 2 GiB, not 200 GiB.
        assert_eq!(required_free_bytes(4096 * GIB), 2 * GIB);
        assert_eq!(disk_block(&capacity(2 * GIB, 4096 * GIB)), None);
        assert!(disk_block(&capacity(2 * GIB - 1, 4096 * GIB)).is_some());
    }

    #[test]
    fn a_full_disk_says_how_much_is_free_and_what_to_do() {
        let block = disk_block(&capacity(0, 40 * GIB)).expect("a full disk blocks");
        assert_eq!(block.code(), "NodeDiskFull");
        assert_eq!(
            block.to_string(),
            "has almost no free disk (0 MiB free of 40.0 GiB; deployments need at least 2.0 \
             GiB): free some space on it and it is used again after its next heartbeat"
        );
        // A float report (the control plane's own sampler) reads the same.
        assert!(disk_block(&json!({
            "disk_used_bytes": 42_949_672_960.0,
            "disk_total_bytes": 42_949_672_960.0,
        }))
        .is_some());
    }

    #[test]
    fn only_an_address_the_deploy_step_publishes_on_is_accepted() {
        for address in [
            "10.0.0.5",
            "172.16.4.2",
            "192.168.1.5",
            "127.0.0.1",
            "169.254.1.1",
            "fd00::5",
            "::1",
            "fe80::1",
        ] {
            assert_eq!(address_block(address), None, "{address}");
        }
        for address in [
            "203.0.113.10",
            "8.8.8.8",
            // Carrier-grade NAT, which overlay VPNs use: shared, not private.
            "100.64.0.7",
            "172.32.0.1",
            "2001:db8::10",
            "0.0.0.0",
            "worker.example.com",
            "10.0.0.5:3100",
            "",
        ] {
            let block = address_block(address).expect("not publishable");
            assert_eq!(block.code(), "NodeAddressNotPrivate");
            let message = block.to_string();
            assert!(message.contains(&format!("'{address}'")), "{message}");
            assert!(message.contains("--private-address"), "{message}");
            assert!(message.contains("WireGuard mesh"), "{message}");
        }
    }
}
