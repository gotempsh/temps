// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The headline numbers of a project's analytics overview: visitors,
//! sessions, page views and bounce rate in a window and in the window of the
//! same length just before it, so every number can be shown with its change.
//!
//! It adds no SQL: it composes [`AnalyticsEvents::query_unique_counts`] and
//! [`AnalyticsEvents::query_session_bounce`], which both storage backends
//! already implement and filter by environment.

use std::sync::Arc;

use temps_core::UtcDateTime;

use crate::services::events_service::EventsError;
use crate::services::queries::{AnalyticsScope, SessionBounceSpec, TimeRange, UniqueCountsSpec};
use crate::services::traits::AnalyticsEvents;
use crate::types::{
    OverviewSummaryCounts, OverviewSummaryResponse, OverviewSummaryWindow, SessionBounceCounts,
};

/// Longest window the summary reads. The previous window doubles the scan,
/// so this bounds one request to two years of events, the same 366-day limit
/// the export of raw events has.
pub const MAX_OVERVIEW_SUMMARY_DAYS: i64 = 366;

#[derive(Debug, thiserror::Error)]
pub enum OverviewSummaryError {
    #[error(
        "Overview summary for project {project_id}: the window must end after it starts, got {start} to {end}"
    )]
    InvalidRange {
        project_id: i32,
        start: UtcDateTime,
        end: UtcDateTime,
    },
    #[error(
        "Overview summary for project {project_id}: the window from {start} to {end} is longer than {max_days} days"
    )]
    RangeTooLong {
        project_id: i32,
        start: UtcDateTime,
        end: UtcDateTime,
        max_days: i64,
    },
    #[error(
        "Overview summary for project {project_id}: counting {metric} from {start} to {end} failed: {source}"
    )]
    Query {
        project_id: i32,
        metric: &'static str,
        start: UtcDateTime,
        end: UtcDateTime,
        #[source]
        source: EventsError,
    },
}

/// The window of the same length that ends where `[start, end)` begins.
pub fn previous_window(start: UtcDateTime, end: UtcDateTime) -> (UtcDateTime, UtcDateTime) {
    (start - (end - start), start)
}

/// One-page sessions as a percentage of sessions; `None` with no session,
/// where a rate means nothing.
pub fn bounce_rate(counts: &SessionBounceCounts) -> Option<f64> {
    if counts.sessions <= 0 {
        return None;
    }
    Some(counts.bounced_sessions as f64 * 100.0 / counts.sessions as f64)
}

pub struct OverviewSummaryService {
    events: Arc<dyn AnalyticsEvents>,
}

impl OverviewSummaryService {
    pub fn new(events: Arc<dyn AnalyticsEvents>) -> Self {
        Self { events }
    }

    /// The overview's numbers for `[start, end)` and the window before it.
    ///
    /// The two windows run as two waves of concurrent queries, current then
    /// previous, so one request holds at most five backend connections.
    pub async fn summary(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        start: UtcDateTime,
        end: UtcDateTime,
    ) -> Result<OverviewSummaryResponse, OverviewSummaryError> {
        if end <= start {
            return Err(OverviewSummaryError::InvalidRange {
                project_id,
                start,
                end,
            });
        }
        if end - start > chrono::Duration::days(MAX_OVERVIEW_SUMMARY_DAYS) {
            return Err(OverviewSummaryError::RangeTooLong {
                project_id,
                start,
                end,
                max_days: MAX_OVERVIEW_SUMMARY_DAYS,
            });
        }
        let scope = AnalyticsScope::project(project_id).with_environment(environment_id);
        let (previous_start, previous_end) = previous_window(start, end);

        let (current, returning_visitors) = tokio::try_join!(
            self.counts(scope, start, end),
            self.count(scope, start, end, "returning_visitors"),
        )?;
        let previous = self.counts(scope, previous_start, previous_end).await?;

        Ok(OverviewSummaryResponse {
            window: OverviewSummaryWindow { start, end },
            previous_window: OverviewSummaryWindow {
                start: previous_start,
                end: previous_end,
            },
            current,
            previous,
            returning_visitors,
        })
    }

