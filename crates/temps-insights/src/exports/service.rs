// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! CSV export (ADR-126 D10).
//!
//! Events stream in pages of [`EXPORT_PAGE_ROWS`] read in `(timestamp, id)`
//! order through [`AnalyticsEvents::query_event_page`], so memory holds one
//! page whatever the export's size, and the next page is read only when the
//! client has taken the previous one: a slow reader slows the export, never
//! the server. At most [`MAX_CONCURRENT_EVENT_EXPORTS`] run at once; more
//! get 429. Breakdowns and funnels are at most 100 rows and are written in
//! one chunk.

use std::pin::Pin;
use std::sync::Arc;

use axum::body::Bytes;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use futures_util::stream::{self, Stream};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter};
use temps_analytics_events::services::{
    AnalyticsEvents, AnalyticsScope, EventPageSpec, PropertyBreakdownSpec, TimeRange,
};
use temps_analytics_events::types::{ExportEvent, PropertyBreakdownResponse};
use temps_analytics_funnels::services::{FunnelFilter, FunnelMetrics, FunnelService};
use temps_entities::{funnels, projects};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{error, info};

use super::csv::{number, write_header, write_row, Cell};
use super::types::*;
use crate::common::TimeWindow;
use crate::error::InsightsError;

/// A CSV body: chunks of rows, or the error that cut it short.
pub type CsvStream = Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>;

/// A finished export: a file name and its streamed content.
pub struct CsvExport {
    pub file_name: String,
    pub body: CsvStream,
}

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
        }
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
        self.ensure_project(project_id).await?;
        let permit = self
            .running
            .clone()
            .try_acquire_owned()
            .map_err(|_| InsightsError::Busy {
                project_id,
                operation: "Event export",
                limit: MAX_CONCURRENT_EVENT_EXPORTS,
            })?;
        let spec = EventPageSpec {
            scope: AnalyticsScope::project(project_id).with_environment(query.environment_id),
            start: window.start,
            end: window.end,
            event_name: query.event_name.clone(),
            include_crawlers: query.include_crawlers.unwrap_or(false),
            after: None,
            limit: page_rows(0, max_rows),
        };
        let first = self
            .events
            .query_event_page(spec.clone())
            .await
            .map_err(|e| InsightsError::Dependency {
                project_id,
                service: "Analytics events",
                operation: "export events".into(),
                reason: e.to_string(),
            })?;
        info!(
            project_id,
            start = %window.start,
            end = %window.end,
            max_rows,
            "Event export started"
        );
        let state = EventStream {
            events: self.events.clone(),
            spec,
            max_rows,
            sent: 0,
            pending: Some(first),
            header: true,
            done: false,
            _permit: permit,
        };
        Ok(CsvExport {
            file_name: format!(
                "events-{project_id}-{}-{}.csv",
                window.start.format("%Y%m%d"),
                window.end.format("%Y%m%d")
            ),
            body: Box::pin(stream::unfold(state, EventStream::next)),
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
                None,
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
    done: bool,
    /// Held until the stream is dropped: finished, failed or disconnected.
    _permit: OwnedSemaphorePermit,
}

impl EventStream {
    async fn next(mut self) -> Option<(Result<Bytes, std::io::Error>, Self)> {
        if self.done {
            return None;
        }
        let page = match self.pending.take() {
            Some(page) => page,
            None => {
                self.spec.limit = page_rows(self.sent, self.max_rows);
                match self.events.query_event_page(self.spec.clone()).await {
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
            info!(
                project_id = self.spec.scope.project_id,
                rows = self.sent,
                "Event export finished"
            );
            self.done = true;
        }
        Some((Ok(Bytes::from(out)), self))
    }
}

pub fn write_event(out: &mut String, e: &ExportEvent) {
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
            e.properties.as_deref().into(),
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
}
