// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Query value-types for the analytics read surface.
//!
//! Each `*Spec` struct captures the parameter space of one trait method on
//! [`crate::services::traits::AnalyticsEvents`]. Backends consume these
//! values and render them however they want — Timescale builds parameterized
//! SQL, ClickHouse builds typed query-builder calls, an in-memory mock just
//! filters a `Vec`. No backend ever sees the SQL of another.
//!
//! Validation lives in the constructor: `limit` clamps, `bucket_size`
//! defaults, `aggregation_level` parses. Once a `*Spec` is built, every
//! field is meaningful — backends never have to guess "what does `None`
//! mean here."
//!
//! All structs are `Clone + Debug` so they can be logged, fed into a parity
//! test harness, and replayed against multiple backends.
//!
//! Naming convention: `XxxSpec` for the backend-facing query specification
//! (this module). The HTTP request DTOs in `crate::types::requests` keep
//! their `XxxQuery` names — they're a different concept (JSON shape from
//! the wire) and can collide otherwise. Trait methods are named
//! `query_xxx(&self, q: XxxSpec)` so the dispatch is unambiguous.

use temps_core::UtcDateTime;

use crate::types::{AggregationLevel, PropertyBreakdownFilters, PropertyColumn};

/// Hard cap on `limit` parameters. Matches the project-wide pagination rule
/// (default 20, max 100) called out in CLAUDE.md.
const MAX_LIMIT: i32 = 100;

/// Helper applied at construction time.
fn clamp_limit(requested: Option<i32>, default: i32) -> i32 {
    requested.unwrap_or(default).clamp(1, MAX_LIMIT)
}

// ---------------------------------------------------------------------------
// Shared sub-types
// ---------------------------------------------------------------------------

/// Inclusive time range applied to every windowed query.
///
/// Constructed once in the handler from request params; backends never
/// re-parse strings. `start <= end` is enforced at construction.
#[derive(Debug, Clone, Copy)]
pub struct TimeRange {
    pub start: UtcDateTime,
    pub end: UtcDateTime,
}

impl TimeRange {
    /// Returns `None` if `start > end`. Handlers should produce a
    /// `Validation` error in that case rather than passing through.
    pub fn new(start: UtcDateTime, end: UtcDateTime) -> Option<Self> {
        if start > end {
            None
        } else {
            Some(Self { start, end })
        }
    }
}

/// Project + environment + deployment scope. Most queries are project-scoped;
/// `environment_id` and `deployment_id` further narrow.
#[derive(Debug, Clone, Copy)]
pub struct AnalyticsScope {
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
}

impl AnalyticsScope {
    pub fn project(project_id: i32) -> Self {
        Self {
            project_id,
            environment_id: None,
            deployment_id: None,
        }
    }

    pub fn with_environment(mut self, environment_id: Option<i32>) -> Self {
        self.environment_id = environment_id;
        self
    }

    pub fn with_deployment(mut self, deployment_id: Option<i32>) -> Self {
        self.deployment_id = deployment_id;
        self
    }
}

// ---------------------------------------------------------------------------
// Per-method query types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct EventsCountSpec {
    pub range: TimeRange,
    pub scope: AnalyticsScope,
    pub aggregation_level: AggregationLevel,
    pub limit: i32,
    pub custom_events_only: bool,
}

