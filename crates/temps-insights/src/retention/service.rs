// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Retention (ADR-126 D10) over `AnalyticsEvents::query_retention`, so it
//! reads PostgreSQL or ClickHouse like every other event aggregate.
//!
//! Cost: one lookup of the project's identity mode, then one bounded query
//! (at most 12 cohorts and 12 weeks after them, 24 weeks of events). A
//! split joins each cohort visitor to their flag exposures or errors, so it
//! reads at most [`MAX_RETENTION_SPLIT_VISITORS`] of them, sampled, and
//! says so.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, NaiveTime, Utc};
use sea_orm::{DatabaseConnection, FromQueryResult};
use temps_analytics_events::services::{
    AnalyticsEvents, AnalyticsScope, EventsError, RetentionSpec, RetentionSplit,
    MAX_RETENTION_COHORTS, MAX_RETENTION_PERIODS, MAX_RETENTION_SPLIT_VISITORS,
};
use temps_analytics_events::types::RetentionMatrix;

use super::types::*;
use crate::common::{statement, Binds, StorageProfile};
use crate::error::InsightsError;

pub const DEFAULT_COHORTS: u32 = 8;
pub const DEFAULT_PERIODS: u32 = 8;
pub const MAX_EVENT_NAME_LEN: usize = 200;

pub const DEFINITION: &str = "A visitor joins the cohort of the week (Monday 00:00 UTC) of their \
first start event within the cohort weeks, and counts in period k when they did the return event in \
the k-th week after it, at or after that first event (period 0 is the cohort's own week). Crawlers are \
left out. A visitor already active before the first cohort week joins the first cohort.";

pub struct RetentionService {
    db: Arc<DatabaseConnection>,
    events: Arc<dyn AnalyticsEvents>,
    storage: StorageProfile,
}

#[derive(Debug, FromQueryResult)]
struct ModeRow {
    identity_mode: String,
}

/// Monday 00:00 UTC of the week holding `at`.
pub fn week_start(at: DateTime<Utc>) -> DateTime<Utc> {
    let date = at.date_naive() - Duration::days(i64::from(at.weekday().num_days_from_monday()));
    date.and_time(NaiveTime::MIN).and_utc()
}

/// Cohorts in the response shape: rates over each cohort's size, a period
/// only once its week has started, and missing cells as zero.
pub fn assemble(
    matrix: &RetentionMatrix,
    start: DateTime<Utc>,
    periods: u32,
    now: DateTime<Utc>,
) -> Vec<RetentionCohort> {
    let returned: HashMap<(u32, Option<&str>, u32), i64> = matrix
        .cells
        .iter()
        .map(|c| ((c.cohort, c.segment.as_deref(), c.period), c.visitors))
        .collect();
    matrix
        .sizes
        .iter()
        .filter(|size| size.visitors > 0)
        .map(|size| {
            let cohort_start = start + Duration::weeks(i64::from(size.cohort));
            let periods = (0..=periods)
                .filter(|p| cohort_start + Duration::weeks(i64::from(*p)) <= now)
                .map(|p| {
                    let visitors = returned
                        .get(&(size.cohort, size.segment.as_deref(), p))
                        .copied()
                        .unwrap_or(0);
                    RetentionPeriod {
                        period: p,
                        visitors,
                        rate: visitors as f64 / size.visitors as f64,
                        complete: cohort_start + Duration::weeks(i64::from(p) + 1) <= now,
                    }
                })
                .collect();
            RetentionCohort {
                cohort_start,
                segment: size.segment.clone(),
                visitors: size.visitors,
                periods,
            }
        })
        .collect()
}

fn event_name(
    project_id: i32,
    field: &str,
    value: Option<&str>,
) -> Result<Option<String>, InsightsError> {
    let Some(value) = value.map(str::trim) else {
        return Ok(None);
    };
    if value.is_empty() || value == "page_view" {
        return Ok(None);
    }
    if value.len() > MAX_EVENT_NAME_LEN {
        return Err(InsightsError::validation(
            project_id,
            format!("{field} is longer than {MAX_EVENT_NAME_LEN} characters"),
        ));
    }
    Ok(Some(value.to_string()))
}

