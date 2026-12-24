// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared helper for resolving the true client IP from a request.
//!
//! SECURITY: `X-Forwarded-For` and `X-Real-IP` are honored ONLY when the
//! immediate TCP peer is a trusted proxy (loopback or a configured CIDR). Otherwise an attacker
//! connecting directly to the API could spoof any IP they like by setting
//! these headers, defeating audit logging and IP-based controls.
//!
//! Loopback peers (the local Pingora proxy) and DB-configured proxy ranges
//! may supply forwarded headers. The shared resolver walks the chain from
//! right to left and stops at the first untrusted hop; malformed hops retain
//! the socket peer. Direct callers cannot override their address.

use axum::http::HeaderMap;
use std::net::{IpAddr, SocketAddr};

/// Resolve the real client address for a request, or `None` without a peer.
///
/// The same resolution as [`resolve_client_ip`], for callers that decide on
/// the address (an API key's allowed source networks) rather than print it.
/// An IPv4 client seen through a dual-stack socket (`::ffff:a.b.c.d`) is
/// returned as IPv4, so it compares against IPv4 networks.
///
/// `None` too when the request was forwarded and still resolves to loopback.
/// A proxy on this host whose own forwarded address is not trusted
/// (`trust_loopback_forwarded_ip` off) reaches Temps from `127.0.0.1` for
/// every visitor, so that address says nothing about who is calling: a key
/// limited to `127.0.0.1` would work from anywhere. Only a request that
/// arrives without a forwarding header is this machine's own.
pub fn resolve_client_ip_addr(headers: &HeaderMap, peer: Option<SocketAddr>) -> Option<IpAddr> {
    let peer = peer?;
    let resolved = crate::trusted_proxies::resolve_trusted_proxy_ip(peer.ip(), headers, true)
        .unwrap_or(peer.ip());
    let resolved = match resolved {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    };
    if resolved.is_loopback() && was_forwarded(headers) {
        return None;
    }
    Some(resolved)
}

/// Whether a proxy handled the request, as its headers tell.
fn was_forwarded(headers: &HeaderMap) -> bool {
    ["x-forwarded-for", "x-real-ip", "forwarded"]
        .iter()
        .any(|name| headers.contains_key(*name))
}

