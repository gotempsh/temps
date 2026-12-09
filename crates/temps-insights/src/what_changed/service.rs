// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! "What changed" (ADR-126 D9): the metric in a window against the window
//! before it, and the candidate causes ranked by a deterministic score.
//!
//! Cost: the headline is one impact comparison (two to four bounded
//! queries). Candidates come from one query each for deployments, flag
//! changes, experiments, uptime incidents and error groups (each LIMIT 10),
//! two cached top-route reads and two channel breakdowns through
//! `AnalyticsEvents`. At most eight changes get their own impact comparison.
//! The window is at most 7 days, so every query is bounded.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{DatabaseConnection, FromQueryResult};
use temps_analytics_events::services::{
    AnalyticsEvents, AnalyticsScope, PropertyBreakdownSpec, TimeRange,
};
use temps_analytics_events::types::PropertyColumn;

use super::score::{self, SCORING};
use super::types::*;
use crate::common::{statement, Binds};
use crate::error::InsightsError;
use crate::funnels::UnavailableSection;
use crate::impact::service::{first_line, Unavailable, Windows, FLAG_CHANGE_OPERATIONS};
use crate::impact::{ImpactMetric, ImpactService, ImpactVerdict, RequestTraffic, RouteTraffic};

pub const DEFAULT_WINDOW_HOURS: i64 = 24;
pub const MIN_WINDOW_MINUTES: i64 = 60;
pub const MAX_WINDOW_DAYS: i64 = 7;
/// Changes this long before the window (at most a quarter of it) still count.
pub const MAX_LEAD_HOURS: i64 = 6;
/// Rows read per candidate source.
pub const MAX_PER_SOURCE: i64 = 10;
/// Changes that get their own impact comparison, most recent first.
pub const MAX_IMPACT_EVALUATIONS: usize = 8;
pub const MIN_ROUTE_REQUESTS: i64 = 100;
pub const MIN_ROUTE_LATENCY_SHIFT: f64 = 0.2;
pub const MIN_ROUTE_ERROR_SHIFT: f64 = 0.02;
pub const MIN_CHANNEL_VISITORS: i64 = 30;
pub const MIN_CHANNEL_SHIFT: f64 = 0.2;
pub const DEFAULT_LIMIT: u32 = 10;
/// Why error groups are missing for a caller who may not read them.
pub const ERRORS_NEED_PERMISSION: &str =
    "Error groups are left out: reading them needs error_tracking:read on this project";
pub const MAX_LIMIT: u32 = 50;

pub struct WhatChangedService {
    db: Arc<DatabaseConnection>,
    impact: Arc<ImpactService>,
    events: Arc<dyn AnalyticsEvents>,
    traffic: Arc<dyn RequestTraffic>,
}