impl RetentionService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        events: Arc<dyn AnalyticsEvents>,
        storage: StorageProfile,
    ) -> Self {
        Self {
            db,
            events,
            storage,
        }
    }

    pub async fn retention(
        &self,
        project_id: i32,
        query: &RetentionQuery,
        now: DateTime<Utc>,
    ) -> Result<RetentionResponse, InsightsError> {
        let cohorts = query.cohorts.unwrap_or(DEFAULT_COHORTS);
        let periods = query.periods.unwrap_or(DEFAULT_PERIODS);
        if !(1..=MAX_RETENTION_COHORTS).contains(&cohorts) {
            return Err(InsightsError::validation(
                project_id,
                format!("cohorts must be between 1 and {MAX_RETENTION_COHORTS} (got {cohorts})"),
            ));
        }
        if !(1..=MAX_RETENTION_PERIODS).contains(&periods) {
            return Err(InsightsError::validation(
                project_id,
                format!("periods must be between 1 and {MAX_RETENTION_PERIODS} (got {periods})"),
            ));
        }
        let start_event = event_name(project_id, "start_event", query.start_event.as_deref())?;
        let return_event = event_name(project_id, "return_event", query.return_event.as_deref())?;
        let flag_key = query
            .flag_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty());
        let split = match (query.split, flag_key) {
            (None, None) => None,
            (Some(RetentionSplitKind::FlagVariant), Some(key)) => {
                Some(RetentionSplit::FlagVariant {
                    flag_key: key.to_string(),
                })
            }
            (Some(RetentionSplitKind::FlagVariant), None) => {
                return Err(InsightsError::validation(
                    project_id,
                    "split=flag_variant needs flag_key",
                ))
            }
            (Some(RetentionSplitKind::ErrorInFirstSession), None) => {
                Some(RetentionSplit::ErrorInFirstSession)
            }
            (_, Some(_)) => {
                return Err(InsightsError::validation(
                    project_id,
                    "flag_key is only used with split=flag_variant",
                ))
            }
        };
        let start = week_start(
            query
                .start
                .unwrap_or_else(|| week_start(now) - Duration::weeks(i64::from(cohorts) - 1)),
        );
        if start > now {
            return Err(InsightsError::validation(
                project_id,
                format!("The first cohort week ({start}) has not started yet"),
            ));
        }
        self.ensure_persistent_identity(project_id).await?;
        if split == Some(RetentionSplit::ErrorInFirstSession) && self.storage.events_in_clickhouse {
            return Err(InsightsError::NotSupportedOnBackend {
                project_id,
                feature: "Retention split by errors in the first session",
                backend: "clickhouse",
                reason: "error events live in PostgreSQL and events are read from ClickHouse"
                    .into(),
            });
        }

        let matrix = self
            .events
            .query_retention(RetentionSpec {
                scope: AnalyticsScope {
                    environment_id: query.environment_id,
                    ..AnalyticsScope::project(project_id)
                },
                start,
                cohorts,
                periods,
                start_event: start_event.clone(),
                return_event: return_event.clone(),
                split,
                end: now,
                split_visitor_cap: MAX_RETENTION_SPLIT_VISITORS,
            })
            .await
            .map_err(|e| match e {
                EventsError::Validation(message) | EventsError::InvalidInput(message) => {
                    InsightsError::validation(project_id, message)
                }
                other => InsightsError::Dependency {
                    project_id,
                    service: "analytics events",
                    operation: "compute retention".into(),
                    reason: other.to_string(),
                },
            })?;
        Ok(RetentionResponse {
            project_id,
            start_event: start_event.unwrap_or_else(|| "page_view".into()),
            return_event: return_event.unwrap_or_else(|| "page_view".into()),
            split: query.split,
            flag_key: flag_key.map(str::to_string),
            window_start: start,
            window_end: now,
            cohorts: assemble(&matrix, start, periods, now),
            visitors_total: matrix.visitors_total,
            sampled: matrix.sampled,
            definition: DEFINITION.to_string(),
        })
    }

    /// Retention follows a visitor across weeks, which a cookieless
    /// visitor (one day) cannot be.
    async fn ensure_persistent_identity(&self, project_id: i32) -> Result<(), InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "SELECT analytics_identity_mode::text AS identity_mode FROM projects \
             WHERE id = {} AND NOT is_deleted",
            b.push(project_id)
        );
        let row = ModeRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "read the identity mode"))?
            .ok_or(InsightsError::ProjectNotFound { project_id })?;
        if row.identity_mode == "cookieless" {
            return Err(InsightsError::CookielessProject {
                project_id,
                feature: "Retention",
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use temps_analytics_events::types::{RetentionCell, RetentionCohortSize};

    #[test]
    fn weeks_start_on_monday_at_midnight_utc() {
        // 2026-12-06 is a Sunday.
        let sunday = Utc.with_ymd_and_hms(2026, 12, 6, 15, 30, 0).unwrap();
        assert_eq!(
            week_start(sunday),
            Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap()
        );
        let monday = Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap();
        assert_eq!(week_start(monday), monday);
    }

    #[test]
    fn rates_cover_started_weeks_and_fill_missing_cells_with_zero() {
        let start = Utc.with_ymd_and_hms(2026, 11, 16, 0, 0, 0).unwrap();
        let now = start + Duration::days(17); // Week 2, day 3.
        let matrix = RetentionMatrix {
            sizes: vec![RetentionCohortSize {
                cohort: 0,
                segment: None,
                visitors: 4,
            }],
            cells: vec![
                RetentionCell {
                    cohort: 0,
                    segment: None,
                    period: 0,
                    visitors: 4,
                },
                RetentionCell {
                    cohort: 0,
                    segment: None,
                    period: 2,
                    visitors: 1,
                },
            ],
            ..Default::default()
        };
        let cohorts = assemble(&matrix, start, 8, now);
        let periods: Vec<(u32, i64, f64, bool)> = cohorts[0]
            .periods
            .iter()
            .map(|p| (p.period, p.visitors, p.rate, p.complete))
            .collect();
        assert_eq!(
            periods,
            vec![(0, 4, 1.0, true), (1, 0, 0.0, true), (2, 1, 0.25, false)]
        );
    }
}
