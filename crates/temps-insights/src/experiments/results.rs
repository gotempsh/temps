// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Experiment results and safety checks (ADR-126 D7).
//!
//! Everything is read from the experiment's exposures: a visitor counts for
//! the variant they saw first, and only what they did after that exposure
//! counts (conversions, errors, requests). Cost: one statement for
//! exposures, one for every goal together, one for a funnel, and one each
//! for the error-rate and latency checks, each bounded by the experiment's
//! exposures and its window of at most 90 days.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::{EntityTrait, FromQueryResult};
use temps_analytics_funnels::goals::{AnalyticsGoal, CONVERSION_TRAFFIC};
use temps_analytics_funnels::services::FunnelFilter;
use temps_entities::{experiment_safety_settings, experiments};

use super::service::ExperimentService;
use super::stats::newcombe_difference;
use super::stats::{probability_best, wilson};
use super::types::*;
use crate::common::{statement, Binds};
use crate::error::InsightsError;
use crate::funnels::UnavailableSection;
use crate::persons::service::goal_lateral;

/// "Enough data" for a metric: per variant.
pub const MIN_EXPOSED: i64 = 100;
pub const MIN_CONVERSIONS: i64 = 10;
/// A leader is named once it is this likely best.
pub const LEADER_PROBABILITY: f64 = 0.95;
/// Requests each side needs before a latency comparison is made: enough
/// for the 95th percentile's interval to be a few ranks wide.
pub const MIN_REQUESTS: i64 = 500;
/// Visitors with an error a treatment needs before its error rate can
/// breach: a handful of errors never stops an experiment.
pub const MIN_ERRORS: i64 = 5;
/// The lowest `min_exposed_per_variant` a project may set.
pub const MIN_EXPOSED_FLOOR: i32 = 100;

#[derive(Debug, FromQueryResult)]
struct VariantCount {
    variant: String,
    count: i64,
}

#[derive(Debug, FromQueryResult)]
struct GoalCount {
    variant: String,
    goal_id: i32,
    count: i64,
}

#[derive(Debug, FromQueryResult)]
struct LatencyRow {
    variant: String,
    requests: i64,
    p95: Option<f64>,
    p95_lower: Option<f64>,
    p95_upper: Option<f64>,
}

/// One variant's request latency after exposure.
#[derive(Debug, Clone, PartialEq)]
pub struct LatencySide {
    pub variant: String,
    pub exposed: i64,
    pub requests: i64,
    pub p95: Option<f64>,
    /// 95% order-statistic interval of the p95.
    pub p95_lower: Option<f64>,
    pub p95_upper: Option<f64>,
}

/// The thresholds a check uses; the defaults when the project saved none.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    pub auto_stop: bool,
    pub max_error_rate_increase: f64,
    pub max_p95_latency_increase: f64,
    pub min_exposed_per_variant: i64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            auto_stop: false,
            max_error_rate_increase: 0.02,
            max_p95_latency_increase: 0.25,
            min_exposed_per_variant: 100,
        }
    }
}

impl From<&experiment_safety_settings::Model> for Thresholds {
    fn from(row: &experiment_safety_settings::Model) -> Self {
        Self {
            auto_stop: row.auto_stop,
            max_error_rate_increase: row.max_error_rate_increase,
            max_p95_latency_increase: row.max_p95_latency_increase,
            min_exposed_per_variant: row.min_exposed_per_variant as i64,
        }
    }
}

