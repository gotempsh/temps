// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The source networks a credential may be presented from (ADR-137).
//!
//! An API key optionally carries a list of IPv4/IPv6 networks
//! (`api_keys.allowed_cidrs`). A request presenting the key must then come
//! from one of them; a key without a list is accepted from anywhere, as
//! before the column existed. The list is stored in canonical form, so what
//! the API returns is what is enforced.
//!
//! Every path that verifies a key decides with [`AllowedSources`], built once
//! from the stored list: the console and API middleware, and the telemetry
//! ingest path, which caches it with the rest of the key's authentication so
//! a request costs at most [`MAX_ALLOWED_CIDRS`] prefix comparisons and no
//! allocation. The address to check is the one
//! [`crate::client_ip::resolve_client_ip_addr`] returns.

use std::net::IpAddr;
use std::sync::Arc;

use ipnet::IpNet;

/// Most networks one key may list. The list is checked on every request the
/// key authenticates, and the column's check constraint holds the same
/// bound.
pub const MAX_ALLOWED_CIDRS: usize = 32;

/// Longest accepted entry, in bytes: the longest IPv6 CIDR is 43.
const MAX_ENTRY_BYTES: usize = 64;

/// Why a requested list was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowedCidrsError {
    TooMany { count: usize },
    Invalid { entry: String, reason: &'static str },
}

/// An IPv4 client seen through a dual-stack socket (`::ffff:a.b.c.d`) is an
/// IPv4 client, so it compares against IPv4 networks.
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

fn parse_entry(entry: &str) -> Result<IpNet, AllowedCidrsError> {
    let invalid = |reason| AllowedCidrsError::Invalid {
        // Bounded: the entry is echoed in the error.
        entry: entry.chars().take(MAX_ENTRY_BYTES).collect(),
        reason,
    };
    if entry.len() > MAX_ENTRY_BYTES {
        return Err(invalid("an IP address or CIDR is at most 64 bytes"));
    }
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return Err(invalid("the entry is blank"));
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(IpNet::from(canonical_ip(ip)));
    }
    let net = trimmed.parse::<IpNet>().map_err(|_| {
        invalid("expected an IP address or an IPv4/IPv6 CIDR such as 203.0.113.0/24")
    })?;
    // `203.0.113.7/24` names the network 203.0.113.0/24; store it as such.
    Ok(canonical_net(net.trunc()))
}

/// A network of IPv4-mapped addresses (`::ffff:203.0.113.0/120`) is the IPv4
/// network it maps (`203.0.113.0/24`): sources are compared in canonical form
/// ([`canonical_ip`]), so the IPv6 spelling would never match one.
fn canonical_net(net: IpNet) -> IpNet {
    let IpNet::V6(v6) = net else {
        return net;
    };
    let Some(prefix) = v6.prefix_len().checked_sub(96) else {
        return net;
    };
    match v6.addr().to_ipv4_mapped() {
        Some(v4) => IpNet::new(IpAddr::V4(v4), prefix).map_or(net, |mapped| mapped.trunc()),
        None => net,
    }
}

/// Validates a requested list and returns it in canonical form, sorted and
/// without duplicates. `None` for an empty list: no restriction.
pub fn normalize_allowed_cidrs(
    entries: &[String],
) -> Result<Option<Vec<String>>, AllowedCidrsError> {
    if entries.len() > MAX_ALLOWED_CIDRS {
        return Err(AllowedCidrsError::TooMany {
            count: entries.len(),
        });
    }
    let mut networks = entries
        .iter()
        .map(|entry| parse_entry(entry))
        .collect::<Result<Vec<IpNet>, _>>()?;
    networks.sort();
    networks.dedup();
    if networks.is_empty() {
        return Ok(None);
    }
    Ok(Some(networks.iter().map(IpNet::to_string).collect()))
}

/// Where a key may be presented from, parsed once from its stored list.
///
/// - No list: from anywhere, even an unknown source (every key from before
///   the column).
/// - A list and a known source: only when a network contains it.
/// - A list and an unknown source: no. A request whose address could not be
///   established cannot be shown to come from an allowed network.
/// - A stored entry that does not parse matches nothing, so a corrupted list
///   narrows the key rather than widening it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllowedSources(Option<Arc<[IpNet]>>);

impl AllowedSources {
    /// Accepted from any address.
    pub const ANYWHERE: Self = Self(None);

