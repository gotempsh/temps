// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! CSV export (ADR-126 D10).
//!
//! Events stream in pages of [`EXPORT_PAGE_ROWS`] read in `(timestamp, id)`
//! order through [`AnalyticsEvents::query_event_page`], so memory holds one
//! page whatever the export's size, and the next page is read only when the
//! client has taken the previous one: a slow reader slows the export, never
//! the server. At most [`MAX_CONCURRENT_EVENT_EXPORTS`] run at once; more
//! get 429. A client that stops reading loses its slot after
//! [`EXPORT_STALL_TIMEOUT`], and no export runs longer than
//! [`EXPORT_DEADLINE`] ([`super::guard`]).
//!
//! Before streaming, the events are counted up to `max_rows + 1`, so an
//! export that `max_rows` cuts short says so: in the `X-Temps-Export-Truncated`
//! header and in a last row naming where to resume. Breakdowns and funnels
//! are at most 100 rows and are written in one chunk.

use std::pin::Pin;
use std::sync::Arc;

use axum::body::Bytes;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use futures_util::stream::{self, Stream};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter};
use temps_analytics_events::services::{
    AnalyticsEvents, AnalyticsScope, EventPageSpec, PropertyBreakdownSpec, TimeRange,
};
use temps_analytics_events::types::{
    ExportEvent, PropertyBreakdownFilters, PropertyBreakdownResponse,
};
use temps_analytics_funnels::services::{FunnelFilter, FunnelMetrics, FunnelService};
use temps_entities::{funnels, projects};
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

use super::csv::{number, write_header, write_row, Cell};
use super::guard::{ExportLimits, ExportSlot};
pub use super::guard::{EXPORT_DEADLINE, EXPORT_STALL_TIMEOUT};
use super::types::*;
use crate::common::TimeWindow;
use crate::error::InsightsError;

/// A CSV body: chunks of rows, or the error that cut it short.
pub type CsvStream = Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>;

/// A finished export: a file name and its streamed content.
pub struct CsvExport {
    pub file_name: String,
    pub body: CsvStream,
    /// For an event export, whether `max_rows` leaves matching events out;
    /// `None` for exports that are never cut.
    pub truncated: Option<bool>,
}

/// First cell of the row that ends an export `max_rows` cut short.
pub const TRUNCATED_MARKER: &str = "#truncated";

pub const EVENT_COLUMNS: [&str; 20] = [
    "id",
    "timestamp",
    "environment_id",
    "session_id",
    "visitor_id",
    "event_type",
    "event_name",
    "pathname",
    "page_title",
    "referrer_hostname",
    "channel",
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "browser",
    "operating_system",
    "device_type",
    "country",
    "language",
    "properties",
];

pub struct ExportService {
    db: Arc<DatabaseConnection>,
    events: Arc<dyn AnalyticsEvents>,
    funnels: Arc<FunnelService>,
    running: Arc<Semaphore>,
    limits: ExportLimits,
}