/// One metric's variants from `(converted, exposed)` per variant, in the
/// experiment's variant order.
pub fn metric_result(
    kind: &str,
    goal_id: Option<i32>,
    funnel_id: Option<i32>,
    name: String,
    primary: bool,
    control: &str,
    counts: &[(String, i64, i64)],
) -> MetricResult {
    let probabilities =
        probability_best(&counts.iter().map(|(_, c, n)| (*c, *n)).collect::<Vec<_>>());
    let rate = |c: i64, n: i64| (n > 0).then(|| c as f64 / n as f64);
    let control_rate = counts
        .iter()
        .find(|(v, _, _)| v == control)
        .and_then(|(_, c, n)| rate(*c, *n));
    let variants: Vec<VariantResult> = counts
        .iter()
        .zip(probabilities)
        .map(|((variant, converted, exposed), probability_best)| {
            let conversion_rate = rate(*converted, *exposed);
            let interval = wilson(*converted, *exposed);
            VariantResult {
                variant: variant.clone(),
                is_control: variant == control,
                exposed: *exposed,
                converted: *converted,
                conversion_rate,
                rate_lower: interval.map(|i| i.0),
                rate_upper: interval.map(|i| i.1),
                lift_vs_control: match (conversion_rate, control_rate) {
                    (Some(r), Some(c)) if c > 0.0 && variant != control => Some((r - c) / c),
                    _ => None,
                },
                probability_best,
            }
        })
        .collect();
    let enough_data = !variants.is_empty()
        && variants
            .iter()
            .all(|v| v.exposed >= MIN_EXPOSED && v.converted >= MIN_CONVERSIONS);
    let leader = enough_data
        .then(|| {
            variants
                .iter()
                .filter(|v| v.probability_best >= LEADER_PROBABILITY)
                .map(|v| v.variant.clone())
                .next()
        })
        .flatten();
    MetricResult {
        kind: kind.to_string(),
        goal_id,
        funnel_id,
        name,
        primary,
        variants,
        enough_data,
        leader,
    }
}

/// Error-rate checks of every treatment against control, from
/// `(visitors with an error, exposed)` per variant.
pub fn error_rate_checks(
    control: &str,
    counts: &[(String, i64, i64)],
    thresholds: &Thresholds,
) -> Vec<SafetyCheck> {
    let Some((_, control_errors, control_exposed)) = counts.iter().find(|(v, _, _)| v == control)
    else {
        return Vec::new();
    };
    let rate = |e: i64, n: i64| (n > 0).then(|| e as f64 / n as f64);
    counts
        .iter()
        .filter(|(v, _, _)| v != control)
        .map(|(variant, errors, exposed)| {
            let enough_data = *exposed >= thresholds.min_exposed_per_variant
                && *control_exposed >= thresholds.min_exposed_per_variant;
            let difference =
                newcombe_difference(*control_errors, *control_exposed, *errors, *exposed);
            // The rise must pass the threshold, be significant on an
            // interval that holds at small counts, and rest on a few errors.
            let breached = enough_data
                && *errors >= MIN_ERRORS
                && difference.is_some_and(|d| {
                    d.change > thresholds.max_error_rate_increase && d.lower > 0.0
                });
            let (control_value, variant_value) =
                (rate(*control_errors, *control_exposed), rate(*errors, *exposed));
            SafetyCheck {
                check: "error_rate".into(),
                variant: variant.clone(),
                control_value,
                variant_value,
                threshold: thresholds.max_error_rate_increase,
                enough_data,
                breached,
                detail: match (control_value, variant_value) {
                    (Some(c), Some(v)) => format!(
                        "{:.1}% of '{variant}' visitors hit an error after exposure, against {:.1}% on '{control}'",
                        v * 100.0,
                        c * 100.0
                    ),
                    _ => format!("No exposures yet on '{variant}' or '{control}'"),
                },
            }
        })
        .collect()
}

