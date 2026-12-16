// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response shapes of experiments (ADR-126 D7).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_flags::FlagRule;
use utoipa::{IntoParams, ToSchema};

use crate::funnels::UnavailableSection;

/// Where an experiment is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentStatus {
    /// Being set up; nothing is recorded.
    Draft,
    /// Exposures are recorded and safety is checked every five minutes.
    Running,
    /// Being stopped: the flag's original rules are recorded, then
    /// replaced. A stop that failed part way stays here, and stopping again
    /// resumes it.
    Stopping,
    /// Ended early, by hand or by an automatic stop.
    Stopped,
    /// Ran for its planned days.
    Completed,
}

impl ExperimentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Completed => "completed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "draft" => Some(Self::Draft),
            "running" => Some(Self::Running),
            "stopping" => Some(Self::Stopping),
            "stopped" => Some(Self::Stopped),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }
}

/// What ended an experiment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentStopSource {
    /// A user stopped it (`stopped_by`).
    User,
    /// The safety check stopped it automatically on a breach.
    SafetyCheck,
    /// It ran for its planned days.
    PlannedEnd,
}

impl ExperimentStopSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::SafetyCheck => "safety_check",
            Self::PlannedEnd => "planned_end",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "safety_check" => Some(Self::SafetyCheck),
            "planned_end" => Some(Self::PlannedEnd),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CreateExperimentRequest {
    #[schema(example = "New checkout button")]
    pub name: String,
    pub hypothesis: Option<String>,
    /// The flag whose variants are compared. It must declare the variants.
    #[schema(example = "checkout-button")]
    pub flag_key: String,
    /// The variant the others are compared with.
    #[schema(example = "control")]
    pub control_variant: String,
    /// Variant keys compared (2 to 10). Default: every variant of the flag.
    pub variants: Option<Vec<String>>,
    /// The primary metric: a conversion goal, or else a funnel completed.
    /// Exactly one of the two.
    pub primary_goal_id: Option<i32>,
    pub primary_funnel_id: Option<i32>,
    /// Up to five more goals reported alongside.
    pub secondary_goal_ids: Option<Vec<i32>>,
    /// Share of subjects whose exposure is recorded while it runs, `(0, 1]`.
    /// Default 1.
    pub exposure_sample_rate: Option<f64>,
    /// How long it runs once started, 1 to 90 days. Default 14.
    pub planned_days: Option<i32>,
}