    async fn counts(
        &self,
        scope: AnalyticsScope,
        start: UtcDateTime,
        end: UtcDateTime,
    ) -> Result<OverviewSummaryCounts, OverviewSummaryError> {
        let (visitors, sessions, page_views, bounce) = tokio::try_join!(
            self.count(scope, start, end, "visitors"),
            self.count(scope, start, end, "sessions"),
            self.count(scope, start, end, "page_views"),
            self.bounce(scope, start, end),
        )?;
        Ok(OverviewSummaryCounts {
            visitors,
            sessions,
            page_views,
            bounce_rate: bounce_rate(&bounce),
        })
    }

    async fn count(
        &self,
        scope: AnalyticsScope,
        start: UtcDateTime,
        end: UtcDateTime,
        metric: &'static str,
    ) -> Result<i64, OverviewSummaryError> {
        // Both backends count up to and including `end`; the windows are
        // half-open, so the previous window would also count an event at the
        // current window's start. A microsecond earlier is exclusive on both:
        // Postgres stores microseconds and ClickHouse compares whole
        // milliseconds, flooring this to the one before `end`.
        let inclusive_end = end - chrono::Duration::microseconds(1);
        self.events
            .query_unique_counts(UniqueCountsSpec {
                range: TimeRange {
                    start,
                    end: inclusive_end,
                },
                scope,
                metric: metric.to_string(),
            })
            .await
            .map(|response| response.count)
            .map_err(|source| OverviewSummaryError::Query {
                project_id: scope.project_id,
                metric,
                start,
                end,
                source,
            })
    }

    async fn bounce(
        &self,
        scope: AnalyticsScope,
        start: UtcDateTime,
        end: UtcDateTime,
    ) -> Result<SessionBounceCounts, OverviewSummaryError> {
        self.events
            .query_session_bounce(SessionBounceSpec {
                range: TimeRange { start, end },
                scope,
            })
            .await
            .map_err(|source| OverviewSummaryError::Query {
                project_id: scope.project_id,
                metric: "bounce_rate",
                start,
                end,
                source,
            })
    }
}

