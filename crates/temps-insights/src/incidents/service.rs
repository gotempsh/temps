// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Incident impact (ADR-126 D6): visitors, conversions and revenue during an
//! alarm, an uptime incident or a window, against the same weekday and hour
//! of the four weeks before.
//!
//! Cost: one lookup for the incident and one for the project, then per
//! metric one bounded query per window (five windows of at most 7 days),
//! except revenue, which is one query over all five.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{DatabaseConnection, FromQueryResult};

use super::types::*;
use crate::common::{console, statement, Binds, PAYMENT_EVENT_TYPE};
use crate::error::InsightsError;
use crate::impact::service::Unavailable;
use crate::impact::{ChangeKind, ImpactService};

/// Earlier weeks compared.
pub const BASELINE_WEEKS: i32 = 4;
/// Earlier weeks needed for a verdict.
pub const MIN_BASELINE_WEEKS: usize = 2;
pub const MIN_WINDOW_MINUTES: i64 = 5;
pub const MAX_WINDOW_DAYS: i64 = 7;
/// Average visitors, converted visitors or payments the earlier weeks need
/// for a verdict.
pub const MIN_VISITORS: f64 = 30.0;
pub const MIN_CONVERSIONS: f64 = 5.0;
pub const MIN_PAYMENTS: f64 = 3.0;
/// Currencies reported, the largest first.
pub const MAX_CURRENCIES: usize = 3;

pub const METHOD: &str =
    "Each earlier week is the same UTC hours on the same weekday, 1 to 4 weeks \
before; weeks before the project was created are left out. A verdict needs 2 earlier weeks with \
enough traffic; below or above normal means outside the range of every earlier week.";

pub struct IncidentImpactService {
    db: Arc<DatabaseConnection>,
    impact: Arc<ImpactService>,
}

#[derive(Debug, FromQueryResult)]
struct IncidentRow {
    id: i32,
    title: String,
    started_at: DateTime<Utc>,
    resolved_at: Option<DateTime<Utc>>,
}

#[derive(Debug, FromQueryResult)]
struct ProjectRow {
    created_at: DateTime<Utc>,
}

#[derive(Debug, FromQueryResult)]
struct RevenueRow {
    idx: i32,
    currency: String,
    payments: i64,
    total: i64,
}

/// The incident window shifted back 1 to 4 weeks, leaving out weeks that
/// begin before the project existed.
pub fn baseline_windows(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    project_created_at: DateTime<Utc>,
) -> Vec<(i32, DateTime<Utc>, DateTime<Utc>)> {
    (1..=BASELINE_WEEKS)
        .map(|k| {
            let shift = Duration::weeks(i64::from(k));
            (k, start - shift, end - shift)
        })
        .filter(|(_, s, _)| *s >= project_created_at)
        .collect()
}

fn number(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.2}")
    }
}

/// Verdict on `during` against earlier weeks' `(value, sample)`.
pub fn judge(
    during: f64,
    baseline: &[(f64, f64)],
    min_sample: f64,
    noun: &str,
) -> (BaselineVerdict, String) {
    let n = baseline.len();
    if n < MIN_BASELINE_WEEKS {
        return (
            BaselineVerdict::NotEnoughData,
            format!(
                "Only {n} earlier week(s) at the same weekday and hour to compare with; \
                 {MIN_BASELINE_WEEKS} are needed"
            ),
        );
    }
    let mean_sample = baseline.iter().map(|(_, s)| s).sum::<f64>() / n as f64;
    if mean_sample < min_sample {
        return (
            BaselineVerdict::NotEnoughData,
            format!(
                "The earlier weeks average {} {noun}; at least {} are needed to judge",
                number(mean_sample),
                number(min_sample)
            ),
        );
    }
    let min = baseline
        .iter()
        .map(|(v, _)| *v)
        .fold(f64::INFINITY, f64::min);
    let max = baseline
        .iter()
        .map(|(v, _)| *v)
        .fold(f64::NEG_INFINITY, f64::max);
    let range = format!("{} to {}", number(min), number(max));
    if during < min {
        (
            BaselineVerdict::BelowNormal,
            format!(
                "{} is below all {n} earlier weeks ({range})",
                number(during)
            ),
        )
    } else if during > max {
        (
            BaselineVerdict::AboveNormal,
            format!(
                "{} is above all {n} earlier weeks ({range})",
                number(during)
            ),
        )
    } else {
        (
            BaselineVerdict::WithinNormal,
            format!(
                "{} is within the range of the {n} earlier weeks ({range})",
                number(during)
            ),
        )
    }
}

