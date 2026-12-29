// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The two spellings of a hostname on a service that answers with the IPv4
//! address written in the name.
//!
//! `app.203-0-113-7.sslip.io` and `app.203.0.113.7.sslip.io` are different
//! names with the same address, so both reach this server, but an install
//! configures only one of them as its domain: the installer writes the dashed
//! one. Someone who builds the address from the server's IP types the dotted
//! one, and everything that compares hostnames then treats it as a stranger's
//! (no certificate for it, no route, so the console answered for the app).

use std::net::{IpAddr, Ipv4Addr};

use temps_core::worker_ingress::{address_scope, AddressScope};

use crate::onboarding::ip_name_service;

/// `host` as it is spelled under `zone`, when it names the same place with the
/// address written the other way: `app.203.0.113.7.sslip.io` under the zone
/// `203-0-113-7.sslip.io` is `app.203-0-113-7.sslip.io`, and the reverse.
///
/// `None` for everything else: a host already spelled like the zone, a zone
/// that spells no address, another address, and a name whose last label
/// before the address ends in a number from 0 to 255, in either direction.
/// The services read the leftmost address, so the dotted spelling
/// `app-1.203.0.113.7.sslip.io` is `1.203.0.113`, some other machine: it is
/// neither taken for this server's name nor given as one.
pub fn respelled_in_zone(zone: &str, host: &str) -> Option<String> {
    let host = host.trim().trim_end_matches('.');
    // Almost every host ends here, so nothing is allocated before it.
    if !SERVICE_TLDS
        .iter()
        .any(|tld| ends_with_ignore_case(host, tld))
    {
        return None;
    }

    let zone = zone
        .trim()
        .trim_start_matches("*.")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let service = ip_name_service(&zone)?;
    let spelled = zone.strip_suffix(service)?.strip_suffix('.')?;
    let (parent, address, dashed) = trailing_address(spelled)?;

    let dotted = address.to_string();
    let other = if dashed {
        dotted
    } else {
        dotted.replace('.', "-")
    };
    let host = host.to_ascii_lowercase();
    let parent_and_app = host
        .strip_suffix(service)?
        .strip_suffix('.')?
        .strip_suffix(other.as_str())?
        .strip_suffix('.')?;
    let app = if parent.is_empty() {
        parent_and_app
    } else {
        parent_and_app.strip_suffix(parent)?.strip_suffix('.')?
    };
    if app.is_empty() {
        return None;
    }
    // Whichever of the two is the dotted one would be read into the address.
    let read_into_the_address = parent_and_app
        .rsplit(['.', '-'])
        .next()
        .is_some_and(|last| last.parse::<u8>().is_ok());
    (!read_into_the_address).then(|| format!("{app}.{zone}"))
}

/// Whether `domain` is a name of one of the services for an address the
/// internet cannot reach (`192-168-1-20.sslip.io`): a private network, a
/// tailnet, this computer. It resolves everywhere and opens only inside.
///
/// What counts is the address the service answers with, which is not always
/// the one the name was written for (`apps-1.10.0.0.4.sslip.io` is
/// `1.10.0.0`).
pub fn names_inside_address(domain: &str) -> bool {
    let address = ip_name_service(domain)
        .and_then(|service| domain.strip_suffix(service)?.strip_suffix('.'))
        .and_then(answered_address);
    address.is_some_and(|ip| address_scope(IpAddr::V4(ip)) != AddressScope::Public)
}

/// The address the services answer `name` with: the leftmost four numbers
/// from 0 to 255 joined by dots only, or by dashes only.
fn answered_address(name: &str) -> Option<Ipv4Addr> {
    std::iter::once(0)
        .chain(name.match_indices(['.', '-']).map(|(at, _)| at + 1))
        .filter_map(|start| name.get(start..))
        .find_map(|rest| four_numbers(rest, '.').or_else(|| four_numbers(rest, '-')))
}

/// The four numbers `text` starts with, joined by `separator`.
fn four_numbers(text: &str, separator: char) -> Option<Ipv4Addr> {
    let mut parts = text.splitn(4, separator);
    let mut octet = |last: bool| -> Option<u8> {
        let part = parts.next()?;
        let part = if last {
            part.split(['.', '-']).next()?
        } else {
            part
        };
        // `parse` alone would take `+1`.
        (part.len() <= 3 && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse().ok())?
    };
    Some(Ipv4Addr::new(
        octet(false)?,
        octet(false)?,
        octet(false)?,
        octet(true)?,
    ))
}

/// How the names of the services end.
const SERVICE_TLDS: [&str; 2] = [".io", ".me"];

fn ends_with_ignore_case(text: &str, suffix: &str) -> bool {
    text.len()
        .checked_sub(suffix.len())
        .and_then(|start| text.get(start..))
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}

/// The address `name` ends with, what precedes it, and whether it is written
/// with dashes.
fn trailing_address(name: &str) -> Option<(&str, Ipv4Addr, bool)> {
    let (parent, label) = name.rsplit_once('.').unwrap_or(("", name));
    if label.contains('-') {
        return Some((parent, label.replace('-', ".").parse().ok()?, true));
    }
    let start = name
        .rmatch_indices('.')
        .nth(3)
        .map_or(0, |(index, _)| index + 1);
    let address = name.get(start..)?.parse().ok()?;
    let parent = name.get(..start)?.trim_end_matches('.');
    Some((parent, address, false))
}

#[cfg(test)]
mod tests {
    use super::{names_inside_address, respelled_in_zone};

