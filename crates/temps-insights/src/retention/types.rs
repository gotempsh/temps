// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response shapes of retention (ADR-126 D10).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

/// How each cohort is split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetentionSplitKind {
    /// By the variant of `flag_key` the visitor saw first.
    FlagVariant,
    /// By whether the visitor hit an error in their first session.
    ErrorInFirstSession,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct RetentionQuery {
    /// The event that puts a visitor in a cohort (its first occurrence).
    /// Default: a page view. Example: `signup`.
    pub start_event: Option<String>,
    /// The event that counts as returning. Default: a page view.
    pub return_event: Option<String>,
    /// Weekly cohorts, 1 to 12. Default 8.
    pub cohorts: Option<u32>,
    /// Weeks followed after each cohort's own week, 1 to 12. Default 8.
    pub periods: Option<u32>,
    /// Any instant in the first cohort's week (weeks start Monday 00:00
    /// UTC). Default: so the last cohort is this week.
    pub start: Option<DateTime<Utc>>,
    pub environment_id: Option<i32>,
    /// `flag_variant` (with `flag_key`) or `error_in_first_session`.
    pub split: Option<RetentionSplitKind>,
    pub flag_key: Option<String>,
}

/// One week after a cohort's week.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RetentionPeriod {
    /// Weeks after the cohort's week; 0 is the cohort's own week.
    pub period: u32,
    /// Cohort visitors who did the return event in that week.
    pub visitors: i64,
    /// `visitors / cohort visitors`.
    pub rate: f64,
    /// False while the week has not ended, so the rate can still rise.
    pub complete: bool,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RetentionCohort {
    /// Monday 00:00 UTC of the cohort's week.
    pub cohort_start: DateTime<Utc>,
    /// The flag variant, or `error_in_first_session` /
    /// `no_error_in_first_session`; `None` unsplit or for visitors never
    /// exposed to the flag.
    pub segment: Option<String>,
    pub visitors: i64,
    /// Only weeks that have started.
    pub periods: Vec<RetentionPeriod>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RetentionResponse {
    pub project_id: i32,
    /// `page_view` or the event name.
    pub start_event: String,
    pub return_event: String,
    pub split: Option<RetentionSplitKind>,
    pub flag_key: Option<String>,
    /// Monday of the first cohort.
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    /// Oldest first, then by segment. Weeks without a new visitor are left
    /// out.
    pub cohorts: Vec<RetentionCohort>,
    /// Visitors who joined a cohort, before any sampling.
    pub visitors_total: i64,
    /// A split reads at most 50,000 cohort visitors. When more joined, it
    /// reads a fixed sample of 50,000 (the same visitors on every call), the
    /// counts in `cohorts` are the sample's and the rates estimate the
    /// whole. Always false without a split.
    pub sampled: bool,
    /// What a cohort and a return mean, for a caller reading the numbers.
    pub definition: String,
}
