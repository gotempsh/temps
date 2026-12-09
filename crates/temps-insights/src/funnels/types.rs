// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response shapes of the funnel drop-off API (ADR-126 D6).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DropOffQuery {
    /// The step sessions reached, from 1; they are split on whether they
    /// went on to the next step. Must not be the last step.
    pub step: u32,
    /// ISO 8601 start. Default: 30 days before `end`. At most 90 days.
    pub start: Option<DateTime<Utc>>,
    /// ISO 8601 end. Default: now.
    pub end: Option<DateTime<Utc>>,
    /// Only this environment's events.
    pub environment_id: Option<i32>,
}

/// One value (a browser, a device type) and how common it is on each side.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ShareDifference {
    pub value: String,
    /// Share of sampled sessions that went on to the next step.
    pub continued_share: f64,
    /// Share of sampled sessions that stopped at this step.
    pub dropped_share: f64,
    /// `dropped_share - continued_share`: positive means over-represented
    /// among sessions that dropped.
    pub difference: f64,
}

/// An error group hit by sampled sessions while they were on the site.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DropOffErrorGroup {
    pub error_group_id: i32,
    pub title: String,
    pub continued_sessions: i64,
    pub dropped_sessions: i64,
    pub continued_share: f64,
    pub dropped_share: f64,
    pub difference: f64,
    pub api_path: String,
}

/// Response times of the requests sampled sessions made.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DropOffLatency {
    pub continued_requests: i64,
    pub dropped_requests: i64,
    pub continued_p50_ms: Option<f64>,
    pub dropped_p50_ms: Option<f64>,
    pub continued_p95_ms: Option<f64>,
    pub dropped_p95_ms: Option<f64>,
}

/// Replays recorded during sampled sessions, most recent first.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DropOffReplays {
    pub continued: Vec<DropOffReplay>,
    pub dropped: Vec<DropOffReplay>,
}

/// One replay of a compared session, with the ids its console page takes.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DropOffReplay {
    /// The replay record's id.
    pub id: i32,
    /// The visitor whose session it recorded.
    pub visitor_id: i32,
    /// The recorder's own session id.
    pub session_replay_id: String,
}

/// A part of the comparison that could not be computed, and why.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UnavailableSection {
    /// `errors`, `latency`, `browsers`, `devices` or `replays`.
    pub section: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DropOffResponse {
    pub project_id: i32,
    pub funnel_id: i32,
    pub funnel_name: String,
    /// The step compared, from 1.
    pub step: u32,
    pub step_name: String,
    pub next_step_name: String,
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    /// Sessions that reached `step` in the window.
    pub reached: i64,
    /// Of those, sessions that went on to the next step.
    pub continued: i64,
    /// Of those, sessions that stopped.
    pub dropped: i64,
    /// Sessions compared on each side: the most recent, at most 2,000.
    pub sampled_continued: i64,
    pub sampled_dropped: i64,
    /// At most 10 error groups, largest over-representation among dropped
    /// sessions first.
    pub errors: Vec<DropOffErrorGroup>,
    pub latency: Option<DropOffLatency>,
    pub browsers: Vec<ShareDifference>,
    pub devices: Vec<ShareDifference>,
    pub replays: DropOffReplays,
    pub unavailable: Vec<UnavailableSection>,
    /// The largest differences, in plain sentences, most telling first.
    pub findings: Vec<String>,
}