impl ExportService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        events: Arc<dyn AnalyticsEvents>,
        funnels: Arc<FunnelService>,
    ) -> Self {
        Self {
            db,
            events,
            funnels,
            running: Arc::new(Semaphore::new(MAX_CONCURRENT_EVENT_EXPORTS)),
            limits: ExportLimits::default(),
        }
    }

    /// Shorter stall timeout and deadline, for tests.
    pub fn with_limits(
        mut self,
        stall_timeout: std::time::Duration,
        deadline: std::time::Duration,
    ) -> Self {
        self.limits = ExportLimits {
            stall_timeout,
            deadline,
        };
        self
    }

    /// A missing project is a 404, not an empty file.
    async fn ensure_project(&self, project_id: i32) -> Result<(), InsightsError> {
        let found = projects::Entity::find_by_id(project_id)
            .count(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "load project"))?;
        if found == 0 {
            return Err(InsightsError::ProjectNotFound { project_id });
        }
        Ok(())
    }

    fn window(
        project_id: i32,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<TimeWindow, InsightsError> {
        TimeWindow::resolve(
            project_id,
            start,
            end,
            Duration::days(DEFAULT_EXPORT_DAYS),
            Duration::days(MAX_EXPORT_DAYS),
            now,
        )
    }

    /// Stream the project's events as CSV. The first page is read before
    /// the response starts, so a bad request or an unreachable store is a
    /// Problem, not an empty file; a later failure ends the body early.
    pub async fn events(
        &self,
        project_id: i32,
        query: &EventExportQuery,
        now: DateTime<Utc>,
    ) -> Result<CsvExport, InsightsError> {
        let window = Self::window(project_id, query.start, query.end, now)?;
        let max_rows = query.max_rows.unwrap_or(MAX_EXPORT_ROWS);
        if !(1..=MAX_EXPORT_ROWS).contains(&max_rows) {
            return Err(InsightsError::validation(
                project_id,
                format!("max_rows must be between 1 and {MAX_EXPORT_ROWS} (got {max_rows})"),
            ));
        }
        if query
            .event_name
            .as_deref()
            .is_some_and(|n| n.trim().is_empty() || n.chars().count() > 200)
        {
            return Err(InsightsError::validation(
                project_id,
                "event_name must be 1 to 200 characters",
            ));
        }
        if query.after_id.is_some() && query.start.is_none() {
            return Err(InsightsError::validation(
                project_id,
                "after_id resumes at a timestamp: pass it with start",
            ));
        }
        self.ensure_project(project_id).await?;
        let slot = ExportSlot::acquire(&self.running, project_id, self.limits).ok_or(
            InsightsError::Busy {
                project_id,
                operation: "Event export",
                limit: MAX_CONCURRENT_EVENT_EXPORTS,
            },
        )?;
        let spec = EventPageSpec {
            scope: AnalyticsScope::project(project_id).with_environment(query.environment_id),
            start: window.start,
            end: window.end,
            event_name: query.event_name.clone(),
            include_crawlers: query.include_crawlers.unwrap_or(false),
            after: query.after_id.map(|id| (window.start, id)),
            limit: page_rows(0, max_rows),
        };
        let dependency = |operation: &str, e: temps_analytics_events::services::EventsError| {
            InsightsError::Dependency {
                project_id,
                service: "Analytics events",
                operation: operation.into(),
                reason: e.to_string(),
            }
        };
        let matching = self
            .events
            .count_event_pages(spec.clone(), max_rows.saturating_add(1))
            .await
            .map_err(|e| dependency("count the events to export", e))?;
        let truncated = matching > max_rows;
        let first = self
            .events
            .query_event_page(spec.clone())
            .await
            .map_err(|e| dependency("export events", e))?;
        info!(
            project_id,
            start = %window.start,
            end = %window.end,
            max_rows,
            truncated,
            "Event export started"
        );
        let state = EventStream {
            events: self.events.clone(),
            spec,
            max_rows,
            sent: 0,
            pending: Some(first),
            header: true,
            truncated,
            done: false,
            slot,
            limits: self.limits,
        };
        Ok(CsvExport {
            file_name: format!(
                "events-{project_id}-{}-{}.csv",
                window.start.format("%Y%m%d"),
                window.end.format("%Y%m%d")
            ),
            body: Box::pin(stream::unfold(state, EventStream::next)),
            truncated: Some(truncated),
        })
    }

    /// A property breakdown as CSV: value, count, percentage.
    pub async fn breakdown(
        &self,
        project_id: i32,
        query: &BreakdownExportQuery,
        now: DateTime<Utc>,
    ) -> Result<CsvExport, InsightsError> {
        let window = Self::window(project_id, query.start, query.end, now)?;
        let limit = query.limit.unwrap_or(100);
        if !(1..=100).contains(&limit) {
            return Err(InsightsError::validation(
                project_id,
                format!("limit must be between 1 and 100 (got {limit})"),
            ));
        }
        self.ensure_project(project_id).await?;
        let scope = AnalyticsScope::project(project_id).with_environment(query.environment_id);
        let level = query.aggregation_level.unwrap_or_default();
        let range = TimeRange::new(window.start, window.end).ok_or_else(|| {
            InsightsError::validation(project_id, "the window starts after it ends")
        })?;
        let response = self
            .events
            .query_property_breakdown(PropertyBreakdownSpec::new(
                range,
                scope,
                query.event_name.clone(),
                query.group_by.clone(),
                level.as_str(),
                Some(limit as i32),
                query
                    .custom_events_only
                    .filter(|only| *only)
                    .map(|custom_events_only| PropertyBreakdownFilters {
                        custom_events_only,
                        ..Default::default()
                    }),
            ))
            .await
            .map_err(|e| InsightsError::Dependency {
                project_id,
                service: "Analytics events",
                operation: "export a breakdown".into(),
                reason: e.to_string(),
            })?;
        Ok(CsvExport {
            file_name: format!(
                "breakdown-{project_id}-{}-{}.csv",
                query.group_by.as_str(),
                window.end.format("%Y%m%d")
            ),
            body: one_chunk(breakdown_csv(&response)),
            truncated: None,
        })
    }

    /// A funnel's steps as CSV: completions, conversion and drop-off.
    pub async fn funnel(
        &self,
        project_id: i32,
        funnel_id: i32,
        query: &FunnelExportQuery,
        now: DateTime<Utc>,
    ) -> Result<CsvExport, InsightsError> {
        let window = Self::window(project_id, query.start, query.end, now)?;
        // Funnel metrics are looked up by id alone: check the project first.
        let owned = funnels::Entity::find_by_id(funnel_id)
            .filter(funnels::Column::ProjectId.eq(project_id))
            .count(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("load funnel {funnel_id}"),
            ))?;
        if owned == 0 {
            return Err(InsightsError::ResourceNotFound {
                project_id,
                resource: "Funnel",
                id: funnel_id.to_string(),
            });
        }
        let metrics = self
            .funnels
            .get_funnel_metrics(
                funnel_id,
                FunnelFilter {
                    project_id: Some(project_id),
                    environment_id: query.environment_id,
                    country_code: None,
                    start_date: Some(window.start),
                    end_date: Some(window.end),
                },
            )
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("compute funnel {funnel_id}"),
            ))?;
        Ok(CsvExport {
            file_name: format!(
                "funnel-{project_id}-{funnel_id}-{}.csv",
                window.end.format("%Y%m%d")
            ),
            body: one_chunk(funnel_csv(&metrics)),
            truncated: None,
        })
    }
}

