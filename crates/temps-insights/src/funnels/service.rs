// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Why sessions drop off at a funnel step (ADR-126 D6).
//!
//! Sessions that reached a step are split into those that went on to the
//! next step and those that did not, using the funnels crate's own step
//! matching. The most recent 2,000 of each side are compared on the error
//! groups they hit, the latency of their requests, their browser and
//! device, and the replays recorded meanwhile.
//!
//! Cost: one count and four bounded queries, each over at most 4,000
//! sessions inside a window of at most 90 days. Request latency needs the
//! request logs in PostgreSQL; with ClickHouse holding them the section is
//! reported unavailable rather than guessed.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{DatabaseConnection, FromQueryResult};
use temps_analytics_funnels::services::{FunnelFilter, FunnelService, FunnelSessionsSql};

use super::types::*;
use crate::common::{statement, Binds, StorageProfile, TimeWindow};
use crate::error::InsightsError;

/// Sessions compared on each side.
pub const SAMPLE_PER_SIDE: i64 = 2_000;
pub const DEFAULT_WINDOW_DAYS: i64 = 30;
pub const MAX_WINDOW_DAYS: i64 = 90;
/// Error groups and replays returned.
pub const MAX_ERROR_GROUPS: usize = 10;
pub const MAX_REPLAYS_PER_SIDE: i64 = 5;
/// An error or replay counts toward a session up to this long after its
/// last event: the page that failed often sends nothing more.
const SESSION_TAIL_MINUTES: i64 = 5;
/// A difference in share smaller than this is not called out.
const NOTABLE_DIFFERENCE: f64 = 0.05;

pub struct DropOffService {
    db: Arc<DatabaseConnection>,
    funnels: Arc<FunnelService>,
    storage: StorageProfile,
}

#[derive(Debug, FromQueryResult)]
struct CountsRow {
    reached: i64,
    continued: i64,
    sampled_continued: i64,
    sampled_dropped: i64,
}

#[derive(Debug, FromQueryResult)]
struct ErrorRow {
    error_group_id: i32,
    title: String,
    continued_sessions: i64,
    dropped_sessions: i64,
}

#[derive(Debug, FromQueryResult)]
struct LatencyRow {
    continued: bool,
    requests: i64,
    p50: Option<f64>,
    p95: Option<f64>,
}

#[derive(Debug, FromQueryResult)]
struct ShareRow {
    dimension: String,
    value: String,
    continued_sessions: i64,
    dropped_sessions: i64,
}

#[derive(Debug, FromQueryResult)]
struct ReplayRow {
    continued: bool,
    id: i32,
    visitor_id: i32,
    session_replay_id: String,
}

/// Share of `count` in `total`, zero for an empty side.
pub fn share(count: i64, total: i64) -> f64 {
    if total <= 0 {
        0.0
    } else {
        count as f64 / total as f64
    }
}

/// Whether `step` of a funnel with `steps` steps has a next step to drop off
/// before. Saved insights check their definition with this too, so one that
/// is accepted can run.
pub(crate) fn check_drop_off_step(
    project_id: i32,
    funnel_id: i32,
    step: u32,
    steps: usize,
) -> Result<(), InsightsError> {
    let step = step as usize;
    if step == 0 || step >= steps {
        return Err(InsightsError::validation(
            project_id,
            format!(
                "step must be between 1 and {} for funnel {funnel_id}, which has {steps} steps \
                 (the last step has no next step to drop off before)",
                steps.saturating_sub(1)
            ),
        ));
    }
    Ok(())
}