/// p95 latency checks of every treatment against control. A breach needs
/// enough requests on both sides and the treatment's p95 interval to lie
/// wholly above the control's interval raised by the threshold, so two
/// samples of the same latency never breach by chance.
pub fn latency_checks(
    control: &str,
    rows: &[LatencySide],
    thresholds: &Thresholds,
) -> Vec<SafetyCheck> {
    let Some(base) = rows.iter().find(|r| r.variant == control) else {
        return Vec::new();
    };
    rows.iter()
        .filter(|r| r.variant != control)
        .map(|row| {
            let variant = &row.variant;
            let enough_data = row.exposed >= thresholds.min_exposed_per_variant
                && base.exposed >= thresholds.min_exposed_per_variant
                && row.requests >= MIN_REQUESTS
                && base.requests >= MIN_REQUESTS;
            let clearly_slower = match (row.p95_lower, base.p95_upper) {
                (Some(lower), Some(upper)) if upper > 0.0 => {
                    lower > upper * (1.0 + thresholds.max_p95_latency_increase)
                }
                _ => false,
            };
            SafetyCheck {
                check: "p95_latency".into(),
                variant: variant.clone(),
                control_value: base.p95,
                variant_value: row.p95,
                threshold: thresholds.max_p95_latency_increase,
                enough_data,
                breached: enough_data && clearly_slower,
                detail: match (row.p95, base.p95) {
                    (Some(v), Some(c)) => format!(
                        "p95 latency of '{variant}' visitors' requests is {v:.0} ms ({:.0}-{:.0}), against {c:.0} ms ({:.0}-{:.0}) on '{control}'",
                        row.p95_lower.unwrap_or(v),
                        row.p95_upper.unwrap_or(v),
                        base.p95_lower.unwrap_or(c),
                        base.p95_upper.unwrap_or(c),
                    ),
                    _ => format!("No requests yet from '{variant}' or '{control}' visitors"),
                },
            }
        })
        .collect()
}

/// Plain sentences, the most important first.
pub fn findings(response: &ExperimentResultsResponse) -> Vec<String> {
    let mut out = Vec::new();
    for check in response.safety.iter().filter(|c| c.breached) {
        out.push(format!(
            "Safety breach on '{}' ({}): {}",
            check.variant, check.check, check.detail
        ));
    }
    if response.status == ExperimentStatus::Draft {
        out.push("The experiment has not started; nothing is recorded yet".into());
        return out;
    }
    if response.exposed_total == 0 {
        out.push(
            "No exposure is recorded yet: the browser SDK records one when a visitor reads the flag"
                .into(),
        );
    }
    if let Some(primary) = response.metrics.iter().find(|m| m.primary) {
        match &primary.leader {
            Some(leader) => {
                let best = primary.variants.iter().find(|v| &v.variant == leader);
                out.push(format!(
                    "'{leader}' leads on {} with a {:.1}% chance of being best",
                    primary.name,
                    best.map(|v| v.probability_best * 100.0).unwrap_or_default()
                ));
            }
            None if primary.enough_data => out.push(format!(
                "No variant is clearly best on {} yet",
                primary.name
            )),
            None => out.push(format!(
                "Not enough data on {} yet: each variant needs {MIN_EXPOSED} exposed visitors and {MIN_CONVERSIONS} conversions",
                primary.name
            )),
        }
    }
    if response.exposures_dropped > 0 {
        out.push(format!(
            "{} exposures of this experiment were lost on this server (recording queue full, a failed write, or an exposure without a visitor); counts are low",
            response.exposures_dropped
        ));
    }
    out
}