/// Rows to ask for after `sent` rows of at most `max_rows`.
fn page_rows(sent: u64, max_rows: u64) -> u32 {
    max_rows
        .saturating_sub(sent)
        .min(u64::from(EXPORT_PAGE_ROWS))
        .max(1) as u32
}

fn one_chunk(text: String) -> CsvStream {
    Box::pin(stream::once(async move { Ok(Bytes::from(text)) }))
}

struct EventStream {
    events: Arc<dyn AnalyticsEvents>,
    spec: EventPageSpec,
    max_rows: u64,
    sent: u64,
    /// The page read before the response started.
    pending: Option<Vec<ExportEvent>>,
    header: bool,
    /// `max_rows` leaves matching events out: end with a marker row.
    truncated: bool,
    done: bool,
    /// Held until the stream is dropped (finished, failed or disconnected)
    /// or the watchdog takes it back.
    slot: Arc<ExportSlot>,
    limits: ExportLimits,
}

impl EventStream {
    async fn next(mut self) -> Option<(Result<Bytes, std::io::Error>, Self)> {
        if self.done {
            return None;
        }
        self.slot.touch();
        if let Some(expiry) = self.slot.expired() {
            self.done = true;
            return Some((
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "event export for project {} ended after {} rows: {}",
                        self.spec.scope.project_id,
                        self.sent,
                        expiry.describe(self.limits)
                    ),
                )),
                self,
            ));
        }
        let page = match self.pending.take() {
            Some(page) => page,
            None => {
                self.spec.limit = page_rows(self.sent, self.max_rows);
                self.slot.set_reading(true);
                let read = self.events.query_event_page(self.spec.clone()).await;
                self.slot.set_reading(false);
                match read {
                    Ok(page) => page,
                    Err(e) => {
                        error!(
                            project_id = self.spec.scope.project_id,
                            sent = self.sent,
                            error = %e,
                            "Event export failed part way; the body ends early"
                        );
                        self.done = true;
                        return Some((
                            Err(std::io::Error::other(format!(
                                "event export for project {} failed after {} rows: {e}",
                                self.spec.scope.project_id, self.sent
                            ))),
                            self,
                        ));
                    }
                }
            }
        };
        let mut out = String::with_capacity(page.len() * 200 + 256);
        if self.header {
            write_header(&mut out, &EVENT_COLUMNS);
            self.header = false;
        }
        for event in &page {
            write_event(&mut out, event);
        }
        self.sent += page.len() as u64;
        self.spec.after = page.last().map(|e| (e.timestamp, e.id));
        if (page.len() as u32) < self.spec.limit || self.sent >= self.max_rows {
            if self.truncated && self.sent >= self.max_rows {
                write_truncation(&mut out, self.max_rows, self.spec.after);
                warn!(
                    project_id = self.spec.scope.project_id,
                    rows = self.sent,
                    "Event export cut at max_rows; more events match"
                );
            } else {
                info!(
                    project_id = self.spec.scope.project_id,
                    rows = self.sent,
                    "Event export finished"
                );
            }
            self.done = true;
        }
        Some((Ok(Bytes::from(out)), self))
    }
}

