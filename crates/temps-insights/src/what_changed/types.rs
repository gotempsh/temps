// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response shapes of "what changed" (ADR-126 D9).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::funnels::UnavailableSection;
use crate::impact::{ImpactComparison, ImpactMetric};

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct WhatChangedQuery {
    /// The metric that moved: `visitors`, `conversion`, `bounce_rate`,
    /// `error_rate`, `p95_latency` or `revenue`.
    pub metric: ImpactMetric,
    /// Window start (ISO 8601). Default: 24 hours before `end`.
    pub start: Option<DateTime<Utc>>,
    /// Window end (ISO 8601). Default and at most: now.
    pub end: Option<DateTime<Utc>>,
    /// Goal for `conversion`. Default: the project's first goal.
    pub goal_id: Option<i32>,
    /// Causes returned, 1 to 50. Default 10.
    pub limit: Option<u32>,
}

/// Which way the metric moved against the previous window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MetricDirection {
    /// Moved in its bad direction (fewer visitors, more errors).
    Worse,
    /// Moved in its good direction.
    Better,
    /// No significant change.
    Unchanged,
    /// Too little data, or the metric could not be measured.
    Unknown,
}

/// What kind of candidate cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CauseKind {
    /// A deployment that became ready in the window or just before it.
    Deployment,
    /// A feature flag change from the audit log.
    FlagChange,
    /// An experiment that started or stopped.
    Experiment,
    /// An uptime incident overlapping the window.
    UptimeIncident,
    /// An error group that is new or fires more than in the previous window.
    ErrorGroup,
    /// A route whose mean latency or error rate shifted.
    RouteShift,
    /// A traffic channel whose visitors shifted.
    ChannelShift,
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
pub struct TimeSpan {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// One candidate cause, with the evidence behind its score.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CandidateCause {
    pub kind: CauseKind,
    /// Deployment, audit log, experiment, incident or error group id; the
    /// route (`GET /path`) or channel name.
    pub id: String,
    pub title: String,
    /// When it happened, for a change or an incident.
    pub at: Option<DateTime<Utc>>,
    /// 0 to 1, higher first: relevance of the kind to the metric times the
    /// strength of the evidence times whether it moved the same way.
    pub score: f64,
    /// The evidence, in one sentence.
    pub evidence: String,
    /// The candidate's own measure in the previous window and this one:
    /// error events, mean latency in ms, or visitors.
    pub before: Option<f64>,
    pub after: Option<f64>,
    /// For a deployment, flag change or experiment: its own impact on the
    /// metric, before and after it.
    pub impact: Option<ImpactComparison>,
    pub api_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct WhatChangedResponse {
    pub project_id: i32,
    pub metric: ImpactMetric,
    pub goal_id: Option<i32>,
    pub window: TimeSpan,
    /// The window of the same length just before.
    pub previous_window: TimeSpan,
    /// The metric in the previous window against this one.
    pub headline: Option<ImpactComparison>,
    /// Why there is no headline, when there is none.
    pub headline_unavailable: Option<String>,
    pub direction: MetricDirection,
    /// Highest score first.
    pub causes: Vec<CandidateCause>,
    /// Candidates that were looked at, before the limit.
    pub candidates_considered: u32,
    /// Sources that could not be read, and why.
    pub unavailable: Vec<UnavailableSection>,
    /// How `score` is computed.
    pub scoring: String,
}
