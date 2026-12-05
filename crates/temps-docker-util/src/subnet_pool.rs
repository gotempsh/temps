// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Address space for the Docker networks Temps creates per sandbox.
//!
//! A network created without explicit IPAM takes a whole subnet from the
//! daemon's `default-address-pools`. With Docker's built-in pools that is a
//! /16 or /20 each, about 30 networks per host, after which every create fails
//! with "all predefined address pools have been fully subnetted". Temps creates
//! one or two networks per sandbox, so a host ran out long before it ran out
//! of CPU or memory.
//!
//! Networks created through [`SubnetAllocator::create_network`] instead get a
//! small block (a /27 by default) from a range Temps owns
//! ([`SubnetPool::default`]: `10.204.0.0/14`, 8192 blocks). The block is chosen
//! from what the daemon reports, never from bookkeeping of its own:
//!
//! * **Reuse**: a removed network's block is free again on the next create.
//! * **Restarts and nodes**: nothing is remembered, so a restart starts from
//!   what exists, and each node's daemon is the authority for its own subnets
//!   (Docker bridge networks are local to a host).
//! * **Overlap**: every subnet of every Docker network and every route of the
//!   host (`/proc/net/route` on Linux) is skipped, so a VPN, a cloud VPC or
//!   another tool's network inside the range is never shadowed.
//! * **Concurrency**: creates in one process are serialized by the allocator's
//!   lock; a create from another process (or another tool) that takes the same
//!   block first makes Docker refuse ours as overlapping, and the next free
//!   block is tried.

use std::net::Ipv4Addr;
use std::str::FromStr;

use bollard::errors::Error as DockerError;
use bollard::models::{Ipam, IpamConfig, NetworkCreateRequest};
use bollard::query_parameters::ListNetworksOptions;
use bollard::Docker;
use ipnet::Ipv4Net;

/// The range Temps allocates sandbox networks from when none is configured.
///
/// Beside the cluster's own WireGuard mesh (`10.201.0.0/16`) and compute pool
/// (`10.202.0.0/16`) without overlapping either, and outside Docker's built-in
/// pools (`172.17.0.0/16`–`172.31.0.0/16`, `192.168.0.0/16`), the common
/// Kubernetes defaults (`10.42.0.0/16`, `10.43.0.0/16`, `10.96.0.0/12`,
/// `10.244.0.0/16`) and CGNAT/Tailscale (`100.64.0.0/10`).
pub const DEFAULT_SUBNET_POOL: &str = "10.204.0.0/14";

/// The block each network gets when none is configured: 32 addresses, 29 for
/// containers after the network, gateway and broadcast addresses. A sandbox's
/// isolated network holds the sandbox, its egress proxy and the preview
/// gateway; its data network holds the sandbox and the services it was joined
/// to, which a /27 leaves ample room for.
pub const DEFAULT_SUBNET_PREFIX_LEN: u8 = 27;

/// Smallest block accepted: a /29 still has 5 addresses for containers.
pub const MAX_SUBNET_PREFIX_LEN: u8 = 29;

/// Largest block accepted: a /16 per network is what exhausted hosts before.
pub const MIN_SUBNET_PREFIX_LEN: u8 = 16;

/// How many blocks one create tries when other processes keep taking the
/// block it picked.
const MAX_CREATE_ATTEMPTS: usize = 8;

