// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP semantic-convention renames, so a metric query finds a label under
//! either name.
//!
//! OpenTelemetry renamed the HTTP attributes in semantic conventions 1.21+
//! (`http.method` → `http.request.method`, `http.status_code` →
//! `http.response.status_code`, …). Instrumentation libraries moved at
//! different times, and the `OTEL_SEMCONV_STABILITY_OPT_IN` transition can
//! emit either, so one project's metrics often carry both. Ingest stores
//! attributes exactly as received; the readers resolve a `group_by` key or a
//! label filter through these pairs: the key asked for first, then its
//! counterpart. `http.route` kept its name and needs no alias.
//!
//! Aliasing resolves the key only, never the value. One value change is
//! known and cannot be undone: under the stable conventions an HTTP method
//! outside the recognised set is recorded as `_OTHER` in `http.request.method`,
//! where `http.method` held the method itself (`PROPFIND`). Such points group
//! and filter as `_OTHER`, separately from legacy points with the original
//! method, because the original value is not in the stable data.
//!
//! Only renames that keep the same value are listed. `http.target` (path and
//! query) is not `url.path` (path only), and `http.flavor` (`"2.0"`) is not
//! `network.protocol.version` (`"2"`), so neither pair is aliased.
//!
//! Every entry is a compile-time constant that passes the label-key
//! allowlist, so the readers may inline the alias in SQL.

/// `(current name, previous name)` pairs.
const RENAMES: &[(&str, &str)] = &[
    ("http.request.method", "http.method"),
    ("http.response.status_code", "http.status_code"),
    ("url.scheme", "http.scheme"),
    ("server.address", "net.host.name"),
    ("server.port", "net.host.port"),
    ("client.address", "http.client_ip"),
    ("user_agent.original", "http.user_agent"),
];

/// The other name a label may be stored under, if it was renamed.
pub(crate) fn label_alias(key: &str) -> Option<&'static str> {
    RENAMES.iter().find_map(|(current, previous)| {
        if *current == key {
            Some(*previous)
        } else if *previous == key {
            Some(*current)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_names_resolve_to_each_other() {
        assert_eq!(label_alias("http.method"), Some("http.request.method"));
        assert_eq!(label_alias("http.request.method"), Some("http.method"));
        assert_eq!(
            label_alias("http.status_code"),
            Some("http.response.status_code")
        );
        assert_eq!(
            label_alias("http.response.status_code"),
            Some("http.status_code")
        );
    }

    #[test]
    fn unrenamed_and_unknown_keys_have_no_alias() {
        assert_eq!(label_alias("http.route"), None);
        assert_eq!(label_alias("url.path"), None);
        assert_eq!(label_alias("http.target"), None);
        assert_eq!(label_alias("http.flavor"), None);
        assert_eq!(label_alias("network.protocol.version"), None);
        assert_eq!(label_alias("tenant"), None);
    }

    #[test]
    fn every_alias_is_safe_to_inline_in_sql() {
        for (current, previous) in RENAMES {
            for key in [current, previous] {
                assert!(
                    key.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')),
                    "{key} must stay inside the label-key allowlist"
                );
            }
        }
    }
}
