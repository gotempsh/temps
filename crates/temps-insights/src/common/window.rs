// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Bounded time windows and pagination.
//!
//! Every insight reads a bounded period: a missing end is now, a missing
//! start is `end - default`, and a period longer than `max` is refused
//! rather than clamped, so a caller never gets a silently shorter answer.

use chrono::{DateTime, Duration, Utc};

use crate::error::InsightsError;

/// Default and maximum page sizes for every list (AGENTS.md).
pub const DEFAULT_PAGE_SIZE: u64 = 20;
pub const MAX_PAGE_SIZE: u64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeWindow {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

impl TimeWindow {
    /// Resolve an optional `[start, end)` against `now`.
    pub fn resolve(
        project_id: i32,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        default: Duration,
        max: Duration,
        now: DateTime<Utc>,
    ) -> Result<Self, InsightsError> {
        let end = end.unwrap_or(now);
        let start = start.unwrap_or(end - default);
        if start >= end {
            return Err(InsightsError::validation(
                project_id,
                format!("start ({start}) must be before end ({end})"),
            ));
        }
        if end - start > max {
            return Err(InsightsError::validation(
                project_id,
                format!(
                    "the period from {start} to {end} is longer than the {} days this report reads; narrow it",
                    max.num_days()
                ),
            ));
        }
        Ok(Self { start, end })
    }

    pub fn duration(&self) -> Duration {
        self.end - self.start
    }

    /// The window of the same length just before this one.
    pub fn previous(&self) -> Self {
        let length = self.duration();
        Self {
            start: self.start - length,
            end: self.start,
        }
    }
}

/// The last page whose offset, `(page - 1) * page_size`, still fits in the
/// `i64` a database `OFFSET` takes at the largest page size.
pub const MAX_PAGE: u64 = i64::MAX as u64 / MAX_PAGE_SIZE;

/// Clamp `page` (1..=[`MAX_PAGE`]) and `page_size` (1..=100, default 20).
pub fn normalize_page(page: Option<u64>, page_size: Option<u64>) -> (u64, u64) {
    let page = page.unwrap_or(1).clamp(1, MAX_PAGE);
    let page_size = page_size
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .clamp(1, MAX_PAGE_SIZE);
    (page, page_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_huge_page_still_has_an_offset_the_database_accepts() {
        for size in [1, MAX_PAGE_SIZE] {
            let (page, page_size) = normalize_page(Some(u64::MAX), Some(size));
            let offset = (page - 1).checked_mul(page_size).expect("no overflow");
            assert!(i64::try_from(offset).is_ok(), "{offset}");
        }
        assert_eq!(normalize_page(Some(0), None), (1, DEFAULT_PAGE_SIZE));
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
            .map(|t| t.with_timezone(&Utc))
            .unwrap()
    }

    #[test]
    fn missing_bounds_default_to_the_period_ending_now() {
        let w = TimeWindow::resolve(1, None, None, Duration::days(7), Duration::days(90), now())
            .unwrap();
        assert_eq!(w.end, now());
        assert_eq!(w.duration(), Duration::days(7));
        assert_eq!(w.previous().end, w.start);
    }

    #[test]
    fn a_period_longer_than_the_maximum_is_refused_not_clamped() {
        let error = TimeWindow::resolve(
            9,
            Some(now() - Duration::days(400)),
            None,
            Duration::days(7),
            Duration::days(366),
            now(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("project 9"));
        assert!(error.to_string().contains("366 days"));
    }

    #[test]
    fn an_empty_or_inverted_period_is_refused() {
        assert!(TimeWindow::resolve(
            1,
            Some(now()),
            Some(now()),
            Duration::days(1),
            Duration::days(2),
            now()
        )
        .is_err());
    }

    #[test]
    fn pages_are_clamped_to_one_hundred() {
        assert_eq!(normalize_page(None, None), (1, 20));
        assert_eq!(normalize_page(Some(0), Some(1000)), (1, 100));
        assert_eq!(normalize_page(Some(3), Some(0)), (3, 1));
    }
}