/// What can go wrong choosing a block or creating a network in it.
#[derive(Debug, thiserror::Error)]
pub enum SubnetPoolError {
    /// The configured range or block size cannot be used.
    #[error("invalid sandbox network pool '{range}' with /{prefix_len} blocks: {reason}")]
    Invalid {
        range: String,
        prefix_len: u8,
        reason: String,
    },
    /// The daemon's networks could not be listed, so no block can be chosen
    /// safely.
    #[error("list Docker networks to choose a subnet for network '{network}': {source}")]
    ListNetworks {
        network: String,
        #[source]
        source: DockerError,
    },
    /// Every block of the range overlaps a Docker network or a host route.
    #[error(
        "no free /{prefix_len} block left in {range} for network '{network}': its {capacity} \
         blocks overlap {docker_subnets} Docker network subnet(s){routes}"
    )]
    Exhausted {
        network: String,
        range: Ipv4Net,
        prefix_len: u8,
        capacity: u64,
        /// Docker network subnets inside the range.
        docker_subnets: usize,
        /// Rendered list of host routes inside the range, empty when none.
        routes: String,
    },
    /// Docker refused the create for a reason other than an overlap.
    #[error("create network '{network}' in {subnet}: {source}")]
    Create {
        network: String,
        subnet: Ipv4Net,
        #[source]
        source: DockerError,
    },
    /// Every block tried was taken by someone else before our create landed.
    #[error(
        "create network '{network}': {attempts} free blocks of {range} were taken by other \
         creates before this one; last tried {last}"
    )]
    Contended {
        network: String,
        range: Ipv4Net,
        attempts: usize,
        last: Ipv4Net,
    },
}

impl SubnetPoolError {
    /// The range has no free block: the fix is freeing networks or widening
    /// the range, not retrying.
    pub fn is_exhausted(&self) -> bool {
        matches!(self, Self::Exhausted { .. })
    }
}

/// A private IPv4 range cut into equal blocks, one per network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubnetPool {
    range: Ipv4Net,
    prefix_len: u8,
}

impl Default for SubnetPool {
    fn default() -> Self {
        Self {
            range: Ipv4Net::new(Ipv4Addr::new(10, 204, 0, 0), 14).unwrap_or_default(),
            prefix_len: DEFAULT_SUBNET_PREFIX_LEN,
        }
    }
}

impl std::fmt::Display for SubnetPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} in /{} blocks", self.range, self.prefix_len)
    }
}

impl SubnetPool {
    /// Parse and check a range and block size. The range must be a private
    /// IPv4 network (RFC 1918) given by its network address, and hold at
    /// least one block between /16 and /29.
    pub fn new(range: &str, prefix_len: u8) -> Result<Self, SubnetPoolError> {
        let invalid = |reason: String| SubnetPoolError::Invalid {
            range: range.to_string(),
            prefix_len,
            reason,
        };
        let parsed = Ipv4Net::from_str(range.trim())
            .map_err(|_| invalid("not an IPv4 CIDR range such as 10.204.0.0/14".to_string()))?;
        if parsed.network() != parsed.addr() {
            return Err(invalid(format!(
                "give the range by its network address, {}",
                parsed.trunc()
            )));
        }
        let private = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"]
            .iter()
            .filter_map(|block| Ipv4Net::from_str(block).ok())
            .any(|block| block.contains(&parsed));
        if !private {
            return Err(invalid(
                "must be inside a private range (10.0.0.0/8, 172.16.0.0/12 or 192.168.0.0/16)"
                    .to_string(),
            ));
        }
        if !(MIN_SUBNET_PREFIX_LEN..=MAX_SUBNET_PREFIX_LEN).contains(&prefix_len) {
            return Err(invalid(format!(
                "blocks must be between /{MIN_SUBNET_PREFIX_LEN} and /{MAX_SUBNET_PREFIX_LEN}"
            )));
        }
        if prefix_len < parsed.prefix_len() {
            return Err(invalid(format!(
                "a /{prefix_len} block does not fit in a /{} range",
                parsed.prefix_len()
            )));
        }
        Ok(Self {
            range: parsed,
            prefix_len,
        })
    }

    pub fn range(&self) -> Ipv4Net {
        self.range
    }

    pub fn prefix_len(&self) -> u8 {
        self.prefix_len
    }

    /// How many networks the range holds.
    pub fn capacity(&self) -> u64 {
        1u64 << (self.prefix_len - self.range.prefix_len())
    }

