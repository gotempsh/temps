// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which OTLP metric names Temps stores.
//!
//! One rule for every store, applied once at ingest, so a name is either kept
//! by both TimescaleDB and ClickHouse or dropped, logged and counted by both.
//! It is the OpenTelemetry instrument-name grammar (ASCII letters, digits,
//! `_`, `.`, `-`, `/`, at most 255 characters) plus `:`, which Prometheus-style
//! names use. Every name an OpenTelemetry SDK can create passes; the bytes are
//! always bound as query parameters, never spliced into SQL.

/// Longest metric name kept: the OpenTelemetry instrument-name limit.
pub const MAX_METRIC_NAME_LEN: usize = 255;

/// Whether ingest keeps a metric with this name.
pub fn is_storable_metric_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_METRIC_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'/' | b':'))
}

/// Why a name is not stored, for the drop log. Never includes the name itself:
/// it is producer-controlled and may be arbitrarily long.
pub fn rejection_reason(name: &str) -> &'static str {
    if name.is_empty() {
        "empty"
    } else if name.len() > MAX_METRIC_NAME_LEN {
        "longer than 255 bytes"
    } else {
        "characters outside [A-Za-z0-9_.:/-]"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opentelemetry_instrument_names_are_kept() {
        for name in [
            "http.server.duration",
            "http.server.request.duration",
            "app.auth.failures",
            "app/auth.failures",
            "process.runtime.go.gc.count",
            "job:requests_total:rate5m",
            "a",
            &"x".repeat(MAX_METRIC_NAME_LEN),
        ] {
            assert!(is_storable_metric_name(name), "{name} should be kept");
        }
    }

    #[test]
    fn other_names_are_rejected_with_a_reason() {
        let long = "x".repeat(MAX_METRIC_NAME_LEN + 1);
        for (name, reason) in [
            ("", "empty"),
            (long.as_str(), "longer than 255 bytes"),
            ("auth failures", "characters outside [A-Za-z0-9_.:/-]"),
            (
                "x'); DROP TABLE metrics; --",
                "characters outside [A-Za-z0-9_.:/-]",
            ),
            ("métrica", "characters outside [A-Za-z0-9_.:/-]"),
        ] {
            assert!(
                !is_storable_metric_name(name),
                "{name:?} should be rejected"
            );
            assert_eq!(rejection_reason(name), reason);
        }
    }
}
