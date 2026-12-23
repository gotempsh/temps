// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What decides a managed service container's overlay address, shared by the
//! control plane and the node agent.
//!
//! A service is reached through a DNS record that names its container's
//! overlay address. When the container is replaced, the replacement must
//! come up on the same address, or the record keeps naming the old one and
//! the next container to take that address receives the service's traffic.
//! Two things make that hold:
//!
//! - a recreate sets the original aside under [`is_set_aside_name`] while
//!   the replacement is created, so the agent can find the original and give
//!   its fixed address to the replacement;
//! - a create carries an [`OverlayAddressHint`]: the address the service's
//!   records name now (kept when free) and every address other records on
//!   that node still name (never handed out).

use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

/// What a recreate inserts between a container's name and the timestamp of
/// the name its original is set aside under.
pub const SET_ASIDE_INFIX: &str = "-pre-recreate-";

/// Digits of the set-aside timestamp: `%Y%m%d%H%M%S` and nine of nanoseconds.
pub const SET_ASIDE_STAMP_DIGITS: usize = 23;

/// Whether `name` is exactly the name a recreate sets `container_name`'s
/// original aside under: `<container>-pre-recreate-` followed by the 23-digit
/// timestamp and nothing else. Another service whose name merely starts the
/// same way does not count.
pub fn is_set_aside_name(container_name: &str, name: &str) -> bool {
    let container_name = container_name.trim_start_matches('/');
    name.trim_start_matches('/')
        .strip_prefix(container_name)
        .and_then(|rest| rest.strip_prefix(SET_ASIDE_INFIX))
        .is_some_and(|stamp| {
            stamp.len() == SET_ASIDE_STAMP_DIGITS && stamp.bytes().all(|b| b.is_ascii_digit())
        })
}

/// Most addresses one hint reserves. A node runs at most a few hundred
/// containers; this only bounds a request built from a corrupt registry.
pub const MAX_RESERVED_OVERLAY_ADDRESSES: usize = 4096;

/// How the agent picks a new service container's overlay address, sent by
/// the control plane with a create. Absent from older control planes, in
/// which case the agent picks the highest free address as before.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct OverlayAddressHint {
    /// The address the service's own records name now. Kept when no other
    /// container holds it, so recreating the service does not move it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub preferred: Option<Ipv4Addr>,
    /// Addresses that other DNS records on this node still name. No
    /// container may hold them right now (a stopped or removed one did),
    /// but handing one out would send that record's traffic to this
    /// service, so they are never picked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Vec<String>)]
    pub reserved: Vec<Ipv4Addr>,
}

impl OverlayAddressHint {
    /// A hint from what the control plane read, bounded. A preferred
    /// address another record also names stays reserved: the agent then
    /// picks another free one rather than take that record's traffic. (The
    /// service's own records are never among the reserved.)
    pub fn new(preferred: Option<Ipv4Addr>, reserved: impl IntoIterator<Item = Ipv4Addr>) -> Self {
        let mut reserved: Vec<Ipv4Addr> = reserved.into_iter().collect();
        reserved.sort_unstable();
        reserved.dedup();
        reserved.truncate(MAX_RESERVED_OVERLAY_ADDRESSES);
        Self {
            preferred,
            reserved,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.preferred.is_none() && self.reserved.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp() -> String {
        "2".repeat(SET_ASIDE_STAMP_DIGITS)
    }

    #[test]
    fn only_exact_set_aside_names_count() {
        let made = format!("postgres-app{SET_ASIDE_INFIX}{}", stamp());
        assert!(is_set_aside_name("postgres-app", &made));
        assert!(is_set_aside_name("/postgres-app", &format!("/{made}")));
        assert!(!is_set_aside_name(
            "postgres-app",
            "postgres-app-pre-recreate-reporting"
        ));
        assert!(!is_set_aside_name("postgres-app", &format!("{made}-x")));
        assert!(!is_set_aside_name(
            "postgres-app",
            "postgres-app-pre-recreate-2026"
        ));
        assert!(!is_set_aside_name("postgres-ap", &made));
        assert!(!is_set_aside_name("postgres-app", "postgres-app"));
    }

    #[test]
    fn a_preferred_address_another_record_names_stays_reserved_and_is_bounded() {
        let own = Ipv4Addr::new(10, 0, 0, 250);
        let other = Ipv4Addr::new(10, 0, 0, 249);
        let hint = OverlayAddressHint::new(Some(own), [own, other, other]);
        assert_eq!(hint.preferred, Some(own));
        assert_eq!(hint.reserved, vec![other, own]);

        let many = (0..=u16::MAX).map(|i| Ipv4Addr::from(0x0a00_0000 | u32::from(i)));
        let hint = OverlayAddressHint::new(None, many);
        assert_eq!(hint.reserved.len(), MAX_RESERVED_OVERLAY_ADDRESSES);
    }

    #[test]
    fn an_older_control_plane_sends_no_hint_and_an_empty_one_is_not_sent() {
        let parsed: OverlayAddressHint = serde_json::from_str("{}").unwrap();
        assert!(parsed.is_empty());
        assert_eq!(serde_json::to_string(&parsed).unwrap(), "{}");
        let hint = OverlayAddressHint::new(Some(Ipv4Addr::new(10, 0, 0, 9)), []);
        assert_eq!(
            serde_json::to_value(&hint).unwrap(),
            serde_json::json!({"preferred": "10.0.0.9"})
        );
    }
}