    /// The first block that overlaps none of `taken`, lowest address first,
    /// so freed blocks are reused before new ones are touched.
    ///
    /// Walks the taken ranges in address order instead of testing every
    /// block, so a wide range (a /8 cut into /29s is two million blocks)
    /// costs what the number of networks on the host costs.
    pub fn first_free(&self, taken: &[Ipv4Net]) -> Option<Ipv4Net> {
        let mut inside: Vec<(u64, u64)> = taken
            .iter()
            .filter(|subnet| overlaps(subnet, &self.range))
            .map(|subnet| {
                (
                    u64::from(u32::from(subnet.network())),
                    u64::from(u32::from(subnet.broadcast())),
                )
            })
            .collect();
        inside.sort_unstable();
        let size = 1u64 << (32 - u32::from(self.prefix_len));
        let last = u64::from(u32::from(self.range.broadcast()));
        let mut candidate = u64::from(u32::from(self.range.network()));
        for (start, end) in inside {
            if candidate + size - 1 < start {
                break;
            }
            if end >= candidate {
                // The next block boundary after this taken range.
                candidate = (end + 1).div_ceil(size) * size;
            }
        }
        if candidate + size - 1 > last {
            return None;
        }
        let address = Ipv4Addr::from(u32::try_from(candidate).ok()?);
        Ipv4Net::new(address, self.prefix_len).ok()
    }
}

/// Whether two networks share any address.
pub fn overlaps(a: &Ipv4Net, b: &Ipv4Net) -> bool {
    a.contains(&b.network()) || b.contains(&a.network())
}

/// The IPv4 subnets of every Docker network on the daemon.
pub fn docker_subnets(networks: &[bollard::models::Network]) -> Vec<Ipv4Net> {
    networks
        .iter()
        .filter_map(|network| network.ipam.as_ref()?.config.as_ref())
        .flatten()
        .filter_map(|config| config.subnet.as_deref())
        .filter_map(|subnet| Ipv4Net::from_str(subnet).ok())
        .map(|subnet| subnet.trunc())
        .collect()
}

/// The destination networks of a Linux routing table in `/proc/net/route`
/// form, without default routes. Addresses there are little-endian hex.
pub fn parse_proc_net_route(contents: &str) -> Vec<Ipv4Net> {
    contents
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            // The kernel prints the network-order value as a host-order
            // integer, so its native bytes are the address bytes.
            let destination = u32::from_str_radix(fields.get(1)?, 16).ok()?.to_ne_bytes();
            let mask = u32::from_str_radix(fields.get(7)?, 16).ok()?.to_ne_bytes();
            let prefix = u8::try_from(u32::from_be_bytes(mask).leading_ones()).ok()?;
            (prefix > 0).then_some(())?;
            Ipv4Net::new(Ipv4Addr::from(destination), prefix)
                .ok()
                .map(|net| net.trunc())
        })
        .collect()
}

/// The host's routes, on Linux. Elsewhere (Docker Desktop, Colima) the daemon
/// runs in a VM whose routes this process cannot see, and none are returned.
pub fn host_routes() -> Vec<Ipv4Net> {
    std::fs::read_to_string("/proc/net/route")
        .map(|contents| parse_proc_net_route(&contents))
        .unwrap_or_default()
}

/// Whether Docker refused a create because its subnet is in use.
fn is_overlap_error(error: &DockerError) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("overlaps") || message.contains("pool overlaps")
}

/// Creates networks in a [`SubnetPool`], one at a time per allocator.
#[derive(Debug, Default)]
pub struct SubnetAllocator {
    lock: tokio::sync::Mutex<()>,
}

/// The allocator every caller in this process shares, so two creates here
/// never pick the same block.
pub fn shared_allocator() -> &'static SubnetAllocator {
    static SHARED: SubnetAllocator = SubnetAllocator {
        lock: tokio::sync::Mutex::const_new(()),
    };
    &SHARED
}

