// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! AI gateway cost per customer (ADR-126 D8).
//!
//! A gateway request is attributed to a person when it carries the tag
//! `user:<user id>` (sent as the `x-tags` header) and the project knows a
//! visitor identified with that user id. Nothing else is guessed: untagged
//! cost, and cost tagged with an unknown person, is reported as
//! unattributed and never spread over customers.
//!
//! Cost: one statement aggregates the window's tagged usage per person
//! (the usage table is a hypertable on `timestamp` with a GIN index on
//! `tags`), one adds the page's recurring revenue, and one sums the
//! unattributed rest; each over a window of at most 90 days.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{DatabaseConnection, FromQueryResult};

use super::types::*;
use crate::common::{normalize_page, statement, url_encode, Binds, TimeWindow};
use crate::error::InsightsError;
use crate::errors::Money;

pub const DEFAULT_WINDOW_DAYS: i64 = 30;
pub const DEFAULT_PLAN_TRAIT: &str = "plan";
pub const MAX_WINDOW_DAYS: i64 = 90;
/// Estimated cost is stored in millionths of a US cent.
pub const MICROCENTS_PER_USD: f64 = 100_000_000.0;
/// Subscription states that are still paying.
const PAYING: &str = "('active', 'past_due')";

/// The person a usage row's tags attribute it to: the first `user:` tag.
pub fn person_of_tags(tags: &[String]) -> Option<&str> {
    tags.iter()
        .find_map(|t| t.strip_prefix(PERSON_TAG_PREFIX))
        .filter(|id| !id.is_empty())
}

/// SQL for a usage row's attributed user id over `ai_usage_logs u`.
pub fn person_tag_sql() -> String {
    format!(
        "(SELECT substr(t, {start}) FROM unnest(u.tags) AS t \
          WHERE t LIKE '{PERSON_TAG_PREFIX}%' AND length(t) > {len} LIMIT 1)",
        start = PERSON_TAG_PREFIX.len() + 1,
        len = PERSON_TAG_PREFIX.len(),
    )
}

pub struct AiCostService {
    db: Arc<DatabaseConnection>,
}

#[derive(Debug, FromQueryResult)]
struct CountRow {
    total: i64,
}

#[derive(Debug, FromQueryResult)]
struct PersonRow {
    user_id: String,
    plan: Option<String>,
    customer_ref: Option<String>,
    requests: i64,
    input_tokens: i64,
    output_tokens: i64,
    cost: i64,
    unpriced: i64,
    total: i64,
}

#[derive(Debug, FromQueryResult)]
struct PlanRow {
    plan: Option<String>,
    customers: i64,
    cost: i64,
}

#[derive(Debug, FromQueryResult)]
struct SummaryRow {
    requests: i64,
    paying_customers: i64,
    paying_cost: i64,
}

#[derive(Debug, FromQueryResult)]
struct TotalsRow {
    project_cost: i64,
    project_requests: i64,
}

#[derive(Debug, FromQueryResult)]
struct MrrRow {
    customer_ref: String,
    currency: String,
    amount: i64,
}

fn usd(microcents: i64) -> f64 {
    microcents as f64 / MICROCENTS_PER_USD
}

/// The window's cost scaled to 30 days, over a USD-only MRR.
pub fn cost_share_of_mrr(cost_usd: f64, window: &TimeWindow, mrr: &[Money]) -> Option<f64> {
    let [only] = mrr else {
        return None;
    };
    if only.currency != "USD" || only.amount_minor <= 0 {
        return None;
    }
    let days = window.duration().num_seconds() as f64 / 86_400.0;
    if days <= 0.0 {
        return None;
    }
    let monthly_cost = cost_usd * 30.0 / days;
    Some(monthly_cost / (only.amount_minor as f64 / 100.0))
}

