// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Errors ranked by who they reach, and page speed against conversion
//! (ADR-126 D6).
//!
//! Error impact reads `error_events` in the window, joins each event's
//! visitor once, and ranks groups by the paying customers they reached
//! (subscriptions active or past due, matched through the visitor's
//! `customer_ref` trait), then identified persons, then visitors. Recurring
//! revenue and goal revenue are added only for the page returned.
//!
//! Page speed reads `performance_metrics`: each visitor's slowest LCP on a
//! page decides whether they had a fast or slow load, and their conversion
//! on the goal after that first load is compared between the two sides.
//! Loads from hosting networks are left out as the Speed reports leave them
//! out: a goal event from there is excluded when it is ingested, so counting
//! only the load would lower the page's conversion rate.
//!
//! Cost: four statements for error impact and two for page speed, each over
//! a window of at most 90 days, grouped in the database.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{DatabaseConnection, FromQueryResult};
use temps_analytics::datacenter::hosting_traffic_counted;
use temps_analytics_funnels::goals::{
    goal_condition_sql, AnalyticsGoal, AnalyticsGoalService, CONVERSION_TRAFFIC,
};

use super::types::*;
use crate::common::{console, normalize_page, statement, Binds, TimeWindow};
use crate::error::InsightsError;
use crate::impact::stats::proportion_difference;
use crate::persons::service::goal_lateral;

pub const ERRORS_DEFAULT_WINDOW_DAYS: i64 = 7;
pub const SPEED_DEFAULT_WINDOW_DAYS: i64 = 30;
pub const MAX_WINDOW_DAYS: i64 = 90;
/// Revenue goals summed per error group.
pub const MAX_REVENUE_GOALS: usize = 10;
/// The "good" LCP boundary of Core Web Vitals.
pub const LCP_GOOD_MS: f64 = 2_500.0;
/// Visitors each side needs before a difference is reported.
pub const MIN_VISITORS_PER_SIDE: i64 = 30;
pub const DEFAULT_PAGES: u64 = 20;
pub const MAX_PAGES: u64 = 100;

/// Subscription states that are still paying.
const PAYING: &str = "('active', 'past_due')";

pub struct ErrorImpactService {
    db: Arc<DatabaseConnection>,
    goals: Arc<AnalyticsGoalService>,
}

#[derive(Debug, FromQueryResult)]
struct SummaryRow {
    total: i64,
    without_visitor: i64,
}

#[derive(Debug, FromQueryResult)]
struct GroupRow {
    error_group_id: i32,
    title: String,
    status: String,
    events: i64,
    visitors: i64,
    persons: i64,
    paying_customers: i64,
    first_seen: DateTime<Utc>,
    last_seen: DateTime<Utc>,
}

#[derive(Debug, FromQueryResult)]
struct MrrRow {
    error_group_id: i32,
    currency: String,
    amount: i64,
}

#[derive(Debug, FromQueryResult)]
struct GoalRevenueRow {
    error_group_id: i32,
    goal_id: i32,
    amount: f64,
}

#[derive(Debug, FromQueryResult)]
struct PageRow {
    pathname: String,
    visitors: i64,
    lcp_p75: Option<f64>,
    fast: i64,
    fast_converted: i64,
    slow: i64,
    slow_converted: i64,
}

/// The `error_events ee` rows of the window, as a `WHERE` clause.
fn error_scope(
    b: &mut Binds,
    project_id: i32,
    window: &TimeWindow,
    environment_id: Option<i32>,
) -> String {
    let p = b.push(project_id);
    let start = b.push(window.start);
    let end = b.push(window.end);
    let mut sql =
        format!("ee.project_id = {p} AND ee.timestamp >= {start} AND ee.timestamp < {end}");
    if let Some(environment_id) = environment_id {
        sql.push_str(&format!(
            " AND ee.environment_id = {}",
            b.push(environment_id)
        ));
    }
    sql
}

/// `rate` when there is a denominator.
fn rate(successes: i64, trials: i64) -> Option<f64> {
    (trials > 0).then(|| successes as f64 / trials as f64)
}

