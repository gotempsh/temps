// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The rules for a server's pool: which ranges it may hold and where its
//! ports are published. Pure, so every rule is tested without a database.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use temps_entities::public_port_pools::PoolRange;

/// The pool the console suggests: clear of the ephemeral range and of the
/// database clusters' first blocks.
pub const SUGGESTED_RANGE: PoolRange = PoolRange {
    start: 20000,
    end: 29999,
};

/// Ranges one pool may list, after merging.
pub const MAX_RANGES: usize = 64;

/// Ports no pool may hold on any server, and what uses them.
const RESERVED: &[(u16, u16, &str)] = &[
    (22, 22, "SSH"),
    (53, 53, "DNS"),
    (80, 80, "the Temps proxy"),
    (443, 443, "the Temps proxy"),
    (591, 591, "the internal proxy"),
    (2375, 2376, "the Docker API"),
    (3000, 3000, "the Temps console"),
    (3100, 3100, "the Temps agent"),
    (4789, 4789, "the container overlay network"),
    (7480, 7489, "tunnels"),
    (51820, 51820, "the WireGuard mesh"),
];

/// Why a pool was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PoolRefused {
    #[error("range {start}-{end} is not a range of ports: both ends are between 1 and 65535 and the first is not above the last")]
    NotARange { start: u16, end: u16 },
    #[error("a pool holds at most {MAX_RANGES} separate ranges, and this one has {count}")]
    TooMany { count: usize },
    #[error("port {port} is used by {owner} and cannot be in the pool")]
    Reserved { port: u16, owner: String },
    #[error(
        "range {start}-{end} overlaps {first}-{last}, the ports this server gives to outgoing \
         connections and to containers that ask for any port. A claimed port there could be \
         taken while its own container is stopped. Use ports below {first}, for example \
         20000-29999"
    )]
    Ephemeral {
        start: u16,
        end: u16,
        first: u16,
        last: u16,
    },
    #[error("'{address}' cannot be used to publish ports: {reason}")]
    PublishAddress { address: String, reason: String },
    #[error("'{address}' is not an IP address or a hostname that clients can be given")]
    PublicAddress { address: String },
}

/// The ranges sorted, with the ones that touch or overlap merged, or why they
/// cannot be a pool on this server. `also_reserved` are ports this server in
/// particular uses, with what uses them.
pub fn normalize(
    ranges: &[PoolRange],
    ephemeral: (u16, u16),
    also_reserved: &[(u16, String)],
) -> Result<Vec<PoolRange>, PoolRefused> {
    let mut sorted = ranges.to_vec();
    for range in &sorted {
        if range.start == 0 || range.start > range.end {
            return Err(PoolRefused::NotARange {
                start: range.start,
                end: range.end,
            });
        }
    }
    sorted.sort_unstable();
    let mut merged: Vec<PoolRange> = Vec::with_capacity(sorted.len());
    for range in sorted {
        match merged.last_mut() {
            Some(last) if range.start <= last.end.saturating_add(1) => {
                last.end = last.end.max(range.end);
            }
            _ => merged.push(range),
        }
    }
    if merged.len() > MAX_RANGES {
        return Err(PoolRefused::TooMany {
            count: merged.len(),
        });
    }
    for range in &merged {
        if let Some((first, _, owner)) = RESERVED
            .iter()
            .find(|(first, last, _)| *first <= range.end && *last >= range.start)
        {
            return Err(PoolRefused::Reserved {
                port: (*first).max(range.start),
                owner: (*owner).to_string(),
            });
        }
        if let Some((port, owner)) = also_reserved
            .iter()
            .find(|(port, _)| contains(range, *port))
        {
            return Err(PoolRefused::Reserved {
                port: *port,
                owner: owner.clone(),
            });
        }
        let (first, last) = ephemeral;
        if range.start <= last && range.end >= first {
            return Err(PoolRefused::Ephemeral {
                start: range.start,
                end: range.end,
                first,
                last,
            });
        }
    }
    Ok(merged)
}

fn contains(range: &PoolRange, port: u16) -> bool {
    (range.start..=range.end).contains(&port)
}