impl AiCostService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// `WITH tagged AS (...), persons AS (...), attributed AS (...)`: the
    /// window's usage attributed to persons the project knows.
    fn attributed_prefix(
        b: &mut Binds,
        project_id: i32,
        window: &TimeWindow,
        plan_trait: &str,
    ) -> String {
        let p = b.push(project_id);
        let start = b.push(window.start);
        let end = b.push(window.end);
        let plan = b.push(plan_trait.to_string());
        format!(
            "WITH tagged AS ( \
                 SELECT {person} AS user_id, u.input_tokens, u.output_tokens, \
                        u.estimated_cost_microcents, u.price_known \
                 FROM ai_usage_logs u \
                 WHERE u.project_id = {p} AND u.timestamp >= {start} AND u.timestamp < {end} \
                   AND cardinality(u.tags) > 0 \
             ), persons AS ( \
                 SELECT v.user_id, \
                        (array_agg(v.custom_data ->> {plan}::text ORDER BY v.last_seen DESC) \
                            FILTER (WHERE v.custom_data ->> {plan}::text IS NOT NULL))[1] AS plan, \
                        (array_agg(v.custom_data ->> 'customer_ref' ORDER BY v.last_seen DESC) \
                            FILTER (WHERE v.custom_data ->> 'customer_ref' IS NOT NULL))[1] AS customer_ref \
                 FROM visitor v \
                 WHERE v.project_id = {p} AND v.user_id IN (SELECT user_id FROM tagged WHERE user_id IS NOT NULL) \
                 GROUP BY v.user_id \
             ), attributed AS ( \
                 SELECT t.user_id, p.plan, p.customer_ref, COUNT(*) AS requests, \
                        COALESCE(SUM(t.input_tokens), 0)::bigint AS input_tokens, \
                        COALESCE(SUM(t.output_tokens), 0)::bigint AS output_tokens, \
                        COALESCE(SUM(t.estimated_cost_microcents) \
                            FILTER (WHERE t.price_known IS NOT FALSE), 0)::bigint AS cost, \
                        COUNT(*) FILTER (WHERE t.price_known IS FALSE) AS unpriced \
                 FROM tagged t JOIN persons p ON p.user_id = t.user_id \
                 GROUP BY t.user_id, p.plan, p.customer_ref \
             )",
            person = person_tag_sql(),
        )
    }

    pub async fn by_customer(
        &self,
        project_id: i32,
        query: &AiCostQuery,
        now: DateTime<Utc>,
    ) -> Result<AiCostByCustomerResponse, InsightsError> {
        let window = TimeWindow::resolve(
            project_id,
            query.start,
            query.end,
            Duration::days(DEFAULT_WINDOW_DAYS),
            Duration::days(MAX_WINDOW_DAYS),
            now,
        )?;
        let (page, page_size) = normalize_page(query.page, query.page_size);
        let plan_trait = query.plan_trait.as_deref().unwrap_or(DEFAULT_PLAN_TRAIT);
        if plan_trait.is_empty()
            || plan_trait.len() > 64
            || !plan_trait
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(InsightsError::validation(
                project_id,
                format!(
                    "plan_trait must be 1 to 64 letters, digits or underscores; got '{plan_trait}'"
                ),
            ));
        }
        let plan = query
            .plan
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty());

        let mut b = Binds::default();
        let prefix = Self::attributed_prefix(&mut b, project_id, &window, plan_trait);
        let plan_filter = match plan {
            Some(plan) => format!("WHERE a.plan = {}", b.push(plan.to_string())),
            None => String::new(),
        };
        let count_binds = b.clone();
        let limit = b.push(page_size as i64);
        let offset = b.push(((page - 1) * page_size) as i64);
        let people = PersonRow::find_by_statement(statement(
            format!(
                "{prefix} SELECT a.*, COUNT(*) OVER () AS total FROM attributed a {plan_filter} \
                 ORDER BY a.cost DESC, a.requests DESC, a.user_id \
                 LIMIT {limit} OFFSET {offset}"
            ),
            b,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(InsightsError::db(project_id, "sum AI cost per person"))?;

        let mut b = Binds::default();
        let prefix = Self::attributed_prefix(&mut b, project_id, &window, plan_trait);
        let plans = PlanRow::find_by_statement(statement(
            format!(
                "{prefix} SELECT plan, COUNT(*) AS customers, SUM(cost)::bigint AS cost \
                 FROM attributed GROUP BY plan ORDER BY SUM(cost) DESC, plan NULLS LAST"
            ),
            b,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(InsightsError::db(project_id, "sum AI cost per plan"))?;

        let mut b = Binds::default();
        let totals = TotalsRow::find_by_statement(statement(
            format!(
                "SELECT COALESCE(SUM(u.estimated_cost_microcents) \
                            FILTER (WHERE u.price_known IS NOT FALSE), 0)::bigint AS project_cost, \
                        COUNT(*) AS project_requests \
                 FROM ai_usage_logs u \
                 WHERE u.project_id = {} AND u.timestamp >= {} AND u.timestamp < {}",
                b.push(project_id),
                b.push(window.start),
                b.push(window.end)
            ),
            b,
        ))
        .one(self.db.as_ref())
        .await
        .map_err(InsightsError::db(project_id, "sum the project's AI cost"))?
        .unwrap_or(TotalsRow {
            project_cost: 0,
            project_requests: 0,
        });

        if people.is_empty() && totals.project_requests == 0 {
            // Nothing in the window: tell an unknown project from a quiet one.
            crate::common::ensure_project(self.db.as_ref(), project_id).await?;
        }
        let refs: Vec<String> = people
            .iter()
            .filter_map(|p| p.customer_ref.clone())
            .collect();
        let mrr = self.mrr(project_id, refs).await?;

        let attributed_cost: i64 = plans.iter().map(|p| p.cost).sum();
        let mut b = Binds::default();
        let prefix = Self::attributed_prefix(&mut b, project_id, &window, plan_trait);
        let summary = SummaryRow::find_by_statement(statement(
            format!(
                "{prefix}, paying AS ( \
                     SELECT DISTINCT customer_ref FROM revenue_subscriptions_state \
                     WHERE project_id = $1 AND status IN {PAYING} \
                       AND customer_ref IN (SELECT customer_ref FROM attributed) \
                 ) \
                 SELECT COALESCE(SUM(a.requests), 0)::bigint AS requests, \
                        COUNT(*) FILTER (WHERE y.customer_ref IS NOT NULL) AS paying_customers, \
                        COALESCE(SUM(a.cost) FILTER (WHERE y.customer_ref IS NOT NULL), 0)::bigint \
                            AS paying_cost \
                 FROM attributed a LEFT JOIN paying y ON y.customer_ref = a.customer_ref"
            ),
            b,
        ))
        .one(self.db.as_ref())
        .await
        .map_err(InsightsError::db(
            project_id,
            "count attributed AI requests",
        ))?
        .unwrap_or(SummaryRow {
            requests: 0,
            paying_customers: 0,
            paying_cost: 0,
        });
        let attributed_requests = summary.requests;
        let total = match people.first() {
            Some(p) => p.total.max(0) as u64,
            // A page past the end still reports how many there are.
            None if page > 1 => CountRow::find_by_statement(statement(
                format!(
                    "{prefix} SELECT COUNT(*)::bigint AS total FROM attributed a {plan_filter}"
                ),
                count_binds,
            ))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "count people with AI cost"))?
            .map_or(0, |c| c.total.max(0) as u64),
            None => 0,
        };
        let customers = people
            .into_iter()
            .map(|p| {
                let mrr: Vec<Money> = p
                    .customer_ref
                    .as_ref()
                    // People sharing a billing customer each see its revenue.
                    .and_then(|r| mrr.get(r).cloned())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(currency, amount_minor)| Money {
                        currency,
                        amount_minor,
                    })
                    .collect();
                let cost_usd = usd(p.cost);
                CustomerAiCost {
                    cost_share_of_mrr: cost_share_of_mrr(cost_usd, &window, &mrr),
                    person_path: format!(
                        "/projects/{project_id}/analytics/persons/profile?user_id={}",
                        url_encode(&p.user_id)
                    ),
                    user_id: p.user_id,
                    plan: p.plan,
                    requests: p.requests,
                    input_tokens: p.input_tokens,
                    output_tokens: p.output_tokens,
                    cost_usd,
                    requests_without_price: p.unpriced,
                    mrr,
                }
            })
            .collect();
        Ok(AiCostByCustomerResponse {
            project_id,
            window_start: window.start,
            window_end: window.end,
            attributed_cost_usd: usd(attributed_cost),
            unattributed_cost_usd: usd((totals.project_cost - attributed_cost).max(0)),
            unattributed_requests: (totals.project_requests - attributed_requests).max(0),
            paying_customers: summary.paying_customers,
            paying_customers_cost_usd: usd(summary.paying_cost),
            cost_per_paying_customer_usd: (summary.paying_customers > 0)
                .then(|| usd(summary.paying_cost) / summary.paying_customers as f64),
            customers,
            plans: plans
                .into_iter()
                .map(|p| PlanAiCost {
                    cost_per_customer_usd: if p.customers > 0 {
                        usd(p.cost) / p.customers as f64
                    } else {
                        0.0
                    },
                    plan: p.plan,
                    customers: p.customers,
                    cost_usd: usd(p.cost),
                })
                .collect(),
            total,
            page,
            page_size,
            total_pages: total.div_ceil(page_size),
            attribution: format!(
                "A gateway request is attributed when it carries the tag '{PERSON_TAG_PREFIX}<user id>' \
                 (header x-tags) and a visitor of the project is identified with that user id"
            ),
            not_included: vec![
                "Compute and resource cost: Temps records container metrics, not a cost per workload"
                    .to_string(),
            ],
        })
    }

    async fn mrr(
        &self,
        project_id: i32,
        customer_refs: Vec<String>,
    ) -> Result<HashMap<String, BTreeMap<String, i64>>, InsightsError> {
        if customer_refs.is_empty() {
            return Ok(HashMap::new());
        }
        let mut b = Binds::default();
        let sql = format!(
            "SELECT customer_ref, COALESCE(UPPER(currency), 'XXX') AS currency, \
                    SUM(mrr_minor)::bigint AS amount \
             FROM revenue_subscriptions_state \
             WHERE project_id = {} AND status IN {PAYING} AND customer_ref = ANY({}::text[]) \
             GROUP BY 1, 2",
            b.push(project_id),
            b.push(customer_refs)
        );
        let rows = MrrRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "sum recurring revenue of customers",
            ))?;
        let mut out: HashMap<String, BTreeMap<String, i64>> = HashMap::new();
        for row in rows {
            *out.entry(row.customer_ref)
                .or_default()
                .entry(row.currency)
                .or_default() += row.amount;
        }
        Ok(out)
    }
}

