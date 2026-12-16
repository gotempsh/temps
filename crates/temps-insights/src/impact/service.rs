// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One impact service (ADR-126 D4): did this change move this metric?
//!
//! The after window runs from the change for the requested hours, cut at
//! now or at an alarm's resolution. Ratios (conversion, bounce, errors) and
//! p95 compare it with the same length right before the change. Counts and
//! amounts (visitors, revenue) do not: a partial after window at night
//! against a full day before would always look like a drop, and distinct
//! visitors do not add up across hours. They compare the after window with
//! the same clock hours on up to five earlier days (or earlier spans of the
//! window's own length, for windows over a day), with an interval from
//! those days' own spread. Every metric is measured through the
//! storage-neutral path ADR-126 D2 names for it, with a verdict in the
//! metric's own direction.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use sea_orm::{DatabaseConnection, FromQueryResult};
use temps_analytics::api_traffic::ApiTrafficService;
use temps_analytics_events::services::{
    AnalyticsEvents, AnalyticsScope, SessionBounceSpec, TimeRange, UniqueCountsSpec,
};
use temps_analytics_funnels::goals::{
    goal_condition_sql, AnalyticsGoal, AnalyticsGoalService, CONVERSION_TRAFFIC, VISITOR_TRAFFIC,
};

use super::stats::{self, Difference};
use super::types::*;
use crate::common::{console, statement, Binds, PAYMENT_EVENT_TYPE};
use crate::error::InsightsError;

pub const DEFAULT_WINDOW_HOURS: i64 = 24;
pub const MAX_WINDOW_HOURS: i64 = 168;
/// Visitors, sessions, requests or payments needed in each window.
pub const MIN_SAMPLE: i64 = 30;
/// Shortest after window that can be judged.
pub const MIN_AFTER_MINUTES: i64 = 60;
/// p95 has no interval; a relative move this large is called a change.
pub const P95_CHANGE_THRESHOLD: f64 = 0.2;
/// Earlier periods at the same clock hours a count or an amount is judged
/// against, and how many must exist (after the project was created).
pub const BASELINE_PERIODS: i64 = 5;
pub const MIN_BASELINE_PERIODS: usize = 3;
pub const SEASONAL_METHOD: &str = "seasonal_baseline";
/// A total against the window just before, with Poisson noise on each.
pub const PREVIOUS_WINDOW_METHOD: &str = "poisson_difference";

/// Two windows around a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Windows {
    pub before: (DateTime<Utc>, DateTime<Utc>),
    pub after: (DateTime<Utc>, DateTime<Utc>),
}

impl Windows {
    /// `hours` before `at`, and `hours` after it cut at `ended_at` and `now`.
    pub fn around(
        at: DateTime<Utc>,
        ended_at: Option<DateTime<Utc>>,
        hours: i64,
        now: DateTime<Utc>,
    ) -> Self {
        let span = Duration::hours(hours);
        let mut after_end = (at + span).min(now);
        if let Some(end) = ended_at {
            after_end = after_end.min(end.max(at));
        }
        Self {
            before: (at - span, at),
            after: (at, after_end.max(at)),
        }
    }

    pub fn after_minutes(&self) -> i64 {
        (self.after.1 - self.after.0).num_minutes()
    }

    fn hours(window: (DateTime<Utc>, DateTime<Utc>)) -> f64 {
        (window.1 - window.0).num_seconds() as f64 / 3600.0
    }

    /// The after window moved back by whole days, newest first: one day at a
    /// time for windows up to a day, otherwise by the window's length
    /// rounded up to whole days, so no period overlaps another or the after
    /// window. Periods starting before `not_before` are left out.
    pub fn baseline_periods(
        &self,
        not_before: DateTime<Utc>,
    ) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
        let length = (self.after.1 - self.after.0).num_seconds().max(0);
        let step_days = ((length + 86_399) / 86_400).max(1);
        (1..=BASELINE_PERIODS)
            .map(|k| {
                let shift = Duration::days(step_days * k);
                (self.after.0 - shift, self.after.1 - shift)
            })
            .filter(|(start, _)| *start >= not_before)
            .collect()
    }
}

/// One period of a seasonal comparison: its total, its sample (visitors or
/// payments) and the variance chance alone would give it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PeriodTotal {
    pub total: f64,
    pub sample: i64,
    pub noise: f64,
}

/// What one side of a comparison measured.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measured {
    /// Successes (proportions), count (rates) or sum (amounts).
    pub numerator: f64,
    /// Trials (proportions); sum of squares (amounts); unused for rates.
    pub denominator: f64,
    pub sample: i64,
}

pub struct ImpactService {
    db: Arc<DatabaseConnection>,
    goals: Arc<AnalyticsGoalService>,
    events: Arc<dyn AnalyticsEvents>,
    traffic: Arc<dyn RequestTraffic>,
}

/// Requests, errors and p95 over a window, from wherever request logs live
/// (PostgreSQL, or ClickHouse when it holds them; ADR-126 D2).
#[async_trait]
pub trait RequestTraffic: Send + Sync {
    async fn window(
        &self,
        project_id: i32,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<RequestWindow, String>;

    /// The busiest routes in a window (at most 100), by request count.
    /// Implementations without per-route data report none.
    async fn top_routes(
        &self,
        _project_id: i32,
        _start: DateTime<Utc>,
        _end: DateTime<Utc>,
    ) -> Result<Vec<RouteTraffic>, String> {
        Ok(Vec::new())
    }
}

/// One route's traffic in a window.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteTraffic {
    pub method: String,
    /// The raw request path; paths with ids are separate routes.
    pub path: String,
    pub requests: i64,
    pub avg_latency_ms: Option<f64>,
    pub error_rate: f64,
}