/// An [`AnalyticsEvents`] that answers the summary's two queries from a
/// closure and records every spec it was asked, for this module's tests and
/// the handler's.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::services::queries::{
        ActiveVisitorsSpec, AggregatedBucketsSpec, DashboardProjectsSpec, EventPageSpec,
        EventTypeBreakdownSpec, EventsCountSpec, EventsTimelineSpec, HasEventsSpec,
        HourlyVisitsSpec, PropertyBreakdownSpec, PropertyTimelineSpec, RetentionSpec,
        SessionEventsSpec, VisitorBucketsSpec,
    };
    use crate::types::{
        AggregatedBucketsResponse, AnalyticsSessionEventsResponse,
        DashboardProjectsAnalyticsResponse, EventCount, EventTimeline, EventTypeBreakdown,
        ExportEvent, PropertyBreakdownResponse, PropertyTimelineResponse, RetentionMatrix,
        UniqueCountsResponse, VisitorBucket,
    };

    /// A query the summary sent: its metric, window and scope.
    #[derive(Debug, Clone, PartialEq)]
    pub struct Asked {
        pub metric: String,
        pub start: UtcDateTime,
        pub end: UtcDateTime,
        pub environment_id: Option<i32>,
    }

    type Answer = dyn Fn(&Asked) -> Result<i64, EventsError> + Send + Sync;

    /// Answers `unique-counts` with `answer(asked)`, and the bounce query
    /// with `answer` for `"sessions"` and `"bounced_sessions"`.
    pub struct FakeEvents {
        answer: Box<Answer>,
        pub asked: Mutex<Vec<Asked>>,
    }

    impl FakeEvents {
        pub fn new(
            answer: impl Fn(&Asked) -> Result<i64, EventsError> + Send + Sync + 'static,
        ) -> Self {
            Self {
                answer: Box::new(answer),
                asked: Mutex::new(Vec::new()),
            }
        }

        fn ask(
            &self,
            metric: &str,
            range: TimeRange,
            scope: AnalyticsScope,
        ) -> Result<i64, EventsError> {
            let asked = Asked {
                metric: metric.to_string(),
                start: range.start,
                end: range.end,
                environment_id: scope.environment_id,
            };
            self.asked
                .lock()
                .expect("the fake's lock is never poisoned")
                .push(asked.clone());
            (self.answer)(&asked)
        }
    }

    fn unused<T>(method: &str) -> Result<T, EventsError> {
        Err(EventsError::Validation(format!(
            "the overview summary does not call {method}"
        )))
    }

    #[async_trait]
    impl AnalyticsEvents for FakeEvents {
        async fn query_events_count(
            &self,
            _: EventsCountSpec,
        ) -> Result<Vec<EventCount>, EventsError> {
            unused("query_events_count")
        }
        async fn query_session_events(
            &self,
            _: SessionEventsSpec,
        ) -> Result<Option<AnalyticsSessionEventsResponse>, EventsError> {
            unused("query_session_events")
        }
        async fn query_has_events(&self, _: HasEventsSpec) -> Result<bool, EventsError> {
            unused("query_has_events")
        }
        async fn query_event_type_breakdown(
            &self,
            _: EventTypeBreakdownSpec,
        ) -> Result<Vec<EventTypeBreakdown>, EventsError> {
            unused("query_event_type_breakdown")
        }
        async fn query_events_timeline(
            &self,
            _: EventsTimelineSpec,
        ) -> Result<Vec<EventTimeline>, EventsError> {
            unused("query_events_timeline")
        }
        async fn query_property_breakdown(
            &self,
            _: PropertyBreakdownSpec,
        ) -> Result<PropertyBreakdownResponse, EventsError> {
            unused("query_property_breakdown")
        }
        async fn query_property_timeline(
            &self,
            _: PropertyTimelineSpec,
        ) -> Result<PropertyTimelineResponse, EventsError> {
            unused("query_property_timeline")
        }
        async fn query_active_visitors(&self, _: ActiveVisitorsSpec) -> Result<i64, EventsError> {
            unused("query_active_visitors")
        }
        async fn query_hourly_visits(
            &self,
            _: HourlyVisitsSpec,
        ) -> Result<Vec<EventTimeline>, EventsError> {
            unused("query_hourly_visits")
        }
        async fn query_unique_counts(
            &self,
            q: UniqueCountsSpec,
        ) -> Result<UniqueCountsResponse, EventsError> {
            let count = self.ask(&q.metric, q.range, q.scope)?;
            Ok(UniqueCountsResponse { count })
        }
        async fn query_dashboard_projects(
            &self,
            _: DashboardProjectsSpec,
        ) -> Result<DashboardProjectsAnalyticsResponse, EventsError> {
            unused("query_dashboard_projects")
        }
        async fn query_aggregated_buckets(
            &self,
            _: AggregatedBucketsSpec,
        ) -> Result<AggregatedBucketsResponse, EventsError> {
            unused("query_aggregated_buckets")
        }
        async fn query_session_bounce(
            &self,
            q: SessionBounceSpec,
        ) -> Result<SessionBounceCounts, EventsError> {
            let sessions = self.ask("bounce_sessions", q.range, q.scope)?;
            let bounced_sessions = self.ask("bounced_sessions", q.range, q.scope)?;
            Ok(SessionBounceCounts {
                sessions,
                bounced_sessions,
            })
        }
        async fn query_visitor_buckets(
            &self,
            _: VisitorBucketsSpec,
        ) -> Result<Vec<VisitorBucket>, EventsError> {
            unused("query_visitor_buckets")
        }
        async fn query_retention(&self, _: RetentionSpec) -> Result<RetentionMatrix, EventsError> {
            unused("query_retention")
        }
        async fn query_event_page(
            &self,
            _: EventPageSpec,
        ) -> Result<Vec<ExportEvent>, EventsError> {
            unused("query_event_page")
        }
        async fn count_event_pages(&self, _: EventPageSpec, _: u64) -> Result<u64, EventsError> {
            unused("count_event_pages")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Asked, FakeEvents};
    use super::*;
    use chrono::TimeZone;

    fn at(hour: u32) -> UtcDateTime {
        chrono::Utc
            .with_ymd_and_hms(2026, 1, 2, hour, 0, 0)
            .single()
            .expect("a valid test instant")
    }

    fn day() -> (UtcDateTime, UtcDateTime) {
        (at(0), at(0) + chrono::Duration::days(1))
    }

    /// Counts that differ per window so a swapped window shows up.
    fn by_window(current_start: UtcDateTime) -> impl Fn(&Asked) -> Result<i64, EventsError> {
        move |asked| {
            let current = asked.start == current_start;
            Ok(match (asked.metric.as_str(), current) {
                ("visitors", true) => 269,
                ("visitors", false) => 195,
                ("sessions", true) => 431,
                ("sessions", false) => 300,
                ("page_views", true) => 880,
                ("page_views", false) => 610,
                ("returning_visitors", _) => 12,
                ("bounce_sessions", true) => 400,
                ("bounce_sessions", false) => 200,
                ("bounced_sessions", true) => 100,
                ("bounced_sessions", false) => 62,
                (other, _) => panic!("unexpected metric {other}"),
            })
        }
    }

    #[test]
    fn the_previous_window_has_the_same_length_and_ends_at_the_start() {
        let (start, end) = day();
        assert_eq!(
            previous_window(start, end),
            (start - chrono::Duration::days(1), start)
        );
        let hour = (at(3), at(4));
        assert_eq!(previous_window(hour.0, hour.1), (at(2), at(3)));
    }

    #[test]
    fn bounce_rate_is_none_without_sessions() {
        assert_eq!(
            bounce_rate(&SessionBounceCounts {
                sessions: 0,
                bounced_sessions: 0
            }),
            None
        );
        assert_eq!(
            bounce_rate(&SessionBounceCounts {
                sessions: 4,
                bounced_sessions: 1
            }),
            Some(25.0)
        );
    }

    #[tokio::test]
    async fn both_windows_are_queried_with_their_own_bounds() {
        let (start, end) = day();
        let events = Arc::new(FakeEvents::new(by_window(start)));
        let service = OverviewSummaryService::new(events.clone());

        let summary = service
            .summary(7, None, start, end)
            .await
            .expect("the summary succeeds");

        assert_eq!(summary.window.start, start);
        assert_eq!(summary.window.end, end);
        assert_eq!(
            summary.previous_window.start,
            start - chrono::Duration::days(1)
        );
        assert_eq!(summary.previous_window.end, start);
        assert_eq!(summary.current.visitors, 269);
        assert_eq!(summary.current.sessions, 431);
        assert_eq!(summary.current.page_views, 880);
        assert_eq!(summary.current.bounce_rate, Some(25.0));
        assert_eq!(summary.previous.visitors, 195);
        assert_eq!(summary.previous.sessions, 300);
        assert_eq!(summary.previous.page_views, 610);
        assert_eq!(summary.previous.bounce_rate, Some(31.0));
        assert_eq!(summary.returning_visitors, 12);

        let asked = events.asked.lock().expect("unpoisoned").clone();
        // Returning visitors only for the current window: nine aggregates.
        let returning: Vec<_> = asked
            .iter()
            .filter(|a| a.metric == "returning_visitors")
            .collect();
        assert_eq!(returning.len(), 1);
        assert_eq!(returning[0].start, start);
        // Counts end a microsecond early (their queries include the end);
        // the bounce query already excludes it.
        let micro = chrono::Duration::microseconds(1);
        for (metric, cut) in [
            ("visitors", micro),
            ("sessions", micro),
            ("page_views", micro),
            ("bounce_sessions", chrono::Duration::zero()),
        ] {
            let windows: Vec<_> = asked
                .iter()
                .filter(|a| a.metric == metric)
                .map(|a| (a.start, a.end))
                .collect();
            assert_eq!(windows.len(), 2, "{metric} is asked once per window");
            assert!(windows.contains(&(start, end - cut)), "{metric}");
            assert!(
                windows.contains(&(start - chrono::Duration::days(1), start - cut)),
                "{metric}"
            );
        }
    }

    #[tokio::test]
    async fn an_event_on_the_boundary_counts_in_one_window_only() {
        let (start, end) = day();
        // One visit exactly at the current window's start, answered the way
        // both backends count: `start <= t <= end`.
        let at = start;
        let events = Arc::new(FakeEvents::new(move |asked: &Asked| {
            Ok(match asked.metric.as_str() {
                "visitors" | "sessions" | "page_views" | "returning_visitors" => {
                    i64::from(asked.start <= at && at <= asked.end)
                }
                _ => 0,
            })
        }));

        let summary = OverviewSummaryService::new(events)
            .summary(7, None, start, end)
            .await
            .expect("the summary succeeds");

        assert_eq!(summary.current.visitors, 1);
        assert_eq!(summary.previous.visitors, 0);
        assert_eq!(summary.previous.page_views, 0);
    }

    #[tokio::test]
    async fn the_environment_reaches_every_query() {
        let (start, end) = day();
        let events = Arc::new(FakeEvents::new(by_window(start)));
        OverviewSummaryService::new(events.clone())
            .summary(7, Some(3), start, end)
            .await
            .expect("the summary succeeds");

        let asked = events.asked.lock().expect("unpoisoned").clone();
        assert!(!asked.is_empty());
        assert!(asked.iter().all(|a| a.environment_id == Some(3)));
    }

    #[tokio::test]
    async fn a_previous_window_with_no_traffic_reports_zeros_not_a_rate() {
        // The client shows "New" for a change from zero, never +100%; that
        // needs a true zero from here and no invented bounce rate.
        let (start, end) = day();
        let events = Arc::new(FakeEvents::new(move |asked| {
            Ok(if asked.start == start {
                match asked.metric.as_str() {
                    "bounced_sessions" => 3,
                    "returning_visitors" => 0,
                    _ => 10,
                }
            } else {
                0
            })
        }));
        let summary = OverviewSummaryService::new(events)
            .summary(7, None, start, end)
            .await
            .expect("the summary succeeds");

        assert_eq!(summary.current.visitors, 10);
        assert_eq!(summary.current.bounce_rate, Some(30.0));
        assert_eq!(summary.previous.visitors, 0);
        assert_eq!(summary.previous.sessions, 0);
        assert_eq!(summary.previous.page_views, 0);
        assert_eq!(summary.previous.bounce_rate, None);
    }

    #[tokio::test]
    async fn an_empty_range_reports_zeros_and_no_bounce_rate() {
        let (start, end) = day();
        let summary = OverviewSummaryService::new(Arc::new(FakeEvents::new(|_| Ok(0))))
            .summary(7, None, start, end)
            .await
            .expect("the summary succeeds");

        for counts in [&summary.current, &summary.previous] {
            assert_eq!(counts.visitors, 0);
            assert_eq!(counts.sessions, 0);
            assert_eq!(counts.page_views, 0);
            assert_eq!(counts.bounce_rate, None);
        }
        assert_eq!(summary.returning_visitors, 0);
    }

    #[tokio::test]
    async fn a_window_that_does_not_move_forward_is_rejected_before_any_query() {
        let events = Arc::new(FakeEvents::new(|_| Ok(1)));
        let service = OverviewSummaryService::new(events.clone());
        for (start, end) in [(at(4), at(4)), (at(5), at(4))] {
            let error = service
                .summary(7, None, start, end)
                .await
                .expect_err("an empty or reversed window is rejected");
            assert!(matches!(
                error,
                OverviewSummaryError::InvalidRange { project_id: 7, .. }
            ));
            assert!(error.to_string().contains("project 7"));
        }
        assert!(events.asked.lock().expect("unpoisoned").is_empty());
    }

    #[tokio::test]
    async fn a_window_longer_than_the_limit_is_rejected() {
        let service = OverviewSummaryService::new(Arc::new(FakeEvents::new(|_| Ok(1))));
        let start = at(0);
        let at_limit = start + chrono::Duration::days(MAX_OVERVIEW_SUMMARY_DAYS);
        service
            .summary(7, None, start, at_limit)
            .await
            .expect("exactly the limit is allowed");

        let error = service
            .summary(7, None, start, at_limit + chrono::Duration::seconds(1))
            .await
            .expect_err("past the limit is rejected");
        assert!(matches!(
            error,
            OverviewSummaryError::RangeTooLong {
                project_id: 7,
                max_days: MAX_OVERVIEW_SUMMARY_DAYS,
                ..
            }
        ));
        assert!(error.to_string().contains("366 days"));
    }

    #[tokio::test]
    async fn a_backend_failure_names_the_metric_and_project() {
        let (start, end) = day();
        let service = OverviewSummaryService::new(Arc::new(FakeEvents::new(|asked| {
            if asked.metric == "page_views" {
                Err(EventsError::Validation("backend unavailable".to_string()))
            } else {
                Ok(1)
            }
        })));

        let error = service
            .summary(7, None, start, end)
            .await
            .expect_err("a failed query fails the summary");
        assert!(matches!(
            error,
            OverviewSummaryError::Query {
                project_id: 7,
                metric: "page_views",
                source: EventsError::Validation(_),
                ..
            }
        ));
        let message = error.to_string();
        assert!(message.contains("page_views"));
        assert!(message.contains("backend unavailable"));
    }
}