impl ExperimentService {
    pub async fn thresholds(&self, project_id: i32) -> Result<Thresholds, InsightsError> {
        Ok(experiment_safety_settings::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "load experiment safety settings",
            ))?
            .as_ref()
            .map(Thresholds::from)
            .unwrap_or_default())
    }

    /// Exposed visitors per variant, every variant listed: those exposed
    /// before the end of the window the results read, the same cut the
    /// conversions take.
    pub async fn exposed_by_variant(
        &self,
        project_id: i32,
        model: &experiments::Model,
        now: DateTime<Utc>,
    ) -> Result<HashMap<String, i64>, InsightsError> {
        let (_, end) = Self::window(model, now);
        let mut b = Binds::default();
        let sql = format!(
            "SELECT variant, COUNT(*) AS count FROM experiment_exposures \
             WHERE experiment_id = {} AND exposed_at < {} GROUP BY variant",
            b.push(model.id),
            b.push(end)
        );
        let rows = VariantCount::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("count exposures of experiment {}", model.id),
            ))?;
        let mut counts: HashMap<String, i64> =
            model.variants.iter().map(|v| (v.clone(), 0)).collect();
        for row in rows {
            counts.insert(row.variant, row.count);
        }
        Ok(counts)
    }

    /// The window results read: from the start to the earliest of the
    /// planned end, the stop and now. A completion the safety checker
    /// records minutes after the planned end does not extend it, so
    /// conversions and errors stop counting where exposures did.
    fn window(
        model: &experiments::Model,
        now: DateTime<Utc>,
    ) -> (Option<DateTime<Utc>>, DateTime<Utc>) {
        let end = [model.ends_at, model.stopped_at]
            .into_iter()
            .flatten()
            .fold(now, DateTime::min);
        (model.started_at, end)
    }

    async fn goal_counts(
        &self,
        project_id: i32,
        model: &experiments::Model,
        goals: &[AnalyticsGoal],
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<HashMap<(String, i32), i64>, InsightsError> {
        let Some((sql, b)) = goal_counts_sql(project_id, model.id, goals, start, end) else {
            return Ok(HashMap::new());
        };
        let rows = GoalCount::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("count goal conversions of experiment {}", model.id),
            ))?;
        Ok(rows
            .into_iter()
            .map(|r| ((r.variant, r.goal_id), r.count))
            .collect())
    }

    /// Visitors who completed the funnel in a session that began after
    /// their exposure.
    async fn funnel_counts(
        &self,
        project_id: i32,
        model: &experiments::Model,
        funnel_id: i32,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<(String, HashMap<String, i64>)>, InsightsError> {
        let Some(funnel) = self
            .funnels
            .funnel_sessions_sql(
                project_id,
                funnel_id,
                &FunnelFilter {
                    project_id: Some(project_id),
                    environment_id: None,
                    country_code: None,
                    start_date: Some(start),
                    end_date: Some(end),
                },
            )
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("load funnel {funnel_id}"),
            ))?
        else {
            return Ok(None);
        };
        if funnel.with.is_empty() {
            return Ok(Some((funnel.funnel_name, HashMap::new())));
        }
        let mut b = Binds {
            values: funnel.values.clone(),
        };
        let last = format!("step{}_time", funnel.step_names.len());
        let id = b.push(model.id);
        let lo = b.push(start);
        let hi = b.push(end);
        let sql = format!(
            "{with}, \
             completed AS (SELECT session_id, step1_time FROM funnel_sessions WHERE {last} IS NOT NULL), \
             visitors AS ( \
               SELECT DISTINCT c.session_id, c.step1_time, e.visitor_id \
               FROM completed c JOIN events e ON e.project_id = $1 AND e.session_id = c.session_id \
                 AND e.timestamp >= {lo} AND e.timestamp < {hi} \
             ) \
             SELECT x.variant, COUNT(DISTINCT x.visitor_id) AS count \
             FROM experiment_exposures x \
             JOIN visitors s ON s.visitor_id = x.visitor_id AND s.step1_time >= x.exposed_at \
             WHERE x.experiment_id = {id} \
             GROUP BY x.variant",
            with = funnel.with,
        );
        let rows = VariantCount::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("count funnel completions of experiment {}", model.id),
            ))?;
        Ok(Some((
            funnel.funnel_name,
            rows.into_iter().map(|r| (r.variant, r.count)).collect(),
        )))
    }

    /// Visitors per variant with an error after their exposure.
    async fn error_counts(
        &self,
        project_id: i32,
        model: &experiments::Model,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<HashMap<String, i64>, InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "SELECT x.variant, COUNT(DISTINCT x.visitor_id) AS count \
             FROM experiment_exposures x \
             JOIN error_events ee ON ee.project_id = {p} AND ee.visitor_id = x.visitor_id \
                  AND ee.timestamp >= x.exposed_at AND ee.timestamp >= {lo} AND ee.timestamp < {hi} \
             WHERE x.experiment_id = {id} GROUP BY x.variant",
            p = b.push(project_id),
            lo = b.push(start),
            hi = b.push(end),
            id = b.push(model.id),
        );
        Ok(VariantCount::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("count errors of experiment {}", model.id),
            ))?
            .into_iter()
            .map(|r| (r.variant, r.count))
            .collect())
    }

    async fn latency(
        &self,
        project_id: i32,
        model: &experiments::Model,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<HashMap<String, LatencyRow>, InsightsError> {
        let mut b = Binds::default();
        // The interval's ranks are those of `stats::p95_interval_ranks`.
        let sql = format!(
            "WITH lat AS ( \
                 SELECT x.variant, pl.response_time_ms::float8 AS ms \
                 FROM experiment_exposures x \
                 JOIN proxy_logs pl ON pl.project_id = {p} AND pl.visitor_id = x.visitor_id \
                      AND pl.timestamp >= x.exposed_at AND pl.timestamp >= {lo} \
                      AND pl.timestamp < {hi} AND pl.response_time_ms IS NOT NULL \
                 WHERE x.experiment_id = {id} \
             ), ranked AS ( \
                 SELECT variant, ms, \
                        row_number() OVER (PARTITION BY variant ORDER BY ms) AS r, \
                        count(*) OVER (PARTITION BY variant) AS n \
                 FROM lat \
             ) \
             SELECT variant, MAX(n)::bigint AS requests, \
                    percentile_cont(0.95) WITHIN GROUP (ORDER BY ms)::float8 AS p95, \
                    MIN(ms) FILTER (WHERE r >= GREATEST(1, floor(n * 0.95 - {z} * sqrt(n * 0.0475))))::float8 \
                        AS p95_lower, \
                    MIN(ms) FILTER (WHERE r >= LEAST(n, GREATEST(1, ceil(n * 0.95 + {z} * sqrt(n * 0.0475)))))::float8 \
                        AS p95_upper \
             FROM ranked GROUP BY variant",
            z = crate::impact::stats::Z95,
            p = b.push(project_id),
            lo = b.push(start),
            hi = b.push(end),
            id = b.push(model.id),
        );
        Ok(LatencyRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("read request latency of experiment {}", model.id),
            ))?
            .into_iter()
            .map(|r| (r.variant.clone(), r))
            .collect())
    }

    /// Safety checks of a started experiment, plus what could not be checked.
    pub async fn safety(
        &self,
        project_id: i32,
        model: &experiments::Model,
        exposed: &HashMap<String, i64>,
        thresholds: &Thresholds,
        now: DateTime<Utc>,
    ) -> Result<(Vec<SafetyCheck>, Vec<UnavailableSection>), InsightsError> {
        let (Some(start), end) = Self::window(model, now) else {
            return Ok((Vec::new(), Vec::new()));
        };
        let errors = self.error_counts(project_id, model, start, end).await?;
        let error_rows: Vec<(String, i64, i64)> = model
            .variants
            .iter()
            .map(|v| {
                (
                    v.clone(),
                    errors.get(v).copied().unwrap_or(0),
                    exposed.get(v).copied().unwrap_or(0),
                )
            })
            .collect();
        let mut checks = error_rate_checks(&model.control_variant, &error_rows, thresholds);
        let mut unavailable = Vec::new();
        if self.storage.request_logs_in_clickhouse {
            unavailable.push(UnavailableSection {
                section: "p95_latency".into(),
                reason: "Request logs are stored in ClickHouse on this installation; latency per \
                         exposed visitor is only computed from PostgreSQL request logs"
                    .into(),
            });
        } else {
            let latency = self.latency(project_id, model, start, end).await?;
            let rows: Vec<LatencySide> = model
                .variants
                .iter()
                .map(|v| {
                    let row = latency.get(v);
                    LatencySide {
                        variant: v.clone(),
                        exposed: exposed.get(v).copied().unwrap_or(0),
                        requests: row.map_or(0, |r| r.requests),
                        p95: row.and_then(|r| r.p95),
                        p95_lower: row.and_then(|r| r.p95_lower),
                        p95_upper: row.and_then(|r| r.p95_upper),
                    }
                })
                .collect();
            checks.extend(latency_checks(&model.control_variant, &rows, thresholds));
        }
        unavailable.push(UnavailableSection {
            section: "ai_cost".into(),
            reason: format!(
                "AI gateway cost is not compared per variant yet. Cost per person (requests \
                 tagged 'user:<user id>') is under Insights, AI cost (API: \
                 /projects/{}/insights/ai-cost/customers)",
                model.project_id
            ),
        });
        Ok((checks, unavailable))
    }

    pub async fn results(
        &self,
        project_id: i32,
        experiment_id: i32,
        now: DateTime<Utc>,
    ) -> Result<ExperimentResultsResponse, InsightsError> {
        let (model, _) = self.load(project_id, experiment_id).await?;
        let status = ExperimentStatus::parse(&model.status).unwrap_or(ExperimentStatus::Stopped);
        let (start, end) = Self::window(&model, now);
        let mut response = ExperimentResultsResponse {
            experiment_id,
            status,
            window_start: start,
            window_end: end,
            exposed_total: 0,
            exposures_dropped: self.recorder.dropped_for(experiment_id),
            metrics: Vec::new(),
            safety: Vec::new(),
            unavailable: Vec::new(),
            findings: Vec::new(),
        };
        let Some(start) = start else {
            response.findings = findings(&response);
            return Ok(response);
        };
        let exposed = self.exposed_by_variant(project_id, &model, now).await?;
        response.exposed_total = exposed.values().sum();

        let all_goals =
            self.goals
                .all(project_id)
                .await
                .map_err(|e| InsightsError::Dependency {
                    project_id,
                    service: "analytics goals",
                    operation: "list goals".into(),
                    reason: e.to_string(),
                })?;
        let wanted: Vec<AnalyticsGoal> = model
            .primary_goal_id
            .iter()
            .chain(model.secondary_goal_ids.iter())
            .filter_map(|id| all_goals.iter().find(|g| g.id == *id).cloned())
            .collect();
        let goal_counts = self
            .goal_counts(project_id, &model, &wanted, start, end)
            .await?;
        let counts_for = |lookup: &dyn Fn(&str) -> i64| -> Vec<(String, i64, i64)> {
            model
                .variants
                .iter()
                .map(|v| (v.clone(), lookup(v), exposed.get(v).copied().unwrap_or(0)))
                .collect()
        };
        if let Some(funnel_id) = model.primary_funnel_id {
            match self
                .funnel_counts(project_id, &model, funnel_id, start, end)
                .await?
            {
                Some((name, counts)) => response.metrics.push(metric_result(
                    "funnel",
                    None,
                    Some(funnel_id),
                    name,
                    true,
                    &model.control_variant,
                    &counts_for(&|v| counts.get(v).copied().unwrap_or(0)),
                )),
                None => response.unavailable.push(UnavailableSection {
                    section: "primary_metric".into(),
                    reason: format!("funnel {funnel_id} no longer exists in the project"),
                }),
            }
        }
        for goal in &wanted {
            response.metrics.push(metric_result(
                "goal",
                Some(goal.id),
                None,
                goal.name.clone(),
                model.primary_goal_id == Some(goal.id),
                &model.control_variant,
                &counts_for(&|v| {
                    goal_counts
                        .get(&(v.to_string(), goal.id))
                        .copied()
                        .unwrap_or(0)
                }),
            ));
        }
        if model.primary_goal_id.is_none() && model.primary_funnel_id.is_none() {
            response.unavailable.push(UnavailableSection {
                section: "primary_metric".into(),
                reason: "the experiment's primary goal or funnel was deleted".into(),
            });
        }
        response.metrics.sort_by_key(|m| !m.primary);

        let thresholds = self.thresholds(project_id).await?;
        let (safety, unavailable) = self
            .safety(project_id, &model, &exposed, &thresholds, now)
            .await?;
        response.safety = safety;
        response.unavailable.extend(unavailable);
        response.findings = findings(&response);
        Ok(response)
    }
}