/// The last row of an export `max_rows` cut short: what happened and where
/// to resume. Only the first cell is filled, so it never parses as an event.
fn write_truncation(out: &mut String, max_rows: u64, last: Option<(DateTime<Utc>, i64)>) {
    let resume = match last {
        Some((timestamp, id)) => format!(
            "; export again with start={}&after_id={id}",
            timestamp.to_rfc3339_opts(SecondsFormat::AutoSi, true)
        ),
        None => String::new(),
    };
    let text =
        format!("{TRUNCATED_MARKER}: stopped at max_rows={max_rows}, more events match{resume}");
    let mut cells = vec![Cell::Text(&text)];
    cells.extend((1..EVENT_COLUMNS.len()).map(|_| Cell::Empty));
    write_row(out, &cells);
}

/// Property keys the browser SDK adds to every page view and page leave:
/// the full referring URL, the page's full URL (query string included) and
/// the user agent. The export carries the referrer's host and the path in
/// their own columns instead (ADR-126 D10).
const SDK_CONTEXT_KEYS: [&str; 7] = [
    "userAgent",
    "user_agent",
    "referrer",
    "referer",
    "url",
    "href",
    "current_url",
];

/// Whether a property value is a full URL, which may carry a query string
/// with tokens or personal data.
fn is_full_url(value: &str) -> bool {
    let value = value.trim_start();
    let lower = value.get(..8).unwrap_or(value).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Remove full URLs from a property value, at any depth.
fn without_urls(value: serde_json::Value) -> Option<serde_json::Value> {
    use serde_json::Value;
    match value {
        Value::String(text) if is_full_url(&text) => None,
        Value::Object(map) => Some(Value::Object(
            map.into_iter()
                .filter_map(|(k, v)| without_urls(v).map(|v| (k, v)))
                .collect(),
        )),
        Value::Array(items) => Some(Value::Array(
            items.into_iter().filter_map(without_urls).collect(),
        )),
        other => Some(other),
    }
}

/// The `properties` cell of an exported event: the app's own properties,
/// without what ADR-126 D10 keeps out of an export. The SDK's context keys
/// (user agent, referrer, page URL) are dropped, and so is any value that is
/// a full URL, since a query string can carry tokens or personal data.
/// Properties that are not JSON are left out whole: they cannot be checked.
pub fn exportable_properties(raw: &str) -> Option<String> {
    let serde_json::Value::Object(mut map) = serde_json::from_str(raw).ok()? else {
        return None;
    };
    for key in SDK_CONTEXT_KEYS {
        map.remove(key);
    }
    match without_urls(serde_json::Value::Object(map))? {
        serde_json::Value::Object(map) if map.is_empty() => None,
        value => Some(value.to_string()),
    }
}

pub fn write_event(out: &mut String, e: &ExportEvent) {
    let properties = e.properties.as_deref().and_then(exportable_properties);
    write_row(
        out,
        &[
            Cell::Plain(e.id.to_string()),
            Cell::Plain(e.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)),
            number(e.environment_id),
            e.session_id.as_deref().into(),
            number(e.visitor_id),
            Cell::Text(&e.event_type),
            e.event_name.as_deref().into(),
            Cell::Text(&e.pathname),
            e.page_title.as_deref().into(),
            e.referrer_hostname.as_deref().into(),
            e.channel.as_deref().into(),
            e.utm_source.as_deref().into(),
            e.utm_medium.as_deref().into(),
            e.utm_campaign.as_deref().into(),
            e.browser.as_deref().into(),
            e.operating_system.as_deref().into(),
            e.device_type.as_deref().into(),
            e.country.as_deref().into(),
            e.language.as_deref().into(),
            properties.as_deref().into(),
        ],
    );
}

pub fn breakdown_csv(response: &PropertyBreakdownResponse) -> String {
    let mut out = String::new();
    write_header(
        &mut out,
        &[response.property.as_str(), "count", "percentage"],
    );
    for item in &response.items {
        write_row(
            &mut out,
            &[
                Cell::Text(&item.value),
                Cell::Plain(item.count.to_string()),
                Cell::Plain(format!("{:.4}", item.percentage)),
            ],
        );
    }
    out
}

