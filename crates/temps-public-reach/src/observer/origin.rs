// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which address the observer measures, and when it refuses to.
//!
//! The origin is the TCP peer of the measurement request, and nothing else:
//! no request field and no forwarding header (`X-Forwarded-For`,
//! `Forwarded`, `CF-Connecting-IP`) is read. An address is refused when
//! connecting to it would not measure a server on the internet, or could
//! reach something it must not:
//!
//! - private, loopback, link-local, CGNAT, multicast, cloud metadata,
//!   reserved and documentation ranges ([`temps_core::url_validation`]);
//! - a CDN edge ([`temps_core::known_proxies`]): the request came through
//!   the CDN, so its peer is the CDN, not the instance;
//! - the observer's own addresses: the address the request arrived on, and
//!   any the operator lists, so the observer never connects to itself.

use std::net::IpAddr;

use temps_core::url_validation::{validate_ipv4, validate_ipv6, UrlValidationError};

/// Why the observer will not measure a connection's peer. The messages
/// never contain the address: they are returned to whoever asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OriginRefusal {
    #[error(
        "the request came from an address that is not on the public internet ({reason}); \
         the observer only measures public addresses"
    )]
    NotPublic { reason: String },
    #[error(
        "the request came through {provider}'s edge, so its address is {provider}'s, not the \
         server's; send the measurement from the server itself, not through a proxy"
    )]
    Cdn { provider: &'static str },
    #[error("the request came from one of the observer's own addresses")]
    ObserverOwned,
}

/// The address to measure: `peer` with an IPv4-mapped IPv6 address
/// unwrapped, or why it is refused. `own` are the observer's addresses,
/// including the local address the request arrived on.
pub fn judge_origin(peer: IpAddr, own: &[IpAddr]) -> Result<IpAddr, OriginRefusal> {
    let peer = canonical(peer);
    let public: Result<(), UrlValidationError> = match peer {
        IpAddr::V4(ip) => validate_ipv4(&ip),
        IpAddr::V6(ip) => validate_ipv6(&ip),
    };
    if let Err(error) = public {
        return Err(OriginRefusal::NotPublic {
            reason: range_name(&error).to_string(),
        });
    }
    if let Some(proxy) = temps_core::known_proxies::known_proxy(peer) {
        return Err(OriginRefusal::Cdn {
            provider: proxy.name(),
        });
    }
    if own.iter().any(|address| canonical(*address) == peer) {
        return Err(OriginRefusal::ObserverOwned);
    }
    Ok(peer)
}

/// The kind of range an address was refused for, in the observer's own
/// words: the shared validation messages mention settings of a Temps
/// instance that mean nothing to the observer's caller.
fn range_name(error: &UrlValidationError) -> &'static str {
    match error {
        UrlValidationError::PrivateIp => "a private range",
        UrlValidationError::LoopbackIp => "loopback",
        UrlValidationError::LinkLocalIp => "link-local",
        UrlValidationError::CloudMetadata => "a cloud metadata address",
        UrlValidationError::MulticastIp => "multicast",
        UrlValidationError::BroadcastIp => "broadcast",
        UrlValidationError::DocumentationIp => "a documentation range",
        UrlValidationError::UnspecifiedIp => "unspecified",
        UrlValidationError::ReservedIp => "a reserved or shared range",
        UrlValidationError::InvalidFormat(_)
        | UrlValidationError::InvalidScheme
        | UrlValidationError::DnsResolutionFailed(_)
        | UrlValidationError::DomainResolvesToBlockedIp
        | UrlValidationError::NotLocalOrPrivate
        | UrlValidationError::InvalidTrustedNetwork { .. } => "not a public address",
    }
}

/// `::ffff:a.b.c.d` is the IPv4 address it carries.
pub fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Public addresses used by tests. These are ordinary unicast addresses
    // chosen only for their range; nothing connects to them.
    const PUBLIC_V4: &str = "11.22.33.44";
    const PUBLIC_V6: &str = "2a01:4f9:1:2::3";

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn a_public_peer_is_measured() {
        assert_eq!(judge_origin(ip(PUBLIC_V4), &[]), Ok(ip(PUBLIC_V4)));
        assert_eq!(judge_origin(ip(PUBLIC_V6), &[]), Ok(ip(PUBLIC_V6)));
    }

    #[test]
    fn private_loopback_and_link_local_peers_are_refused() {
        for address in [
            "10.0.0.5",
            "172.16.3.4",
            "192.168.1.10",
            "127.0.0.1",
            "169.254.169.254",
            "169.254.10.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:10.0.0.5",
            "::ffff:127.0.0.1",
        ] {
            assert!(
                matches!(
                    judge_origin(ip(address), &[]),
                    Err(OriginRefusal::NotPublic { .. })
                ),
                "{address} must be refused"
            );
        }
    }

    #[test]
    fn reserved_cgnat_and_multicast_peers_are_refused() {
        for address in [
            "100.64.0.1",
            "0.1.2.3",
            "240.0.0.1",
            "255.255.255.255",
            "224.0.0.1",
            "198.18.0.1",
            "0.0.0.0",
            "::",
            "ff02::1",
        ] {
            assert!(
                matches!(
                    judge_origin(ip(address), &[]),
                    Err(OriginRefusal::NotPublic { .. })
                ),
                "{address} must be refused"
            );
        }
    }

    #[test]
    fn documentation_peers_are_refused() {
        for address in ["192.0.2.1", "198.51.100.7", "203.0.113.9", "2001:db8::1"] {
            assert!(
                matches!(
                    judge_origin(ip(address), &[]),
                    Err(OriginRefusal::NotPublic { .. })
                ),
                "{address} must be refused"
            );
        }
    }

    #[test]
    fn cdn_edge_peers_are_refused() {
        for address in ["104.16.0.1", "2606:4700::1", "::ffff:104.16.0.1"] {
            assert_eq!(
                judge_origin(ip(address), &[]),
                Err(OriginRefusal::Cdn {
                    provider: "Cloudflare"
                }),
                "{address} is a Cloudflare edge"
            );
        }
    }

    #[test]
    fn the_observers_own_addresses_are_refused() {
        let own = [ip(PUBLIC_V4)];
        assert_eq!(
            judge_origin(ip(PUBLIC_V4), &own),
            Err(OriginRefusal::ObserverOwned)
        );
        assert_eq!(
            judge_origin(ip(&format!("::ffff:{PUBLIC_V4}")), &own),
            Err(OriginRefusal::ObserverOwned),
            "a mapped spelling of an own address is still the observer's"
        );
        assert_eq!(judge_origin(ip(PUBLIC_V6), &own), Ok(ip(PUBLIC_V6)));
    }

    #[test]
    fn refusals_never_contain_the_address() {
        for address in ["10.0.0.5", "104.16.0.1", PUBLIC_V4] {
            let error = judge_origin(ip(address), &[ip(PUBLIC_V4)]).unwrap_err();
            assert!(
                !error.to_string().contains(address),
                "{error} must not echo {address}"
            );
        }
    }
}