/// Distinct exposed visitors per variant who converted on each goal after
/// their exposure. `e.timestamp >= start` is implied by `>= x.exposed_at`
/// but is a constant, so TimescaleDB excludes the chunks before the
/// experiment instead of scanning them. `None` when no goal can match.
fn goal_counts_sql(
    project_id: i32,
    experiment_id: i32,
    goals: &[AnalyticsGoal],
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Option<(String, Binds)> {
    let mut b = Binds::default();
    let p = b.push(project_id);
    let id = b.push(experiment_id);
    let start = b.push(start);
    let end = b.push(end);
    let lateral = goal_lateral(goals, &mut b)?;
    let sql = format!(
        "SELECT x.variant, m.goal_id, COUNT(DISTINCT x.visitor_id) AS count \
         FROM experiment_exposures x \
         JOIN events e ON e.visitor_id = x.visitor_id AND e.project_id = {p} \
              AND e.timestamp >= {start} AND e.timestamp >= x.exposed_at \
              AND e.timestamp < {end} AND {CONVERSION_TRAFFIC} \
         CROSS JOIN LATERAL ({lateral}) m \
         WHERE x.experiment_id = {id} \
         GROUP BY x.variant, m.goal_id"
    );
    Some((sql, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_counts_bound_events_by_the_experiment_start_for_chunk_exclusion() {
        let goal = AnalyticsGoal {
            id: 11,
            project_id: 1,
            name: "Signup".into(),
            kind: temps_analytics_funnels::goals::AnalyticsGoalKind::Event,
            event_name: Some("signup".into()),
            event_filter: vec![],
            page_path: None,
            revenue_property: None,
            revenue_currency: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let (sql, _) = goal_counts_sql(1, 9, &[goal], Utc::now(), Utc::now()).unwrap();
        // $3 is the experiment's start: a constant bound, not only the
        // per-row `x.exposed_at`.
        assert!(
            sql.contains("e.timestamp >= $3 AND e.timestamp >= x.exposed_at"),
            "{sql}"
        );
        assert!(goal_counts_sql(1, 9, &[], Utc::now(), Utc::now()).is_none());
    }

    fn rows(control: (i64, i64), test: (i64, i64)) -> Vec<(String, i64, i64)> {
        vec![
            ("control".into(), control.0, control.1),
            ("test".into(), test.0, test.1),
        ]
    }

    #[test]
    fn a_leader_needs_enough_data_and_a_95_percent_chance() {
        let small = metric_result(
            "goal",
            Some(1),
            None,
            "Signup".into(),
            true,
            "control",
            &rows((5, 50), (20, 50)),
        );
        assert!(!small.enough_data && small.leader.is_none());
        let clear = metric_result(
            "goal",
            Some(1),
            None,
            "Signup".into(),
            true,
            "control",
            &rows((100, 1000), (150, 1000)),
        );
        assert_eq!(clear.leader.as_deref(), Some("test"));
        let test = &clear.variants[1];
        assert!((test.lift_vs_control.unwrap() - 0.5).abs() < 1e-9);
        assert!(clear.variants[0].lift_vs_control.is_none());
        let close = metric_result(
            "goal",
            Some(1),
            None,
            "Signup".into(),
            true,
            "control",
            &rows((100, 1000), (101, 1000)),
        );
        assert!(close.enough_data && close.leader.is_none());
    }

    #[test]
    fn an_error_breach_needs_the_threshold_significance_and_data() {
        let t = Thresholds::default();
        let breach = error_rate_checks("control", &rows((10, 1000), (80, 1000)), &t);
        assert!(breach[0].breached, "{breach:?}");
        assert!(breach[0].detail.contains("8.0%"));
        let small_rise = error_rate_checks("control", &rows((10, 1000), (25, 1000)), &t);
        assert!(!small_rise[0].breached);
        let thin = error_rate_checks("control", &rows((0, 50), (30, 50)), &t);
        assert!(!thin[0].enough_data && !thin[0].breached);
    }

    #[test]
    fn small_samples_never_stop_an_experiment() {
        // The lowest minimum a project may set.
        let t = Thresholds {
            min_exposed_per_variant: i64::from(MIN_EXPOSED_FLOOR),
            ..Thresholds::default()
        };
        // 0/10 against 3/10 is below the minimum exposure.
        assert!(!error_rate_checks("control", &rows((0, 10), (3, 10)), &t)[0].breached);
        // At the minimum exposure, fewer than five errors never breach,
        // whatever the control saw.
        for errors in 0..MIN_ERRORS {
            let check = &error_rate_checks("control", &rows((0, 100), (errors, 100)), &t)[0];
            assert!(check.enough_data && !check.breached, "{errors} errors");
        }
        // Nor does a rise the score interval cannot tell from noise.
        assert!(!error_rate_checks("control", &rows((1, 100), (6, 100)), &t)[0].breached);
    }

    /// A deterministic generator, so every run tests the same samples.
    struct Lcg(u64);

    impl Lcg {
        fn uniform(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        }

        /// A long-tailed latency in ms (log-normal around 120 ms).
        fn latency(&mut self) -> f64 {
            let (u1, u2) = (self.uniform(), self.uniform());
            let normal = (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos();
            (120f64.ln() + 0.8 * normal).exp()
        }
    }

    fn side(variant: &str, samples: &[f64]) -> LatencySide {
        let (lower, p95, upper) = super::super::stats::p95_with_interval(samples).unwrap();
        LatencySide {
            variant: variant.into(),
            exposed: 1_000,
            requests: samples.len() as i64,
            p95: Some(p95),
            p95_lower: Some(lower),
            p95_upper: Some(upper),
        }
    }

    #[test]
    fn identical_latency_distributions_never_breach() {
        let t = Thresholds::default();
        for seed in 0..500u64 {
            let mut rng = Lcg(seed);
            let control: Vec<f64> = (0..MIN_REQUESTS).map(|_| rng.latency()).collect();
            let test: Vec<f64> = (0..MIN_REQUESTS).map(|_| rng.latency()).collect();
            let rows = [side("control", &control), side("test", &test)];
            let check = &latency_checks("control", &rows, &t)[0];
            assert!(check.enough_data, "seed {seed}");
            assert!(!check.breached, "seed {seed}: {}", check.detail);
        }
    }

    #[test]
    fn a_real_latency_regression_breaches() {
        let t = Thresholds::default();
        let mut rng = Lcg(7);
        let control: Vec<f64> = (0..2_000).map(|_| rng.latency()).collect();
        let doubled: Vec<f64> = (0..2_000).map(|_| rng.latency() * 2.0).collect();
        let rows = [side("control", &control), side("test", &doubled)];
        assert!(latency_checks("control", &rows, &t)[0].breached);
        let few = [
            side("control", &control[..100]),
            side("test", &doubled[..100]),
        ];
        assert!(!latency_checks("control", &few, &t)[0].enough_data);
    }
}