    #[test]
    fn a_name_for_a_private_address_is_told_from_a_public_one() {
        for inside in [
            "192-168-1-20.sslip.io",
            "10.0.0.4.sslip.io",
            "apps.172-16-0-9.nip.io",
            "100-64-0-7.sslip.io",
            "127-0-0-1.sslip.io",
            "app-10-9-8-7.traefik.me",
            "apps-1.10-9-8-7.sslip.io",
            "10-9-8-7.apps.sslip.io",
            "10-9-8-7.203.0.113.7.sslip.io",
        ] {
            assert!(names_inside_address(inside), "{inside}");
        }
        for other in [
            "8-8-4-4.sslip.io",
            "sslip.io",
            "apps.example.com",
            "192-168-1-20.example.com",
            "x.sslip.io",
            // The services read the leftmost numbers: 1.192.168.1.
            "apps-1.192.168.1.20.sslip.io",
            "10.0.0.sslip.io",
            "10.0-0.4.sslip.io",
            "10.0.0.400.sslip.io",
        ] {
            assert!(!names_inside_address(other), "{other}");
        }
    }

    const DASHED: &str = "203-0-113-7.sslip.io";
    const DOTTED: &str = "203.0.113.7.sslip.io";

    #[test]
    fn a_name_spelled_the_other_way_is_the_zones_own() {
        for (zone, host, expected) in [
            (
                DASHED,
                "console.203.0.113.7.sslip.io",
                "console.203-0-113-7.sslip.io",
            ),
            (
                DASHED,
                "my-app-production.203.0.113.7.sslip.io",
                "my-app-production.203-0-113-7.sslip.io",
            ),
            (
                DASHED,
                "App.203.0.113.7.SSLIP.io.",
                "app.203-0-113-7.sslip.io",
            ),
            (
                "*.203-0-113-7.sslip.io",
                "app.203.0.113.7.sslip.io",
                "app.203-0-113-7.sslip.io",
            ),
            (
                DASHED,
                "a.b.203.0.113.7.sslip.io",
                "a.b.203-0-113-7.sslip.io",
            ),
            (
                DOTTED,
                "console.203-0-113-7.sslip.io",
                "console.203.0.113.7.sslip.io",
            ),
            (
                "203-0-113-7.nip.io",
                "app.203.0.113.7.nip.io",
                "app.203-0-113-7.nip.io",
            ),
            (
                "apps.203-0-113-7.sslip.io",
                "shop.apps.203.0.113.7.sslip.io",
                "shop.apps.203-0-113-7.sslip.io",
            ),
            (
                "apps.203.0.113.7.sslip.io",
                "shop.apps.203-0-113-7.sslip.io",
                "shop.apps.203.0.113.7.sslip.io",
            ),
        ] {
            assert_eq!(
                respelled_in_zone(zone, host).as_deref(),
                Some(expected),
                "{host} under {zone}"
            );
        }
    }

    #[test]
    fn other_names_are_left_alone() {
        for (zone, host) in [
            // Already spelled like the zone.
            (DASHED, "app.203-0-113-7.sslip.io"),
            (DOTTED, "app.203.0.113.7.sslip.io"),
            // The zone itself: no application, and the console is elsewhere.
            (DASHED, DOTTED),
            // Another address, another service, another parent.
            (DASHED, "app.203.0.113.8.sslip.io"),
            (DASHED, "app.203.0.113.7.nip.io"),
            ("apps.203-0-113-7.sslip.io", "shop.203.0.113.7.sslip.io"),
            (DASHED, "203.0.113.7.sslip.io.example.com"),
            (DASHED, "app203.0.113.7.sslip.io"),
            // Not a zone that spells an address.
            ("apps.example.com", "app.203.0.113.7.sslip.io"),
            ("sslip.io", "app.203.0.113.7.sslip.io"),
            ("1-2-3.sslip.io", "app.1.2.3.sslip.io"),
            ("999-0-113-7.sslip.io", "app.999.0.113.7.sslip.io"),
            ("", "app.203.0.113.7.sslip.io"),
            // Not names at all.
            (DASHED, ""),
            (DASHED, "203.0.113.7"),
            (DASHED, "ñandú.io"),
        ] {
            assert_eq!(respelled_in_zone(zone, host), None, "{host} under {zone}");
        }
    }

    /// `app-1.203.0.113.7.sslip.io` is the address 1.203.0.113, so no order may be
    /// sent for it, no visitor of this server asked for it, and no visitor is
    /// sent there.
    #[test]
    fn a_number_before_a_dotted_address_belongs_to_the_address() {
        for host in [
            "app-1.203.0.113.7.sslip.io",
            "pr-42.203.0.113.7.sslip.io",
            "42.203.0.113.7.sslip.io",
        ] {
            assert_eq!(respelled_in_zone(DASHED, host), None, "{host}");
        }
        // Not an octet, so the address is still the server's.
        assert_eq!(
            respelled_in_zone(DASHED, "app-2024.203.0.113.7.sslip.io").as_deref(),
            Some("app-2024.203-0-113-7.sslip.io")
        );
        // Under a dotted zone the dashed name is this server's, but its dotted
        // spelling is not, so it is not given.
        assert_eq!(
            respelled_in_zone(DOTTED, "app-1.203-0-113-7.sslip.io"),
            None
        );
        assert_eq!(
            respelled_in_zone(DOTTED, "app-256.203-0-113-7.sslip.io").as_deref(),
            Some("app-256.203.0.113.7.sslip.io")
        );
    }
}