impl DropOffService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        funnels: Arc<FunnelService>,
        storage: StorageProfile,
    ) -> Self {
        Self {
            db,
            funnels,
            storage,
        }
    }

    pub async fn explain(
        &self,
        project_id: i32,
        funnel_id: i32,
        query: &DropOffQuery,
        now: DateTime<Utc>,
    ) -> Result<DropOffResponse, InsightsError> {
        let window = TimeWindow::resolve(
            project_id,
            query.start,
            query.end,
            Duration::days(DEFAULT_WINDOW_DAYS),
            Duration::days(MAX_WINDOW_DAYS),
            now,
        )?;
        let funnel = self
            .funnels
            .funnel_sessions_sql(
                project_id,
                funnel_id,
                &FunnelFilter {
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
                format!("load funnel {funnel_id}"),
            ))?
            .ok_or(InsightsError::ResourceNotFound {
                project_id,
                resource: "Funnel",
                id: funnel_id.to_string(),
            })?;
        let steps = funnel.step_names.len();
        check_drop_off_step(project_id, funnel_id, query.step, steps)?;
        let step = query.step as usize;

        let cohort = Cohort::new(&funnel, step, window);
        let counts = self.counts(project_id, &cohort).await?;
        let mut unavailable = Vec::new();
        let errors = self.errors(project_id, &cohort, &counts).await?;
        let latency = if self.storage.request_logs_in_clickhouse {
            unavailable.push(UnavailableSection {
                section: "latency".into(),
                reason: "Request logs are stored in ClickHouse on this installation; latency per \
                         funnel session is only computed from PostgreSQL request logs"
                    .into(),
            });
            None
        } else {
            Some(self.latency(project_id, &cohort).await?)
        };
        let (browsers, devices) = self.shares(project_id, &cohort, &counts).await?;
        let replays = self.replays(project_id, &cohort).await?;

        let mut response = DropOffResponse {
            project_id,
            funnel_id,
            funnel_name: funnel.funnel_name.clone(),
            step: query.step,
            step_name: funnel.step_names[step - 1].clone(),
            next_step_name: funnel.step_names[step].clone(),
            window_start: window.start,
            window_end: window.end,
            reached: counts.reached,
            continued: counts.continued,
            dropped: counts.reached - counts.continued,
            sampled_continued: counts.sampled_continued,
            sampled_dropped: counts.sampled_dropped,
            errors,
            latency,
            browsers,
            devices,
            replays,
            unavailable,
            findings: Vec::new(),
        };
        response.findings = findings(&response);
        Ok(response)
    }

    async fn counts(&self, project_id: i32, cohort: &Cohort) -> Result<CountsRow, InsightsError> {
        let (prefix, b) = cohort.prefix();
        let sql = format!(
            "{prefix} SELECT \
               (SELECT COUNT(*) FROM cohort)::bigint AS reached, \
               (SELECT COUNT(*) FROM cohort WHERE continued)::bigint AS continued, \
               (SELECT COUNT(*) FROM sampled WHERE continued)::bigint AS sampled_continued, \
               (SELECT COUNT(*) FROM sampled WHERE NOT continued)::bigint AS sampled_dropped"
        );
        Ok(CountsRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "count funnel sessions"))?
            .unwrap_or(CountsRow {
                reached: 0,
                continued: 0,
                sampled_continued: 0,
                sampled_dropped: 0,
            }))
    }

    async fn errors(
        &self,
        project_id: i32,
        cohort: &Cohort,
        counts: &CountsRow,
    ) -> Result<Vec<DropOffErrorGroup>, InsightsError> {
        let (prefix, mut b) = cohort.prefix();
        let p = b.push(project_id);
        let lo = b.push(cohort.window.start);
        let hi = b.push(cohort.window.end + Duration::minutes(SESSION_TAIL_MINUTES));
        // Twice the groups returned, so ranking by share still has room.
        let limit = b.push((MAX_ERROR_GROUPS * 2) as i64);
        let sql = format!(
            "{prefix} SELECT g.id AS error_group_id, g.title, \
               COUNT(DISTINCT sp.session_id) FILTER (WHERE sp.continued)::bigint AS continued_sessions, \
               COUNT(DISTINCT sp.session_id) FILTER (WHERE NOT sp.continued)::bigint AS dropped_sessions \
             FROM spans sp \
             JOIN error_events ee ON ee.project_id = {p} AND ee.visitor_id = sp.visitor_id \
               AND ee.timestamp >= {lo} AND ee.timestamp <= {hi} \
               AND ee.timestamp >= sp.started \
               AND ee.timestamp <= sp.ended + interval '{SESSION_TAIL_MINUTES} minutes' \
             JOIN error_groups g ON g.id = ee.error_group_id \
             GROUP BY g.id, g.title \
             ORDER BY COUNT(DISTINCT sp.session_id) DESC, g.id \
             LIMIT {limit}"
        );
        let rows = ErrorRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "compare error groups"))?;
        let mut groups: Vec<DropOffErrorGroup> = rows
            .into_iter()
            .map(|r| {
                let continued_share = share(r.continued_sessions, counts.sampled_continued);
                let dropped_share = share(r.dropped_sessions, counts.sampled_dropped);
                DropOffErrorGroup {
                    error_group_id: r.error_group_id,
                    title: r.title,
                    continued_sessions: r.continued_sessions,
                    dropped_sessions: r.dropped_sessions,
                    continued_share,
                    dropped_share,
                    difference: dropped_share - continued_share,
                    api_path: format!("/projects/{project_id}/error-groups/{}", r.error_group_id),
                }
            })
            .collect();
        groups.sort_by(|a, b| {
            b.difference
                .total_cmp(&a.difference)
                .then(a.error_group_id.cmp(&b.error_group_id))
        });
        groups.truncate(MAX_ERROR_GROUPS);
        Ok(groups)
    }

    async fn latency(
        &self,
        project_id: i32,
        cohort: &Cohort,
    ) -> Result<DropOffLatency, InsightsError> {
        let (prefix, mut b) = cohort.prefix();
        let p = b.push(project_id);
        let lo = b.push(cohort.window.start);
        let hi = b.push(cohort.window.end);
        let sql = format!(
            "{prefix} SELECT sp.continued, COUNT(*)::bigint AS requests, \
               percentile_cont(0.5) WITHIN GROUP (ORDER BY pl.response_time_ms)::float8 AS p50, \
               percentile_cont(0.95) WITHIN GROUP (ORDER BY pl.response_time_ms)::float8 AS p95 \
             FROM spans sp \
             JOIN proxy_logs pl ON pl.project_id = {p} AND pl.visitor_id = sp.visitor_id \
               AND pl.timestamp >= {lo} AND pl.timestamp <= {hi} \
               AND pl.timestamp >= sp.started AND pl.timestamp <= sp.ended \
               AND pl.response_time_ms IS NOT NULL \
             GROUP BY sp.continued"
        );
        let rows = LatencyRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "compare request latency"))?;
        let side = |continued: bool| rows.iter().find(|r| r.continued == continued);
        Ok(DropOffLatency {
            continued_requests: side(true).map_or(0, |r| r.requests),
            dropped_requests: side(false).map_or(0, |r| r.requests),
            continued_p50_ms: side(true).and_then(|r| r.p50),
            dropped_p50_ms: side(false).and_then(|r| r.p50),
            continued_p95_ms: side(true).and_then(|r| r.p95),
            dropped_p95_ms: side(false).and_then(|r| r.p95),
        })
    }

    async fn shares(
        &self,
        project_id: i32,
        cohort: &Cohort,
        counts: &CountsRow,
    ) -> Result<(Vec<ShareDifference>, Vec<ShareDifference>), InsightsError> {
        let (prefix, b) = cohort.prefix();
        let sql = format!(
            "{prefix} SELECT 'browser' AS dimension, COALESCE(sp.browser, 'unknown') AS value, \
               COUNT(*) FILTER (WHERE sp.continued)::bigint AS continued_sessions, \
               COUNT(*) FILTER (WHERE NOT sp.continued)::bigint AS dropped_sessions \
             FROM spans sp GROUP BY 2 \
             UNION ALL \
             SELECT 'device' AS dimension, COALESCE(sp.device_type, 'unknown') AS value, \
               COUNT(*) FILTER (WHERE sp.continued)::bigint, \
               COUNT(*) FILTER (WHERE NOT sp.continued)::bigint \
             FROM spans sp GROUP BY 2"
        );
        let rows = ShareRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "compare browsers and devices",
            ))?;
        let mut browsers = Vec::new();
        let mut devices = Vec::new();
        for r in rows {
            let continued_share = share(r.continued_sessions, counts.sampled_continued);
            let dropped_share = share(r.dropped_sessions, counts.sampled_dropped);
            let entry = ShareDifference {
                value: r.value,
                continued_share,
                dropped_share,
                difference: dropped_share - continued_share,
            };
            if r.dimension == "browser" {
                browsers.push(entry);
            } else {
                devices.push(entry);
            }
        }
        for list in [&mut browsers, &mut devices] {
            list.sort_by(|a, b| {
                b.difference
                    .abs()
                    .total_cmp(&a.difference.abs())
                    .then(a.value.cmp(&b.value))
            });
            list.truncate(10);
        }
        Ok((browsers, devices))
    }

    async fn replays(
        &self,
        project_id: i32,
        cohort: &Cohort,
    ) -> Result<DropOffReplays, InsightsError> {
        let (prefix, mut b) = cohort.prefix();
        let p = b.push(project_id);
        let per_side = b.push(MAX_REPLAYS_PER_SIDE);
        let sql = format!(
            "{prefix} SELECT continued, id, visitor_id, session_replay_id FROM ( \
               SELECT sp.continued, r.id, r.visitor_id, r.session_replay_id, \
                 ROW_NUMBER() OVER (PARTITION BY sp.continued ORDER BY r.created_at DESC, r.id DESC) AS rank \
               FROM spans sp \
               JOIN session_replay_sessions r ON r.project_id = {p} AND r.visitor_id = sp.visitor_id \
                 AND r.created_at >= sp.started - interval '{SESSION_TAIL_MINUTES} minutes' \
                 AND r.created_at <= sp.ended \
             ) ranked WHERE rank <= {per_side} ORDER BY continued, rank"
        );
        let rows = ReplayRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "find replays"))?;
        let (continued, dropped): (Vec<_>, Vec<_>) = rows.into_iter().partition(|r| r.continued);
        let replay = |r: ReplayRow| DropOffReplay {
            id: r.id,
            visitor_id: r.visitor_id,
            session_replay_id: r.session_replay_id,
        };
        Ok(DropOffReplays {
            continued: continued.into_iter().map(replay).collect(),
            dropped: dropped.into_iter().map(replay).collect(),
        })
    }
}

