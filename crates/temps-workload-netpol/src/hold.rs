// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Holding a new container's traffic until it is identified.
//!
//! Every rule in [`crate::nft`] is keyed by the addresses of an identified
//! workload, so an address no pass has seen matches no rule. Without this
//! module such an address would pass, and a container could use the time
//! between its start and the next pass to open connections its policy
//! refuses. In `enforce`, an address inside a workload network that the last
//! pass did not see is held instead:
//!
//! ```text
//! table inet temps_netpol {
//!   set held_subnets_v4 { type ipv4_addr; flags interval; auto-merge; elements = { 172.20.0.0/16 } }
//!   set known_v4 { type ipv4_addr; elements = { 172.20.0.5, 172.20.0.9 } }
//!   chain hold_forward {
//!     type filter hook forward priority -191; policy accept;
//!     ip saddr @held_subnets_v4 ip saddr != @known_v4 counter drop
//!     ip daddr @held_subnets_v4 ip daddr != @known_v4 ip daddr != { 172.20.255.255 } counter drop
//!   }
//!   chain hold_input { … ip saddr @held_subnets_v4 ip saddr != @known_v4 counter drop }
//! }
//! ```
//!
//! - **Known is every container the pass saw**, identified or not: a
//!   container Temps does not manage is held like any other until the next
//!   pass, and then passes as before.
//! - **Dropped, not rejected.** The wait is the length of one pass after the
//!   container's start event. A dropped SYN or DNS query is sent again, a
//!   refused one fails the application.
//! - **IPv6 link-local cannot be held by address**: no list shows it. On a
//!   held network it carries neighbour discovery and nothing else, which is
//!   what an identified workload's port allows too ([`crate::binding`]).
//! - **Only workload networks** ([`ObservedNetwork::from_docker`]): bridges
//!   Docker created, that Temps owns or that hold an identified workload.
//!   Never Docker's default bridge (image builds run containers there that no
//!   container list shows) and never a network an operator put on a bridge of
//!   their own, whose subnet may be the host's LAN.
//! - **The host always reaches its containers.** What it dials leaves through
//!   `output`, which is not filtered, and the replies are let back in, so
//!   health checks and the proxy work from the first moment. Loopback is
//!   never looked at.
//! - **It fails closed.** Rules outlive the process that applied them, so
//!   while no pass succeeds a container with a new address stays held. While
//!   the policy cannot be read the enforcer keeps passing over the policy it
//!   holds, so a workload that restarts is let go; see
//!   [`crate::enforcer::NodeEnforcer::reconcile`].

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};

use bollard::models::Network;

use crate::nft::{TableName, HOOK_PRIORITY};
use crate::rule::Cidr;

/// Just before the policy: nothing the policy accepts gets past a hold.
pub const HOLD_PRIORITY: i32 = HOOK_PRIORITY - 1;

/// What a chain on `input` that drops by workload subnet lets through first:
/// the host's own traffic to itself, the replies to what the host dialled
/// (health checks, the proxy, Docker's userland proxy) and neighbour
/// discovery, without which the host could not reach a container over IPv6.
pub const HOST_INPUT_EXEMPTIONS: [&str; 3] = [
    "iifname \"lo\" return",
    "ct direction reply return",
    NEIGHBOUR_DISCOVERY,
];

pub const NEIGHBOUR_DISCOVERY: &str = "icmpv6 type { nd-router-solicit, nd-router-advert, nd-neighbor-solicit, nd-neighbor-advert } return";

/// Docker's option naming the bridge of a network.
const BRIDGE_NAME_OPTION: &str = "com.docker.network.bridge.name";
const DEFAULT_BRIDGE_OPTION: &str = "com.docker.network.bridge.default_bridge";

/// Prefix of the labels Temps puts on the networks it creates.
const TEMPS_LABEL_PREFIX: &str = "sh.temps.";

/// A Docker network whose subnets may be held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedNetwork {
    pub name: String,
    pub subnets: Vec<Cidr>,
    /// Addresses the network's configuration sets aside for something that is
    /// not one of its containers (`--aux-address`). Never held.
    pub reserved: Vec<IpAddr>,
    /// The bridge's interface on the host.
    pub bridge: Option<String>,
    /// Carries a Temps label: a sandbox network, the node overlay.
    pub temps_owned: bool,
}