impl EventsCountSpec {
    pub fn new(
        range: TimeRange,
        scope: AnalyticsScope,
        aggregation_level: AggregationLevel,
        limit: Option<i32>,
        custom_events_only: Option<bool>,
    ) -> Self {
        Self {
            range,
            scope,
            aggregation_level,
            limit: clamp_limit(limit, 20),
            // Default true — exclude system events like page_view/heartbeat.
            // Mirrors prior behavior in get_events_count.
            custom_events_only: custom_events_only.unwrap_or(true),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionEventsSpec {
    pub session_id: String,
    pub scope: AnalyticsScope,
}

#[derive(Debug, Clone, Copy)]
pub struct HasEventsSpec {
    pub scope: AnalyticsScope,
}

#[derive(Debug, Clone, Copy)]
pub struct EventTypeBreakdownSpec {
    pub range: TimeRange,
    pub scope: AnalyticsScope,
    pub aggregation_level: AggregationLevel,
}

#[derive(Debug, Clone)]
pub struct EventsTimelineSpec {
    pub range: TimeRange,
    pub scope: AnalyticsScope,
    pub aggregation_level: AggregationLevel,
    pub event_name: Option<String>,
    /// Time bucket size (e.g. `"5 minutes"`, `"1 hour"`). `None` lets the
    /// backend auto-pick based on range width.
    pub bucket_size: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PropertyBreakdownSpec {
    pub range: TimeRange,
    pub scope: AnalyticsScope,
    pub event_name: Option<String>,
    pub group_by_column: PropertyColumn,
    /// String for now to match the existing API surface; consider lifting to
    /// a typed enum in a follow-up.
    pub aggregation_level: String,
    pub limit: i32,
    pub filters: Option<PropertyBreakdownFilters>,
    /// Include crawler/bot traffic. Defaults to false so breakdowns share a
    /// denominator with the headline counts from `unique-counts`, which always
    /// exclude crawlers. Callers opt in explicitly when they want bot traffic.
    pub include_crawlers: bool,
}

impl PropertyBreakdownSpec {
    pub fn new(
        range: TimeRange,
        scope: AnalyticsScope,
        event_name: Option<String>,
        group_by_column: PropertyColumn,
        aggregation_level: impl Into<String>,
        limit: Option<i32>,
        filters: Option<PropertyBreakdownFilters>,
    ) -> Self {
        Self {
            range,
            scope,
            event_name,
            group_by_column,
            aggregation_level: aggregation_level.into(),
            limit: clamp_limit(limit, 20),
            filters,
            include_crawlers: false,
        }
    }

    /// Opt in to crawler/bot traffic. Off by default — see
    /// [`PropertyBreakdownSpec::include_crawlers`].
    pub fn with_crawlers(mut self, include: bool) -> Self {
        self.include_crawlers = include;
        self
    }
}

#[derive(Debug, Clone)]
pub struct PropertyTimelineSpec {
    pub range: TimeRange,
    pub scope: AnalyticsScope,
    pub event_name: Option<String>,
    pub group_by_column: PropertyColumn,
    pub aggregation_level: String,
    pub bucket_size: Option<String>,
    /// See [`PropertyBreakdownSpec::include_crawlers`].
    pub include_crawlers: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ActiveVisitorsSpec {
    pub scope: AnalyticsScope,
}

#[derive(Debug, Clone, Copy)]
pub struct HourlyVisitsSpec {
    pub range: TimeRange,
    pub scope: AnalyticsScope,
    pub aggregation_level: AggregationLevel,
}

#[derive(Debug, Clone)]
pub struct UniqueCountsSpec {
    pub range: TimeRange,
    pub scope: AnalyticsScope,
    /// What to count: `"sessions"`, `"visitors"`, `"returning_visitors"`, or
    /// `"page_views"`. The backend validates and returns a Validation error for
    /// unknown values.
    pub metric: String,
}

#[derive(Debug, Clone)]
pub struct DashboardProjectsSpec {
    /// Project IDs to summarize. Empty input is allowed and returns an
    /// empty response without hitting the backend.
    pub project_ids: Vec<i32>,
    pub range: TimeRange,
}

#[derive(Debug, Clone)]
pub struct AggregatedBucketsSpec {
    pub range: TimeRange,
    pub scope: AnalyticsScope,
    pub aggregation_level: AggregationLevel,
    /// Bucket size string (e.g. `"5 minutes"`). Required — the unified
    /// observe page always specifies one.
    pub bucket_size: String,
}

/// Sessions with page views in a window, and how many viewed exactly one
/// page (ADR-126 D4). The window is half-open, `[start, end)`; crawlers are
/// left out, and a `v2|<id>|...` session id counts as its `<id>`.
#[derive(Debug, Clone, Copy)]
pub struct SessionBounceSpec {
    pub range: TimeRange,
    pub scope: AnalyticsScope,
}

/// Seconds in a retention period (one week).
pub const RETENTION_PERIOD_SECS: i64 = 604_800;
/// Most cohorts, and most periods after a cohort's week, one query reads.
pub const MAX_RETENTION_COHORTS: u32 = 12;
pub const MAX_RETENTION_PERIODS: u32 = 12;
/// Most cohort visitors a split retention reads (ADR-126 Footprint); past
/// it, a deterministic sample of this many.
pub const MAX_RETENTION_SPLIT_VISITORS: u32 = 50_000;

/// The order a split retention samples visitors in: a multiplicative hash of
/// the visitor id, then the id. Both backends compute the same integers, so
/// they sample the same visitors, and the same ones on every call.
pub const RETENTION_SAMPLE_MULTIPLIER: i64 = 2_654_435_761;
pub const RETENTION_SAMPLE_MODULUS: i64 = 4_294_967_296;

/// Weekly retention (ADR-126 D10): a visitor joins the cohort of the week
/// of their first `start_event` in the cohort range
/// `[start, start + cohorts weeks)`, and counts in period `k` when they did
/// `return_event` in week `cohort + k` at or after that first event
/// (period 0 is the cohort's own week), up to `periods` and before `end`.
/// Crawlers are left out. `None` for an event means a page view.
#[derive(Debug, Clone)]
pub struct RetentionSpec {
    pub scope: AnalyticsScope,
    pub start: UtcDateTime,
    pub cohorts: u32,
    pub periods: u32,
    pub start_event: Option<String>,
    pub return_event: Option<String>,
    pub split: Option<RetentionSplit>,
    /// Nothing at or after this instant is read (normally now).
    pub end: UtcDateTime,
    /// With a split, at most this many cohort visitors are read, sampled in
    /// [`RETENTION_SAMPLE_MULTIPLIER`] order. Normally
    /// [`MAX_RETENTION_SPLIT_VISITORS`].
    pub split_visitor_cap: u32,
}

impl RetentionSpec {
    /// End of the cohort range: a visitor's first event must fall before it.
    pub fn cohort_end(&self) -> UtcDateTime {
        (self.start + chrono::Duration::seconds(RETENTION_PERIOD_SECS * i64::from(self.cohorts)))
            .min(self.end)
    }

    /// End of everything read: the last cohort's last period, or `end`.
    pub fn read_end(&self) -> UtcDateTime {
        (self.start
            + chrono::Duration::seconds(
                RETENTION_PERIOD_SECS * i64::from(self.cohorts + self.periods),
            ))
        .min(self.end)
    }

    /// How many cohort visitors to sample, when the split is capped.
    pub fn sample_limit(&self) -> Option<u32> {
        self.split.as_ref().map(|_| self.split_visitor_cap)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(1..=MAX_RETENTION_SPLIT_VISITORS).contains(&self.split_visitor_cap) {
            return Err(format!(
                "split_visitor_cap must be between 1 and {MAX_RETENTION_SPLIT_VISITORS} (got {})",
                self.split_visitor_cap
            ));
        }
        if !(1..=MAX_RETENTION_COHORTS).contains(&self.cohorts) {
            return Err(format!(
                "cohorts must be between 1 and {MAX_RETENTION_COHORTS} (got {})",
                self.cohorts
            ));
        }
        if !(1..=MAX_RETENTION_PERIODS).contains(&self.periods) {
            return Err(format!(
                "periods must be between 1 and {MAX_RETENTION_PERIODS} (got {})",
                self.periods
            ));
        }
        if self.start >= self.end {
            return Err(format!(
                "the first cohort starts at {} which is not before {}",
                self.start, self.end
            ));
        }
        Ok(())
    }
}

/// Most events one [`EventPageSpec`] page returns.
pub const MAX_EVENT_PAGE_ROWS: u32 = 5_000;
/// Longest range an event page may read, in days.
pub const MAX_EVENT_PAGE_DAYS: i64 = 366;

/// One page of raw events for export (ADR-126 D10), ordered by
/// `(timestamp, id)` and resumed strictly after `after`, so paging never
/// skips or repeats an event that shares a timestamp with another.
#[derive(Debug, Clone)]
pub struct EventPageSpec {
    pub scope: AnalyticsScope,
    pub start: UtcDateTime,
    pub end: UtcDateTime,
    /// Only events with this name.
    pub event_name: Option<String>,
    pub include_crawlers: bool,
    /// `(timestamp, id)` of the last event of the previous page.
    pub after: Option<(UtcDateTime, i64)>,
    /// 1 to [`MAX_EVENT_PAGE_ROWS`].
    pub limit: u32,
}

impl EventPageSpec {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=MAX_EVENT_PAGE_ROWS).contains(&self.limit) {
            return Err(format!(
                "an event page holds 1 to {MAX_EVENT_PAGE_ROWS} events (asked for {})",
                self.limit
            ));
        }
        if self.start >= self.end {
            return Err(format!(
                "the range starts at {} which is not before its end {}",
                self.start, self.end
            ));
        }
        if self.end - self.start > chrono::Duration::days(MAX_EVENT_PAGE_DAYS) {
            return Err(format!(
                "the range from {} to {} is longer than {MAX_EVENT_PAGE_DAYS} days",
                self.start, self.end
            ));
        }
        Ok(())
    }
}

/// How each cohort is split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetentionSplit {
    /// By the variant of `flag_key` in the visitor's first `flag_exposure`
    /// event in the read range; `None` for visitors never exposed.
    FlagVariant { flag_key: String },
    /// By whether an error event of the visitor fell in their first
    /// session (from its first event to five minutes after its last).
    /// Error events live in PostgreSQL only.
    ErrorInFirstSession,
}

/// Distinct visitors with a page view per `bucket_secs` bucket over
/// `[start, end)`, buckets aligned to the Unix epoch, crawlers left out: the
/// same definition as the `visitors` unique count, so an alert baseline and
/// the window it scores measure the same thing (ADR-126 D5).
#[derive(Debug, Clone, Copy)]
pub struct VisitorBucketsSpec {
    pub range: TimeRange,
    pub scope: AnalyticsScope,
    pub bucket_secs: i64,
}