    pub fn from_stored(stored: Option<&[String]>) -> Self {
        Self(stored.map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.parse::<IpNet>().ok().map(canonical_net))
                .collect()
        }))
    }

    /// Whether the key may be used from `source`.
    pub fn allows(&self, source: Option<IpAddr>) -> bool {
        let Some(networks) = &self.0 else {
            return true;
        };
        let Some(source) = source.map(canonical_ip) else {
            return false;
        };
        networks.iter().any(|network| network.contains(&source))
    }

    /// Whether every address `other` allows is allowed here too, so `other`
    /// widens nothing. An unrestricted `other` is covered only by an
    /// unrestricted list. Networks are compared by containment, in canonical
    /// form, and adjacent ones count together: two halves cover their whole.
    pub fn covers(&self, other: &Self) -> bool {
        let Some(own) = &self.0 else {
            return true;
        };
        let Some(other) = &other.0 else {
            return false;
        };
        let own = IpNet::aggregate(&own.to_vec());
        other
            .iter()
            .all(|network| own.iter().any(|allowed| allowed.contains(network)))
    }

    /// The networks both lists allow, in canonical form; empty when they
    /// share none, `None` when neither is restricted.
    pub fn intersection(&self, other: &Self) -> Option<Vec<String>> {
        let mut shared: Vec<IpNet> = match (&self.0, &other.0) {
            (None, None) => return None,
            (Some(only), None) | (None, Some(only)) => only.to_vec(),
            // Two CIDR networks are nested or disjoint, never partly shared.
            (Some(own), Some(other)) => own
                .iter()
                .flat_map(|a| {
                    other.iter().filter_map(move |b| {
                        if a.contains(b) {
                            Some(*b)
                        } else if b.contains(a) {
                            Some(*a)
                        } else {
                            None
                        }
                    })
                })
                .collect(),
        };
        shared.sort();
        shared.dedup();
        Some(shared.iter().map(IpNet::to_string).collect())
    }

    /// Whether the key carries a list at all.
    pub fn is_restricted(&self) -> bool {
        self.0.is_some()
    }
}

