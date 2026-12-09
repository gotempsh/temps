// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `X-Sentry-Rate-Limits`: tells an SDK which data categories to stop
//! sending, for how long and at what scope, so it backs off per category
//! instead of retrying every item type after a `429`.
//!
//! The value is a comma-separated list of
//! `retry_after:categories:scope:reason_code`, where `categories` is a
//! `;`-separated list and empty means every category.

use axum::http::HeaderValue;
use axum::response::Response;

/// The header's name.
pub const X_SENTRY_RATE_LIMITS: &str = "x-sentry-rate-limits";

/// What the limit applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitScope {
    /// The project's ingest budget (`project_dsns.rate_limit_per_minute`).
    Project,
    /// The instance-wide budget for requests whose key resolved to no
    /// project.
    Key,
}

impl RateLimitScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Key => "key",
        }
    }
}

/// Categories the telemetry pipeline's rate limit and storage quota govern:
/// every Sentry item stored outside error tracking.
pub const TELEMETRY_CATEGORIES: &[&str] = &[
    "transaction",
    "span",
    "log_item",
    "log_byte",
    "monitor",
    "feedback",
    "replay",
    "trace_metric",
    "metric_bucket",
];

/// One limit: `retry_after:categories:scope:reason_code`. No categories
/// means all of them.
pub fn rate_limit_value(
    retry_after_secs: u64,
    categories: &[&str],
    scope: RateLimitScope,
    reason_code: &str,
) -> String {
    format!(
        "{retry_after_secs}:{}:{}:{reason_code}",
        categories.join(";"),
        scope.as_str()
    )
}

/// Set the header on `response`.
pub fn set_rate_limits(response: &mut Response, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        response.headers_mut().insert(X_SENTRY_RATE_LIMITS, value);
    }
}

/// The reason code for a telemetry pipeline refusal that limits categories
/// (a rate limit or an exhausted storage quota); `None` for any other
/// failure, which is not a limit an SDK should back off from per category.
pub fn telemetry_limit_reason(error: &temps_otel::OtelError) -> Option<&'static str> {
    match error {
        temps_otel::OtelError::RateLimitExceeded { .. } => Some("rate_limited"),
        temps_otel::OtelError::QuotaExceeded { .. } => Some("quota_exceeded"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_all_category_limit_has_an_empty_category_list() {
        assert_eq!(
            rate_limit_value(60, &[], RateLimitScope::Project, "rate_limited"),
            "60::project:rate_limited"
        );
        assert_eq!(
            rate_limit_value(60, &[], RateLimitScope::Key, "unknown_key_budget"),
            "60::key:unknown_key_budget"
        );
    }

    #[test]
    fn categories_are_separated_by_semicolons() {
        assert_eq!(
            rate_limit_value(
                30,
                &["log_item", "span"],
                RateLimitScope::Project,
                "quota_exceeded"
            ),
            "30:log_item;span:project:quota_exceeded"
        );
        let telemetry = rate_limit_value(
            60,
            TELEMETRY_CATEGORIES,
            RateLimitScope::Project,
            "quota_exceeded",
        );
        assert!(telemetry.starts_with("60:transaction;span;log_item;"));
        assert!(!telemetry.contains(":error"), "errors are not limited");
    }

    #[test]
    fn only_rate_limits_and_quotas_limit_categories() {
        assert_eq!(
            telemetry_limit_reason(&temps_otel::OtelError::RateLimitExceeded {
                project_id: 1,
                limit: 10
            }),
            Some("rate_limited")
        );
        assert_eq!(
            telemetry_limit_reason(&temps_otel::OtelError::QuotaExceeded {
                project_id: 1,
                used_bytes: 2,
                limit_bytes: 1
            }),
            Some("quota_exceeded")
        );
        assert_eq!(
            telemetry_limit_reason(&temps_otel::OtelError::IngestSaturated { limit: 4 }),
            None
        );
    }
}