/// Percent-encode a query value (RFC 3986 unreserved characters kept).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_person_tag_attributes_a_request() {
        let tags = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            person_of_tags(&tags(&["env:prod", "user:u-1", "user:u-2"])),
            Some("u-1")
        );
        assert_eq!(person_of_tags(&tags(&["user:"])), None);
        assert_eq!(person_of_tags(&tags(&["agent:support"])), None);
    }

    #[test]
    fn cost_is_compared_with_mrr_only_in_dollars() {
        let now = Utc::now();
        let window = TimeWindow {
            start: now - Duration::days(15),
            end: now,
        };
        let usd = vec![Money {
            currency: "USD".into(),
            amount_minor: 10_000,
        }];
        // $5 in 15 days is $10 a month, against $100 MRR.
        assert!((cost_share_of_mrr(5.0, &window, &usd).unwrap() - 0.1).abs() < 1e-9);
        let eur = vec![Money {
            currency: "EUR".into(),
            amount_minor: 10_000,
        }];
        assert_eq!(cost_share_of_mrr(5.0, &window, &eur), None);
        assert_eq!(cost_share_of_mrr(5.0, &window, &[]), None);
    }

    #[test]
    fn query_values_are_encoded() {
        assert_eq!(url_encode("a b&c"), "a%20b%26c");
        assert_eq!(url_encode("user-1_x.y~"), "user-1_x.y~");
    }
}