/// The pool this process allocates sandbox networks from: the one in the
/// platform settings (`agent_sandbox.network_pool_cidr` and
/// `agent_sandbox.network_pool_prefix_len`), applied with [`configure_pool`]
/// by whoever reads them (the control plane on every settings change, a worker
/// from the control plane's peer list). [`SubnetPool::default`] until then.
///
/// Process-wide like the allocator above: one process talks to one Docker
/// daemon, and every network it creates must come out of one range.
static CONFIGURED_POOL: std::sync::RwLock<Option<SubnetPool>> = std::sync::RwLock::new(None);

/// Allocate the sandbox networks this process creates from now on out of
/// `pool`. Networks that already exist keep their subnets. Returns whether the
/// pool changed.
pub fn configure_pool(pool: SubnetPool) -> bool {
    let mut slot = CONFIGURED_POOL
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let changed = slot.unwrap_or_default() != pool;
    *slot = Some(pool);
    changed
}

/// The pool sandbox networks are allocated from now.
pub fn configured_pool() -> SubnetPool {
    CONFIGURED_POOL
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .unwrap_or_default()
}

/// Build the pool from the stored settings, where `None` means the default
/// range or block size.
pub fn pool_from_settings(
    range: Option<&str>,
    prefix_len: Option<u8>,
) -> Result<SubnetPool, SubnetPoolError> {
    SubnetPool::new(
        range.unwrap_or(DEFAULT_SUBNET_POOL),
        prefix_len.unwrap_or(DEFAULT_SUBNET_PREFIX_LEN),
    )
}

/// Apply the range stored in the platform settings to this process, as read
/// by the control plane or received by a worker. A range that does not parse
/// (written around the settings API, or by a newer control plane) is logged
/// and ignored: networks keep coming from the range in use.
pub fn apply_settings(range: Option<&str>, prefix_len: Option<u8>) {
    match pool_from_settings(range, prefix_len) {
        Ok(pool) => {
            if configure_pool(pool) {
                tracing::info!(pool = %pool, "Sandbox networks are allocated from {pool}");
            }
        }
        Err(error) => tracing::warn!(
            %error,
            in_use = %configured_pool(),
            "Ignoring the stored sandbox network range; sandbox networks keep coming from the \
             range in use"
        ),
    }
}

