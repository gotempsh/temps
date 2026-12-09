// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Query shapes of CSV export (ADR-126 D10).

use chrono::{DateTime, Utc};
use serde::Deserialize;
use temps_analytics_events::types::requests::{AggregationLevel, PropertyColumn};
use utoipa::IntoParams;

/// Events per page read from storage, and per streamed chunk.
pub const EXPORT_PAGE_ROWS: u32 = 5_000;
/// Most events one export streams.
pub const MAX_EXPORT_ROWS: u64 = 1_000_000;
/// Longest period an export covers, in days.
pub const MAX_EXPORT_DAYS: i64 = 366;
/// Default period, in days.
pub const DEFAULT_EXPORT_DAYS: i64 = 30;
/// Event exports running at once on this server; more get 429.
pub const MAX_CONCURRENT_EVENT_EXPORTS: usize = 2;

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct EventExportQuery {
    /// ISO 8601 start. Default: 30 days before `end`. At most 366 days.
    pub start: Option<DateTime<Utc>>,
    /// ISO 8601 end. Default: now.
    pub end: Option<DateTime<Utc>>,
    /// Only events with this name, e.g. `signup` or `page_view`.
    pub event_name: Option<String>,
    pub environment_id: Option<i32>,
    /// Include crawler traffic. Default false.
    pub include_crawlers: Option<bool>,
    /// Stop after this many events, 1 to 1,000,000. Default 1,000,000.
    pub max_rows: Option<u64>,
    /// Resume a truncated export: skip events at exactly `start` whose id is
    /// at or below this one. Needs `start`; both come from the `#truncated`
    /// row.
    pub after_id: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BreakdownExportQuery {
    /// The property to group by, e.g. `country` or `utm_source`.
    pub group_by: PropertyColumn,
    /// ISO 8601 start. Default: 30 days before `end`. At most 366 days.
    pub start: Option<DateTime<Utc>>,
    /// ISO 8601 end. Default: now.
    pub end: Option<DateTime<Utc>>,
    pub event_name: Option<String>,
    /// `events` (default), `sessions` or `visitors`.
    pub aggregation_level: Option<AggregationLevel>,
    pub environment_id: Option<i32>,
    /// Values, 1 to 100. Default 100.
    pub limit: Option<u32>,
    /// Only custom events: none without a name, and no page views, page
    /// leaves or heartbeats. The population of the console's Events page.
    pub custom_events_only: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct FunnelExportQuery {
    /// ISO 8601 start. Default: 30 days before `end`. At most 366 days.
    pub start: Option<DateTime<Utc>>,
    /// ISO 8601 end. Default: now.
    pub end: Option<DateTime<Utc>>,
    pub environment_id: Option<i32>,
}
