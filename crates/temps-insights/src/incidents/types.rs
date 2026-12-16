// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response shapes of incident impact (ADR-126 D6).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

/// What the incident window comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IncidentSource {
    /// An alarm of the project: from when it fired until it resolved (or now).
    Alarm,
    /// An uptime (status page) incident: from its start until it resolved
    /// (or now).
    UptimeIncident,
    /// An explicit `start` and `end`.
    Window,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct IncidentImpactQuery {
    /// `alarm`, `uptime_incident` or `window`.
    pub source: IncidentSource,
    /// The alarm or uptime incident id. Required unless `source=window`.
    pub id: Option<i32>,
    /// Window start (ISO 8601), for `source=window`.
    pub start: Option<DateTime<Utc>>,
    /// Window end (ISO 8601), for `source=window`. Cut at now.
    pub end: Option<DateTime<Utc>>,
    /// Goal for conversions. Default: the project's first goal.
    pub goal_id: Option<i32>,
}

/// The window being measured.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct IncidentWindow {
    pub source: IncidentSource,
    pub id: Option<i32>,
    /// The alarm or incident title, or the window itself.
    pub label: String,
    pub start: DateTime<Utc>,
    /// The resolution, or now while the incident is still open.
    pub end: DateTime<Utc>,
    /// True when the incident is not resolved yet, so `end` is now.
    pub ongoing: bool,
    pub api_path: Option<String>,
}

/// What an incident metric counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IncidentMetricKind {
    /// Distinct visitors in the window.
    Visitors,
    /// Distinct visitors who converted on `goal_id` in the window.
    Conversions,
    /// Payments in the window, in minor units of `currency`.
    Revenue,
}

/// How the window compares with the same weekday and hour of earlier weeks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BaselineVerdict {
    /// Lower than every earlier week compared.
    BelowNormal,
    /// Inside the range of the earlier weeks.
    WithinNormal,
    /// Higher than every earlier week compared.
    AboveNormal,
    /// Too few earlier weeks, or too little traffic in them, to judge.
    NotEnoughData,
}

/// The same window, `weeks_ago` weeks earlier.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BaselineWeek {
    pub weeks_ago: i32,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub value: f64,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct IncidentMetric {
    pub metric: IncidentMetricKind,
    /// The goal of `conversions`.
    pub goal_id: Option<i32>,
    /// ISO 4217 code of `revenue`.
    pub currency: Option<String>,
    /// `visitors`, `converted_visitors` or `minor_units`.
    pub unit: String,
    /// The value during the incident.
    pub during: f64,
    /// Earlier weeks compared, most recent first.
    pub baseline: Vec<BaselineWeek>,
    pub baseline_mean: Option<f64>,
    pub baseline_min: Option<f64>,
    pub baseline_max: Option<f64>,
    /// `during - baseline_mean`.
    pub change: Option<f64>,
    /// `change / baseline_mean`, when the mean is not zero.
    pub relative_change: Option<f64>,
    /// `baseline_mean - during` when the incident fell short of it: the
    /// visitors, conversions or revenue it likely cost. `None` otherwise.
    pub estimated_shortfall: Option<f64>,
    pub verdict: BaselineVerdict,
    /// Why the verdict is what it is, in one sentence.
    pub verdict_reason: String,
}

/// A metric that could not be measured, and why.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct IncidentUnavailable {
    pub metric: IncidentMetricKind,
    pub reason: String,
    pub setup_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct IncidentImpactResponse {
    pub project_id: i32,
    pub incident: IncidentWindow,
    pub window_minutes: i64,
    /// Earlier weeks that could be compared (weeks before the project
    /// existed are left out), at most 4.
    pub baseline_weeks: i32,
    pub metrics: Vec<IncidentMetric>,
    pub unavailable: Vec<IncidentUnavailable>,
    /// How the baseline is built, for a caller reading the numbers.
    pub method: String,
}