impl ObservedNetwork {
    /// `network`, unless its subnets must never be held: anything but a local
    /// bridge (the subnet of a macvlan network is the host's LAN), Docker's
    /// default bridge, and a bridge somebody else named or made.
    pub fn from_docker(network: Network) -> Option<Self> {
        let driver = network.driver.as_deref();
        let scope = network.scope.as_deref().unwrap_or("local");
        let options = network.options.unwrap_or_default();
        let temps_owned = is_temps_owned(network.labels.as_ref());
        if driver != Some("bridge")
            || scope != "local"
            || is_foreign_bridge(network.name.as_deref(), &options, temps_owned)
        {
            return None;
        }
        let mut subnets = Vec::new();
        let mut reserved = Vec::new();
        for config in network
            .ipam
            .and_then(|ipam| ipam.config)
            .unwrap_or_default()
        {
            subnets.extend(config.subnet.and_then(|s| s.parse::<Cidr>().ok()));
            reserved.extend(
                config
                    .auxiliary_addresses
                    .unwrap_or_default()
                    .into_values()
                    .filter_map(|a| a.parse::<IpAddr>().ok()),
            );
        }
        Some(Self {
            name: network.name?,
            subnets,
            reserved,
            bridge: bridge_interface(network.id.as_deref(), &options),
            temps_owned,
        })
    }
}

/// The host interface of a bridge network: the name its options give it, or
/// the one Docker derives from its id. None for what is no interface name, so
/// that a rule can quote it.
pub fn bridge_interface(id: Option<&str>, options: &HashMap<String, String>) -> Option<String> {
    let name = match options.get(BRIDGE_NAME_OPTION) {
        Some(name) => name.clone(),
        None => format!("br-{}", id?.get(..12)?),
    };
    let valid = (1..=15).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    valid.then_some(name)
}

/// The rule dropping what containers on `bridges` send from an IPv6
/// link-local address. Neighbour discovery has to be let through before it.
pub fn link_local_drop<'a>(bridges: impl IntoIterator<Item = &'a String>) -> Option<String> {
    let bridges: Vec<String> = bridges.into_iter().map(|b| format!("\"{b}\"")).collect();
    (!bridges.is_empty()).then(|| {
        format!(
            "iifname {{ {} }} ip6 saddr fe80::/10 counter drop",
            bridges.join(", ")
        )
    })
}

/// Whether a network carries a label Temps puts on the ones it creates.
pub fn is_temps_owned(labels: Option<&HashMap<String, String>>) -> bool {
    labels.is_some_and(|labels| labels.keys().any(|k| k.starts_with(TEMPS_LABEL_PREFIX)))
}

/// Docker's default bridge, or a bridge somebody else named. An operator can
/// point a Docker network at a bridge that already carries the host's LAN, and
/// dropping by that subnet would cut them off. Temps names a bridge itself
/// only for the overlay, which it labels.
pub fn is_foreign_bridge(
    name: Option<&str>,
    options: &HashMap<String, String>,
    temps_owned: bool,
) -> bool {
    name == Some("bridge")
        || options.get(DEFAULT_BRIDGE_OPTION).map(String::as_str) == Some("true")
        || (options.contains_key(BRIDGE_NAME_OPTION) && !temps_owned)
}

/// The subnets held on a node, and the addresses in them that are not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hold {
    pub subnets: BTreeSet<Cidr>,
    pub known: BTreeSet<IpAddr>,
    /// The host interfaces of the held networks.
    pub bridges: BTreeSet<String>,
}

impl Hold {
    /// Holds the subnets of `networks`, except for `known`. Addresses outside
    /// those subnets are left out, so a container elsewhere on the host never
    /// changes the ruleset.
    pub fn new<'a>(
        networks: impl IntoIterator<Item = &'a ObservedNetwork>,
        known: impl IntoIterator<Item = IpAddr>,
    ) -> Self {
        let mut subnets = BTreeSet::new();
        let mut reserved = Vec::new();
        let mut bridges = BTreeSet::new();
        for network in networks {
            bridges.extend(network.bridge.clone());
            subnets.extend(network.subnets.iter().copied());
            reserved.extend(network.reserved.iter().copied());
        }
        let known = known
            .into_iter()
            .chain(reserved)
            .filter(|addr| subnets.iter().any(|subnet| subnet.contains(*addr)))
            .collect();
        Self {
            subnets,
            known,
            bridges,
        }
    }
}