/// One earlier week's value, and the visitors, conversions or payments
/// behind it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeekValue {
    pub weeks_ago: i32,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub value: f64,
    pub sample: f64,
}

/// Revenue per window index (0 is the incident) as `(total, payments)`.
type RevenueByWindow = BTreeMap<i32, (i64, i64)>;

/// One measured metric: the window's value and each earlier week's.
pub struct Measurement {
    pub metric: IncidentMetricKind,
    pub goal_id: Option<i32>,
    pub currency: Option<String>,
    pub unit: &'static str,
    pub during: f64,
    pub weeks: Vec<WeekValue>,
    pub min_sample: f64,
    pub noun: &'static str,
}

pub fn summarize(m: Measurement) -> IncidentMetric {
    let pairs: Vec<(f64, f64)> = m.weeks.iter().map(|w| (w.value, w.sample)).collect();
    let (verdict, verdict_reason) = judge(m.during, &pairs, m.min_sample, m.noun);
    let values: Vec<f64> = pairs.iter().map(|(v, _)| *v).collect();
    let mean = (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64);
    let change = mean.map(|mean| m.during - mean);
    IncidentMetric {
        metric: m.metric,
        goal_id: m.goal_id,
        currency: m.currency,
        unit: m.unit.to_string(),
        during: m.during,
        baseline: m
            .weeks
            .iter()
            .map(|w| BaselineWeek {
                weeks_ago: w.weeks_ago,
                start: w.start,
                end: w.end,
                value: w.value,
            })
            .collect(),
        baseline_mean: mean,
        baseline_min: values.iter().copied().reduce(f64::min),
        baseline_max: values.iter().copied().reduce(f64::max),
        change,
        relative_change: mean.filter(|m| *m != 0.0).zip(change).map(|(m, c)| c / m),
        estimated_shortfall: change.filter(|c| *c < 0.0).map(|c| -c),
        verdict,
        verdict_reason,
    }
}

impl IncidentImpactService {
    pub fn new(db: Arc<DatabaseConnection>, impact: Arc<ImpactService>) -> Self {
        Self { db, impact }
    }

    /// The window an incident covers, checked for length.
    pub async fn window(
        &self,
        project_id: i32,
        query: &IncidentImpactQuery,
        now: DateTime<Utc>,
    ) -> Result<IncidentWindow, InsightsError> {
        let need_id = || {
            query.id.ok_or_else(|| {
                InsightsError::validation(
                    project_id,
                    format!("id is required for source {:?}", query.source),
                )
            })
        };
        let window = match query.source {
            IncidentSource::Window => {
                let (Some(start), Some(end)) = (query.start, query.end) else {
                    return Err(InsightsError::validation(
                        project_id,
                        "start and end are required for source=window",
                    ));
                };
                IncidentWindow {
                    source: IncidentSource::Window,
                    id: None,
                    label: format!(
                        "{} to {}",
                        start.format("%Y-%m-%dT%H:%M:%SZ"),
                        end.format("%Y-%m-%dT%H:%M:%SZ")
                    ),
                    start,
                    end: end.min(now),
                    ongoing: end > now,
                    api_path: None,
                }
            }
            IncidentSource::Alarm => {
                let id = need_id()?;
                let alarm = self
                    .impact
                    .change_event(project_id, ChangeKind::Alarm, Some(i64::from(id)), None)
                    .await?;
                IncidentWindow {
                    source: IncidentSource::Alarm,
                    id: Some(id),
                    label: alarm.label,
                    start: alarm.at,
                    end: alarm.ended_at.unwrap_or(now).min(now),
                    ongoing: alarm.ended_at.is_none(),
                    api_path: alarm.api_path,
                }
            }
            IncidentSource::UptimeIncident => {
                let id = need_id()?;
                let row = self.uptime_incident(project_id, id).await?;
                IncidentWindow {
                    source: IncidentSource::UptimeIncident,
                    id: Some(row.id),
                    label: row.title,
                    start: row.started_at,
                    end: row.resolved_at.unwrap_or(now).min(now),
                    ongoing: row.resolved_at.is_none(),
                    api_path: Some(format!("/incidents/{}", row.id)),
                }
            }
        };
        let minutes = (window.end - window.start).num_minutes();
        if minutes < MIN_WINDOW_MINUTES {
            return Err(InsightsError::validation(
                project_id,
                format!(
                    "The incident window is {minutes} minutes (from {} to {}); at least \
                     {MIN_WINDOW_MINUTES} are needed",
                    window.start, window.end
                ),
            ));
        }
        if window.end - window.start > Duration::days(MAX_WINDOW_DAYS) {
            return Err(InsightsError::validation(
                project_id,
                format!(
                    "The incident window is longer than {MAX_WINDOW_DAYS} days (from {} to {}), \
                     so it would overlap its own baseline; use source=window with a shorter \
                     start and end",
                    window.start, window.end
                ),
            ));
        }
        Ok(window)
    }

