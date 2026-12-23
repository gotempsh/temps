// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod ch_backfill;
pub mod ch_fanout;
pub mod clickhouse_backend;
pub mod events_service;
pub mod overview_summary;
pub mod queries;
pub mod referrer_scope;
pub mod traits;
pub mod user_agent;
pub mod visitor_creation_cap;

pub use ch_backfill::{
    apply_clickhouse_schema, backfill_events_window, count_events_window, BackfillCursor,
    BackfillReport, ChBackfillError, ClickHouseBackend, ClickHouseConfig, MigrationReport,
};
pub use ch_fanout::{ChFanoutConfig, ChFanoutError, ChFanoutWorker};
pub use clickhouse_backend::ClickHouseEventsBackend;
pub use events_service::*;
pub use overview_summary::{
    OverviewSummaryError, OverviewSummaryService, MAX_OVERVIEW_SUMMARY_DAYS,
};
pub use queries::{
    ActiveVisitorsSpec, AggregatedBucketsSpec, AnalyticsScope, DashboardProjectsSpec,
    EventPageSpec, EventTypeBreakdownSpec, EventsCountSpec, EventsTimelineSpec, HasEventsSpec,
    HourlyVisitsSpec, PropertyBreakdownSpec, PropertyTimelineSpec, RetentionSpec, RetentionSplit,
    SessionBounceSpec, SessionEventsSpec, TimeRange, UniqueCountsSpec, VisitorBucketsSpec,
    MAX_EVENT_PAGE_DAYS, MAX_EVENT_PAGE_ROWS, MAX_RETENTION_COHORTS, MAX_RETENTION_PERIODS,
    MAX_RETENTION_SPLIT_VISITORS, RETENTION_PERIOD_SECS,
};
pub use traits::AnalyticsEvents;
pub use user_agent::*;
pub use visitor_creation_cap::{
    VisitorBudget, VisitorCreationCap, MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE,
    MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE,
};