/// The comparison of one page, from its counts.
pub fn page_conversion(
    pathname: String,
    visitors: i64,
    lcp_p75_ms: Option<f64>,
    (fast, fast_converted): (i64, i64),
    (slow, slow_converted): (i64, i64),
) -> PageSpeedConversion {
    let enough = fast >= MIN_VISITORS_PER_SIDE && slow >= MIN_VISITORS_PER_SIDE;
    let difference = enough
        .then(|| proportion_difference(fast_converted, fast, slow_converted, slow))
        .flatten();
    let verdict = match difference {
        None => "not_enough_data",
        Some(d) if d.significant() && d.change < 0.0 => "slower_converts_less",
        Some(d) if d.significant() => "slower_converts_more",
        Some(_) => "no_significant_difference",
    };
    PageSpeedConversion {
        pathname,
        visitors,
        lcp_p75_ms,
        fast_visitors: fast,
        fast_conversion_rate: rate(fast_converted, fast),
        slow_visitors: slow,
        slow_conversion_rate: rate(slow_converted, slow),
        difference: difference.map(|d| d.change),
        difference_lower: difference.map(|d| d.lower),
        difference_upper: difference.map(|d| d.upper),
        verdict: verdict.to_string(),
    }
}

/// Sum `(group, currency, amount)` rows into per-group lists sorted by
/// currency.
fn by_group<T>(
    rows: impl IntoIterator<Item = (i32, String, T)>,
    add: impl Fn(&mut T, T),
) -> HashMap<i32, BTreeMap<String, T>> {
    let mut out: HashMap<i32, BTreeMap<String, T>> = HashMap::new();
    for (group, currency, amount) in rows {
        let entry = out.entry(group).or_default();
        match entry.get_mut(&currency) {
            Some(total) => add(total, amount),
            None => {
                entry.insert(currency, amount);
            }
        }
    }
    out
}

impl ErrorImpactService {
    pub fn new(db: Arc<DatabaseConnection>, goals: Arc<AnalyticsGoalService>) -> Self {
        Self { db, goals }
    }

    async fn goals(&self, project_id: i32) -> Result<Vec<AnalyticsGoal>, InsightsError> {
        self.goals
            .all(project_id)
            .await
            .map_err(|e| InsightsError::Dependency {
                project_id,
                service: "analytics goals",
                operation: "list goals".into(),
                reason: e.to_string(),
            })
    }