#[async_trait]
impl RequestTraffic for ApiTrafficService {
    async fn window(
        &self,
        project_id: i32,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<RequestWindow, String> {
        let response = self
            .get_timeseries(project_id, None, start, end)
            .await
            .map_err(|e| e.to_string())?;
        Ok(RequestWindow {
            requests: response.total_requests,
            errors: response.total_errors,
            p95_ms: stats::weighted_mean(
                response
                    .points
                    .iter()
                    .filter_map(|p| p.p95_latency_ms.map(|v| (v, p.request_count))),
            ),
        })
    }

    async fn top_routes(
        &self,
        project_id: i32,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<RouteTraffic>, String> {
        let response = self
            .get_top_routes(project_id, None, start, end, 100, 0)
            .await
            .map_err(|e| e.to_string())?;
        Ok(response
            .routes
            .into_iter()
            .map(|r| RouteTraffic {
                method: r.method,
                path: r.path,
                requests: r.request_count,
                avg_latency_ms: r.avg_latency_ms,
                error_rate: r.error_rate,
            })
            .collect())
    }
}

#[derive(Debug, FromQueryResult)]
pub(crate) struct ConversionRow {
    pub(crate) visitors: i64,
    pub(crate) converted: i64,
}

#[derive(Debug, FromQueryResult)]
struct RevenueRow {
    payments: i64,
    total: Option<f64>,
    total_squares: Option<f64>,
}

#[derive(Debug, FromQueryResult)]
struct CreatedRow {
    created_at: DateTime<Utc>,
}

#[derive(Debug, FromQueryResult)]
struct CurrencyRow {
    currency: String,
}

#[derive(Debug, FromQueryResult)]
struct DeploymentRow {
    id: i32,
    at: DateTime<Utc>,
    commit_message: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct DeploymentListRow {
    id: i32,
    environment_id: i32,
    ready_at: DateTime<Utc>,
    commit_sha: Option<String>,
    commit_message: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct TotalRow {
    total: i64,
}

#[derive(Debug, FromQueryResult)]
struct FlagChangeRow {
    id: i32,
    at: DateTime<Utc>,
    operation_type: String,
    flag_key: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct AlarmRow {
    id: i32,
    fired_at: DateTime<Utc>,
    resolved_at: Option<DateTime<Utc>>,
    title: String,
}

/// Flag audit operations that change what visitors get.
pub const FLAG_CHANGE_OPERATIONS: [&str; 4] = [
    "FEATURE_FLAG_UPDATED",
    "FEATURE_FLAG_RULES_SET",
    "FEATURE_FLAG_ENVIRONMENT_VALUE_SET",
    "FEATURE_FLAG_RESHUFFLED",
];

pub fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect()
}

/// Resolve the change a comparison is about: look it up in the project, or
/// refuse it as the run endpoint does. Saved insights check their definition
/// with this too, so one that is accepted can run.
pub(crate) async fn resolve_change(
    db: &DatabaseConnection,
    project_id: i32,
    kind: ChangeKind,
    id: Option<i64>,
    at: Option<DateTime<Utc>>,
) -> Result<ChangeEvent, InsightsError> {
    let need_id = || {
        id.ok_or_else(|| {
            InsightsError::validation(
                project_id,
                format!("change_id is required for a {kind:?} change"),
            )
        })
    };
    match kind {
        ChangeKind::Instant => {
            let at = at.ok_or_else(|| {
                InsightsError::validation(project_id, "`at` is required for an instant")
            })?;
            // The other kinds look the change up in the project; an
            // instant names none, so the project is checked on its own.
            crate::common::ensure_project(db, project_id).await?;
            Ok(ChangeEvent {
                kind,
                id: None,
                at,
                ended_at: None,
                label: format!("{}", at.format("%Y-%m-%dT%H:%M:%SZ")),
                api_path: None,
            })
        }
        ChangeKind::Deployment => {
            let id = i32::try_from(need_id()?)
                .map_err(|_| InsightsError::validation(project_id, "change_id is out of range"))?;
            deployment(db, project_id, id).await
        }
        ChangeKind::FlagChange => flag_change(db, project_id, need_id()?).await,
        ChangeKind::Alarm => {
            let id = i32::try_from(need_id()?)
                .map_err(|_| InsightsError::validation(project_id, "change_id is out of range"))?;
            alarm(db, project_id, id).await
        }
    }
}

async fn deployment(
    db: &DatabaseConnection,
    project_id: i32,
    deployment_id: i32,
) -> Result<ChangeEvent, InsightsError> {
    let mut b = Binds::default();
    let sql = format!(
        "SELECT id, COALESCE(ready_at, created_at) AS at, commit_message FROM deployments \
         WHERE project_id = {} AND id = {}",
        b.push(project_id),
        b.push(deployment_id)
    );
    let row = DeploymentRow::find_by_statement(statement(sql, b))
        .one(db)
        .await
        .map_err(InsightsError::db(
            project_id,
            format!("load deployment {deployment_id}"),
        ))?
        .ok_or(InsightsError::ResourceNotFound {
            project_id,
            resource: "Deployment",
            id: deployment_id.to_string(),
        })?;
    Ok(ChangeEvent {
        kind: ChangeKind::Deployment,
        id: Some(i64::from(row.id)),
        at: row.at,
        ended_at: None,
        label: row
            .commit_message
            .as_deref()
            .map(first_line)
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| format!("Deployment {}", row.id)),
        api_path: Some(format!("/projects/{project_id}/deployments/{}", row.id)),
    })
}

async fn flag_change(
    db: &DatabaseConnection,
    project_id: i32,
    audit_id: i64,
) -> Result<ChangeEvent, InsightsError> {
    let id = i32::try_from(audit_id)
        .map_err(|_| InsightsError::validation(project_id, "change_id is out of range"))?;
    let mut b = Binds::default();
    let ops = b.push(
        FLAG_CHANGE_OPERATIONS
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
    );
    let sql = format!(
        "SELECT id, audit_date AS at, operation_type, (data::jsonb ->> 'key') AS flag_key \
         FROM audit_logs \
         WHERE id = {} AND operation_type = ANY({ops}::text[]) \
           AND (data::jsonb ->> 'project_id') = {}",
        b.push(id),
        b.push(project_id.to_string())
    );
    let row = FlagChangeRow::find_by_statement(statement(sql, b))
        .one(db)
        .await
        .map_err(InsightsError::db(
            project_id,
            format!("load flag change {audit_id}"),
        ))?
        .ok_or(InsightsError::ResourceNotFound {
            project_id,
            resource: "Flag change",
            id: audit_id.to_string(),
        })?;
    let key = row.flag_key.unwrap_or_default();
    Ok(ChangeEvent {
        kind: ChangeKind::FlagChange,
        id: Some(i64::from(row.id)),
        at: row.at,
        ended_at: None,
        label: format!(
            "{} {}",
            row.operation_type
                .trim_start_matches("FEATURE_FLAG_")
                .to_lowercase(),
            key
        ),
        api_path: (!key.is_empty()).then(|| format!("/projects/{project_id}/flags/{key}")),
    })
}

async fn alarm(
    db: &DatabaseConnection,
    project_id: i32,
    alarm_id: i32,
) -> Result<ChangeEvent, InsightsError> {
    let mut b = Binds::default();
    let sql = format!(
        "SELECT id, fired_at, resolved_at, title FROM alarms WHERE project_id = {} AND id = {}",
        b.push(project_id),
        b.push(alarm_id)
    );
    let row = AlarmRow::find_by_statement(statement(sql, b))
        .one(db)
        .await
        .map_err(InsightsError::db(
            project_id,
            format!("load alarm {alarm_id}"),
        ))?
        .ok_or(InsightsError::ResourceNotFound {
            project_id,
            resource: "Alarm",
            id: alarm_id.to_string(),
        })?;
    Ok(ChangeEvent {
        kind: ChangeKind::Alarm,
        id: Some(i64::from(row.id)),
        at: row.fired_at,
        ended_at: row.resolved_at,
        label: row.title,
        api_path: Some(format!("/projects/{project_id}/alarms")),
    })
}

impl ImpactService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        goals: Arc<AnalyticsGoalService>,
        events: Arc<dyn AnalyticsEvents>,
        traffic: Arc<dyn RequestTraffic>,
    ) -> Self {
        Self {
            db,
            goals,
            events,
            traffic,
        }
    }

    pub fn window_hours(project_id: i32, hours: Option<i64>) -> Result<i64, InsightsError> {
        let hours = hours.unwrap_or(DEFAULT_WINDOW_HOURS);
        if !(1..=MAX_WINDOW_HOURS).contains(&hours) {
            return Err(InsightsError::validation(
                project_id,
                format!("window_hours must be between 1 and {MAX_WINDOW_HOURS} (got {hours})"),
            ));
        }
        Ok(hours)
    }

    pub fn parse_metrics(
        project_id: i32,
        text: Option<&str>,
    ) -> Result<Vec<ImpactMetric>, InsightsError> {
        let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
            return Ok(ImpactMetric::ALL.to_vec());
        };
        let mut metrics = Vec::new();
        for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let metric = ImpactMetric::parse(part).ok_or_else(|| {
                InsightsError::validation(
                    project_id,
                    format!(
                        "Unknown metric '{part}'; use visitors, conversion, bounce_rate, error_rate, p95_latency or revenue"
                    ),
                )
            })?;
            if !metrics.contains(&metric) {
                metrics.push(metric);
            }
        }
        Ok(metrics)
    }

    /// Resolve the change a comparison is about.
    pub async fn change_event(
        &self,
        project_id: i32,
        kind: ChangeKind,
        id: Option<i64>,
        at: Option<DateTime<Utc>>,
    ) -> Result<ChangeEvent, InsightsError> {
        resolve_change(self.db.as_ref(), project_id, kind, id, at).await
    }

    pub async fn deployment(
        &self,
        project_id: i32,
        deployment_id: i32,
    ) -> Result<ChangeEvent, InsightsError> {
        deployment(self.db.as_ref(), project_id, deployment_id).await
    }

    /// Compare `metrics` around `change`.
    pub async fn compare(
        &self,
        project_id: i32,
        change: ChangeEvent,
        metrics: &[ImpactMetric],
        goal_id: Option<i32>,
        window_hours: i64,
        now: DateTime<Utc>,
    ) -> Result<ImpactResponse, InsightsError> {
        let windows = Windows::around(change.at, change.ended_at, window_hours, now);
        let mut comparisons = Vec::new();
        let mut unavailable = Vec::new();
        for metric in metrics {
            match self
                .compare_one(project_id, *metric, goal_id, windows)
                .await
            {
                Ok(comparison) => comparisons.push(comparison),
                Err(Unavailable { reason, setup_path }) => unavailable.push(UnavailableMetric {
                    metric: *metric,
                    reason,
                    setup_path,
                }),
            }
        }
        if comparisons.is_empty() && unavailable.iter().any(|u| u.reason.starts_with("failed:")) {
            // Every metric failed to load: that is an error, not an answer.
            let reasons: Vec<String> = unavailable
                .iter()
                .map(|u| format!("{}: {}", u.metric.as_str(), u.reason))
                .collect();
            return Err(InsightsError::Dependency {
                project_id,
                service: "impact",
                operation: "compare metrics".into(),
                reason: reasons.join("; "),
            });
        }
        Ok(ImpactResponse {
            project_id,
            change,
            window_hours,
            comparisons,
            unavailable,
        })
    }

    /// One metric, or why it cannot be compared.
    pub async fn compare_one(
        &self,
        project_id: i32,
        metric: ImpactMetric,
        goal_id: Option<i32>,
        windows: Windows,
    ) -> Result<ImpactComparison, Unavailable> {
        let failed = |e: InsightsError| Unavailable {
            reason: format!("failed: {e}"),
            setup_path: None,
        };
        match metric {
            ImpactMetric::Visitors => {
                let periods = self.periods(project_id, windows).await.map_err(failed)?;
                let mut baseline = Vec::with_capacity(periods.len());
                for period in &periods {
                    let count = self.visitors(project_id, *period).await.map_err(failed)?;
                    baseline.push(PeriodTotal {
                        total: count as f64,
                        sample: count,
                        noise: count as f64,
                    });
                }
                let after = self
                    .visitors(project_id, windows.after)
                    .await
                    .map_err(failed)?;
                Ok(seasonal_comparison(
                    metric,
                    None,
                    "visitors_per_hour",
                    windows,
                    &periods,
                    &baseline,
                    (after as f64, after),
                ))
            }
            ImpactMetric::Conversion => {
                let goal = self.goal(project_id, goal_id).await?;
                let b = self
                    .conversion(project_id, &goal, windows.before)
                    .await
                    .map_err(failed)?;
                let a = self
                    .conversion(project_id, &goal, windows.after)
                    .await
                    .map_err(failed)?;
                let diff =
                    stats::proportion_difference(b.converted, b.visitors, a.converted, a.visitors);
                Ok(build(
                    metric,
                    Some(goal.id),
                    None,
                    "ratio",
                    windows,
                    (b.visitors, a.visitors),
                    diff,
                    "normal_approximation",
                    None,
                ))
            }
            ImpactMetric::BounceRate => {
                let b = self
                    .bounce(project_id, windows.before)
                    .await
                    .map_err(failed)?;
                let a = self
                    .bounce(project_id, windows.after)
                    .await
                    .map_err(failed)?;
                let diff = stats::proportion_difference(
                    b.bounced_sessions,
                    b.sessions,
                    a.bounced_sessions,
                    a.sessions,
                );
                Ok(build(
                    metric,
                    None,
                    None,
                    "ratio",
                    windows,
                    (b.sessions, a.sessions),
                    diff,
                    "normal_approximation",
                    None,
                ))
            }
            ImpactMetric::ErrorRate | ImpactMetric::P95Latency => {
                let b = self
                    .requests(project_id, windows.before)
                    .await
                    .map_err(failed)?;
                let a = self
                    .requests(project_id, windows.after)
                    .await
                    .map_err(failed)?;
                if metric == ImpactMetric::ErrorRate {
                    let diff =
                        stats::proportion_difference(b.errors, b.requests, a.errors, a.requests);
                    Ok(build(
                        metric,
                        None,
                        None,
                        "ratio",
                        windows,
                        (b.requests, a.requests),
                        diff,
                        "normal_approximation",
                        None,
                    ))
                } else {
                    Ok(p95_comparison(windows, &b, &a))
                }
            }
            ImpactMetric::Revenue => {
                let periods = self.periods(project_id, windows).await.map_err(failed)?;
                let since = periods.last().map_or(windows.before.0, |p| p.0);
                let Some(currency) = self
                    .main_currency(project_id, since, windows.after.1)
                    .await
                    .map_err(failed)?
                else {
                    return Err(Unavailable {
                        reason: "No payment with an amount was recorded around this change; connect a revenue integration to measure revenue".into(),
                        setup_path: console::project_slug(&self.db, project_id)
                            .await
                            .map(|slug| console::revenue(&slug)),
                    });
                };
                let mut baseline = Vec::with_capacity(periods.len());
                for period in &periods {
                    let row = self
                        .revenue(project_id, &currency, *period)
                        .await
                        .map_err(failed)?;
                    baseline.push(PeriodTotal {
                        total: row.total.unwrap_or(0.0),
                        sample: row.payments,
                        noise: row.total_squares.unwrap_or(0.0),
                    });
                }
                let a = self
                    .revenue(project_id, &currency, windows.after)
                    .await
                    .map_err(failed)?;
                Ok(seasonal_comparison(
                    metric,
                    Some(currency),
                    "minor_units_per_hour",
                    windows,
                    &periods,
                    &baseline,
                    (a.total.unwrap_or(0.0), a.payments),
                ))
            }
        }
    }

    /// One metric in `windows.after` against `windows.before` itself, the
    /// window just before it. Visitors and revenue are otherwise judged
    /// against the same clock hours of earlier days ([`Self::compare_one`]);
    /// here they compare the two totals, with the variance chance alone
    /// gives each. The other metrics already compare the two windows.
    pub async fn compare_previous(
        &self,
        project_id: i32,
        metric: ImpactMetric,
        goal_id: Option<i32>,
        windows: Windows,
    ) -> Result<ImpactComparison, Unavailable> {
        let failed = |e: InsightsError| Unavailable {
            reason: format!("failed: {e}"),
            setup_path: None,
        };
        let hours = Windows::hours(windows.after);
        match metric {
            ImpactMetric::Visitors => {
                let b = self
                    .visitors(project_id, windows.before)
                    .await
                    .map_err(failed)?;
                let a = self
                    .visitors(project_id, windows.after)
                    .await
                    .map_err(failed)?;
                let diff = stats::total_difference(b as f64, b as f64, a as f64, a as f64)
                    .and_then(|d| d.scaled(hours));
                Ok(previous_total_comparison(
                    metric,
                    None,
                    "visitors_per_hour",
                    windows,
                    (b, a),
                    diff,
                ))
            }
            ImpactMetric::Revenue => {
                let Some(currency) = self
                    .main_currency(project_id, windows.before.0, windows.after.1)
                    .await
                    .map_err(failed)?
                else {
                    return Err(Unavailable {
                        reason: "No payment with an amount was recorded in these windows; connect a revenue integration to measure revenue".into(),
                        setup_path: console::project_slug(&self.db, project_id)
                            .await
                            .map(|slug| console::revenue(&slug)),
                    });
                };
                let b = self
                    .revenue(project_id, &currency, windows.before)
                    .await
                    .map_err(failed)?;
                let a = self
                    .revenue(project_id, &currency, windows.after)
                    .await
                    .map_err(failed)?;
                let diff = stats::total_difference(
                    b.total.unwrap_or(0.0),
                    b.total_squares.unwrap_or(0.0),
                    a.total.unwrap_or(0.0),
                    a.total_squares.unwrap_or(0.0),
                )
                .and_then(|d| d.scaled(hours));
                Ok(previous_total_comparison(
                    metric,
                    Some(currency),
                    "minor_units_per_hour",
                    windows,
                    (b.payments, a.payments),
                    diff,
                ))
            }
            _ => self.compare_one(project_id, metric, goal_id, windows).await,
        }
    }

    /// The earlier periods a count or an amount is judged against, left out
    /// before the project existed.
    async fn periods(
        &self,
        project_id: i32,
        windows: Windows,
    ) -> Result<Vec<(DateTime<Utc>, DateTime<Utc>)>, InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "SELECT created_at FROM projects WHERE id = {}",
            b.push(project_id)
        );
        let created = CreatedRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "load the project's creation time",
            ))?
            .ok_or(InsightsError::ResourceNotFound {
                project_id,
                resource: "Project",
                id: project_id.to_string(),
            })?;
        Ok(windows.baseline_periods(created.created_at))
    }

    /// Deployments that became ready, newest first, each with its impact
    /// on one metric. Every row costs one comparison (two to four bounded
    /// queries; up to eight for visitors or revenue, one per earlier
    /// period), run one after another, so a page of 100 stays a bounded
    /// amount of work.
    pub async fn list_deployment_impacts(
        &self,
        project_id: i32,
        query: &DeploymentImpactListQuery,
        now: DateTime<Utc>,
    ) -> Result<DeploymentImpactListResponse, InsightsError> {
        let window_hours = Self::window_hours(project_id, query.window_hours)?;
        let metric = query.metric.unwrap_or(ImpactMetric::ErrorRate);
        let (page, page_size) = crate::common::normalize_page(query.page, query.page_size);

        let mut b = Binds::default();
        let mut scope = format!(
            "project_id = {} AND ready_at IS NOT NULL",
            b.push(project_id)
        );
        if let Some(environment_id) = query.environment_id {
            scope.push_str(&format!(" AND environment_id = {}", b.push(environment_id)));
        }
        let count_binds = b.clone();
        let total = TotalRow::find_by_statement(statement(
            format!("SELECT COUNT(*)::bigint AS total FROM deployments WHERE {scope}"),
            count_binds,
        ))
        .one(self.db.as_ref())
        .await
        .map_err(InsightsError::db(project_id, "count deployments"))?
        .map_or(0, |r| r.total.max(0) as u64);

        let limit = b.push(page_size as i64);
        let offset = b.push(((page - 1) * page_size) as i64);
        let rows = DeploymentListRow::find_by_statement(statement(
            format!(
                "SELECT id, environment_id, ready_at, commit_sha, commit_message FROM deployments \
                 WHERE {scope} ORDER BY created_at DESC, id DESC LIMIT {limit} OFFSET {offset}"
            ),
            b,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(InsightsError::db(project_id, "list deployments"))?;
        if rows.is_empty() {
            crate::common::ensure_project(self.db.as_ref(), project_id).await?;
        }

        let mut deployments = Vec::with_capacity(rows.len());
        for row in rows {
            let windows = Windows::around(row.ready_at, None, window_hours, now);
            let (comparison, unavailable_reason) = match self
                .compare_one(project_id, metric, query.goal_id, windows)
                .await
            {
                Ok(comparison) => (Some(comparison), None),
                Err(Unavailable { reason, .. }) => (None, Some(reason)),
            };
            deployments.push(DeploymentImpactSummary {
                deployment_id: row.id,
                environment_id: row.environment_id,
                ready_at: row.ready_at,
                commit_sha: row.commit_sha,
                commit_message: row.commit_message.as_deref().map(first_line),
                comparison,
                unavailable_reason,
                api_path: format!(
                    "/projects/{project_id}/insights/deployments/{}/impact",
                    row.id
                ),
            });
        }
        Ok(DeploymentImpactListResponse {
            deployments,
            total,
            page,
            page_size,
            total_pages: total.div_ceil(page_size.max(1)),
        })
    }

    pub(crate) async fn goal(
        &self,
        project_id: i32,
        goal_id: Option<i32>,
    ) -> Result<AnalyticsGoal, Unavailable> {
        let goals = self.goals.all(project_id).await.map_err(|e| Unavailable {
            reason: format!("failed: loading goals: {e}"),
            setup_path: None,
        })?;
        let goal = match goal_id {
            Some(id) => goals.into_iter().find(|g| g.id == id),
            None => goals.into_iter().next(),
        };
        match goal {
            Some(goal) => Ok(goal),
            None => Err(Unavailable {
                reason: match goal_id {
                    Some(id) => format!("Goal {id} not found in project {project_id}"),
                    None => "The project defines no conversion goals".into(),
                },
                setup_path: console::project_slug(&self.db, project_id)
                    .await
                    .map(|slug| console::goals(&slug)),
            }),
        }
    }

    pub async fn visitors(
        &self,
        project_id: i32,
        window: (DateTime<Utc>, DateTime<Utc>),
    ) -> Result<i64, InsightsError> {
        let response = self
            .events
            .query_unique_counts(UniqueCountsSpec {
                range: TimeRange {
                    start: window.0,
                    end: window.1,
                },
                scope: AnalyticsScope::project(project_id),
                metric: "visitors".into(),
            })
            .await
            .map_err(|e| InsightsError::Dependency {
                project_id,
                service: "analytics events",
                operation: "count visitors".into(),
                reason: e.to_string(),
            })?;
        Ok(response.count)
    }

    async fn bounce(
        &self,
        project_id: i32,
        window: (DateTime<Utc>, DateTime<Utc>),
    ) -> Result<temps_analytics_events::types::SessionBounceCounts, InsightsError> {
        self.events
            .query_session_bounce(SessionBounceSpec {
                range: TimeRange {
                    start: window.0,
                    end: window.1,
                },
                scope: AnalyticsScope::project(project_id),
            })
            .await
            .map_err(|e| InsightsError::Dependency {
                project_id,
                service: "analytics events",
                operation: "count bounced sessions".into(),
                reason: e.to_string(),
            })
    }

    pub(crate) async fn conversion(
        &self,
        project_id: i32,
        goal: &AnalyticsGoal,
        window: (DateTime<Utc>, DateTime<Utc>),
    ) -> Result<ConversionRow, InsightsError> {
        let mut b = Binds::default();
        let p = b.push(project_id);
        let start = b.push(window.0);
        let end = b.push(window.1);
        let matched = goal_condition_sql(goal, b.next_index()).ok_or_else(|| {
            InsightsError::validation(
                project_id,
                format!("Goal {} cannot be matched safely", goal.id),
            )
        })?;
        b.extend(matched.values);
        let sql = format!(
            "SELECT COUNT(DISTINCT e.visitor_id) FILTER (WHERE {VISITOR_TRAFFIC})::bigint AS visitors, \
                    COUNT(DISTINCT e.visitor_id) FILTER (WHERE {CONVERSION_TRAFFIC} AND ({cond}))::bigint AS converted \
             FROM events e \
             WHERE e.project_id = {p} AND e.timestamp >= {start} AND e.timestamp < {end} \
               AND e.visitor_id IS NOT NULL",
            cond = matched.condition,
        );
        Ok(ConversionRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("count conversions on goal {}", goal.id),
            ))?
            .unwrap_or(ConversionRow {
                visitors: 0,
                converted: 0,
            }))
    }

    pub async fn requests(
        &self,
        project_id: i32,
        window: (DateTime<Utc>, DateTime<Utc>),
    ) -> Result<RequestWindow, InsightsError> {
        self.traffic
            .window(project_id, window.0, window.1)
            .await
            .map_err(|reason| InsightsError::Dependency {
                project_id,
                service: "request traffic",
                operation: "read request timeseries".into(),
                reason,
            })
    }

    async fn main_currency(
        &self,
        project_id: i32,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<String>, InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "SELECT currency FROM revenue_events \
             WHERE project_id = {} AND occurred_at >= {} AND occurred_at < {} \
               AND event_type = {} AND amount_minor > 0 AND currency IS NOT NULL \
             GROUP BY currency ORDER BY COUNT(*) DESC, currency LIMIT 1",
            b.push(project_id),
            b.push(start),
            b.push(end),
            b.push(PAYMENT_EVENT_TYPE)
        );
        Ok(CurrencyRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "find the main revenue currency",
            ))?
            .map(|r| r.currency))
    }

    async fn revenue(
        &self,
        project_id: i32,
        currency: &str,
        window: (DateTime<Utc>, DateTime<Utc>),
    ) -> Result<RevenueRow, InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "SELECT COUNT(*)::bigint AS payments, SUM(amount_minor)::float8 AS total, \
                    SUM((amount_minor::float8) * (amount_minor::float8)) AS total_squares \
             FROM revenue_events \
             WHERE project_id = {} AND currency = {} AND occurred_at >= {} AND occurred_at < {} \
               AND event_type = {} AND amount_minor > 0",
            b.push(project_id),
            b.push(currency.to_string()),
            b.push(window.0),
            b.push(window.1),
            b.push(PAYMENT_EVENT_TYPE)
        );
        Ok(RevenueRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "sum revenue"))?
            .unwrap_or(RevenueRow {
                payments: 0,
                total: None,
                total_squares: None,
            }))
    }
}