/// A deployment, flag change or experiment, before its impact is measured.
#[derive(Debug, Clone)]
pub struct Change {
    pub kind: CauseKind,
    pub id: String,
    pub title: String,
    pub at: DateTime<Utc>,
    pub api_path: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct ProjectRow {
    #[allow(dead_code, reason = "selected only to prove the project exists")]
    id: i32,
}

#[derive(Debug, FromQueryResult)]
struct DeploymentRow {
    id: i32,
    ready_at: DateTime<Utc>,
    commit_message: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct FlagChangeRow {
    id: i32,
    at: DateTime<Utc>,
    operation_type: String,
    flag_key: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct ExperimentRow {
    id: i32,
    name: String,
    started_at: Option<DateTime<Utc>>,
    stopped_at: Option<DateTime<Utc>>,
}

#[derive(Debug, FromQueryResult)]
struct IncidentRow {
    id: i32,
    title: String,
    severity: String,
    started_at: DateTime<Utc>,
    resolved_at: Option<DateTime<Utc>>,
}

#[derive(Debug, FromQueryResult)]
struct ErrorGroupRow {
    id: i32,
    title: String,
    first_seen: DateTime<Utc>,
    current: i64,
    previous: i64,
    total_increase: i64,
}

/// The window and the one of the same length before it.
pub fn resolve_window(
    project_id: i32,
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<(TimeSpan, TimeSpan), InsightsError> {
    let end = end.unwrap_or(now).min(now);
    let start = start.unwrap_or(end - Duration::hours(DEFAULT_WINDOW_HOURS));
    let length = end - start;
    if length < Duration::minutes(MIN_WINDOW_MINUTES) {
        return Err(InsightsError::validation(
            project_id,
            format!(
                "The window from {start} to {end} is under {MIN_WINDOW_MINUTES} minutes (an end in \
                 the future is cut at now)"
            ),
        ));
    }
    if length > Duration::days(MAX_WINDOW_DAYS) {
        return Err(InsightsError::validation(
            project_id,
            format!("The window from {start} to {end} is longer than {MAX_WINDOW_DAYS} days"),
        ));
    }
    Ok((
        TimeSpan { start, end },
        TimeSpan {
            start: start - length,
            end: start,
        },
    ))
}

fn verdict_text(verdict: ImpactVerdict) -> &'static str {
    match verdict {
        ImpactVerdict::Regressed => "regressed",
        ImpactVerdict::Improved => "improved",
        ImpactVerdict::NoSignificantChange => "did not change significantly",
        ImpactVerdict::NotEnoughData => "had too little data to judge",
    }
}

fn percent(value: f64) -> String {
    format!("{:.1}%", value * 100.0)
}

/// A stable, short id for a route whose path is withheld (FNV-1a, 64 bit).
pub fn route_key(method: &str, path: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in method.bytes().chain(*b" ").chain(path.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{method} route {hash:016x}")
}

/// Routes whose mean latency or error rate moved, with at least
/// [`MIN_ROUTE_REQUESTS`] requests on both sides.
///
/// Request paths are written by whoever sends the request, so for an
/// assistant (`include_paths` false) a route is named by its method and a
/// stable hash, and `api_path` points to the routes listing a person can
/// read.
pub fn route_shifts(
    project_id: i32,
    previous: &[RouteTraffic],
    current: &[RouteTraffic],
    metric: ImpactMetric,
    direction: MetricDirection,
    include_paths: bool,
) -> Vec<CandidateCause> {
    let before: HashMap<(&str, &str), &RouteTraffic> = previous
        .iter()
        .map(|r| ((r.method.as_str(), r.path.as_str()), r))
        .collect();
    let relevance = score::relevance(CauseKind::RouteShift, metric);
    let mut out = Vec::new();
    for now in current {
        let Some(then) = before.get(&(now.method.as_str(), now.path.as_str())) else {
            continue;
        };
        if now.requests < MIN_ROUTE_REQUESTS || then.requests < MIN_ROUTE_REQUESTS {
            continue;
        }
        let latency = match (then.avg_latency_ms, now.avg_latency_ms) {
            (Some(b), Some(a)) if b > 0.0 => Some((b, a, (a - b) / b)),
            _ => None,
        };
        let latency_strength = latency
            .filter(|(_, _, rel)| rel.abs() >= MIN_ROUTE_LATENCY_SHIFT)
            .map_or(0.0, |(_, _, rel)| rel.abs().min(1.0));
        let error_shift = now.error_rate - then.error_rate;
        let error_strength = if error_shift.abs() >= MIN_ROUTE_ERROR_SHIFT {
            (error_shift.abs() * 10.0).min(1.0)
        } else {
            0.0
        };
        if latency_strength == 0.0 && error_strength == 0.0 {
            continue;
        }
        let route = if include_paths {
            format!("{} {}", now.method, now.path)
        } else {
            route_key(&now.method, &now.path)
        };
        let latency_text = latency.map(|(b, a, rel)| {
            format!("mean latency {b:.0} ms to {a:.0} ms ({:+.0}%)", rel * 100.0)
        });
        let errors_text = format!(
            "errors {} to {}",
            percent(then.error_rate),
            percent(now.error_rate)
        );
        let (bad, before_value, after_value) = if latency_strength >= error_strength {
            let (b, a, rel) = latency.unwrap_or((0.0, 0.0, 0.0));
            (rel > 0.0, b, a)
        } else {
            (error_shift > 0.0, then.error_rate, now.error_rate)
        };
        out.push(CandidateCause {
            kind: CauseKind::RouteShift,
            id: route.clone(),
            title: if include_paths {
                route.clone()
            } else {
                format!("{route} (path withheld from assistants)")
            },
            at: None,
            score: score::score(
                relevance,
                latency_strength.max(error_strength),
                score::alignment(bad, direction),
            ),
            evidence: format!(
                "{route}: {}{errors_text}, over {} requests (from {})",
                latency_text.map(|t| format!("{t}, ")).unwrap_or_default(),
                now.requests,
                then.requests
            ),
            before: Some(before_value),
            after: Some(after_value),
            impact: None,
            api_path: (!include_paths)
                .then(|| format!("/projects/{project_id}/api-analytics/routes")),
        });
    }
    out
}

/// Channels whose visitors moved by at least [`MIN_CHANNEL_SHIFT`], scored
/// by their share of all channels' movement.
pub fn channel_shifts(
    previous: &[(String, i64)],
    current: &[(String, i64)],
    metric: ImpactMetric,
    direction: MetricDirection,
) -> Vec<CandidateCause> {
    let mut channels: BTreeMap<&str, (i64, i64)> = BTreeMap::new();
    for (name, count) in previous {
        channels.entry(name.as_str()).or_default().0 += count;
    }
    for (name, count) in current {
        channels.entry(name.as_str()).or_default().1 += count;
    }
    let total_movement: f64 = channels.values().map(|(b, a)| (a - b).abs() as f64).sum();
    let relevance = score::relevance(CauseKind::ChannelShift, metric);
    channels
        .into_iter()
        .filter_map(|(name, (before, after))| {
            if before.max(after) < MIN_CHANNEL_VISITORS {
                return None;
            }
            let change = after - before;
            let relative = if before > 0 {
                change as f64 / before as f64
            } else {
                1.0
            };
            if relative.abs() < MIN_CHANNEL_SHIFT {
                return None;
            }
            // Fewer visitors from a channel is bad for visitors; for other
            // metrics a shift in mix can go either way.
            let alignment = if metric == ImpactMetric::Visitors {
                score::alignment(change < 0, direction)
            } else {
                0.5
            };
            Some(CandidateCause {
                kind: CauseKind::ChannelShift,
                id: name.to_string(),
                title: format!("{name} traffic"),
                at: None,
                score: score::score(
                    relevance,
                    score::share(change.abs() as f64, total_movement),
                    alignment,
                ),
                // A channel with no visitors before is new; a percentage
                // from zero would be invented.
                evidence: if before > 0 {
                    format!(
                        "{name}: {before} visitors to {after} ({:+.0}%)",
                        relative * 100.0
                    )
                } else {
                    format!("{name}: new, {after} visitors (none before)")
                },
                before: Some(before as f64),
                after: Some(after as f64),
                impact: None,
                api_path: None,
            })
        })
        .collect()
}

impl WhatChangedService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        impact: Arc<ImpactService>,
        events: Arc<dyn AnalyticsEvents>,
        traffic: Arc<dyn RequestTraffic>,
    ) -> Self {
        Self {
            db,
            impact,
            events,
            traffic,
        }
    }

    pub async fn what_changed(
        &self,
        project_id: i32,
        query: &WhatChangedQuery,
        include_paths: bool,
        include_errors: bool,
        now: DateTime<Utc>,
    ) -> Result<WhatChangedResponse, InsightsError> {
        let (window, previous) = resolve_window(project_id, query.start, query.end, now)?;
        let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(InsightsError::validation(
                project_id,
                format!("limit must be between 1 and {MAX_LIMIT} (got {limit})"),
            ));
        }
        self.ensure_project(project_id).await?;
        let metric = query.metric;
        // The headline is the window against the one just before it, as the
        // response says, for every metric.
        let (headline, headline_unavailable) = match self
            .impact
            .compare_previous(
                project_id,
                metric,
                query.goal_id,
                Windows {
                    before: (previous.start, previous.end),
                    after: (window.start, window.end),
                },
            )
            .await
        {
            Ok(comparison) => (Some(comparison), None),
            Err(Unavailable { reason, .. }) => (None, Some(reason)),
        };
        let direction = score::direction(headline.as_ref().map(|h| h.verdict));
        let mut causes = Vec::new();
        let mut unavailable = Vec::new();
        let mut failed = |section: &str, e: String| {
            unavailable.push(UnavailableSection {
                section: section.to_string(),
                reason: format!("failed: {e}"),
            })
        };

        let length = window.end - window.start;
        let lead_start = window.start - (length / 4).min(Duration::hours(MAX_LEAD_HOURS));
        let mut changes = Vec::new();
        match self.deployments(project_id, lead_start, window.end).await {
            Ok(found) => changes.extend(found),
            Err(e) => failed("deployments", e.to_string()),
        }
        match self.flag_changes(project_id, lead_start, window.end).await {
            Ok(found) => changes.extend(found),
            Err(e) => failed("flag_changes", e.to_string()),
        }
        match self.experiments(project_id, lead_start, window.end).await {
            Ok(found) => changes.extend(found),
            Err(e) => failed("experiments", e.to_string()),
        }
        changes.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.id.cmp(&b.id)));
        let hours = ((length.num_minutes() + 59) / 60).clamp(1, 24);
        for (n, change) in changes.into_iter().enumerate() {
            let impact = if n < MAX_IMPACT_EVALUATIONS {
                self.impact
                    .compare_one(
                        project_id,
                        metric,
                        query.goal_id,
                        Windows::around(change.at, None, hours, now),
                    )
                    .await
                    .ok()
            } else {
                None
            };
            let verdict = impact.as_ref().map(|i| i.verdict);
            let evidence = match &impact {
                Some(i) => format!(
                    "Around it, {} {}: {}",
                    metric.as_str(),
                    verdict_text(i.verdict),
                    i.verdict_reason
                ),
                None if n < MAX_IMPACT_EVALUATIONS => {
                    format!("Its impact on {} could not be measured", metric.as_str())
                }
                None => format!(
                    "Not measured: only the {MAX_IMPACT_EVALUATIONS} most recent changes are"
                ),
            };
            causes.push(CandidateCause {
                score: score::score(
                    score::relevance(change.kind, metric),
                    score::change_strength(verdict, direction),
                    1.0,
                ),
                kind: change.kind,
                id: change.id,
                title: change.title,
                at: Some(change.at),
                evidence,
                before: None,
                after: None,
                impact,
                api_path: change.api_path,
            });
        }

