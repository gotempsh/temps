// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response shapes of AI cost per customer (ADR-126 D8).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::errors::Money;

/// The tag a gateway request carries to attribute its cost to a person:
/// `user:<user id>`, the same id `identify` sets.
pub const PERSON_TAG_PREFIX: &str = "user:";

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AiCostQuery {
    /// ISO 8601 start. Default: 30 days before `end`. At most 90 days.
    pub start: Option<DateTime<Utc>>,
    /// ISO 8601 end. Default: now.
    pub end: Option<DateTime<Utc>>,
    /// The trait that names a person's plan. Default `plan`. Letters,
    /// digits and underscores.
    pub plan_trait: Option<String>,
    /// Only persons whose plan trait is this.
    pub plan: Option<String>,
    pub page: Option<u64>,
    /// 1 to 100. Default 20.
    pub page_size: Option<u64>,
}

/// One person's AI gateway cost in the window.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CustomerAiCost {
    pub user_id: String,
    /// The person's plan trait, from their most recent visitor.
    pub plan: Option<String>,
    /// Gateway requests tagged with the person.
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    /// Estimated cost in US dollars, from the gateway's price table.
    pub cost_usd: f64,
    /// Requests whose model had no known price, so no cost is included.
    pub requests_without_price: i64,
    /// Monthly recurring revenue of the person's active or past-due
    /// subscriptions (through the `customer_ref` trait), per currency.
    pub mrr: Vec<Money>,
    /// `cost / MRR` over the window scaled to 30 days, when the person pays
    /// in US dollars only.
    pub cost_share_of_mrr: Option<f64>,
    pub person_path: String,
}

/// Cost per plan, over every attributed person in the window.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PlanAiCost {
    /// The plan trait's value; `None` for persons without one.
    pub plan: Option<String>,
    pub customers: i64,
    pub cost_usd: f64,
    pub cost_per_customer_usd: f64,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AiCostByCustomerResponse {
    pub project_id: i32,
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    /// Cost of requests tagged with a person the project knows.
    pub attributed_cost_usd: f64,
    /// Cost of the project's requests with no person tag, or a tag naming
    /// no known person. Reported, never spread over customers.
    pub unattributed_cost_usd: f64,
    pub unattributed_requests: i64,
    /// Attributed persons with an active or past-due subscription, and
    /// their cost.
    pub paying_customers: i64,
    pub paying_customers_cost_usd: f64,
    pub cost_per_paying_customer_usd: Option<f64>,
    /// Most expensive first.
    pub customers: Vec<CustomerAiCost>,
    /// Every plan, most expensive first.
    pub plans: Vec<PlanAiCost>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
    pub total_pages: u64,
    /// How a request is attributed, for a caller that sees no customers.
    pub attribution: String,
    /// Costs this report does not include, and why.
    pub not_included: Vec<String>,
}