/// Changes to a draft. Absent fields stay; setting one primary metric clears
/// the other.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct UpdateExperimentRequest {
    pub name: Option<String>,
    /// An empty string clears it.
    pub hypothesis: Option<String>,
    pub control_variant: Option<String>,
    pub variants: Option<Vec<String>>,
    pub primary_goal_id: Option<i32>,
    pub primary_funnel_id: Option<i32>,
    pub secondary_goal_ids: Option<Vec<i32>>,
    pub exposure_sample_rate: Option<f64>,
    pub planned_days: Option<i32>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct StopExperimentRequest {
    /// Why it is stopped, kept on the experiment and in the audit log.
    #[schema(example = "The new layout broke checkout on Safari")]
    pub reason: String,
    /// Also make the flag serve the control variant in every environment
    /// (its rules are replaced by none and kept on the experiment). Default
    /// false: the flag keeps serving what it serves.
    #[serde(default)]
    pub serve_control: bool,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ExperimentListQuery {
    /// Only experiments in this state.
    pub status: Option<ExperimentStatus>,
    pub page: Option<u64>,
    /// 1 to 100. Default 20.
    pub page_size: Option<u64>,
}

/// What an automatic or requested stop replaced in one environment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ReplacedEnvironment {
    pub environment_id: i32,
    /// The rules the environment had.
    pub rules: Vec<FlagRule>,
    /// The environment's value override before, as JSON text; `None` when
    /// it inherited the flag's default.
    pub value_json: Option<String>,
    /// Whether the environment's override was switched on; `None` when the
    /// environment had no override row and served the flag's default.
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// A stopped or completed experiment copied into a new draft ("Run
/// again").
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DuplicateExperimentResponse {
    /// The new draft.
    pub experiment: ExperimentResponse,
    /// What could not be copied as it was and must be fixed before the
    /// draft can start (a goal since deleted, a variant the flag no longer
    /// declares). Empty when the copy is ready to start.
    pub needs_fixing: Vec<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ExperimentResponse {
    pub id: i32,
    pub project_id: i32,
    pub flag_id: i32,
    pub flag_key: String,
    pub name: String,
    pub hypothesis: Option<String>,
    pub status: ExperimentStatus,
    pub control_variant: String,
    pub variants: Vec<String>,
    pub primary_goal_id: Option<i32>,
    pub primary_funnel_id: Option<i32>,
    pub secondary_goal_ids: Vec<i32>,
    pub exposure_sample_rate: f64,
    /// The flag's rate before the experiment raised it; restored when it
    /// ends.
    pub previous_exposure_sample_rate: Option<f64>,
    pub planned_days: i32,
    pub started_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
    pub stopped_at: Option<DateTime<Utc>>,
    pub stop_reason: Option<String>,
    /// Whether the stop serves the control in every environment. A stop
    /// that failed part way resumes with this choice.
    pub stop_serve_control: bool,
    /// What ended it, once it is stopping, stopped or completed.
    pub stop_source: Option<ExperimentStopSource>,
    /// The user who stopped it, when `stop_source` is `user`.
    pub stopped_by: Option<i32>,
    /// When a safety breach was notified while automatic stop was off.
    pub breach_notified_at: Option<DateTime<Utc>>,
    /// When the safety check last looked at it (every five minutes while
    /// it runs).
    pub safety_checked_at: Option<DateTime<Utc>>,
    /// Rules a stop replaced to serve the control, per environment. They
    /// are the flag's targeting rules, so a read without `flags:read` gets
    /// `null` here (an empty list means nothing was replaced).
    pub replaced_rules: Option<Vec<ReplacedEnvironment>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Where the results are.
    pub results_path: String,
}

impl ExperimentResponse {
    /// The experiment as a caller who cannot read the project's flags sees
    /// it: without the flag rules a stop replaced.
    pub fn without_flag_rules(mut self) -> Self {
        self.replaced_rules = None;
        self
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ExperimentListResponse {
    pub items: Vec<ExperimentResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

/// One variant on one metric.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct VariantResult {
    pub variant: String,
    pub is_control: bool,
    /// Visitors whose first exposure was to this variant.
    pub exposed: i64,
    /// Of those, visitors who converted after their exposure.
    pub converted: i64,
    pub conversion_rate: Option<f64>,
    /// 95% Wilson score interval of the rate (frequentist; not the
    /// posterior's credible interval, which `probability_best` uses).
    pub rate_lower: Option<f64>,
    pub rate_upper: Option<f64>,
    /// `(rate - control rate) / control rate`.
    pub lift_vs_control: Option<f64>,
    /// Probability that this variant has the highest true rate, under a
    /// Beta(1, 1) prior.
    pub probability_best: f64,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MetricResult {
    /// `goal` or `funnel`.
    pub kind: String,
    pub goal_id: Option<i32>,
    pub funnel_id: Option<i32>,
    pub name: String,
    pub primary: bool,
    pub variants: Vec<VariantResult>,
    /// Every variant has at least 100 exposed visitors and 10 conversions.
    pub enough_data: bool,
    /// The variant most likely best, once there is enough data and it is at
    /// least 95% likely.
    pub leader: Option<String>,
}

/// One safety check of one treatment variant against control.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SafetyCheck {
    /// `error_rate` or `p95_latency`.
    pub check: String,
    pub variant: String,
    pub control_value: Option<f64>,
    pub variant_value: Option<f64>,
    /// The project's threshold for this check.
    pub threshold: f64,
    /// Both sides have the project's minimum of exposed visitors.
    pub enough_data: bool,
    /// The variant is worse than control by more than the threshold.
    pub breached: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ExperimentResultsResponse {
    pub experiment_id: i32,
    pub status: ExperimentStatus,
    pub window_start: Option<DateTime<Utc>>,
    pub window_end: DateTime<Utc>,
    /// Visitors with a recorded exposure, all variants.
    pub exposed_total: i64,
    /// Exposures of this experiment that this server lost since it started,
    /// because the recording queue was full, a batch failed to insert, or
    /// the exposure was stored without a visitor (so it could not be
    /// attributed). Non-zero means exposure counts are low.
    pub exposures_dropped: u64,
    pub metrics: Vec<MetricResult>,
    pub safety: Vec<SafetyCheck>,
    pub unavailable: Vec<UnavailableSection>,
    /// The answer in plain sentences, most important first.
    pub findings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ExperimentSafetySettings {
    pub project_id: i32,
    /// Stop a running experiment automatically on a breach and serve the
    /// control. When false a breach is only notified.
    pub auto_stop: bool,
    /// Largest acceptable rise of a variant's error rate over control,
    /// absolute (`0.02` is two percentage points).
    pub max_error_rate_increase: f64,
    /// Largest acceptable rise of a variant's p95 latency over control,
    /// relative (`0.25` is 25% slower).
    pub max_p95_latency_increase: f64,
    /// Exposed visitors each side needs before a breach is called.
    pub min_exposed_per_variant: i32,
    /// True when the project never saved settings and these are defaults.
    pub is_default: bool,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct UpdateExperimentSafetySettingsRequest {
    pub auto_stop: Option<bool>,
    /// 0 to 1.
    pub max_error_rate_increase: Option<f64>,
    /// 0 or more.
    pub max_p95_latency_increase: Option<f64>,
    /// 100 or more.
    #[schema(minimum = 100)]
    pub min_exposed_per_variant: Option<i32>,
}