/// Requests in one window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RequestWindow {
    pub requests: i64,
    pub errors: i64,
    pub p95_ms: Option<f64>,
}

/// Why a metric could not be compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable {
    pub reason: String,
    pub setup_path: Option<String>,
}

/// Verdict for a difference with an interval, in the metric's direction.
pub fn verdict(
    metric: ImpactMetric,
    windows: Windows,
    samples: (i64, i64),
    diff: Option<&Difference>,
) -> (ImpactVerdict, String) {
    let unit = match metric {
        ImpactMetric::Visitors | ImpactMetric::Conversion => "visitors",
        ImpactMetric::BounceRate => "sessions",
        ImpactMetric::ErrorRate | ImpactMetric::P95Latency => "requests",
        ImpactMetric::Revenue => "payments",
    };
    if windows.after_minutes() < MIN_AFTER_MINUTES {
        return (
            ImpactVerdict::NotEnoughData,
            format!(
                "Only {} minutes have passed since the change; at least {MIN_AFTER_MINUTES} are needed",
                windows.after_minutes().max(0)
            ),
        );
    }
    if samples.0 < MIN_SAMPLE || samples.1 < MIN_SAMPLE {
        return (
            ImpactVerdict::NotEnoughData,
            format!(
                "{} {unit} before and {} after; at least {MIN_SAMPLE} are needed on each side",
                samples.0, samples.1
            ),
        );
    }
    let Some(diff) = diff else {
        return (
            ImpactVerdict::NotEnoughData,
            "There was nothing to measure in one of the windows".into(),
        );
    };
    if !diff.significant() {
        return (
            ImpactVerdict::NoSignificantChange,
            "The 95% interval on the change includes zero".into(),
        );
    }
    let went_up = diff.change > 0.0;
    if went_up == metric.higher_is_better() {
        (
            ImpactVerdict::Improved,
            "The 95% interval on the change is entirely on the good side".into(),
        )
    } else {
        (
            ImpactVerdict::Regressed,
            "The 95% interval on the change is entirely on the bad side".into(),
        )
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "one comparison's parts, assembled in one place"
)]
fn build(
    metric: ImpactMetric,
    goal_id: Option<i32>,
    currency: Option<String>,
    unit: &str,
    windows: Windows,
    samples: (i64, i64),
    diff: Option<Difference>,
    method: &str,
    approximation: Option<String>,
) -> ImpactComparison {
    let (verdict, verdict_reason) = verdict(metric, windows, samples, diff.as_ref());
    ImpactComparison {
        metric,
        goal_id,
        unit: unit.into(),
        currency,
        before: ImpactWindow {
            start: windows.before.0,
            end: windows.before.1,
            value: diff.map(|d| d.before),
            sample_size: samples.0,
        },
        after: ImpactWindow {
            start: windows.after.0,
            end: windows.after.1,
            value: diff.map(|d| d.after),
            sample_size: samples.1,
        },
        absolute_change: diff.map(|d| d.change),
        relative_change: diff.and_then(|d| stats::relative_change(d.before, d.after)),
        interval: diff.map(|d| ChangeInterval {
            lower: d.lower,
            upper: d.upper,
            method: method.into(),
        }),
        baseline: Vec::new(),
        verdict,
        verdict_reason,
        approximation,
    }
}