    pub async fn rank_errors(
        &self,
        project_id: i32,
        query: &ErrorImpactQuery,
        now: DateTime<Utc>,
    ) -> Result<ErrorImpactResponse, InsightsError> {
        let window = TimeWindow::resolve(
            project_id,
            query.start,
            query.end,
            Duration::days(ERRORS_DEFAULT_WINDOW_DAYS),
            Duration::days(MAX_WINDOW_DAYS),
            now,
        )?;
        let (page, page_size) = normalize_page(query.page, query.page_size);

        let mut b = Binds::default();
        let scope = error_scope(&mut b, project_id, &window, query.environment_id);
        let summary = SummaryRow::find_by_statement(statement(
            format!(
                "SELECT COUNT(DISTINCT ee.error_group_id) FILTER (WHERE v.id IS NOT NULL) AS total, \
                        COUNT(*) FILTER (WHERE v.id IS NULL) AS without_visitor \
                 FROM error_events ee \
                 LEFT JOIN visitor v ON v.id = ee.visitor_id AND v.project_id = ee.project_id \
                 WHERE {scope}"
            ),
            b,
        ))
        .one(self.db.as_ref())
        .await
        .map_err(InsightsError::db(project_id, "count error groups with visitors"))?
        .unwrap_or(SummaryRow {
            total: 0,
            without_visitor: 0,
        });

        let mut b = Binds::default();
        let scope = error_scope(&mut b, project_id, &window, query.environment_id);
        let limit = b.push(page_size as i64);
        let offset = b.push(((page - 1) * page_size) as i64);
        let groups = GroupRow::find_by_statement(statement(
            format!(
                "WITH hit AS ( \
                     SELECT ee.error_group_id, v.id AS visitor_id, v.user_id, \
                            NULLIF(v.custom_data ->> 'customer_ref', '') AS customer_ref, \
                            COUNT(*) AS events, MIN(ee.timestamp) AS first_seen, \
                            MAX(ee.timestamp) AS last_seen \
                     FROM error_events ee \
                     JOIN visitor v ON v.id = ee.visitor_id AND v.project_id = ee.project_id \
                     WHERE {scope} \
                     GROUP BY ee.error_group_id, v.id \
                 ), paying AS ( \
                     SELECT DISTINCT s.customer_ref FROM revenue_subscriptions_state s \
                     WHERE s.project_id = $1 AND s.status IN {PAYING} \
                       AND s.customer_ref IN (SELECT customer_ref FROM hit) \
                 ), ranked AS ( \
                     SELECT h.error_group_id, SUM(h.events)::bigint AS events, \
                            COUNT(*) AS visitors, COUNT(DISTINCT h.user_id) AS persons, \
                            COUNT(DISTINCT p.customer_ref) AS paying_customers, \
                            MIN(h.first_seen) AS first_seen, MAX(h.last_seen) AS last_seen \
                     FROM hit h LEFT JOIN paying p ON p.customer_ref = h.customer_ref \
                     GROUP BY h.error_group_id \
                 ) \
                 SELECT r.*, g.title, g.status \
                 FROM ranked r JOIN error_groups g ON g.id = r.error_group_id AND g.project_id = $1 \
                 ORDER BY r.paying_customers DESC, r.persons DESC, r.visitors DESC, \
                          r.events DESC, r.error_group_id \
                 LIMIT {limit} OFFSET {offset}"
            ),
            b,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(InsightsError::db(project_id, "rank error groups by impact"))?;

        if groups.is_empty() && summary.total == 0 && summary.without_visitor == 0 {
            // Nothing in the window: tell an unknown project from a quiet one.
            crate::common::ensure_project(self.db.as_ref(), project_id).await?;
        }
        let ids: Vec<i32> = groups.iter().map(|g| g.error_group_id).collect();
        let mut mrr = if ids.is_empty() {
            HashMap::new()
        } else {
            self.mrr(project_id, &window, query.environment_id, &ids)
                .await?
        };
        let mut revenue = if ids.is_empty() {
            HashMap::new()
        } else {
            self.goal_revenue(project_id, &window, query.environment_id, &ids)
                .await?
        };

        let error_groups = groups
            .into_iter()
            .map(|g| ErrorGroupImpact {
                mrr_at_risk: mrr
                    .remove(&g.error_group_id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(currency, amount_minor)| Money {
                        currency,
                        amount_minor,
                    })
                    .collect(),
                goal_revenue: revenue
                    .remove(&g.error_group_id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(currency, amount)| RevenueAmount { currency, amount })
                    .collect(),
                api_path: format!("/projects/{project_id}/error-groups/{}", g.error_group_id),
                error_group_id: g.error_group_id,
                title: g.title,
                status: g.status,
                events: g.events,
                visitors: g.visitors,
                persons: g.persons,
                paying_customers: g.paying_customers,
                first_seen_in_window: g.first_seen,
                last_seen_in_window: g.last_seen,
            })
            .collect();
        let total = summary.total.max(0) as u64;
        Ok(ErrorImpactResponse {
            project_id,
            window_start: window.start,
            window_end: window.end,
            error_groups,
            events_without_visitor: summary.without_visitor,
            total,
            page,
            page_size,
            total_pages: total.div_ceil(page_size),
        })
    }

    /// Recurring revenue of the paying customers each group reached.
    async fn mrr(
        &self,
        project_id: i32,
        window: &TimeWindow,
        environment_id: Option<i32>,
        ids: &[i32],
    ) -> Result<HashMap<i32, BTreeMap<String, i64>>, InsightsError> {
        let mut b = Binds::default();
        let scope = error_scope(&mut b, project_id, window, environment_id);
        let ids = b.push(ids.to_vec());
        let rows = MrrRow::find_by_statement(statement(
            format!(
                "WITH reached AS ( \
                     SELECT DISTINCT ee.error_group_id, v.custom_data ->> 'customer_ref' AS customer_ref \
                     FROM error_events ee \
                     JOIN visitor v ON v.id = ee.visitor_id AND v.project_id = ee.project_id \
                     WHERE {scope} AND ee.error_group_id = ANY({ids}::int[]) \
                       AND NULLIF(v.custom_data ->> 'customer_ref', '') IS NOT NULL \
                 ) \
                 SELECT r.error_group_id, COALESCE(UPPER(s.currency), 'XXX') AS currency, \
                        SUM(s.mrr_minor)::bigint AS amount \
                 FROM reached r \
                 JOIN revenue_subscriptions_state s ON s.project_id = $1 \
                      AND s.customer_ref = r.customer_ref AND s.status IN {PAYING} \
                 GROUP BY 1, 2"
            ),
            b,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(InsightsError::db(project_id, "sum recurring revenue of affected customers"))?;
        Ok(by_group(
            rows.into_iter()
                .map(|r| (r.error_group_id, r.currency, r.amount)),
            |total, amount| *total += amount,
        ))
    }

    /// Goal revenue of the visitors each group reached, in the window.
    async fn goal_revenue(
        &self,
        project_id: i32,
        window: &TimeWindow,
        environment_id: Option<i32>,
        ids: &[i32],
    ) -> Result<HashMap<i32, BTreeMap<String, f64>>, InsightsError> {
        let goals: Vec<AnalyticsGoal> = self
            .goals(project_id)
            .await?
            .into_iter()
            .filter(|g| g.revenue_property.is_some() && g.revenue_currency.is_some())
            .take(MAX_REVENUE_GOALS)
            .collect();
        if goals.is_empty() {
            return Ok(HashMap::new());
        }
        let mut b = Binds::default();
        let scope = error_scope(&mut b, project_id, window, environment_id);
        let ids = b.push(ids.to_vec());
        let Some(lateral) = goal_lateral(&goals, &mut b) else {
            return Ok(HashMap::new());
        };
        let rows = GoalRevenueRow::find_by_statement(statement(
            format!(
                "WITH reached AS ( \
                     SELECT DISTINCT ee.error_group_id, ee.visitor_id \
                     FROM error_events ee \
                     WHERE {scope} AND ee.error_group_id = ANY({ids}::int[]) \
                       AND ee.visitor_id IS NOT NULL \
                 ) \
                 SELECT r.error_group_id, m.goal_id, SUM(m.revenue)::float8 AS amount \
                 FROM reached r \
                 JOIN events e ON e.visitor_id = r.visitor_id AND e.project_id = $1 \
                      AND e.timestamp >= $2 AND e.timestamp < $3 AND {CONVERSION_TRAFFIC} \
                 CROSS JOIN LATERAL ({lateral}) m \
                 WHERE m.revenue IS NOT NULL \
                 GROUP BY 1, 2"
            ),
            b,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(InsightsError::db(
            project_id,
            "sum goal revenue of affected visitors",
        ))?;
        let currency: HashMap<i32, String> = goals
            .iter()
            .filter_map(|g| Some((g.id, g.revenue_currency.clone()?.to_uppercase())))
            .collect();
        Ok(by_group(
            rows.into_iter().filter_map(|r| {
                Some((
                    r.error_group_id,
                    currency.get(&r.goal_id)?.clone(),
                    r.amount,
                ))
            }),
            |total, amount| *total += amount,
        ))
    }

    pub async fn page_speed(
        &self,
        project_id: i32,
        query: &PageSpeedQuery,
        now: DateTime<Utc>,
    ) -> Result<PageSpeedResponse, InsightsError> {
        let window = TimeWindow::resolve(
            project_id,
            query.start,
            query.end,
            Duration::days(SPEED_DEFAULT_WINDOW_DAYS),
            Duration::days(MAX_WINDOW_DAYS),
            now,
        )?;
        let limit = query.limit.unwrap_or(DEFAULT_PAGES).clamp(1, MAX_PAGES);
        let goals = self.goals(project_id).await?;
        let goal = match query.goal_id {
            Some(goal_id) => goals.into_iter().find(|g| g.id == goal_id).ok_or(
                InsightsError::ResourceNotFound {
                    project_id,
                    resource: "Goal",
                    id: goal_id.to_string(),
                },
            )?,
            None => match goals.into_iter().next() {
                Some(goal) => goal,
                None => {
                    let slug = console::project_slug(&self.db, project_id)
                        .await
                        .ok_or(InsightsError::ProjectNotFound { project_id })?;
                    return Err(InsightsError::NotConfigured {
                        project_id,
                        feature: "page speed against conversion",
                        reason: "the project defines no conversion goals".into(),
                        setup_path: console::goals(&slug),
                    });
                }
            },
        };

        let mut b = Binds::default();
        // The first bind, so the project is `$1` for the predicate too.
        let p = b.push(project_id);
        let hosting_counted = hosting_traffic_counted("ig", "$1");
        let start = b.push(window.start);
        let end = b.push(window.end);
        let limit_bind = b.push(limit as i64);
        let threshold = b.push(LCP_GOOD_MS);
        let matched = goal_condition_sql(&goal, b.next_index()).ok_or_else(|| {
            InsightsError::validation(
                project_id,
                format!(
                    "goal {} ({}) has no match rule that can be evaluated",
                    goal.id, goal.name
                ),
            )
        })?;
        b.extend(matched.values);
        let condition = matched.condition;
        let rows = PageRow::find_by_statement(statement(
            format!(
                "WITH per AS ( \
                     SELECT pm.pathname, pm.visitor_id, MAX(pm.lcp)::float8 AS lcp, \
                            MIN(pm.recorded_at) AS first_at \
                     FROM performance_metrics pm \
                     LEFT JOIN ip_geolocations ig ON ig.id = pm.ip_address_id \
                     WHERE pm.project_id = {p} AND pm.recorded_at >= {start} \
                       AND pm.recorded_at < {end} AND NOT pm.is_crawler \
                       AND {hosting_counted} \
                       AND pm.lcp IS NOT NULL AND pm.visitor_id IS NOT NULL \
                       AND pm.pathname IS NOT NULL \
                     GROUP BY pm.pathname, pm.visitor_id \
                 ), top AS ( \
                     SELECT pathname FROM per GROUP BY pathname \
                     ORDER BY COUNT(*) DESC, pathname LIMIT {limit_bind} \
                 ), sample AS ( \
                     SELECT per.* FROM per JOIN top USING (pathname) \
                 ), converted AS ( \
                     SELECT e.visitor_id, MAX(e.timestamp) AS last_at \
                     FROM events e \
                     WHERE e.project_id = {p} AND e.timestamp >= {start} AND e.timestamp < {end} \
                       AND e.visitor_id IN (SELECT visitor_id FROM sample) \
                       AND {CONVERSION_TRAFFIC} AND ({condition}) \
                     GROUP BY e.visitor_id \
                 ) \
                 SELECT s.pathname, COUNT(*) AS visitors, \
                        percentile_cont(0.75) WITHIN GROUP (ORDER BY s.lcp) AS lcp_p75, \
                        COUNT(*) FILTER (WHERE s.lcp <= {threshold}) AS fast, \
                        COUNT(*) FILTER (WHERE s.lcp <= {threshold} AND c.last_at >= s.first_at) AS fast_converted, \
                        COUNT(*) FILTER (WHERE s.lcp > {threshold}) AS slow, \
                        COUNT(*) FILTER (WHERE s.lcp > {threshold} AND c.last_at >= s.first_at) AS slow_converted \
                 FROM sample s LEFT JOIN converted c ON c.visitor_id = s.visitor_id \
                 GROUP BY s.pathname \
                 ORDER BY visitors DESC, s.pathname"
            ),
            b,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(InsightsError::db(
            project_id,
            format!("compare page speed with conversion on goal {}", goal.id),
        ))?;

        Ok(PageSpeedResponse {
            project_id,
            goal_id: goal.id,
            goal_name: goal.name,
            window_start: window.start,
            window_end: window.end,
            threshold_ms: LCP_GOOD_MS,
            pages: rows
                .into_iter()
                .map(|r| {
                    page_conversion(
                        r.pathname,
                        r.visitors,
                        r.lcp_p75,
                        (r.fast, r.fast_converted),
                        (r.slow, r.slow_converted),
                    )
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_samples_are_not_judged() {
        let page = page_conversion("/".into(), 40, Some(1800.0), (29, 10), (11, 1));
        assert_eq!(page.verdict, "not_enough_data");
        assert_eq!(page.difference, None);
        assert_eq!(page.fast_conversion_rate, Some(10.0 / 29.0));
    }

    #[test]
    fn a_clear_drop_on_slow_loads_is_called_out() {
        let page = page_conversion(
            "/pricing".into(),
            2000,
            Some(3100.0),
            (1000, 200),
            (1000, 80),
        );
        assert_eq!(page.verdict, "slower_converts_less");
        let difference = page.difference.unwrap();
        assert!((difference - -0.12).abs() < 1e-9);
        assert!(page.difference_upper.unwrap() < 0.0);
    }

    #[test]
    fn equal_rates_are_not_significant_and_reversed_ones_are_reported() {
        let same = page_conversion("/a".into(), 200, None, (100, 10), (100, 11));
        assert_eq!(same.verdict, "no_significant_difference");
        let reversed = page_conversion("/b".into(), 2000, None, (1000, 80), (1000, 200));
        assert_eq!(reversed.verdict, "slower_converts_more");
    }

    #[test]
    fn amounts_are_summed_per_group_and_currency() {
        let grouped = by_group(
            [
                (1, "EUR".to_string(), 10),
                (1, "EUR".to_string(), 5),
                (1, "USD".to_string(), 7),
                (2, "EUR".to_string(), 1),
            ],
            |total, amount| *total += amount,
        );
        assert_eq!(
            grouped[&1].iter().collect::<Vec<_>>(),
            vec![(&"EUR".to_string(), &15), (&"USD".to_string(), &7)]
        );
        assert_eq!(grouped[&2]["EUR"], 1);
    }
}
