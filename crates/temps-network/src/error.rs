// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Error type for `temps-network`.
//!
//! Following the project-wide error-handling rules: every variant carries
//! identifying context (interface name, peer node id, CIDR, etc.) so a single
//! line in a log file is enough to reproduce the failure.

use ipnet::Ipv4Net;
use thiserror::Error;
use uuid::Uuid;

/// Errors returned by the `temps-network` crate.
///
/// Variants are split by *what* failed and *where*. Callers (e.g. a future
/// `temps-node-agent` integration) match on these to decide whether to retry, log
/// and continue, or propagate to the control plane.
#[derive(Debug, Error)]
pub enum NetworkError {
    // ----- platform / preconditions -----
    /// Kernel data-plane operations were requested on a non-Linux host.
    #[error(
        "network data-plane operations are only supported on Linux (current target: {target})"
    )]
    UnsupportedPlatform { target: &'static str },

    // ----- link / bridge -----
    /// `rtnetlink` failed while creating, modifying, or deleting a link.
    #[error("netlink operation '{op}' on link '{link}' failed: {reason}")]
    Netlink {
        op: &'static str,
        link: String,
        reason: String,
    },

    /// A bridge or device with the requested name already exists but with
    /// configuration that conflicts with what we want.
    #[error(
        "interface '{name}' exists but its configuration conflicts with the desired state: {reason}"
    )]
    InterfaceConflict { name: String, reason: String },

    // ----- transport -----
    /// VXLAN device creation or FDB management failed.
    #[error("vxlan transport error on '{device}': {reason}")]
    Vxlan { device: String, reason: String },

    /// Another VXLAN device on this host holds the network ID and port this
    /// overlay needs (ADR 062). `diagnosis` names the holder, what is
    /// attached to it, the commands that remove it and the alternative.
    #[error("{diagnosis}")]
    VxlanIdInUse {
        device: String,
        holder: String,
        vni: u32,
        port: u16,
        diagnosis: String,
    },

    /// An `ip` or `bridge` command that keeps overlay unicast frames on the
    /// path to the one node hosting their destination failed.
    #[error("overlay unicast forwarding command `{command}` failed: {reason}")]
    OverlayCommand { command: String, reason: String },

    // ----- routes -----
    /// Adding or removing a route failed.
    #[error("route operation '{op}' for {cidr} via {via} failed: {reason}")]
    Route {
        op: &'static str,
        cidr: Ipv4Net,
        via: String,
        reason: String,
    },

    /// No interface in a container's network namespace has an address in
    /// the overlay gateway's /24, so its peer routes cannot be installed.
    #[error(
        "no interface in the network namespace of container pid {pid} has an address beside \
         overlay gateway {gateway}; its overlay peer routes were not installed"
    )]
    ContainerOverlayInterfaceMissing { pid: i32, gateway: String },

    /// Some of a container's overlay peer routes could not be written or
    /// removed; every prefix was still attempted.
    #[error(
        "{op} failed for {failed} of {total} overlay peer routes via {gateway} in the network \
         namespace of container pid {pid}: {reasons}"
    )]
    ContainerRoutesIncomplete {
        op: &'static str,
        pid: i32,
        gateway: String,
        failed: usize,
        total: usize,
        reasons: String,
    },

    /// Auto-detecting the underlay device (the interface carrying the
    /// default route) failed. Callers fall back to an operator-supplied
    /// override or a hardcoded default and log this reason.
    #[error("could not auto-detect underlay device from the default route: {reason}")]
    UnderlayDetection { reason: String },

    /// Reading the MTU from the selected underlay device failed. Building a
    /// VXLAN with a guessed MTU is unsafe because Linux rejects an overlay
    /// larger than its parent and a too-large path MTU causes silent packet
    /// loss on provider networks such as Hetzner vSwitch.
    #[error("could not detect MTU for underlay device '{device}': {reason}")]
    UnderlayMtuDetection { device: String, reason: String },

    // ----- firewall -----
    /// nftables rule installation failed.
    #[error("nftables operation '{op}' on table '{table}' failed: {reason}")]
    Nftables {
        op: &'static str,
        table: String,
        reason: String,
    },

    /// Docker's documented `DOCKER-USER` firewall hook could not be
    /// reconciled. Cross-host VXLAN frames enter through the VXLAN device,
    /// not the Docker bridge, so Docker's generated bridge rules alone do
    /// not permit them through a default-DROP FORWARD chain.
    #[error("iptables operation '{op}' on chain '{chain}' failed: {reason}")]
    Iptables {
        op: &'static str,
        chain: String,
        reason: String,
    },

    // ----- docker -----
    /// Bollard returned an error while creating or inspecting the Docker
    /// network.
    #[error("docker network operation '{op}' on network '{network}' failed: {reason}")]
    Docker {
        op: &'static str,
        network: String,
        reason: String,
    },

    /// No address on the network's subnet is free to pin a container to.
    #[error(
        "no free fixed address on Docker network '{network}' ({subnet}) for container \
         '{container}': {reason}"
    )]
    NoFreeAddress {
        network: String,
        subnet: Ipv4Net,
        container: String,
        reason: String,
    },

    /// The CIDR we were asked to use for our Docker network is already in use
    /// by a different Docker network on this host.
    #[error(
        "overlay subnet {cidr}, which this node routes, overlaps {existing_cidr} used by Docker \
         network '{existing_network}', so '{desired_network}' cannot be set up here. Fix: change \
         the cluster compute pool to a range this host does not use, while no node runs the \
         overlay on it (console: Worker Nodes -> Cluster network, or `temps network \
         setup-multi-node --compute-pool-cidr <cidr>` on the control plane), or recreate '{existing_network}' on another subnet. Until then this node runs without \
         cross-node networking; its deployments keep working"
    )]
    DockerCidrCollision {
        cidr: Ipv4Net,
        existing_cidr: Ipv4Net,
        existing_network: String,
        desired_network: String,
    },

    #[error(
        "overlay subnet {subnet}, which this node routes, overlaps host route {existing_cidr} on \
         device '{device}'. Fix: change the cluster compute pool to a range this host does not use, \
         while no node runs the overlay on it (console: Worker Nodes -> Cluster network, or `temps \
         network setup-multi-node --compute-pool-cidr <cidr>` on the control plane), or move the network on '{device}' to another range. Until \
         then this node runs without cross-node networking; its deployments keep working"
    )]
    HostRouteCollision {
        /// The overlay subnet (own or a peer's) the route overlaps.
        subnet: Ipv4Net,
        existing_cidr: Ipv4Net,
        device: String,
    },

    #[error(
        "WireGuard mesh pool {pool} overlaps host route {existing_cidr} on device '{device}'; \
         the mesh would shadow that network. Pick another pool with \
         `temps network setup-multi-node --wireguard --wireguard-cidr <cidr>` before nodes join, \
         or free that range on this host"
    )]
    MeshRouteCollision {
        pool: Ipv4Net,
        existing_cidr: Ipv4Net,
        device: String,
    },

    /// A macOS worker's operation in the Docker app's VM, run through the
    /// mesh sidecar (ADR 090), failed or could not run.
    #[error("'{operation}' in the Docker app's VM (mesh sidecar) failed: {reason}")]
    VmExec { operation: String, reason: String },

    // ----- config / validation -----
    /// The provided config was internally inconsistent (e.g. peer CIDR
    /// overlaps the node's own CIDR).
    #[error("invalid network configuration: {reason}")]
    InvalidConfig { reason: String },

    /// A peer entry referenced a node id that we do not know about, or had
    /// an invalid underlay address.
    #[error("invalid peer entry for node {node_id}: {reason}")]
    InvalidPeer { node_id: Uuid, reason: String },

    // ----- generic IO escape hatch -----
    /// Filesystem operation failed (e.g. writing to `/proc/sys/...`).
    #[error("io error during '{op}' at '{path}': {reason}")]
    Io {
        op: &'static str,
        path: String,
        reason: String,
    },
}

#[cfg(target_os = "linux")]
impl From<rtnetlink::Error> for NetworkError {
    fn from(e: rtnetlink::Error) -> Self {
        // Default mapping; call sites that have more context should wrap with
        // a dedicated variant via `map_err` instead of relying on this `From`.
        NetworkError::Netlink {
            op: "rtnetlink",
            link: String::from("(unknown)"),
            reason: e.to_string(),
        }
    }
}

// We deliberately do *not* implement `From<bollard::errors::Error>`: every
// Docker call site has a clear notion of which network and which operation
// it is performing, so we want each call site to map errors with that
// context using `map_err` to produce `NetworkError::Docker { op, network, reason }`.
