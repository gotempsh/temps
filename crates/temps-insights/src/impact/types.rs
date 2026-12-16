// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response shapes of the impact API (ADR-126 D4).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

/// What an impact comparison measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImpactMetric {
    /// Distinct visitors over the after window, per hour, against the same
    /// clock hours on earlier days.
    Visitors,
    /// Share of visitors who converted on `goal_id`.
    Conversion,
    /// Share of sessions with a single page view.
    BounceRate,
    /// Share of requests answered with a status of 400 or more.
    ErrorRate,
    /// 95th percentile response time, in milliseconds.
    P95Latency,
    /// Revenue per hour over the after window, in minor units of the
    /// project's main currency, against the same clock hours on earlier days.
    Revenue,
}

impl ImpactMetric {
    pub const ALL: [ImpactMetric; 6] = [
        ImpactMetric::Visitors,
        ImpactMetric::Conversion,
        ImpactMetric::BounceRate,
        ImpactMetric::ErrorRate,
        ImpactMetric::P95Latency,
        ImpactMetric::Revenue,
    ];

    /// Whether a higher value is better.
    pub fn higher_is_better(self) -> bool {
        matches!(
            self,
            ImpactMetric::Visitors | ImpactMetric::Conversion | ImpactMetric::Revenue
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ImpactMetric::Visitors => "visitors",
            ImpactMetric::Conversion => "conversion",
            ImpactMetric::BounceRate => "bounce_rate",
            ImpactMetric::ErrorRate => "error_rate",
            ImpactMetric::P95Latency => "p95_latency",
            ImpactMetric::Revenue => "revenue",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == text)
    }
}

/// The plain answer to "did this change move the metric?".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImpactVerdict {
    /// Too few visitors, sessions, requests or payments in a window, or too
    /// short an after window; `verdict_reason` says which.
    NotEnoughData,
    /// The interval on the change includes zero.
    NoSignificantChange,
    /// Moved in the metric's good direction (fewer errors, more conversions).
    Improved,
    /// Moved in the metric's bad direction.
    Regressed,
}

/// What kind of change a comparison is centred on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// A deployment; the change is when it became ready.
    Deployment,
    /// A feature flag change recorded in the audit log.
    FlagChange,
    /// An alarm; the after window is the time it was firing.
    Alarm,
    /// Any instant (`at`) the caller names.
    Instant,
}

/// The change a comparison is about.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ChangeEvent {
    pub kind: ChangeKind,
    /// Deployment, audit log or alarm id; `None` for an instant.
    pub id: Option<i64>,
    /// When the change happened (ISO 8601).
    pub at: DateTime<Utc>,
    /// When it ended, for an alarm that resolved.
    pub ended_at: Option<DateTime<Utc>>,
    /// Human label: the commit message, the flag key, the alarm title.
    pub label: String,
    /// API path of the change itself, when there is one.
    pub api_path: Option<String>,
}

/// One side of a comparison.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImpactWindow {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    /// The metric over the window; `None` when there was nothing to measure.
    pub value: Option<f64>,
    /// Visitors, sessions, requests or payments behind the value.
    pub sample_size: i64,
}

/// A 95% interval on `after - before`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ChangeInterval {
    pub lower: f64,
    pub upper: f64,
    /// `normal_approximation` (a difference of two proportions),
    /// `seasonal_baseline` (a 95% prediction interval from the spread of the
    /// same clock hours on earlier periods, never narrower than chance) or
    /// `poisson_difference` (a count or an amount against the window just
    /// before, with the noise chance alone gives each; "what changed").
    pub method: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImpactComparison {
    pub metric: ImpactMetric,
    /// The goal of a `conversion` comparison.
    pub goal_id: Option<i32>,
    /// What `value` is in: `visitors_per_hour`, `ratio`, `milliseconds`,
    /// `minor_units_per_hour`.
    pub unit: String,
    /// ISO 4217 code of a `revenue` comparison.
    pub currency: Option<String>,
    /// The window compared with. For `visitors` and `revenue` it spans the
    /// earlier periods in `baseline`, and its value is their mean.
    pub before: ImpactWindow,
    pub after: ImpactWindow,
    pub absolute_change: Option<f64>,
    /// `absolute_change / before`, when `before` is not zero.
    pub relative_change: Option<f64>,
    pub interval: Option<ChangeInterval>,
    /// For `visitors` and `revenue`: the same clock hours on each earlier
    /// period (one day back each, or the window's length in whole days for
    /// longer windows), newest first. Empty for the other metrics.
    pub baseline: Vec<ImpactWindow>,
    pub verdict: ImpactVerdict,
    /// Why the verdict is what it is, in one sentence.
    pub verdict_reason: String,
    /// Set when the value is an approximation (p95 from bucket percentiles).
    pub approximation: Option<String>,
}

/// A metric that could not be compared, and why.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UnavailableMetric {
    pub metric: ImpactMetric,
    pub reason: String,
    pub setup_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImpactResponse {
    pub project_id: i32,
    pub change: ChangeEvent,
    /// Length of each window, in hours.
    pub window_hours: i64,
    pub comparisons: Vec<ImpactComparison>,
    pub unavailable: Vec<UnavailableMetric>,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ImpactQuery {
    /// `deployment`, `flag_change`, `alarm` or `instant`.
    pub change_kind: ChangeKind,
    /// Deployment id, audit log id of the flag change, or alarm id.
    pub change_id: Option<i64>,
    /// The instant to compare around, for `instant` (ISO 8601).
    pub at: Option<DateTime<Utc>>,
    /// Comma-separated metrics. Default: every metric the project can answer.
    /// Example: `error_rate,p95_latency`.
    pub metrics: Option<String>,
    /// Goal for the `conversion` metric. Default: the project's first goal.
    pub goal_id: Option<i32>,
    /// Hours on each side, 1 to 168. Default 24.
    pub window_hours: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DeploymentImpactQuery {
    /// Comma-separated metrics. Default: every metric the project can answer.
    pub metrics: Option<String>,
    pub goal_id: Option<i32>,
    /// Hours on each side, 1 to 168. Default 24.
    pub window_hours: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DeploymentImpactListQuery {
    /// The one metric to compare for each deployment. Default `error_rate`.
    pub metric: Option<ImpactMetric>,
    pub goal_id: Option<i32>,
    /// Only this environment's deployments.
    pub environment_id: Option<i32>,
    /// Hours on each side, 1 to 168. Default 24.
    pub window_hours: Option<i64>,
    pub page: Option<u64>,
    /// 1 to 100. Default 20.
    pub page_size: Option<u64>,
}

/// One deployment with its impact on one metric.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DeploymentImpactSummary {
    pub deployment_id: i32,
    pub environment_id: i32,
    pub ready_at: DateTime<Utc>,
    pub commit_sha: Option<String>,
    pub commit_message: Option<String>,
    /// `None` when the metric cannot be measured for the project.
    pub comparison: Option<ImpactComparison>,
    pub unavailable_reason: Option<String>,
    pub api_path: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DeploymentImpactListResponse {
    pub deployments: Vec<DeploymentImpactSummary>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
    pub total_pages: u64,
}