/// A count or an amount against the window just before. Only the earlier
/// window needs the minimum sample: an outage that empties this one is the
/// change to report, not a lack of data.
fn previous_total_comparison(
    metric: ImpactMetric,
    currency: Option<String>,
    unit: &str,
    windows: Windows,
    samples: (i64, i64),
    diff: Option<Difference>,
) -> ImpactComparison {
    let mut comparison = build(
        metric,
        None,
        currency,
        unit,
        windows,
        samples,
        diff,
        PREVIOUS_WINDOW_METHOD,
        None,
    );
    (comparison.verdict, comparison.verdict_reason) =
        verdict(metric, windows, (samples.0, samples.0), diff.as_ref());
    comparison
}

/// Verdict of a count or an amount against earlier periods.
pub fn seasonal_verdict(
    metric: ImpactMetric,
    windows: Windows,
    periods: usize,
    mean_sample: f64,
    diff: Option<&Difference>,
) -> (ImpactVerdict, String) {
    let unit = if metric == ImpactMetric::Revenue {
        "payments"
    } else {
        "visitors"
    };
    if windows.after_minutes() < MIN_AFTER_MINUTES {
        return (
            ImpactVerdict::NotEnoughData,
            format!(
                "Only {} minutes have passed since the change; at least {MIN_AFTER_MINUTES} are needed",
                windows.after_minutes().max(0)
            ),
        );
    }
    if periods < MIN_BASELINE_PERIODS {
        return (
            ImpactVerdict::NotEnoughData,
            format!(
                "Only {periods} earlier period(s) at the same clock hours to compare with; \
                 {MIN_BASELINE_PERIODS} are needed"
            ),
        );
    }
    if mean_sample < MIN_SAMPLE as f64 {
        return (
            ImpactVerdict::NotEnoughData,
            format!(
                "The earlier periods average {mean_sample:.1} {unit}; at least {MIN_SAMPLE} are needed"
            ),
        );
    }
    let Some(diff) = diff else {
        return (
            ImpactVerdict::NotEnoughData,
            "There was nothing to measure in the after window".into(),
        );
    };
    if !diff.significant() {
        return (
            ImpactVerdict::NoSignificantChange,
            format!(
                "Within the usual range of the same clock hours on {periods} earlier periods (95% prediction interval)"
            ),
        );
    }
    let went_up = diff.change > 0.0;
    let side = if went_up { "above" } else { "below" };
    let verdict = if went_up == metric.higher_is_better() {
        ImpactVerdict::Improved
    } else {
        ImpactVerdict::Regressed
    };
    (
        verdict,
        format!(
            "Outside the usual range, {side} the same clock hours on {periods} earlier periods (95% prediction interval)"
        ),
    )
}

