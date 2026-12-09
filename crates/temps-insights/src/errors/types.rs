// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response shapes of errors ranked by impact and of page
//! speed against conversion (ADR-126 D6).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ErrorImpactQuery {
    /// ISO 8601 start. Default: 7 days before `end`. At most 90 days.
    pub start: Option<DateTime<Utc>>,
    /// ISO 8601 end. Default: now.
    pub end: Option<DateTime<Utc>>,
    /// Only this environment's errors.
    pub environment_id: Option<i32>,
    pub page: Option<u64>,
    /// 1 to 100. Default 20.
    pub page_size: Option<u64>,
}

/// Recurring revenue in one currency, in minor units.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Money {
    /// ISO 4217 code, as the payment provider reported it; `XXX` when the
    /// subscription carries none.
    pub currency: String,
    /// In minor units (cents).
    pub amount_minor: i64,
}

/// Goal revenue in one currency, in the units the goal's revenue property
/// records (usually major units, e.g. `49.90`).
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RevenueAmount {
    /// ISO 4217 code of the goal.
    pub currency: String,
    pub amount: f64,
}

/// One error group and who it reached.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ErrorGroupImpact {
    pub error_group_id: i32,
    pub title: String,
    /// `unresolved`, `resolved` or `ignored`.
    pub status: String,
    /// Events in the window that carried a visitor.
    pub events: i64,
    /// Distinct visitors who hit it.
    pub visitors: i64,
    /// Distinct identified persons (user ids) among them.
    pub persons: i64,
    /// Distinct customers among them with an active or past-due
    /// subscription, matched through the `customer_ref` trait.
    pub paying_customers: i64,
    /// Monthly recurring revenue of those customers, per currency.
    pub mrr_at_risk: Vec<Money>,
    /// Revenue of goal conversions by the affected visitors in the window,
    /// per currency (at most 10 goals with a revenue property and currency).
    pub goal_revenue: Vec<RevenueAmount>,
    pub first_seen_in_window: DateTime<Utc>,
    pub last_seen_in_window: DateTime<Utc>,
    pub api_path: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ErrorImpactResponse {
    pub project_id: i32,
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    /// Paying customers first, then persons, then visitors.
    pub error_groups: Vec<ErrorGroupImpact>,
    /// Error events with no visitor (server-side errors) are left out;
    /// this many were in the window.
    pub events_without_visitor: i64,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
    pub total_pages: u64,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PageSpeedQuery {
    /// The goal whose conversion is compared. Default: the project's first goal.
    pub goal_id: Option<i32>,
    /// ISO 8601 start. Default: 30 days before `end`. At most 90 days.
    pub start: Option<DateTime<Utc>>,
    /// ISO 8601 end. Default: now.
    pub end: Option<DateTime<Utc>>,
    /// Pages to compare, the most visited first: 1 to 100. Default 20.
    pub limit: Option<u64>,
}

/// Conversion of visitors whose page loaded fast, against those whose page
/// loaded slowly.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PageSpeedConversion {
    pub pathname: String,
    /// Visitors with an LCP measurement on the page.
    pub visitors: i64,
    /// 75th percentile of each visitor's slowest LCP on the page, in ms.
    pub lcp_p75_ms: Option<f64>,
    /// Visitors whose slowest LCP was at most 2,500 ms ("good").
    pub fast_visitors: i64,
    pub fast_conversion_rate: Option<f64>,
    /// Visitors whose slowest LCP was over 2,500 ms.
    pub slow_visitors: i64,
    pub slow_conversion_rate: Option<f64>,
    /// `slow - fast` conversion rate with its 95% interval, when both sides
    /// have at least 30 visitors.
    pub difference: Option<f64>,
    pub difference_lower: Option<f64>,
    pub difference_upper: Option<f64>,
    /// `slower_converts_less`, `no_significant_difference` or
    /// `not_enough_data`; `slower_converts_more` when the data says so.
    pub verdict: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PageSpeedResponse {
    pub project_id: i32,
    pub goal_id: i32,
    pub goal_name: String,
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    /// The LCP threshold between fast and slow, in ms.
    pub threshold_ms: f64,
    pub pages: Vec<PageSpeedConversion>,
}