/// [`AllowedSources::allows`] on a stored list, for a caller that checks once.
pub fn source_allowed(allowed: Option<&[String]>, source: Option<IpAddr>) -> bool {
    AllowedSources::from_stored(allowed).allows(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| entry.to_string()).collect()
    }

    fn ip(address: &str) -> Option<IpAddr> {
        Some(address.parse().unwrap())
    }

    #[test]
    fn a_list_is_stored_canonical_sorted_and_deduplicated() {
        assert_eq!(
            normalize_allowed_cidrs(&list(&[
                " 203.0.113.7/24 ",
                "198.51.100.4",
                "203.0.113.0/24",
                "2001:DB8::1/32",
                "::ffff:192.0.2.1",
            ]))
            .unwrap(),
            Some(list(&[
                "192.0.2.1/32",
                "198.51.100.4/32",
                "203.0.113.0/24",
                "2001:db8::/32",
            ]))
        );
    }

    #[test]
    fn an_ipv4_mapped_network_is_stored_as_the_ipv4_network_it_maps() {
        let stored = normalize_allowed_cidrs(&list(&["::ffff:203.0.113.0/120", "::ffff:0:0/96"]))
            .unwrap()
            .unwrap();
        assert_eq!(stored, list(&["0.0.0.0/0", "203.0.113.0/24"]));

        let sources = AllowedSources::from_stored(Some(&stored[1..]));
        assert!(sources.allows(ip("203.0.113.5")));
        assert!(sources.allows(ip("::ffff:203.0.113.5")));
        assert!(!sources.allows(ip("203.0.114.5")));
        // A network wider than the mapped range is not a mapped network.
        assert_eq!(
            normalize_allowed_cidrs(&list(&["::/64"])).unwrap(),
            Some(list(&["::/64"]))
        );
    }

    #[test]
    fn an_empty_list_means_no_restriction() {
        assert_eq!(normalize_allowed_cidrs(&[]).unwrap(), None);
    }

    #[test]
    fn invalid_entries_are_refused_by_name() {
        for entry in [
            "office",
            "203.0.113.0/33",
            "10.0.0.0/8/8",
            "",
            "   ",
            "2001:db8::/129",
        ] {
            match normalize_allowed_cidrs(&list(&[entry])) {
                Err(AllowedCidrsError::Invalid { entry: named, .. }) => assert_eq!(named, entry),
                other => panic!("{entry:?} was accepted: {other:?}"),
            }
        }
        let long = "1".repeat(200);
        match normalize_allowed_cidrs(&[long]) {
            Err(AllowedCidrsError::Invalid { entry, .. }) => assert_eq!(entry.len(), 64),
            other => panic!("an oversized entry was accepted: {other:?}"),
        }
    }

    #[test]
    fn the_list_is_bounded() {
        let at_limit: Vec<String> = (0..MAX_ALLOWED_CIDRS)
            .map(|n| format!("10.0.{n}.0/24"))
            .collect();
        assert_eq!(
            normalize_allowed_cidrs(&at_limit).unwrap().map(|l| l.len()),
            Some(MAX_ALLOWED_CIDRS)
        );
        let mut over = at_limit;
        over.push("10.1.0.0/24".to_string());
        assert_eq!(
            normalize_allowed_cidrs(&over),
            Err(AllowedCidrsError::TooMany {
                count: MAX_ALLOWED_CIDRS + 1
            })
        );
    }

    #[test]
    fn a_key_without_a_list_is_allowed_from_anywhere_even_an_unknown_source() {
        assert!(source_allowed(None, ip("198.51.100.4")));
        assert!(source_allowed(None, None));
        assert!(AllowedSources::ANYWHERE.allows(None));
        assert!(!AllowedSources::ANYWHERE.is_restricted());
    }

    #[test]
    fn a_listed_key_is_allowed_only_from_its_networks() {
        let allowed = list(&["203.0.113.0/24", "2001:db8::/32", "198.51.100.4/32"]);
        let sources = AllowedSources::from_stored(Some(&allowed));
        assert!(sources.is_restricted());
        for inside in [
            "203.0.113.1",
            "203.0.113.255",
            "2001:db8::1",
            "198.51.100.4",
        ] {
            assert!(sources.allows(ip(inside)), "{inside}");
        }
        for outside in [
            "203.0.114.1",
            "198.51.100.5",
            "2001:db9::1",
            "127.0.0.1",
            "::1",
        ] {
            assert!(!sources.allows(ip(outside)), "{outside}");
        }
        // An IPv4 client seen through a dual-stack socket is still IPv4.
        assert!(sources.allows(ip("::ffff:203.0.113.9")));
        assert!(!sources.allows(ip("::ffff:203.0.114.9")));
    }

    #[test]
    fn a_listed_key_is_refused_when_the_source_is_unknown() {
        let allowed = list(&["0.0.0.0/0", "::/0"]);
        assert!(!source_allowed(Some(allowed.as_slice()), None));
        assert!(source_allowed(Some(allowed.as_slice()), ip("198.51.100.4")));
    }

    #[test]
    fn a_list_covers_another_only_by_containment() {
        let sources = |entries: &[&str]| AllowedSources::from_stored(Some(&list(entries)));
        let office = sources(&["203.0.113.0/24", "2001:db8::/32"]);
        for inside in [
            &["203.0.113.0/24"][..],
            &["203.0.113.9/32", "203.0.113.128/25"],
            &["2001:db8:7::/48"],
            // The IPv4-mapped spelling of a network it contains.
            &["::ffff:203.0.113.0/121"],
            // Nothing allowed is no more than anything.
            &[],
        ] {
            assert!(office.covers(&sources(inside)), "{inside:?}");
        }
        for outside in [
            &["203.0.112.0/23"][..],
            &["203.0.113.9/32", "198.51.100.4/32"],
            &["0.0.0.0/0"],
            &["::/0"],
            // As text these start like an allowed entry.
            &["203.0.113.0/2"],
            &["2001:db8::/31"],
            &["::ffff:203.0.112.0/119"],
        ] {
            assert!(!office.covers(&sources(outside)), "{outside:?}");
        }
        assert!(!office.covers(&AllowedSources::ANYWHERE));
        assert!(AllowedSources::ANYWHERE.covers(&office));
        assert!(AllowedSources::ANYWHERE.covers(&AllowedSources::ANYWHERE));
        // Every address listed is still not "no list": a request from an
        // unknown address is refused by one and not by the other.
        assert!(!sources(&["0.0.0.0/0", "::/0"]).covers(&AllowedSources::ANYWHERE));
        // Two halves cover their whole; all of IPv6 covers no IPv4 client.
        assert!(
            sources(&["203.0.113.0/25", "203.0.113.128/25"]).covers(&sources(&["203.0.113.0/24"]))
        );
        assert!(!sources(&["::/0"]).covers(&sources(&["::ffff:203.0.113.0/120"])));
    }

    #[test]
    fn an_intersection_keeps_what_both_lists_allow() {
        let sources = |entries: &[&str]| AllowedSources::from_stored(Some(&list(entries)));
        assert_eq!(
            sources(&["203.0.113.0/24", "10.0.0.0/8", "2001:db8::/32"]).intersection(&sources(&[
                "203.0.112.0/23",
                "10.1.0.0/16",
                "2001:db9::/32"
            ])),
            Some(list(&["10.1.0.0/16", "203.0.113.0/24"]))
        );
        assert_eq!(
            sources(&["10.0.0.0/8"]).intersection(&sources(&["203.0.113.0/24"])),
            Some(Vec::new())
        );
        assert_eq!(
            AllowedSources::ANYWHERE.intersection(&sources(&["10.0.0.0/8"])),
            Some(list(&["10.0.0.0/8"]))
        );
        assert_eq!(
            AllowedSources::ANYWHERE.intersection(&AllowedSources::ANYWHERE),
            None
        );
    }

    #[test]
    fn a_stored_entry_that_does_not_parse_matches_nothing() {
        let allowed = list(&["not-a-network", "203.0.113.0/24"]);
        assert!(source_allowed(Some(allowed.as_slice()), ip("203.0.113.5")));
        assert!(!source_allowed(
            Some(allowed.as_slice()),
            ip("198.51.100.4")
        ));
        let only_garbage = list(&["not-a-network"]);
        assert!(!source_allowed(
            Some(only_garbage.as_slice()),
            ip("198.51.100.4")
        ));
        // An empty stored list (the column refuses one) allows nothing.
        assert!(!source_allowed(Some(&[]), ip("198.51.100.4")));
    }
}