        match self.incidents(project_id, window, metric, direction).await {
            Ok(found) => causes.extend(found),
            Err(e) => failed("uptime_incidents", e.to_string()),
        }
        // Error titles quote exception messages: a caller without
        // `error_tracking:read` gets the other causes, up to the limit.
        if include_errors {
            match self
                .error_groups(project_id, window, previous, metric, direction)
                .await
            {
                Ok(found) => causes.extend(found),
                Err(e) => failed("error_groups", e.to_string()),
            }
        }
        match (
            self.traffic
                .top_routes(project_id, previous.start, previous.end)
                .await,
            self.traffic
                .top_routes(project_id, window.start, window.end)
                .await,
        ) {
            (Ok(before), Ok(after)) => causes.extend(route_shifts(
                project_id,
                &before,
                &after,
                metric,
                direction,
                include_paths,
            )),
            (Err(e), _) | (_, Err(e)) => failed("routes", e),
        }
        match (
            self.channels(project_id, previous).await,
            self.channels(project_id, window).await,
        ) {
            (Ok(before), Ok(after)) => {
                causes.extend(channel_shifts(&before, &after, metric, direction))
            }
            (Err(e), _) | (_, Err(e)) => failed("channels", e.to_string()),
        }

        causes.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.id.cmp(&b.id))
        });
        let candidates_considered = causes.len() as u32;
        causes.truncate(limit as usize);
        if !include_errors {
            unavailable.push(UnavailableSection {
                section: "error_groups".to_string(),
                reason: ERRORS_NEED_PERMISSION.to_string(),
            });
        }
        Ok(WhatChangedResponse {
            project_id,
            metric,
            goal_id: headline.as_ref().and_then(|h| h.goal_id).or(query.goal_id),
            window,
            previous_window: previous,
            headline,
            headline_unavailable,
            direction,
            causes,
            candidates_considered,
            unavailable,
            scoring: SCORING.to_string(),
        })
    }

    async fn ensure_project(&self, project_id: i32) -> Result<(), InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "SELECT id FROM projects WHERE id = {} AND NOT is_deleted",
            b.push(project_id)
        );
        ProjectRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "load the project"))?
            .map(|_| ())
            .ok_or(InsightsError::ProjectNotFound { project_id })
    }

    async fn deployments(
        &self,
        project_id: i32,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<Change>, InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "SELECT id, ready_at, commit_message FROM deployments \
             WHERE project_id = {} AND ready_at >= {} AND ready_at < {} \
             ORDER BY ready_at DESC, id DESC LIMIT {MAX_PER_SOURCE}",
            b.push(project_id),
            b.push(from),
            b.push(to)
        );
        let rows = DeploymentRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "list deployments in the window",
            ))?;
        Ok(rows
            .into_iter()
            .map(|r| Change {
                kind: CauseKind::Deployment,
                id: r.id.to_string(),
                title: r
                    .commit_message
                    .as_deref()
                    .map(first_line)
                    .filter(|l| !l.is_empty())
                    .unwrap_or_else(|| format!("Deployment {}", r.id)),
                at: r.ready_at,
                api_path: Some(format!("/projects/{project_id}/deployments/{}", r.id)),
            })
            .collect())
    }

    async fn flag_changes(
        &self,
        project_id: i32,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<Change>, InsightsError> {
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
             WHERE operation_type = ANY({ops}::text[]) AND (data::jsonb ->> 'project_id') = {} \
               AND audit_date >= {} AND audit_date < {} \
             ORDER BY audit_date DESC, id DESC LIMIT {MAX_PER_SOURCE}",
            b.push(project_id.to_string()),
            b.push(from),
            b.push(to)
        );
        let rows = FlagChangeRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "list flag changes in the window",
            ))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let key = r.flag_key.unwrap_or_default();
                Change {
                    kind: CauseKind::FlagChange,
                    id: r.id.to_string(),
                    title: format!(
                        "Flag {key}: {}",
                        r.operation_type
                            .trim_start_matches("FEATURE_FLAG_")
                            .to_lowercase()
                            .replace('_', " ")
                    ),
                    at: r.at,
                    api_path: (!key.is_empty())
                        .then(|| format!("/projects/{project_id}/flags/{key}")),
                }
            })
            .collect())
    }

    async fn experiments(
        &self,
        project_id: i32,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<Change>, InsightsError> {
        let mut b = Binds::default();
        let p = b.push(project_id);
        let (start, end) = (from, to);
        let from = b.push(from);
        let to = b.push(to);
        let sql = format!(
            "SELECT id, name, started_at, stopped_at FROM experiments \
             WHERE project_id = {p} \
               AND ((started_at >= {from} AND started_at < {to}) \
                    OR (stopped_at >= {from} AND stopped_at < {to})) \
             ORDER BY GREATEST(started_at, COALESCE(stopped_at, started_at)) DESC, id DESC \
             LIMIT {MAX_PER_SOURCE}"
        );
        let rows = ExperimentRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "list experiments in the window",
            ))?;
        Ok(experiment_changes(project_id, rows, start, end))
    }

    async fn incidents(
        &self,
        project_id: i32,
        window: TimeSpan,
        metric: ImpactMetric,
        direction: MetricDirection,
    ) -> Result<Vec<CandidateCause>, InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "SELECT id, title, severity, started_at, resolved_at FROM status_incidents \
             WHERE project_id = {} AND started_at < {} AND (resolved_at IS NULL OR resolved_at > {}) \
             ORDER BY started_at DESC, id DESC LIMIT {MAX_PER_SOURCE}",
            b.push(project_id),
            b.push(window.end),
            b.push(window.start)
        );
        let rows = IncidentRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "list uptime incidents in the window",
            ))?;
        let window_minutes = (window.end - window.start).num_minutes();
        Ok(rows
            .into_iter()
            .map(|r| {
                let overlap = (r.resolved_at.unwrap_or(window.end).min(window.end)
                    - r.started_at.max(window.start))
                .num_minutes()
                .max(0);
                CandidateCause {
                    kind: CauseKind::UptimeIncident,
                    id: r.id.to_string(),
                    score: score::score(
                        score::relevance(CauseKind::UptimeIncident, metric),
                        score::incident_strength(&r.severity, overlap, window_minutes),
                        score::alignment(true, direction),
                    ),
                    evidence: format!(
                        "A {} incident covered {overlap} of the window's {window_minutes} minutes{}",
                        r.severity,
                        if r.resolved_at.is_none() {
                            " and is still open"
                        } else {
                            ""
                        }
                    ),
                    title: r.title,
                    at: Some(r.started_at),
                    before: None,
                    after: None,
                    impact: None,
                    api_path: Some(format!("/incidents/{}", r.id)),
                }
            })
            .collect())
    }

    async fn error_groups(
        &self,
        project_id: i32,
        window: TimeSpan,
        previous: TimeSpan,
        metric: ImpactMetric,
        direction: MetricDirection,
    ) -> Result<Vec<CandidateCause>, InsightsError> {
        let mut b = Binds::default();
        let p = b.push(project_id);
        let prev_start = b.push(previous.start);
        let cur_start = b.push(window.start);
        let cur_end = b.push(window.end);
        let sql = format!(
            "WITH per_group AS ( \
                 SELECT e.error_group_id, \
                        COUNT(*) FILTER (WHERE e.timestamp >= {cur_start})::bigint AS current, \
                        COUNT(*) FILTER (WHERE e.timestamp < {cur_start})::bigint AS previous \
                 FROM error_events e \
                 WHERE e.project_id = {p} AND e.timestamp >= {prev_start} AND e.timestamp < {cur_end} \
                 GROUP BY e.error_group_id \
             ), rising AS ( \
                 SELECT *, SUM(current - previous) OVER ()::bigint AS total_increase \
                 FROM per_group WHERE current > previous \
             ) \
             SELECT g.id, g.title, g.first_seen, r.current, r.previous, r.total_increase \
             FROM rising r JOIN error_groups g ON g.id = r.error_group_id \
             ORDER BY (r.current - r.previous) DESC, g.id LIMIT {MAX_PER_SOURCE}"
        );
        let rows = ErrorGroupRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "compare error groups between windows",
            ))?;
        let relevance = score::relevance(CauseKind::ErrorGroup, metric);
        let alignment = score::alignment(true, direction);
        Ok(rows
            .into_iter()
            .map(|r| {
                let share = score::share((r.current - r.previous) as f64, r.total_increase as f64);
                let is_new = r.first_seen >= window.start;
                let strength = if is_new {
                    0.4 + 0.6 * share
                } else {
                    0.6 * share
                };
                CandidateCause {
                    kind: CauseKind::ErrorGroup,
                    id: r.id.to_string(),
                    score: score::score(relevance, strength, alignment),
                    evidence: if is_new {
                        format!(
                            "New in the window (first seen {}), {} events",
                            r.first_seen.format("%Y-%m-%dT%H:%M:%SZ"),
                            r.current
                        )
                    } else {
                        format!("{} events, up from {}", r.current, r.previous)
                    },
                    title: r.title,
                    at: is_new.then_some(r.first_seen),
                    before: Some(r.previous as f64),
                    after: Some(r.current as f64),
                    impact: None,
                    api_path: Some(format!("/projects/{project_id}/error-groups/{}", r.id)),
                }
            })
            .collect())
    }

    async fn channels(
        &self,
        project_id: i32,
        span: TimeSpan,
    ) -> Result<Vec<(String, i64)>, InsightsError> {
        let response = self
            .events
            .query_property_breakdown(PropertyBreakdownSpec::new(
                TimeRange {
                    start: span.start,
                    end: span.end,
                },
                AnalyticsScope::project(project_id),
                None,
                PropertyColumn::Channel,
                "visitors",
                Some(50),
                None,
            ))
            .await
            .map_err(|e| InsightsError::Dependency {
                project_id,
                service: "analytics events",
                operation: "break visitors down by channel".into(),
                reason: e.to_string(),
            })?;
        Ok(response
            .items
            .into_iter()
            .map(|i| (i.value, i.count))
            .collect())
    }
}