/// A count or an amount over the after window against the same clock hours
/// of earlier periods, reported per hour. `before` spans the periods and
/// holds their mean; `baseline` lists each one.
pub fn seasonal_comparison(
    metric: ImpactMetric,
    currency: Option<String>,
    unit: &str,
    windows: Windows,
    periods: &[(DateTime<Utc>, DateTime<Utc>)],
    baseline: &[PeriodTotal],
    after: (f64, i64),
) -> ImpactComparison {
    let hours = Windows::hours(windows.after);
    let n = baseline.len();
    let mean_sample = if n == 0 {
        0.0
    } else {
        baseline.iter().map(|p| p.sample as f64).sum::<f64>() / n as f64
    };
    let noise = if n == 0 {
        0.0
    } else {
        baseline.iter().map(|p| p.noise).sum::<f64>() / n as f64
    };
    let totals: Vec<f64> = baseline.iter().map(|p| p.total).collect();
    let diff = stats::baseline_difference(&totals, after.0, noise).and_then(|d| d.scaled(hours));
    let (verdict, verdict_reason) =
        seasonal_verdict(metric, windows, n, mean_sample, diff.as_ref());
    let per_hour = |total: f64| (hours > 0.0).then(|| total / hours);
    let (start, end) = match (periods.last(), periods.first()) {
        (Some(oldest), Some(newest)) => (oldest.0, newest.1),
        _ => windows.before,
    };
    ImpactComparison {
        metric,
        goal_id: None,
        unit: unit.into(),
        currency,
        before: ImpactWindow {
            start,
            end,
            value: diff.map(|d| d.before),
            sample_size: mean_sample.round() as i64,
        },
        after: ImpactWindow {
            start: windows.after.0,
            end: windows.after.1,
            value: per_hour(after.0),
            sample_size: after.1,
        },
        absolute_change: diff.map(|d| d.change),
        relative_change: diff.and_then(|d| stats::relative_change(d.before, d.after)),
        interval: diff.map(|d| ChangeInterval {
            lower: d.lower,
            upper: d.upper,
            method: SEASONAL_METHOD.into(),
        }),
        baseline: periods
            .iter()
            .zip(baseline)
            .map(|(period, total)| ImpactWindow {
                start: period.0,
                end: period.1,
                value: per_hour(total.total),
                sample_size: total.sample,
            })
            .collect(),
        verdict,
        verdict_reason,
        approximation: None,
    }
}