impl SubnetAllocator {
    /// Create `request` with the first free block of `pool` as its subnet,
    /// returning the block. Any IPAM in `request` is replaced.
    ///
    /// Holds this allocator's lock while it lists and creates, so the block it
    /// read as free is still free when it creates, as far as this process is
    /// concerned. That is two local daemon calls; nothing else waits on it.
    pub async fn create_network(
        &self,
        docker: &Docker,
        mut request: NetworkCreateRequest,
        pool: &SubnetPool,
    ) -> Result<Ipv4Net, SubnetPoolError> {
        let _serialized = self.lock.lock().await;
        let network = request.name.clone();
        let networks = docker
            .list_networks(None::<ListNetworksOptions>)
            .await
            .map_err(|source| SubnetPoolError::ListNetworks {
                network: network.clone(),
                source,
            })?;
        let docker_taken = docker_subnets(&networks);
        let routes = host_routes();
        let mut taken: Vec<Ipv4Net> = docker_taken.iter().chain(&routes).copied().collect();
        let mut last = None;
        for _ in 0..MAX_CREATE_ATTEMPTS {
            let Some(block) = pool.first_free(&taken) else {
                return Err(exhausted(&network, pool, &docker_taken, &routes));
            };
            request.ipam = Some(Ipam {
                driver: Some("default".to_string()),
                config: Some(vec![IpamConfig {
                    subnet: Some(block.to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            });
            match docker.create_network(request.clone()).await {
                Ok(_) => return Ok(block),
                // Another process, or another tool on this daemon, took it
                // since the listing: try the next one.
                Err(error) if is_overlap_error(&error) => {
                    tracing::debug!(
                        network = %network,
                        subnet = %block,
                        "Subnet was taken before the network was created; trying the next block"
                    );
                    taken.push(block);
                    last = Some(block);
                }
                Err(source) => {
                    return Err(SubnetPoolError::Create {
                        network,
                        subnet: block,
                        source,
                    })
                }
            }
        }
        Err(SubnetPoolError::Contended {
            network,
            range: pool.range(),
            attempts: MAX_CREATE_ATTEMPTS,
            last: last.unwrap_or(pool.range()),
        })
    }
}

fn exhausted(
    network: &str,
    pool: &SubnetPool,
    docker_taken: &[Ipv4Net],
    routes: &[Ipv4Net],
) -> SubnetPoolError {
    let in_range = |subnet: &&Ipv4Net| overlaps(subnet, &pool.range());
    let routes: Vec<String> = routes
        .iter()
        .filter(in_range)
        .map(ToString::to_string)
        .collect();
    SubnetPoolError::Exhausted {
        network: network.to_string(),
        range: pool.range(),
        prefix_len: pool.prefix_len(),
        capacity: pool.capacity(),
        docker_subnets: docker_taken.iter().filter(in_range).count(),
        routes: if routes.is_empty() {
            String::new()
        } else {
            format!(" and host route(s) {}", routes.join(", "))
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(cidr: &str) -> Ipv4Net {
        Ipv4Net::from_str(cidr).expect("cidr")
    }

    #[test]
    fn the_default_pool_holds_8192_networks_beside_the_cluster_ranges() {
        let pool = SubnetPool::default();
        assert_eq!(pool.range(), net(DEFAULT_SUBNET_POOL));
        assert_eq!(pool.prefix_len(), 27);
        assert_eq!(pool.capacity(), 8192);
        assert_eq!(SubnetPool::new(DEFAULT_SUBNET_POOL, 27).ok(), Some(pool));
        for cluster in [
            "10.201.0.0/16",
            "10.202.0.0/16",
            "172.17.0.0/16",
            "10.244.0.0/16",
        ] {
            assert!(!overlaps(&pool.range(), &net(cluster)), "{cluster}");
        }
    }

    #[test]
    fn invalid_pools_are_refused_with_the_reason() {
        let reason =
            |range: &str, prefix: u8| SubnetPool::new(range, prefix).expect_err(range).to_string();
        assert!(reason("not-a-cidr", 27).contains("not an IPv4 CIDR"));
        assert!(reason("10.204.0.1/14", 27).contains("network address, 10.204.0.0/14"));
        assert!(reason("8.8.0.0/16", 27).contains("private range"));
        assert!(reason("10.204.0.0/14", 30).contains("between /16 and /29"));
        assert!(reason("10.204.0.0/14", 8).contains("between /16 and /29"));
        assert!(reason("10.204.0.0/28", 27).contains("does not fit"));
        assert!(SubnetPool::new("192.168.200.0/24", 28).is_ok());
    }

    #[test]
    fn blocks_are_handed_out_lowest_first_skipping_taken_ones() {
        let pool = SubnetPool::new("10.204.0.0/26", 28).expect("pool");
        assert_eq!(pool.capacity(), 4);
        assert_eq!(pool.first_free(&[]), Some(net("10.204.0.0/28")));
        let taken = [net("10.204.0.0/28"), net("10.204.0.16/28")];
        assert_eq!(pool.first_free(&taken), Some(net("10.204.0.32/28")));
    }

    #[test]
    fn a_wide_range_skips_taken_space_without_testing_every_block() {
        let pool = SubnetPool::new("10.0.0.0/8", 29).expect("pool");
        assert_eq!(pool.capacity(), 1 << 21);
        let taken = [
            net("10.0.0.0/9"),
            net("10.128.0.0/29"),
            net("10.128.0.8/30"),
            net("10.200.0.0/16"),
        ];
        assert_eq!(pool.first_free(&taken), Some(net("10.128.0.16/29")));
        // Unsorted input and ranges that end before the next free block.
        let taken = [net("10.128.0.0/16"), net("10.0.0.0/9"), net("10.0.0.0/24")];
        assert_eq!(pool.first_free(&taken), Some(net("10.129.0.0/29")));
        assert_eq!(pool.first_free(&[net("10.0.0.0/8")]), None);
        assert_eq!(pool.first_free(&[net("0.0.0.0/1")]), None);
        let last = SubnetPool::new("10.204.0.0/26", 28).expect("pool");
        assert_eq!(
            last.first_free(&[net("10.204.0.0/27"), net("10.204.0.32/28")]),
            Some(net("10.204.0.48/28"))
        );
    }

    #[test]
    fn a_freed_block_is_reused_before_a_new_one() {
        let pool = SubnetPool::new("10.204.0.0/26", 28).expect("pool");
        // The first network was removed; the second and third remain.
        let taken = [net("10.204.0.16/28"), net("10.204.0.32/28")];
        assert_eq!(pool.first_free(&taken), Some(net("10.204.0.0/28")));
    }

    #[test]
    fn a_wider_network_or_route_covers_every_block_it_overlaps() {
        let pool = SubnetPool::new("10.204.0.0/26", 28).expect("pool");
        // A VPN route over the first half of the range.
        assert_eq!(
            pool.first_free(&[net("10.204.0.0/27")]),
            Some(net("10.204.0.32/28"))
        );
        // A narrower route inside a block takes the whole block.
        assert_eq!(
            pool.first_free(&[net("10.204.0.5/32").trunc()]),
            Some(net("10.204.0.16/28"))
        );
        // Ranges outside the pool change nothing.
        assert_eq!(
            pool.first_free(&[net("172.17.0.0/16"), net("10.205.0.0/16")]),
            Some(net("10.204.0.0/28"))
        );
    }

    #[test]
    fn an_exhausted_pool_has_no_free_block_and_says_what_holds_it() {
        let pool = SubnetPool::new("10.204.0.0/26", 28).expect("pool");
        let docker = [
            net("10.204.0.0/28"),
            net("10.204.0.16/28"),
            net("172.17.0.0/16"),
        ];
        let routes = [net("10.204.0.32/27"), net("0.0.0.0/1")];
        let all: Vec<Ipv4Net> = docker.iter().chain(&routes).copied().collect();
        assert_eq!(pool.first_free(&all), None);
        let error = exhausted("temps-sandbox-net-v3-x", &pool, &docker, &routes);
        assert!(error.is_exhausted());
        let message = error.to_string();
        assert!(
            message.contains("no free /28 block left in 10.204.0.0/26"),
            "{message}"
        );
        assert!(
            message.contains("its 4 blocks overlap 2 Docker network subnet(s)"),
            "{message}"
        );
        assert!(
            message.contains("host route(s) 10.204.0.32/27"),
            "{message}"
        );
    }

    #[test]
    fn unset_settings_mean_the_default_pool_and_a_configured_one_replaces_it() {
        assert_eq!(
            pool_from_settings(None, None).expect("default"),
            SubnetPool::default()
        );
        assert_eq!(SubnetPool::default().range(), net(DEFAULT_SUBNET_POOL));
        assert_eq!(SubnetPool::default().capacity(), 8192);
        let custom = pool_from_settings(Some("172.30.0.0/16"), Some(28)).expect("custom");
        assert_eq!(custom.capacity(), 4096);
        assert!(pool_from_settings(Some("10.204.0.0/14"), Some(12)).is_err());

        // The only test that touches the process-wide pool.
        assert_eq!(configured_pool(), SubnetPool::default());
        assert!(configure_pool(custom));
        assert!(!configure_pool(custom));
        assert_eq!(configured_pool(), custom);
        assert!(configure_pool(SubnetPool::default()));
        assert_eq!(configured_pool(), SubnetPool::default());
    }

    #[test]
    fn reads_routes_from_proc_net_route() {
        let table =
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
            eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
            eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
            wg0\t0000CC0A\t00000000\t0001\t0\t0\t0\t0000FCFF\t0\t0\t0\n\
            docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n";
        assert_eq!(
            parse_proc_net_route(table),
            vec![
                net("192.168.1.0/24"),
                net("10.204.0.0/14"),
                net("172.17.0.0/16")
            ]
        );
    }

    #[test]
    fn reads_every_docker_network_subnet() {
        let network = |subnets: &[&str]| bollard::models::Network {
            ipam: Some(Ipam {
                config: Some(
                    subnets
                        .iter()
                        .map(|subnet| IpamConfig {
                            subnet: Some((*subnet).to_string()),
                            ..Default::default()
                        })
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        let networks = [
            network(&["172.17.0.0/16"]),
            network(&["10.204.0.0/27", "fd00::/64"]),
            bollard::models::Network::default(),
        ];
        assert_eq!(
            docker_subnets(&networks),
            vec![net("172.17.0.0/16"), net("10.204.0.0/27")]
        );
    }

    /// Against a real daemon, in a small range of its own: concurrent
    /// creates from two allocators that do not share a lock (as two Temps
    /// processes on one daemon would) all succeed on distinct blocks, the
    /// next create finds the range exhausted, and removing a network frees
    /// its block for the following create. Skips without Docker.
    #[tokio::test]
    async fn creates_concurrently_exhausts_and_reuses_against_a_real_daemon() {
        let docker = match Docker::connect_with_local_defaults() {
            Ok(docker) if docker.ping().await.is_ok() => docker,
            _ => {
                eprintln!("Docker unavailable, skipping subnet pool daemon test");
                return;
            }
        };
        let id = uuid::Uuid::new_v4().simple().to_string();
        let third = u8::from_str_radix(&id[..2], 16).unwrap_or(0) % 200 + 20;
        let pool = SubnetPool::new(&format!("10.250.{third}.0/26"), 28).expect("pool");
        let names: Vec<String> = (0..5)
            .map(|i| format!("temps-subnet-pool-test-{}-{i}", &id[..12]))
            .collect();
        let request = |name: &str| NetworkCreateRequest {
            name: name.to_string(),
            driver: Some("bridge".to_string()),
            internal: Some(true),
            ..Default::default()
        };
        // Blocks of this range another network on the host already holds
        // are skipped; the test needs all four free.
        let existing = docker
            .list_networks(None::<ListNetworksOptions>)
            .await
            .expect("list networks");
        if pool.first_free(&docker_subnets(&existing))
            != Some(
                pool.range()
                    .subnets(28)
                    .expect("blocks")
                    .next()
                    .expect("first"),
            )
        {
            eprintln!("{} is partly in use on this host, skipping", pool.range());
            return;
        }

        let (a, b) = (SubnetAllocator::default(), SubnetAllocator::default());
        let concurrent =
            futures::future::join_all(names[..4].iter().enumerate().map(|(i, name)| {
                let allocator = if i % 2 == 0 { &a } else { &b };
                allocator.create_network(&docker, request(name), &pool)
            }))
            .await;
        let exhausted = a.create_network(&docker, request(&names[4]), &pool).await;
        let _ = docker.remove_network(&names[1]).await;
        let reused = b.create_network(&docker, request(&names[4]), &pool).await;
        for name in &names {
            let _ = docker.remove_network(name).await;
        }

        let blocks: Vec<Ipv4Net> = concurrent
            .into_iter()
            .map(|created| created.expect("each concurrent create gets a block"))
            .collect();
        let mut distinct = blocks.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), 4, "{blocks:?}");
        assert!(blocks.iter().all(|block| pool.range().contains(block)));
        assert!(
            exhausted.as_ref().is_err_and(SubnetPoolError::is_exhausted),
            "{exhausted:?}"
        );
        assert_eq!(reused.expect("the freed block is reused"), blocks[1]);
    }
}