/// The chains that hold unknown addresses, to append to the ruleset that
/// (re)creates `table`. Empty when there is nothing to hold.
pub fn hold_ruleset(table: &TableName, hold: &Hold) -> String {
    if hold.subnets.is_empty() {
        return String::new();
    }
    let mut sets = String::new();
    let mut forward = format!("\t\t{NEIGHBOUR_DISCOVERY}\n");
    let mut input: String = HOST_INPUT_EXEMPTIONS
        .iter()
        .map(|rule| format!("\t\t{rule}\n"))
        .collect();
    if let Some(rule) = link_local_drop(&hold.bridges) {
        let _ = writeln!(forward, "\t\t{rule}");
        let _ = writeln!(input, "\t\t{rule}");
    }
    for (family, suffix, kind, v4) in [
        ("ip", "v4", "ipv4_addr", true),
        ("ip6", "v6", "ipv6_addr", false),
    ] {
        let subnets: Vec<&Cidr> = hold.subnets.iter().filter(|c| c.is_ipv4() == v4).collect();
        if subnets.is_empty() {
            continue;
        }
        let known: Vec<String> = hold
            .known
            .iter()
            .filter(|a| a.is_ipv4() == v4)
            .map(ToString::to_string)
            .collect();
        let _ = writeln!(
            sets,
            "\tset held_subnets_{suffix} {{ type {kind}; flags interval; auto-merge; elements = {{ {} }} }}",
            join(&subnets)
        );
        let elements = if known.is_empty() {
            String::new()
        } else {
            format!(" elements = {{ {} }}", known.join(", "))
        };
        let _ = writeln!(sets, "\tset known_{suffix} {{ type {kind};{elements} }}");
        let from = format!(
            "{family} saddr @held_subnets_{suffix} {family} saddr != @known_{suffix} counter drop"
        );
        let broadcasts: Vec<Ipv4Addr> = subnets.iter().filter_map(|c| broadcast(c)).collect();
        let not_broadcast = if broadcasts.is_empty() {
            String::new()
        } else {
            format!(" {family} daddr != {{ {} }}", join(&broadcasts))
        };
        let _ = writeln!(forward, "\t\t{from}");
        let _ = writeln!(
            forward,
            "\t\t{family} daddr @held_subnets_{suffix} {family} daddr != @known_{suffix}{not_broadcast} counter drop"
        );
        let _ = writeln!(input, "\t\t{from}");
    }
    format!(
        "table inet {table} {{\n{sets}\
         \tchain hold_forward {{\n\t\ttype filter hook forward priority {HOLD_PRIORITY}; policy accept;\n{forward}\t}}\n\
         \tchain hold_input {{\n\t\ttype filter hook input priority {HOLD_PRIORITY}; policy accept;\n{input}\t}}\n}}\n"
    )
}

/// The addresses a table listed by `nft list table` already let through:
/// what a previous process had identified. Empty for a table that held
/// nothing, such as one an older version applied.
pub fn known_in_listing(listing: &str) -> BTreeSet<IpAddr> {
    let mut known = BTreeSet::new();
    let mut inside = false;
    for line in listing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("set known_v4 {") || trimmed.starts_with("set known_v6 {") {
            inside = true;
        } else if trimmed == "}" {
            inside = false;
        }
        if inside {
            known.extend(
                trimmed
                    .split(|c: char| c.is_whitespace() || matches!(c, ',' | '{' | '}' | '='))
                    .filter_map(|token| token.parse::<IpAddr>().ok()),
            );
        }
    }
    known
}