/// p95 latency: request-weighted mean of bucket percentiles, judged by a
/// relative threshold because there is no interval.
pub fn p95_comparison(
    windows: Windows,
    before: &RequestWindow,
    after: &RequestWindow,
) -> ImpactComparison {
    let samples = (before.requests, after.requests);
    let (mut verdict_value, mut reason) = verdict(ImpactMetric::P95Latency, windows, samples, None);
    let change = before.p95_ms.zip(after.p95_ms).map(|(b, a)| a - b);
    let relative = before
        .p95_ms
        .zip(after.p95_ms)
        .and_then(|(b, a)| stats::relative_change(b, a));
    if windows.after_minutes() >= MIN_AFTER_MINUTES
        && samples.0 >= MIN_SAMPLE
        && samples.1 >= MIN_SAMPLE
    {
        (verdict_value, reason) = match relative {
            None => (
                ImpactVerdict::NotEnoughData,
                "No response times were recorded in one of the windows".into(),
            ),
            Some(r) if r >= P95_CHANGE_THRESHOLD => (
                ImpactVerdict::Regressed,
                format!(
                    "p95 rose by {:.0}%, above the {:.0}% threshold",
                    r * 100.0,
                    P95_CHANGE_THRESHOLD * 100.0
                ),
            ),
            Some(r) if r <= -P95_CHANGE_THRESHOLD => (
                ImpactVerdict::Improved,
                format!(
                    "p95 fell by {:.0}%, beyond the {:.0}% threshold",
                    -r * 100.0,
                    P95_CHANGE_THRESHOLD * 100.0
                ),
            ),
            Some(r) => (
                ImpactVerdict::NoSignificantChange,
                format!(
                    "p95 moved by {:.0}%, within the {:.0}% threshold",
                    r * 100.0,
                    P95_CHANGE_THRESHOLD * 100.0
                ),
            ),
        };
    }
    ImpactComparison {
        metric: ImpactMetric::P95Latency,
        goal_id: None,
        unit: "milliseconds".into(),
        currency: None,
        before: ImpactWindow {
            start: windows.before.0,
            end: windows.before.1,
            value: before.p95_ms,
            sample_size: before.requests,
        },
        after: ImpactWindow {
            start: windows.after.0,
            end: windows.after.1,
            value: after.p95_ms,
            sample_size: after.requests,
        },
        absolute_change: change,
        relative_change: relative,
        interval: None,
        baseline: Vec::new(),
        verdict: verdict_value,
        verdict_reason: reason,
        approximation: Some(
            "Request-weighted mean of per-bucket p95 values; there is no interval, so a move of 20% or more is called a change"
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at() -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_780_000_000, 0).unwrap()
    }

    #[test]
    fn the_after_window_is_cut_at_now_and_at_resolution() {
        let w = Windows::around(at(), None, 24, at() + Duration::hours(3));
        assert_eq!(w.before, (at() - Duration::hours(24), at()));
        assert_eq!(w.after, (at(), at() + Duration::hours(3)));
        let w = Windows::around(
            at(),
            Some(at() + Duration::hours(2)),
            24,
            at() + Duration::days(5),
        );
        assert_eq!(w.after.1, at() + Duration::hours(2));
        // A resolution before the change never makes a negative window.
        let w = Windows::around(
            at(),
            Some(at() - Duration::hours(1)),
            24,
            at() + Duration::days(5),
        );
        assert_eq!(w.after, (at(), at()));
    }

    #[test]
    fn verdicts_follow_the_metric_direction() {
        let w = Windows::around(at(), None, 24, at() + Duration::days(2));
        let up = Difference {
            before: 0.01,
            after: 0.05,
            change: 0.04,
            lower: 0.03,
            upper: 0.05,
        };
        assert_eq!(
            verdict(ImpactMetric::ErrorRate, w, (500, 500), Some(&up)).0,
            ImpactVerdict::Regressed
        );
        assert_eq!(
            verdict(ImpactMetric::Conversion, w, (500, 500), Some(&up)).0,
            ImpactVerdict::Improved
        );
        let flat = Difference { lower: -0.01, ..up };
        assert_eq!(
            verdict(ImpactMetric::ErrorRate, w, (500, 500), Some(&flat)).0,
            ImpactVerdict::NoSignificantChange
        );
    }

    #[test]
    fn thin_data_is_not_enough_and_says_what_is_missing() {
        let w = Windows::around(at(), None, 24, at() + Duration::days(2));
        let (v, reason) = verdict(ImpactMetric::Visitors, w, (12, 500), None);
        assert_eq!(v, ImpactVerdict::NotEnoughData);
        assert_eq!(
            reason,
            "12 visitors before and 500 after; at least 30 are needed on each side"
        );
        let early = Windows::around(at(), None, 24, at() + Duration::minutes(20));
        let (v, reason) = verdict(ImpactMetric::ErrorRate, early, (500, 500), None);
        assert_eq!(v, ImpactVerdict::NotEnoughData);
        assert!(reason.starts_with("Only 20 minutes"));
    }

    #[test]
    fn p95_uses_a_relative_threshold_and_says_it_is_approximate() {
        let w = Windows::around(at(), None, 24, at() + Duration::days(2));
        let before = RequestWindow {
            requests: 1_000,
            errors: 0,
            p95_ms: Some(200.0),
        };
        let slower = RequestWindow {
            p95_ms: Some(300.0),
            ..before
        };
        let c = p95_comparison(w, &before, &slower);
        assert_eq!(c.verdict, ImpactVerdict::Regressed);
        assert!(c.interval.is_none() && c.approximation.is_some());
        let same = RequestWindow {
            p95_ms: Some(210.0),
            ..before
        };
        assert_eq!(
            p95_comparison(w, &before, &same).verdict,
            ImpactVerdict::NoSignificantChange
        );
        let none = RequestWindow {
            p95_ms: None,
            ..before
        };
        assert_eq!(
            p95_comparison(w, &before, &none).verdict,
            ImpactVerdict::NotEnoughData
        );
    }

    #[test]
    fn metric_lists_are_parsed_strictly() {
        assert_eq!(ImpactService::parse_metrics(1, None).unwrap().len(), 6);
        assert_eq!(
            ImpactService::parse_metrics(1, Some("error_rate, p95_latency,error_rate")).unwrap(),
            vec![ImpactMetric::ErrorRate, ImpactMetric::P95Latency]
        );
        let error = ImpactService::parse_metrics(4, Some("speed")).unwrap_err();
        assert!(error.to_string().contains("Unknown metric 'speed'"));
        assert!(ImpactService::window_hours(1, Some(0)).is_err());
        assert!(ImpactService::window_hours(1, Some(169)).is_err());
        assert_eq!(ImpactService::window_hours(1, None).unwrap(), 24);
    }
}