/// The starts and stops of experiments as changes, keeping only those inside
/// `[from, to)`: an experiment that stopped in the window but started long
/// before it is listed by its stop alone, so its old start is never scored
/// against a period it had nothing to do with.
fn experiment_changes(
    project_id: i32,
    rows: Vec<ExperimentRow>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Vec<Change> {
    let mut out = Vec::new();
    for r in rows {
        let path = format!("/projects/{project_id}/experiments/{}", r.id);
        for (at, what) in [(r.started_at, "started"), (r.stopped_at, "stopped")] {
            let Some(at) = at.filter(|at| *at >= from && *at < to) else {
                continue;
            };
            out.push(Change {
                kind: CauseKind::Experiment,
                id: format!("{}:{what}", r.id),
                title: format!("Experiment {} {what}", r.name),
                at,
                api_path: Some(path.clone()),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(path: &str, requests: i64, latency: f64, errors: f64) -> RouteTraffic {
        RouteTraffic {
            method: "GET".into(),
            path: path.into(),
            requests,
            avg_latency_ms: Some(latency),
            error_rate: errors,
        }
    }

    #[test]
    fn the_window_defaults_to_a_day_and_is_bounded() {
        let now = Utc::now();
        let (window, previous) = resolve_window(1, None, None, now).unwrap();
        assert_eq!(window.end, now);
        assert_eq!(window.start, now - Duration::hours(24));
        assert_eq!(previous.end, window.start);
        assert_eq!(previous.start, now - Duration::hours(48));
        let short = resolve_window(1, Some(now - Duration::minutes(30)), None, now);
        assert!(short.unwrap_err().to_string().contains("under 60 minutes"));
        let long = resolve_window(1, Some(now - Duration::days(8)), None, now);
        assert!(long.unwrap_err().to_string().contains("longer than 7 days"));
    }

    #[test]
    fn a_slower_route_is_a_cause_and_a_steady_one_is_not() {
        let before = [
            route("/checkout", 500, 100.0, 0.01),
            route("/home", 900, 50.0, 0.0),
        ];
        let after = [
            route("/checkout", 450, 400.0, 0.01),
            route("/home", 950, 55.0, 0.0),
            route("/new", 300, 10.0, 0.0),
        ];
        let causes = route_shifts(
            1,
            &before,
            &after,
            ImpactMetric::P95Latency,
            MetricDirection::Worse,
            true,
        );
        assert_eq!(causes.len(), 1);
        assert_eq!(causes[0].id, "GET /checkout");
        assert_eq!(causes[0].score, 1.0);
        assert_eq!(
            (causes[0].before, causes[0].after),
            (Some(100.0), Some(400.0))
        );
        assert!(
            causes[0].evidence.contains("+300%"),
            "{}",
            causes[0].evidence
        );
        // Too few requests on one side: not judged.
        let thin = [route("/checkout", 50, 400.0, 0.5)];
        assert!(route_shifts(
            1,
            &before,
            &thin,
            ImpactMetric::P95Latency,
            MetricDirection::Worse,
            true
        )
        .is_empty());
        // An assistant gets the shift but not the path anyone could write.
        let withheld = route_shifts(
            1,
            &before,
            &after,
            ImpactMetric::P95Latency,
            MetricDirection::Worse,
            false,
        );
        assert_eq!(withheld[0].id, route_key("GET", "/checkout"));
        assert!(!withheld[0].id.contains("checkout"));
        assert!(!withheld[0].evidence.contains("checkout"));
        assert!(!withheld[0].title.contains("checkout"));
        assert_eq!(
            withheld[0].api_path.as_deref(),
            Some("/projects/1/api-analytics/routes")
        );
    }

    #[test]
    fn a_channel_that_lost_visitors_explains_fewer_visitors() {
        let before = [
            ("Organic Search".to_string(), 400),
            ("Direct".to_string(), 300),
            ("Email".to_string(), 10),
        ];
        let after = [
            ("Organic Search".to_string(), 100),
            ("Direct".to_string(), 310),
            ("Email".to_string(), 25),
        ];
        let causes = channel_shifts(
            &before,
            &after,
            ImpactMetric::Visitors,
            MetricDirection::Worse,
        );
        // Direct moved 3%, Email never reached 30 visitors.
        assert_eq!(causes.len(), 1);
        assert_eq!(causes[0].id, "Organic Search");
        // 300 of the 325 visitors that moved, aligned with fewer visitors.
        assert_eq!(causes[0].score, 0.923);
    }

    #[test]
    fn a_channel_with_no_visitors_before_is_new_not_a_percentage() {
        let before = [("Direct".to_string(), 300)];
        let after = [
            ("Direct".to_string(), 300),
            ("Paid Social".to_string(), 120),
        ];
        let causes = channel_shifts(
            &before,
            &after,
            ImpactMetric::Visitors,
            MetricDirection::Better,
        );
        let paid = causes
            .iter()
            .find(|c| c.id == "Paid Social")
            .expect("the new channel is a cause");
        assert_eq!(
            paid.evidence,
            "Paid Social: new, 120 visitors (none before)"
        );
        assert!(!paid.evidence.contains('%'), "{}", paid.evidence);
    }

    #[test]
    fn an_experiment_started_before_the_window_is_listed_by_its_stop_alone() {
        let from = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 12, 7, 9, 0, 0).unwrap();
        let to = from + chrono::Duration::hours(24);
        let row = |id, started_at, stopped_at| ExperimentRow {
            id,
            name: format!("exp-{id}"),
            started_at,
            stopped_at,
        };
        let changes = experiment_changes(
            4,
            vec![
                row(
                    1,
                    Some(from - chrono::Duration::days(20)),
                    Some(from + chrono::Duration::hours(2)),
                ),
                row(2, Some(from + chrono::Duration::hours(1)), None),
                row(3, Some(from + chrono::Duration::hours(3)), Some(to)),
            ],
            from,
            to,
        );
        let ids: Vec<&str> = changes.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["1:stopped", "2:started", "3:started"]);
    }
}