/// Resolve the real client IP for a request.
///
/// A missing peer produces `"unknown"`. X-Real-IP is used only when XFF is absent.
pub fn resolve_client_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    peer.map(|peer| {
        crate::trusted_proxies::resolve_trusted_proxy_ip(peer.ip(), headers, true)
            .unwrap_or(peer.ip())
            .to_string()
    })
    .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn parse_addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    /// The address form agrees with the printed one, cannot be forged by a
    /// direct caller, and reads an IPv4-mapped peer as IPv4.
    #[test]
    fn the_address_form_follows_the_same_trust_rules() {
        let forwarded = make_headers(&[("x-forwarded-for", "203.0.113.9")]);
        assert_eq!(
            resolve_client_ip_addr(&forwarded, Some(parse_addr("127.0.0.1:1234"))),
            Some("203.0.113.9".parse().unwrap()),
            "the local proxy's forwarded address is the client"
        );
        assert_eq!(
            resolve_client_ip_addr(&forwarded, Some(parse_addr("198.51.100.7:443"))),
            Some("198.51.100.7".parse().unwrap()),
            "a direct caller cannot claim another address"
        );
        assert_eq!(
            resolve_client_ip_addr(
                &HeaderMap::new(),
                Some(parse_addr("[::ffff:198.51.100.7]:443"))
            ),
            Some("198.51.100.7".parse().unwrap())
        );
        assert_eq!(resolve_client_ip_addr(&forwarded, None), None);
    }

    /// Behind a proxy on this host whose forwarded address is not trusted,
    /// every visitor looks like loopback: the address is unknown, not local.
    #[test]
    fn a_forwarded_request_never_resolves_to_loopback() {
        for peer in ["127.0.0.1:1234", "[::1]:1234", "[::ffff:127.0.0.1]:1234"] {
            for headers in [
                make_headers(&[("x-forwarded-for", "127.0.0.1")]),
                make_headers(&[("x-forwarded-for", "203.0.113.9, 127.0.0.1")]),
                make_headers(&[("x-forwarded-for", "::1")]),
                make_headers(&[("x-forwarded-for", "::ffff:127.0.0.1")]),
                make_headers(&[("x-forwarded-for", "not an address")]),
                make_headers(&[("x-real-ip", "127.0.0.1")]),
                make_headers(&[("forwarded", "for=203.0.113.9")]),
            ] {
                let resolved = resolve_client_ip_addr(&headers, Some(parse_addr(peer)));
                assert!(
                    resolved.is_none_or(|ip| !ip.is_loopback()),
                    "{peer} {headers:?}: {resolved:?}"
                );
            }
            // A caller on this machine that no proxy handled is loopback.
            assert!(
                resolve_client_ip_addr(&HeaderMap::new(), Some(parse_addr(peer)))
                    .is_some_and(|ip| ip.is_loopback()),
                "{peer}"
            );
        }
        // The printed address, for audit logs, is unchanged.
        let forwarded = make_headers(&[("x-forwarded-for", "127.0.0.1")]);
        assert_eq!(
            resolve_client_ip(&forwarded, Some(parse_addr("127.0.0.1:1234"))),
            "127.0.0.1"
        );
    }

    /// Loopback peer with multi-hop XFF → rightmost entry (proxy-appended).
    #[test]
    fn loopback_peer_xff_returns_rightmost() {
        let headers = make_headers(&[("x-forwarded-for", "1.2.3.4, 5.6.7.8")]);
        let ip = resolve_client_ip(&headers, Some(parse_addr("127.0.0.1:1234")));
        assert_eq!(ip, "5.6.7.8");
    }

    /// Non-loopback peer with XFF → peer IP wins; XFF is ignored.
    #[test]
    fn non_loopback_peer_xff_ignored() {
        let headers = make_headers(&[("x-forwarded-for", "1.2.3.4")]);
        let ip = resolve_client_ip(&headers, Some(parse_addr("8.8.8.8:443")));
        assert_eq!(ip, "8.8.8.8");
    }

    /// No peer at all → "unknown" regardless of headers.
    #[test]
    fn no_peer_returns_unknown() {
        let headers = make_headers(&[("x-forwarded-for", "1.2.3.4")]);
        let ip = resolve_client_ip(&headers, None);
        assert_eq!(ip, "unknown");
    }

    /// Loopback peer, no XFF, X-Real-IP present → X-Real-IP used.
    #[test]
    fn loopback_peer_no_xff_uses_x_real_ip() {
        let headers = make_headers(&[("x-real-ip", "9.9.9.9")]);
        let ip = resolve_client_ip(&headers, Some(parse_addr("127.0.0.1:5555")));
        assert_eq!(ip, "9.9.9.9");
    }

    /// Loopback peer, no XFF, no X-Real-IP → peer IP used.
    #[test]
    fn loopback_peer_no_headers_returns_peer_ip() {
        let headers = make_headers(&[]);
        let ip = resolve_client_ip(&headers, Some(parse_addr("127.0.0.1:5555")));
        assert_eq!(ip, "127.0.0.1");
    }

    /// IPv6 loopback peer (::1) is also trusted.
    #[test]
    fn ipv6_loopback_peer_xff_trusted() {
        let headers = make_headers(&[("x-forwarded-for", "10.0.0.1")]);
        let ip = resolve_client_ip(&headers, Some(parse_addr("[::1]:1234")));
        assert_eq!(ip, "10.0.0.1");
    }

    /// Attacker rotating XFF per request while connecting directly → always peer.
    #[test]
    fn non_loopback_attacker_cannot_rotate_xff() {
        let peer = Some(parse_addr("203.0.113.5:42424"));
        let h1 = make_headers(&[("x-forwarded-for", "1.1.1.1")]);
        let h2 = make_headers(&[("x-forwarded-for", "2.2.2.2")]);
        let h3 = make_headers(&[("x-real-ip", "9.9.9.9")]);

        assert_eq!(resolve_client_ip(&h1, peer), "203.0.113.5");
        assert_eq!(resolve_client_ip(&h2, peer), "203.0.113.5");
        assert_eq!(resolve_client_ip(&h3, peer), "203.0.113.5");
    }
}