/// Whether the pool gives out `port`.
pub fn holds(ranges: &[PoolRange], port: u16) -> bool {
    ranges.iter().any(|range| contains(range, port))
}

/// The port to give a claim that named none: the container's own port when
/// the pool has it free, since many clients assume the protocol's default,
/// otherwise the lowest free one.
pub fn first_free(ranges: &[PoolRange], taken: &BTreeSet<u16>, preferred: u16) -> Option<u16> {
    free(ranges, taken, preferred).next()
}

/// Every free port, the best one to give first: see [`first_free`].
pub fn free<'a>(
    ranges: &'a [PoolRange],
    taken: &'a BTreeSet<u16>,
    preferred: u16,
) -> impl Iterator<Item = u16> + 'a {
    std::iter::once(preferred)
        .filter(|port| holds(ranges, *port))
        .chain(
            ranges
                .iter()
                .flat_map(|range| range.start..=range.end)
                .filter(move |port| *port != preferred),
        )
        .filter(|port| !taken.contains(port))
}

/// `1000-2000, 25565`, for messages.
pub fn describe(ranges: &[PoolRange]) -> String {
    ranges
        .iter()
        .map(|range| {
            if range.start == range.end {
                range.start.to_string()
            } else {
                format!("{}-{}", range.start, range.end)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A local address ports can be published on: one specific IPv4 address that
/// others can reach. Never all interfaces, which would also open the port on
/// the private network and the mesh.
pub fn parse_publish_address(raw: &str) -> Result<Ipv4Addr, PoolRefused> {
    let refuse = |reason: &str| PoolRefused::PublishAddress {
        address: raw.to_string(),
        reason: reason.to_string(),
    };
    let address: Ipv4Addr = raw
        .trim()
        .parse()
        .map_err(|_| refuse("it is not an IPv4 address"))?;
    if address.is_unspecified() {
        return Err(refuse(
            "it means every address of the server, private ones included; name one",
        ));
    }
    if address.is_loopback() {
        return Err(refuse("only the server itself can reach it"));
    }
    if address.is_multicast() || address.is_broadcast() || address.is_link_local() {
        return Err(refuse("it is not an address of one server"));
    }
    Ok(address)
}

/// What clients are given: an IP address or a hostname, never with a port or
/// a scheme.
pub fn parse_public_address(raw: &str) -> Result<String, PoolRefused> {
    let address = raw.trim();
    let refused = || PoolRefused::PublicAddress {
        address: address.to_string(),
    };
    if let Ok(ip) = address.parse::<std::net::IpAddr>() {
        return if ip.is_unspecified() || ip.is_loopback() {
            Err(refused())
        } else {
            Ok(address.to_string())
        };
    }
    let label = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    // `play.example.com.` is the same name, spelled in full.
    let address = address.strip_suffix('.').unwrap_or(address);
    // All digits and dots is a mistyped IP address, not a name.
    let numeric = address.chars().all(|c| c.is_ascii_digit() || c == '.');
    if numeric || address.len() > 253 || !address.split('.').all(label) {
        return Err(refused());
    }
    Ok(address.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPHEMERAL: (u16, u16) = (32768, 60999);

    fn range(start: u16, end: u16) -> PoolRange {
        PoolRange { start, end }
    }

    #[test]
    fn ranges_are_sorted_and_merged() {
        let pool = normalize(
            &[
                range(25565, 25565),
                range(20010, 20020),
                range(20000, 20009),
            ],
            EPHEMERAL,
            &[],
        )
        .unwrap();
        assert_eq!(pool, vec![range(20000, 20020), range(25565, 25565)]);
        assert_eq!(describe(&pool), "20000-20020, 25565");
        assert_eq!(normalize(&[], EPHEMERAL, &[]).unwrap(), vec![]);
    }

    #[test]
    fn a_range_that_is_not_one_is_refused() {
        for (start, end) in [(0, 10), (20, 10)] {
            assert_eq!(
                normalize(&[range(start, end)], EPHEMERAL, &[]),
                Err(PoolRefused::NotARange { start, end })
            );
        }
    }

    #[test]
    fn ports_temps_uses_are_refused_wherever_they_fall_in_a_range() {
        for (pool, port) in [
            (range(1, 21), None),
            (range(20, 30), Some(22)),
            (range(443, 443), Some(443)),
            (range(7485, 7600), Some(7485)),
            (range(4000, 5000), Some(4789)),
        ] {
            let refused = normalize(&[pool], EPHEMERAL, &[]).err();
            match port {
                None => assert_eq!(refused, None),
                Some(port) => assert!(
                    matches!(refused, Some(PoolRefused::Reserved { port: p, .. }) if p == port),
                    "{pool:?}: {refused:?}"
                ),
            }
        }
        let refused = normalize(
            &[range(8000, 9000)],
            EPHEMERAL,
            &[(8443, "its agent".into())],
        )
        .unwrap_err();
        assert_eq!(
            refused.to_string(),
            "port 8443 is used by its agent and cannot be in the pool"
        );
    }

    #[test]
    fn the_servers_own_ephemeral_range_is_refused() {
        for pool in [
            range(32768, 32768),
            range(30000, 40000),
            range(60999, 61000),
        ] {
            assert!(
                matches!(
                    normalize(&[pool], EPHEMERAL, &[]),
                    Err(PoolRefused::Ephemeral { .. })
                ),
                "{pool:?}"
            );
        }
        assert!(normalize(&[range(61000, 62000)], EPHEMERAL, &[]).is_ok());
        assert!(normalize(&[SUGGESTED_RANGE], EPHEMERAL, &[]).is_ok());
    }

    #[test]
    fn too_many_ranges_are_refused_after_merging() {
        let apart: Vec<_> = (0..=MAX_RANGES as u16)
            .map(|i| range(20000 + i * 2, 20000 + i * 2))
            .collect();
        assert_eq!(
            normalize(&apart, EPHEMERAL, &[]),
            Err(PoolRefused::TooMany {
                count: MAX_RANGES + 1
            })
        );
        let touching: Vec<_> = (0..200).map(|i| range(20000 + i, 20000 + i)).collect();
        assert_eq!(
            normalize(&touching, EPHEMERAL, &[]).unwrap(),
            vec![range(20000, 20199)]
        );
    }

    #[test]
    fn the_containers_own_port_is_preferred_when_the_pool_has_it_free() {
        let pool = [range(7777, 7778), range(20000, 20001)];
        let none = BTreeSet::new();
        assert_eq!(first_free(&pool, &none, 20001), Some(20001));
        assert_eq!(first_free(&pool, &none, 9999), Some(7777));
        assert_eq!(first_free(&pool, &[20001].into(), 20001), Some(7777));
        assert_eq!(
            first_free(&pool, &[7777, 7778, 20000, 20001].into(), 7777),
            None
        );
        assert_eq!(first_free(&[], &none, 7777), None);
    }

    #[test]
    fn ports_are_published_on_one_reachable_address() {
        assert_eq!(
            parse_publish_address(" 203.0.113.7 ").unwrap(),
            Ipv4Addr::new(203, 0, 113, 7)
        );
        assert!(parse_publish_address("10.0.0.4").is_ok());
        for refused in [
            "0.0.0.0",
            "127.0.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "169.254.1.1",
            "::",
            "2001:db8::1",
            "play.example.com",
            "",
        ] {
            assert!(parse_publish_address(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn clients_are_given_an_ip_or_a_hostname() {
        assert_eq!(
            parse_public_address("Play.Example.com").unwrap(),
            "play.example.com"
        );
        assert_eq!(parse_public_address("203.0.113.7").unwrap(), "203.0.113.7");
        assert_eq!(
            parse_public_address("play.example.com.").unwrap(),
            "play.example.com"
        );
        for refused in [
            "",
            "0.0.0.0",
            "127.0.0.1",
            "203.0.113",
            "https://play.example.com",
            "play.example.com:7777",
            "play example.com",
            ".",
            "play.example.com..",
            "203.0.113.7.",
            "-play.example.com",
        ] {
            assert!(parse_public_address(refused).is_err(), "{refused}");
        }
    }
}
