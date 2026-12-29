// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: Apache-2.0

//! Reader for the parts of Sentry's wire format Temps ingests.
//!
//! - [`envelope`] splits an envelope into items;
//! - [`event`] reads the fields of an event Temps stores and groups by;
//! - [`session`] reads release-health sessions;
//! - [`security`] turns a browser's CSP report into an event.
//!
//! Everything here reads input anyone on the internet can send, so:
//!
//! - Nothing panics, and work and memory grow linearly with the input. The
//!   limits are the `MAX_` constants; nesting is bounded by `serde_json`.
//! - **One malformed field never loses the event.** SDKs of every age and
//!   quality send events, so a field of the wrong type reads as absent and
//!   the rest is kept. Only an envelope that cannot be split into items, or
//!   an event that is not JSON, is an error.
//!
//! What comes from where, and under which licence, is in `PROVENANCE.md`.
//! Do not open the source of a Relay release less than two years old to write
//! or review this crate.

pub mod envelope;
pub mod event;
pub mod security;
pub mod session;

#[cfg(test)]
mod hostile_tests;

/// A Relay release is source-available, not open source, for its first two
/// years, so none of its crates may be linked into Temps. See ADR-142.
#[cfg(test)]
mod dependency_guard_tests {
    const CARGO_LOCK: &str = include_str!("../../../Cargo.lock");

    const RELAY_CRATES: [&str; 9] = [
        "relay-base-schema",
        "relay-common",
        "relay-conventions",
        "relay-event-derive",
        "relay-event-normalization",
        "relay-event-schema",
        "relay-pattern",
        "relay-protocol",
        "relay-protocol-derive",
    ];

    fn relay_packages(lock: &str) -> Vec<&str> {
        lock.split("[[package]]")
            .filter_map(|package| {
                let value = |key: &str| {
                    package
                        .lines()
                        .find_map(|line| line.strip_prefix(key)?.strip_suffix('"'))
                };
                let relay =
                    value("source = \"").is_some_and(|from| from.contains("getsentry/relay"));
                value("name = \"").filter(|name| relay || RELAY_CRATES.contains(name))
            })
            .collect()
    }

    #[test]
    fn relay_is_not_a_dependency() {
        let found = relay_packages(CARGO_LOCK);
        assert!(
            found.is_empty(),
            "Cargo.lock contains {found:?} from Sentry's Relay. Add what is missing to \
             temps-sentry-protocol instead, from the sources its PROVENANCE.md allows (ADR-142)."
        );
    }

    #[test]
    fn the_guard_sees_relay_under_any_name_or_source() {
        let lock = "version = 4\n\n[[package]]\nname = \"relay-protocol\"\nversion = \"1.0.0\"\n\n\
            [[package]]\nname = \"other\"\nsource = \"git+https://github.com/getsentry/relay?rev=0#0\"\n\n\
            [[package]]\nname = \"relay-pool\"\nsource = \"registry+https://example.invalid\"\n";
        assert_eq!(relay_packages(lock), ["relay-protocol", "other"]);
    }
}