/// The sessions compared, as SQL every section starts from.
struct Cohort {
    with: String,
    values: Vec<sea_orm::Value>,
    step: usize,
    window: TimeWindow,
}

impl Cohort {
    fn new(funnel: &FunnelSessionsSql, step: usize, window: TimeWindow) -> Self {
        Self {
            with: funnel.with.clone(),
            values: funnel.values.clone(),
            step,
            window,
        }
    }

    /// `WITH <funnel>, cohort, sampled, spans` and the binds so far.
    ///
    /// - `cohort`: sessions that reached the step, and whether they went on;
    /// - `sampled`: the most recent `SAMPLE_PER_SIDE` of each side;
    /// - `spans`: each sampled session's visitor, first and last event,
    ///   browser and device, from its own events in the window.
    fn prefix(&self) -> (String, Binds) {
        let mut b = Binds {
            values: self.values.clone(),
        };
        let reached = format!("step{}_time", self.step);
        let next = format!("step{}_time", self.step + 1);
        let sample = b.push(SAMPLE_PER_SIDE);
        // The project is `$1`, bound by the funnel SQL.
        let lo = b.push(self.window.start);
        let hi = b.push(self.window.end);
        let sql = format!(
            "{with}, \
             cohort AS ( \
               SELECT session_id, {reached} AS reached_at, ({next} IS NOT NULL) AS continued \
               FROM funnel_sessions WHERE {reached} IS NOT NULL \
             ), \
             sampled AS ( \
               (SELECT * FROM cohort WHERE continued ORDER BY reached_at DESC, session_id LIMIT {sample}) \
               UNION ALL \
               (SELECT * FROM cohort WHERE NOT continued ORDER BY reached_at DESC, session_id LIMIT {sample}) \
             ), \
             spans AS ( \
               SELECT s.session_id, s.continued, MIN(e.visitor_id) AS visitor_id, \
                 MIN(e.timestamp) AS started, MAX(e.timestamp) AS ended, \
                 MIN(e.browser) AS browser, MIN(e.device_type) AS device_type \
               FROM sampled s \
               JOIN events e ON e.project_id = $1 AND e.session_id = s.session_id \
                 AND e.timestamp >= {lo} AND e.timestamp <= {hi} \
               GROUP BY s.session_id, s.continued \
             )",
            with = self.with,
        );
        (sql, b)
    }
}