    async fn uptime_incident(
        &self,
        project_id: i32,
        incident_id: i32,
    ) -> Result<IncidentRow, InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "SELECT id, title, started_at, resolved_at FROM status_incidents \
             WHERE project_id = {} AND id = {}",
            b.push(project_id),
            b.push(incident_id)
        );
        IncidentRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("load uptime incident {incident_id}"),
            ))?
            .ok_or(InsightsError::ResourceNotFound {
                project_id,
                resource: "Uptime incident",
                id: incident_id.to_string(),
            })
    }

    async fn project_created_at(&self, project_id: i32) -> Result<DateTime<Utc>, InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "SELECT created_at FROM projects WHERE id = {} AND NOT is_deleted",
            b.push(project_id)
        );
        Ok(ProjectRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "load the project"))?
            .ok_or(InsightsError::ProjectNotFound { project_id })?
            .created_at)
    }

    pub async fn impact(
        &self,
        project_id: i32,
        query: &IncidentImpactQuery,
        now: DateTime<Utc>,
    ) -> Result<IncidentImpactResponse, InsightsError> {
        let incident = self.window(project_id, query, now).await?;
        let created_at = self.project_created_at(project_id).await?;
        let weeks = baseline_windows(incident.start, incident.end, created_at);
        let during = (incident.start, incident.end);
        let mut metrics = Vec::new();
        let mut unavailable = Vec::new();
        let failed = |metric, e: InsightsError| IncidentUnavailable {
            metric,
            reason: format!("failed: {e}"),
            setup_path: None,
        };

        match self.visitors(project_id, during, &weeks).await {
            Ok(m) => metrics.push(summarize(m)),
            Err(e) => unavailable.push(failed(IncidentMetricKind::Visitors, e)),
        }
        match self.impact.goal(project_id, query.goal_id).await {
            Ok(goal) => match self.conversions(project_id, &goal, during, &weeks).await {
                Ok(m) => metrics.push(summarize(m)),
                Err(e) => unavailable.push(failed(IncidentMetricKind::Conversions, e)),
            },
            Err(Unavailable { reason, setup_path }) => unavailable.push(IncidentUnavailable {
                metric: IncidentMetricKind::Conversions,
                reason,
                setup_path,
            }),
        }
        match self.revenue(project_id, during, &weeks).await {
            Ok(found) if found.is_empty() => unavailable.push(IncidentUnavailable {
                metric: IncidentMetricKind::Revenue,
                reason: "No payment was recorded during the incident or at the same hours of the \
                         weeks before; connect a revenue integration to measure revenue"
                    .into(),
                setup_path: console::project_slug(&self.db, project_id)
                    .await
                    .map(|slug| console::revenue(&slug)),
            }),
            Ok(found) => metrics.extend(found.into_iter().map(summarize)),
            Err(e) => unavailable.push(failed(IncidentMetricKind::Revenue, e)),
        }
        if metrics.is_empty() && unavailable.iter().any(|u| u.reason.starts_with("failed:")) {
            let reasons: Vec<String> = unavailable
                .iter()
                .map(|u| format!("{:?}: {}", u.metric, u.reason))
                .collect();
            return Err(InsightsError::Dependency {
                project_id,
                service: "incident impact",
                operation: "measure the incident window".into(),
                reason: reasons.join("; "),
            });
        }
        Ok(IncidentImpactResponse {
            project_id,
            window_minutes: (incident.end - incident.start).num_minutes(),
            incident,
            baseline_weeks: weeks.len() as i32,
            metrics,
            unavailable,
            method: METHOD.to_string(),
        })
    }

    async fn visitors(
        &self,
        project_id: i32,
        during: (DateTime<Utc>, DateTime<Utc>),
        weeks: &[(i32, DateTime<Utc>, DateTime<Utc>)],
    ) -> Result<Measurement, InsightsError> {
        let now_value = self.impact.visitors(project_id, during).await? as f64;
        let mut measured = Vec::with_capacity(weeks.len());
        for (k, s, e) in weeks {
            let v = self.impact.visitors(project_id, (*s, *e)).await? as f64;
            measured.push(WeekValue {
                weeks_ago: *k,
                start: *s,
                end: *e,
                value: v,
                sample: v,
            });
        }
        Ok(Measurement {
            metric: IncidentMetricKind::Visitors,
            goal_id: None,
            currency: None,
            unit: "visitors",
            during: now_value,
            weeks: measured,
            min_sample: MIN_VISITORS,
            noun: "visitors",
        })
    }

    async fn conversions(
        &self,
        project_id: i32,
        goal: &temps_analytics_funnels::goals::AnalyticsGoal,
        during: (DateTime<Utc>, DateTime<Utc>),
        weeks: &[(i32, DateTime<Utc>, DateTime<Utc>)],
    ) -> Result<Measurement, InsightsError> {
        let now_value = self
            .impact
            .conversion(project_id, goal, during)
            .await?
            .converted as f64;
        let mut measured = Vec::with_capacity(weeks.len());
        for (k, s, e) in weeks {
            let v = self
                .impact
                .conversion(project_id, goal, (*s, *e))
                .await?
                .converted as f64;
            measured.push(WeekValue {
                weeks_ago: *k,
                start: *s,
                end: *e,
                value: v,
                sample: v,
            });
        }
        Ok(Measurement {
            metric: IncidentMetricKind::Conversions,
            goal_id: Some(goal.id),
            currency: None,
            unit: "converted_visitors",
            during: now_value,
            weeks: measured,
            min_sample: MIN_CONVERSIONS,
            noun: "converted visitors",
        })
    }

    /// Revenue per currency in every window, in one query. Empty when no
    /// window has a payment.
    async fn revenue(
        &self,
        project_id: i32,
        during: (DateTime<Utc>, DateTime<Utc>),
        weeks: &[(i32, DateTime<Utc>, DateTime<Utc>)],
    ) -> Result<Vec<Measurement>, InsightsError> {
        let mut b = Binds::default();
        let p = b.push(project_id);
        let mut values = vec![format!(
            "({}::timestamptz, {}::timestamptz, 0)",
            b.push(during.0),
            b.push(during.1)
        )];
        for (k, s, e) in weeks {
            values.push(format!(
                "({}::timestamptz, {}::timestamptz, {k})",
                b.push(*s),
                b.push(*e)
            ));
        }
        let sql = format!(
            "SELECT w.idx::int AS idx, UPPER(r.currency) AS currency, COUNT(*)::bigint AS payments, \
                    SUM(r.amount_minor)::bigint AS total \
             FROM (VALUES {values}) AS w(start_at, end_at, idx) \
             JOIN revenue_events r ON r.project_id = {p} \
                  AND r.occurred_at >= w.start_at AND r.occurred_at < w.end_at \
             WHERE r.event_type = {payment} AND r.amount_minor > 0 AND r.currency IS NOT NULL \
             GROUP BY w.idx, UPPER(r.currency)",
            values = values.join(", "),
            payment = b.push(PAYMENT_EVENT_TYPE),
        );
        let rows = RevenueRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "sum revenue around the incident",
            ))?;
        // currency -> idx -> (total, payments)
        let mut by_currency: BTreeMap<String, RevenueByWindow> = BTreeMap::new();
        for row in rows {
            by_currency
                .entry(row.currency)
                .or_default()
                .insert(row.idx, (row.total, row.payments));
        }
        let mut ranked: Vec<(String, RevenueByWindow)> = by_currency.into_iter().collect();
        ranked.sort_by(|a, b| {
            let sum = |m: &RevenueByWindow| m.values().map(|(t, _)| *t).sum::<i64>();
            sum(&b.1).cmp(&sum(&a.1)).then_with(|| a.0.cmp(&b.0))
        });
        Ok(ranked
            .into_iter()
            .take(MAX_CURRENCIES)
            .map(|(currency, windows)| {
                let at = |idx: i32| windows.get(&idx).copied().unwrap_or((0, 0));
                Measurement {
                    metric: IncidentMetricKind::Revenue,
                    goal_id: None,
                    unit: "minor_units",
                    during: at(0).0 as f64,
                    weeks: weeks
                        .iter()
                        .map(|(k, s, e)| {
                            let (total, payments) = at(*k);
                            WeekValue {
                                weeks_ago: *k,
                                start: *s,
                                end: *e,
                                value: total as f64,
                                sample: payments as f64,
                            }
                        })
                        .collect(),
                    min_sample: MIN_PAYMENTS,
                    noun: "payments",
                    currency: Some(currency),
                }
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, day, hour, 0, 0).unwrap()
    }

    #[test]
    fn earlier_weeks_keep_weekday_and_hour_and_skip_before_the_project() {
        let weeks = baseline_windows(at(30, 14), at(30, 16), at(1, 0));
        assert_eq!(weeks.len(), 4);
        assert_eq!(weeks[0], (1, at(23, 14), at(23, 16)));
        assert_eq!(weeks[3], (4, at(2, 14), at(2, 16)));
        // Created on the 10th: weeks 3 and 4 (the 9th and 2nd) are left out.
        let weeks = baseline_windows(at(30, 14), at(30, 16), at(10, 0));
        assert_eq!(weeks.iter().map(|w| w.0).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn a_value_outside_every_earlier_week_is_abnormal() {
        let weeks = [(100.0, 100.0), (120.0, 120.0), (110.0, 110.0)];
        let (verdict, reason) = judge(40.0, &weeks, 30.0, "visitors");
        assert_eq!(verdict, BaselineVerdict::BelowNormal);
        assert_eq!(reason, "40 is below all 3 earlier weeks (100 to 120)");
        assert_eq!(
            judge(105.0, &weeks, 30.0, "visitors").0,
            BaselineVerdict::WithinNormal
        );
        assert_eq!(
            judge(121.0, &weeks, 30.0, "visitors").0,
            BaselineVerdict::AboveNormal
        );
    }

    #[test]
    fn too_few_weeks_or_too_little_traffic_is_not_judged() {
        let (verdict, reason) = judge(0.0, &[(10.0, 10.0)], 30.0, "visitors");
        assert_eq!(verdict, BaselineVerdict::NotEnoughData);
        assert!(reason.contains("Only 1 earlier week"), "{reason}");
        let (verdict, reason) = judge(0.0, &[(4.0, 4.0), (6.0, 6.0)], 30.0, "visitors");
        assert_eq!(verdict, BaselineVerdict::NotEnoughData);
        assert!(reason.contains("average 5 visitors"), "{reason}");
    }

    #[test]
    fn a_shortfall_is_reported_only_below_the_mean() {
        let week = |k: i32, v: f64| WeekValue {
            weeks_ago: k,
            start: at(23, 14),
            end: at(23, 16),
            value: v,
            sample: v,
        };
        let metric = summarize(Measurement {
            metric: IncidentMetricKind::Visitors,
            goal_id: None,
            currency: None,
            unit: "visitors",
            during: 60.0,
            weeks: vec![week(1, 100.0), week(2, 80.0)],
            min_sample: MIN_VISITORS,
            noun: "visitors",
        });
        assert_eq!(metric.baseline_mean, Some(90.0));
        assert_eq!(metric.estimated_shortfall, Some(30.0));
        assert_eq!(metric.relative_change, Some(-1.0 / 3.0));
        assert_eq!(metric.verdict, BaselineVerdict::BelowNormal);
        let metric = summarize(Measurement {
            during: 95.0,
            weeks: vec![week(1, 100.0), week(2, 80.0)],
            ..Measurement {
                metric: IncidentMetricKind::Visitors,
                goal_id: None,
                currency: None,
                unit: "visitors",
                during: 0.0,
                weeks: vec![],
                min_sample: MIN_VISITORS,
                noun: "visitors",
            }
        });
        assert_eq!(metric.estimated_shortfall, None);
        assert_eq!(metric.verdict, BaselineVerdict::WithinNormal);
    }
}