pub fn funnel_csv(metrics: &FunnelMetrics) -> String {
    let mut out = String::new();
    write_header(
        &mut out,
        &[
            "step",
            "step_name",
            "completions",
            "conversion_rate",
            "drop_off_rate",
            "average_time_to_complete_seconds",
        ],
    );
    for step in &metrics.step_conversions {
        write_row(
            &mut out,
            &[
                Cell::Plain(step.step_order.to_string()),
                Cell::Text(&step.step_name),
                Cell::Plain(step.completions.to_string()),
                Cell::Plain(format!("{:.4}", step.conversion_rate)),
                Cell::Plain(format!("{:.4}", step.drop_off_rate)),
                Cell::Plain(format!("{:.1}", step.average_time_to_complete_seconds)),
            ],
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_never_ask_for_more_than_is_left() {
        assert_eq!(page_rows(0, MAX_EXPORT_ROWS), EXPORT_PAGE_ROWS);
        assert_eq!(page_rows(0, 3), 3);
        assert_eq!(page_rows(999_998, MAX_EXPORT_ROWS), 2);
    }

    #[test]
    fn an_event_row_has_every_column_and_neutralizes_formulas() {
        let event = ExportEvent {
            id: 7,
            timestamp: DateTime::parse_from_rfc3339("2026-12-06T12:00:00.250Z")
                .unwrap()
                .with_timezone(&Utc),
            environment_id: Some(2),
            session_id: Some("s-1".into()),
            visitor_id: None,
            event_type: "custom".into(),
            event_name: Some("=cmd|' /C calc'!A0".into()),
            pathname: "/pricing".into(),
            page_title: Some("Plans, prices".into()),
            referrer_hostname: None,
            channel: Some("direct".into()),
            utm_source: None,
            utm_medium: None,
            utm_campaign: None,
            browser: Some("Firefox".into()),
            operating_system: None,
            device_type: None,
            country: None,
            language: None,
            properties: Some(r#"{"plan":"pro"}"#.into()),
        };
        let mut out = String::new();
        write_event(&mut out, &event);
        assert_eq!(
            out,
            "7,2026-12-06T12:00:00.250Z,2,s-1,,custom,\"'=cmd|' /C calc'!A0\",/pricing,\"Plans, prices\",,direct,,,,Firefox,,,,,\"{\"\"plan\"\":\"\"pro\"\"}\"\r\n"
        );
    }

    #[test]
    fn the_sdk_page_context_is_not_exported() {
        // What the browser SDK records on a page view and a page leave.
        let page_view = r#"{"referrer":"https://search.example/?q=private+query","userAgent":"Mozilla/5.0 (X11; Linux x86_64)","timestamp":"2026-12-06T12:00:00Z"}"#;
        assert_eq!(
            exportable_properties(page_view).as_deref(),
            Some(r#"{"timestamp":"2026-12-06T12:00:00Z"}"#)
        );
        let page_leave = r#"{"time_on_page_ms":5400,"url":"https://shop.example/account?token=abc","referrer":""}"#;
        assert_eq!(
            exportable_properties(page_leave).as_deref(),
            Some(r#"{"time_on_page_ms":5400}"#)
        );
    }

    #[test]
    fn full_urls_are_removed_at_any_depth_and_the_rest_is_kept() {
        let raw = r#"{"plan":"pro","next":"HTTPS://shop.example/checkout?email=a@b.c","items":[{"sku":"A1","link":"http://x.example/a"}],"path":"/pricing"}"#;
        let kept: serde_json::Value =
            serde_json::from_str(&exportable_properties(raw).unwrap()).unwrap();
        assert_eq!(
            kept,
            serde_json::json!({"items": [{"sku": "A1"}], "path": "/pricing", "plan": "pro"})
        );
    }

    #[test]
    fn nothing_left_or_unreadable_properties_export_an_empty_cell() {
        assert_eq!(exportable_properties(r#"{"userAgent":"curl/8"}"#), None);
        assert_eq!(exportable_properties("not json"), None);
        assert_eq!(exportable_properties(r#"["https://x.example"]"#), None);
    }

    #[test]
    fn an_event_row_leaves_the_user_agent_and_referrer_out() {
        let event = ExportEvent {
            id: 8,
            timestamp: DateTime::parse_from_rfc3339("2026-12-06T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            environment_id: None,
            session_id: None,
            visitor_id: Some(3),
            event_type: "page_view".into(),
            event_name: Some("page_view".into()),
            pathname: "/".into(),
            page_title: None,
            referrer_hostname: Some("search.example".into()),
            channel: None,
            utm_source: None,
            utm_medium: None,
            utm_campaign: None,
            browser: None,
            operating_system: None,
            device_type: None,
            country: None,
            language: None,
            properties: Some(
                r#"{"referrer":"https://search.example/?q=x","userAgent":"Mozilla/5.0"}"#.into(),
            ),
        };
        let mut out = String::new();
        write_event(&mut out, &event);
        assert!(!out.contains("Mozilla"), "{out}");
        assert!(!out.contains("?q=x"), "{out}");
        assert!(out.ends_with(",\r\n"), "{out}");
    }
}