/// The differences worth reading first, as sentences.
pub fn findings(response: &DropOffResponse) -> Vec<String> {
    let mut out = Vec::new();
    if response.reached == 0 {
        out.push(format!(
            "No session reached step {} ({}) between {} and {}",
            response.step, response.step_name, response.window_start, response.window_end
        ));
        return out;
    }
    out.push(format!(
        "{} of {} sessions ({:.1}%) stopped at {} before {}",
        response.dropped,
        response.reached,
        share(response.dropped, response.reached) * 100.0,
        response.step_name,
        response.next_step_name
    ));
    if response.sampled_continued == 0 || response.sampled_dropped == 0 {
        out.push("Every session went the same way, so there is nothing to compare".into());
        return out;
    }
    for error in response
        .errors
        .iter()
        .filter(|e| e.difference >= NOTABLE_DIFFERENCE)
        .take(3)
    {
        out.push(format!(
            "Error \"{}\" hit {:.1}% of sessions that dropped and {:.1}% of those that continued",
            error.title,
            error.dropped_share * 100.0,
            error.continued_share * 100.0
        ));
    }
    if let Some(latency) = &response.latency {
        if let (Some(dropped), Some(continued)) = (latency.dropped_p95_ms, latency.continued_p95_ms)
        {
            if continued > 0.0 && dropped >= continued * 1.2 {
                out.push(format!(
                    "Requests of sessions that dropped were slower: p95 {dropped:.0} ms against {continued:.0} ms"
                ));
            }
        }
    }
    for (label, list) in [
        ("browser", &response.browsers),
        ("device", &response.devices),
    ] {
        if let Some(top) = list.iter().find(|s| s.difference >= NOTABLE_DIFFERENCE) {
            out.push(format!(
                "{} {} is {:.1}% of sessions that dropped and {:.1}% of those that continued",
                capitalize(label),
                top.value,
                top.dropped_share * 100.0,
                top.continued_share * 100.0
            ));
        }
    }
    out
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response() -> DropOffResponse {
        DropOffResponse {
            project_id: 1,
            funnel_id: 2,
            funnel_name: "Checkout".into(),
            step: 2,
            step_name: "add_to_cart".into(),
            next_step_name: "purchase".into(),
            window_start: DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
            window_end: DateTime::<Utc>::from_timestamp(86_400, 0).unwrap(),
            reached: 200,
            continued: 50,
            dropped: 150,
            sampled_continued: 50,
            sampled_dropped: 150,
            errors: vec![DropOffErrorGroup {
                error_group_id: 9,
                title: "TypeError: card is undefined".into(),
                continued_sessions: 1,
                dropped_sessions: 60,
                continued_share: 0.02,
                dropped_share: 0.4,
                difference: 0.38,
                api_path: "/projects/1/error-groups/9".into(),
            }],
            latency: Some(DropOffLatency {
                continued_requests: 500,
                dropped_requests: 900,
                continued_p50_ms: Some(80.0),
                dropped_p50_ms: Some(90.0),
                continued_p95_ms: Some(300.0),
                dropped_p95_ms: Some(900.0),
            }),
            browsers: vec![ShareDifference {
                value: "Safari".into(),
                continued_share: 0.1,
                dropped_share: 0.5,
                difference: 0.4,
            }],
            devices: vec![ShareDifference {
                value: "desktop".into(),
                continued_share: 0.5,
                dropped_share: 0.52,
                difference: 0.02,
            }],
            replays: DropOffReplays {
                continued: vec![],
                dropped: vec![],
            },
            unavailable: vec![],
            findings: vec![],
        }
    }

    #[test]
    fn findings_lead_with_the_drop_and_name_the_big_differences_only() {
        let lines = findings(&response());
        assert_eq!(
            lines,
            vec![
                "150 of 200 sessions (75.0%) stopped at add_to_cart before purchase".to_string(),
                "Error \"TypeError: card is undefined\" hit 40.0% of sessions that dropped and 2.0% of those that continued".into(),
                "Requests of sessions that dropped were slower: p95 900 ms against 300 ms".into(),
                "Browser Safari is 50.0% of sessions that dropped and 10.0% of those that continued".into(),
            ]
        );
    }

    #[test]
    fn an_empty_step_or_a_one_sided_split_says_so() {
        let mut empty = response();
        empty.reached = 0;
        assert_eq!(findings(&empty).len(), 1);
        assert!(findings(&empty)[0].starts_with("No session reached step 2"));

        let mut one_sided = response();
        one_sided.sampled_continued = 0;
        assert_eq!(
            findings(&one_sided)[1],
            "Every session went the same way, so there is nothing to compare"
        );
    }

    #[test]
    fn shares_of_an_empty_side_are_zero() {
        assert_eq!(share(3, 0), 0.0);
        assert_eq!(share(1, 4), 0.25);
    }
}