fn join<T: ToString>(items: &[T]) -> String {
    items
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The directed broadcast address of an IPv4 subnet. No container holds it,
/// but known containers may send to it.
fn broadcast(subnet: &Cidr) -> Option<Ipv4Addr> {
    let IpAddr::V4(network) = subnet.addr() else {
        return None;
    };
    let hosts = u32::MAX
        .checked_shr(u32::from(subnet.prefix()))
        .unwrap_or(0);
    Some(Ipv4Addr::from(u32::from(network) | hosts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::{Ipam, IpamConfig};

    fn docker_network(name: &str, driver: &str, subnet: &str) -> Network {
        Network {
            name: Some(name.into()),
            driver: Some(driver.into()),
            scope: Some("local".into()),
            ipam: Some(Ipam {
                config: Some(vec![IpamConfig {
                    subnet: Some(subnet.into()),
                    auxiliary_addresses: Some(HashMap::from([(
                        "router".to_string(),
                        "172.20.0.250".to_string(),
                    )])),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn option(network: Network, key: &str, value: &str) -> Network {
        Network {
            options: Some(HashMap::from([(key.to_string(), value.to_string())])),
            ..network
        }
    }

    #[test]
    fn an_unknown_address_of_a_workload_network_is_held_both_ways() {
        let network =
            ObservedNetwork::from_docker(docker_network("apps", "bridge", "172.20.0.0/16"))
                .unwrap();
        let hold = Hold::new(
            [&network],
            [
                "172.20.0.5".parse().unwrap(),
                // A container on a network that is not held.
                "192.0.2.7".parse().unwrap(),
            ],
        );
        let ruleset = hold_ruleset(&TableName::default_table(), &hold);
        assert!(
            ruleset.contains("elements = { 172.20.0.0/16 }"),
            "{ruleset}"
        );
        assert!(
            ruleset.contains(
                "set known_v4 { type ipv4_addr; elements = { 172.20.0.5, 172.20.0.250 } }"
            ),
            "a reserved address is not held: {ruleset}"
        );
        let (forward, input) = ruleset.split_once("chain hold_input").unwrap();
        assert!(forward.contains("hook forward priority -191; policy accept;"));
        assert!(forward.contains("ip saddr @held_subnets_v4 ip saddr != @known_v4 counter drop"));
        assert!(forward.contains(
            "ip daddr @held_subnets_v4 ip daddr != @known_v4 ip daddr != { 172.20.255.255 } counter drop"
        ));
        assert!(input.contains("ip saddr @held_subnets_v4 ip saddr != @known_v4 counter drop"));
        assert!(!input.contains("daddr"), "{input}");
    }

    /// The lockout guard: every drop names a workload subnet, no chain drops
    /// by default, and the host's own traffic and the replies to it are let
    /// through before any drop.
    #[test]
    fn nothing_is_dropped_that_does_not_belong_to_a_workload_subnet() {
        let hold = Hold {
            subnets: ["172.20.0.0/16", "fd00:20::/64"]
                .iter()
                .map(|s| s.parse().unwrap())
                .collect(),
            known: BTreeSet::new(),
            bridges: BTreeSet::from(["br-0123456789ab".to_string()]),
        };
        let ruleset = hold_ruleset(&TableName::default_table(), &hold);
        for line in ruleset.lines().filter(|l| l.contains("drop")) {
            assert!(
                line.contains("saddr @held_subnets_")
                    || line.contains("daddr @held_subnets_")
                    || line.trim()
                        == "iifname { \"br-0123456789ab\" } ip6 saddr fe80::/10 counter drop",
                "{line}"
            );
        }
        assert_eq!(ruleset.matches("fe80::/10").count(), 2, "both chains");
        assert_eq!(ruleset.matches("policy accept;").count(), 2);
        assert!(!ruleset.contains("policy drop"));
        let input = ruleset.split_once("chain hold_input").unwrap().1;
        let forward = ruleset.split_once("chain hold_input").unwrap().0;
        assert!(forward.find(NEIGHBOUR_DISCOVERY).unwrap() < forward.find("drop").unwrap());
        let first_drop = input.find("drop").unwrap();
        for exemption in HOST_INPUT_EXEMPTIONS {
            assert!(input.find(exemption).unwrap() < first_drop, "{input}");
        }
        assert!(ruleset.contains("set known_v6 { type ipv6_addr; }"));
    }

    #[test]
    fn nothing_to_hold_adds_nothing() {
        assert_eq!(
            hold_ruleset(&TableName::default_table(), &Hold::default()),
            ""
        );
    }

    /// Subnets that may be an operator's own network, or hold containers no
    /// list shows, are never held.
    #[test]
    fn networks_that_are_not_dockers_own_bridges_are_never_held() {
        let refused = [
            docker_network("lan", "macvlan", "192.168.1.0/24"),
            docker_network("lan2", "ipvlan", "192.168.1.0/24"),
            docker_network("bridge", "bridge", "172.17.0.0/16"),
            option(
                docker_network("renamed", "bridge", "172.17.0.0/16"),
                DEFAULT_BRIDGE_OPTION,
                "true",
            ),
            option(
                docker_network("on-br0", "bridge", "192.168.1.0/24"),
                BRIDGE_NAME_OPTION,
                "br0",
            ),
            Network {
                scope: Some("swarm".into()),
                ..docker_network("swarm", "bridge", "10.0.0.0/24")
            },
        ];
        for network in refused {
            let name = network.name.clone();
            assert_eq!(ObservedNetwork::from_docker(network), None, "{name:?}");
        }
        // The overlay names its bridge too, and says whose it is.
        let overlay = Network {
            labels: Some(HashMap::from([(
                "sh.temps.network".to_string(),
                "overlay".to_string(),
            )])),
            ..option(
                docker_network("temps0", "bridge", "10.20.3.0/24"),
                BRIDGE_NAME_OPTION,
                "br-temps0",
            )
        };
        let overlay = ObservedNetwork::from_docker(overlay).unwrap();
        assert!(overlay.temps_owned);
        assert_eq!(overlay.subnets, ["10.20.3.0/24".parse().unwrap()]);
        assert_eq!(overlay.bridge.as_deref(), Some("br-temps0"));
    }

    #[test]
    fn a_bridge_is_named_after_its_network_unless_an_option_names_it() {
        const ID: &str = "0123456789abcdef0123456789abcdef";
        let named = |id, name: Option<&str>| {
            let options = name
                .map(|n| (BRIDGE_NAME_OPTION.to_string(), n.to_string()))
                .into_iter()
                .collect();
            bridge_interface(id, &options)
        };
        assert_eq!(named(Some(ID), None).as_deref(), Some("br-0123456789ab"));
        assert_eq!(named(Some(ID), Some("work0")).as_deref(), Some("work0"));
        for refused in ["", "a\" accept", "br*", "longer-than-15-ch"] {
            assert_eq!(named(Some(ID), Some(refused)), None, "{refused:?}");
        }
        assert_eq!(named(Some("short"), None), None);
        assert_eq!(named(None, None), None);
    }

    #[test]
    fn a_listing_gives_back_what_a_previous_process_knew() {
        let listing = "table inet t {\n\tset w_sandbox_1_v4 {\n\t\ttype ipv4_addr\n\t\telements = { 10.9.9.9 }\n\t}\n\n\tset known_v4 {\n\t\ttype ipv4_addr\n\t\telements = { 172.20.0.5, 172.20.0.6,\n\t\t\t     172.20.0.7 }\n\t}\n\n\tset known_v6 {\n\t\ttype ipv6_addr\n\t\telements = { fd00::9 }\n\t}\n\n\tchain forward {\n\t\tip saddr 10.8.8.8 drop\n\t}\n}\n";
        let known: Vec<String> = known_in_listing(listing)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(known, ["172.20.0.5", "172.20.0.6", "172.20.0.7", "fd00::9"]);
        assert!(known_in_listing("table inet t {\n\tchain forward {\n\t}\n}\n").is_empty());
    }

    #[test]
    fn broadcast_addresses() {
        let of = |s: &str| broadcast(&s.parse().unwrap()).map(|a| a.to_string());
        assert_eq!(of("172.20.0.0/16").as_deref(), Some("172.20.255.255"));
        assert_eq!(of("10.0.0.4/32").as_deref(), Some("10.0.0.4"));
        assert_eq!(of("0.0.0.0/0").as_deref(), Some("255.255.255.255"));
        assert_eq!(of("fd00::/64"), None);
    }
}
