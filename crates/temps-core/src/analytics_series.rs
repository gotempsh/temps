// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Analytics series for alert rules (ADR-126 D5, amending ADR-109 D8).
//!
//! A metric alert rule may watch visitors per window, or conversions on a
//! goal per window. The evaluator lives in `temps-otel` and the analytics
//! queries in `temps-insights`, which do not depend on each other, so the
//! series is reached through this trait: `temps-insights` registers an
//! implementation and the evaluator looks it up when its plugin
//! initialises, as it does for log series.
//!
//! The evaluator asks for one bounded window per rule per tick, plus a
//! bucketed baseline for anomaly detection that it caches. Nothing here runs
//! on the ingest path.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Widest window an analytics alert may count, in seconds (one day).
pub const ANALYTICS_ALERT_MAX_WINDOW_SECS: i32 = 86_400;

/// Narrowest window, in seconds. Visitors are counted from page views, so a
/// shorter window is mostly noise.
pub const ANALYTICS_ALERT_MIN_WINDOW_SECS: i32 = 300;

/// Most buckets a baseline may span, whatever the lookback and window.
pub const ANALYTICS_BASELINE_MAX_BUCKETS: i64 = 2_016;

/// Which analytics series a rule watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsSeriesKind {
    /// Distinct visitors with a page view in the window.
    Visitors,
    /// Distinct visitors who converted on the rule's goal in the window.
    Conversions,
}

impl AnalyticsSeriesKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Visitors => "visitors",
            Self::Conversions => "conversions",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "visitors" => Some(Self::Visitors),
            "conversions" => Some(Self::Conversions),
            _ => None,
        }
    }
}

/// Why an analytics series could not be produced.
#[derive(Debug, thiserror::Error)]
pub enum AnalyticsSeriesError {
    #[error("Goal {goal_id} not found in project {project_id}")]
    GoalNotFound { project_id: i32, goal_id: i32 },
    #[error("A conversions series needs a goal (project {project_id})")]
    GoalRequired { project_id: i32 },
    #[error("Analytics series are unavailable: {reason}")]
    Unavailable { reason: String },
    #[error("Reading the {series} series for project {project_id} failed: {reason}")]
    Query {
        project_id: i32,
        series: &'static str,
        reason: String,
    },
}

/// Whose traffic a series counts: a whole project, or one of its
/// environments, as an environment-scoped rule expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalyticsSeriesScope {
    pub project_id: i32,
    pub environment_id: Option<i32>,
}

impl AnalyticsSeriesScope {
    /// Every environment of the project.
    pub fn project(project_id: i32) -> Self {
        Self {
            project_id,
            environment_id: None,
        }
    }

    /// Only `environment_id`'s traffic when given, else the whole project.
    pub fn with_environment(self, environment_id: Option<i32>) -> Self {
        Self {
            environment_id,
            ..self
        }
    }
}

/// Counts an analytics series over bounded windows.
#[async_trait]
pub trait AnalyticsSeriesSource: Send + Sync {
    /// The series' value over `[start, end)`, counting `scope`'s traffic.
    async fn value(
        &self,
        scope: AnalyticsSeriesScope,
        series: AnalyticsSeriesKind,
        goal_id: Option<i32>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<f64, AnalyticsSeriesError>;

    /// The series per `bucket_secs` bucket over `[start, end)`, oldest
    /// first, buckets aligned to the epoch. Empty buckets are returned as
    /// zero so a baseline sees quiet hours. At most
    /// [`ANALYTICS_BASELINE_MAX_BUCKETS`] buckets: a longer span is refused.
    /// Counts `scope`'s traffic, as [`AnalyticsSeriesSource::value`] does.
    async fn buckets(
        &self,
        scope: AnalyticsSeriesScope,
        series: AnalyticsSeriesKind,
        goal_id: Option<i32>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        bucket_secs: i64,
    ) -> Result<Vec<(DateTime<Utc>, f64)>, AnalyticsSeriesError>;
}

/// Whether a metric alert evaluator in this process evaluates analytics
/// rules. `temps-insights` registers one and reports it in its capability
/// endpoint; the evaluator's plugin marks it once it holds the series
/// source, after every plugin has registered. Unmarked means an analytics
/// rule can be saved but nothing will evaluate it, and the capability says
/// so instead of reading as ready.
#[derive(Debug, Default)]
pub struct AnalyticsAlertWiring {
    wired: std::sync::atomic::AtomicBool,
}

impl AnalyticsAlertWiring {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that an evaluator now reads analytics series.
    pub fn mark_wired(&self) {
        self.wired.store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn is_wired(&self) -> bool {
        self.wired.load(std::sync::atomic::Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip_through_their_stored_names() {
        for kind in [
            AnalyticsSeriesKind::Visitors,
            AnalyticsSeriesKind::Conversions,
        ] {
            assert_eq!(AnalyticsSeriesKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(AnalyticsSeriesKind::parse("revenue"), None);
    }

    #[test]
    fn errors_name_the_project() {
        let error = AnalyticsSeriesError::GoalNotFound {
            project_id: 3,
            goal_id: 9,
        };
        assert_eq!(error.to_string(), "Goal 9 not found in project 3");
    }

    #[test]
    fn alert_wiring_starts_unwired_until_marked() {
        let wiring = AnalyticsAlertWiring::new();
        assert!(!wiring.is_wired());
        wiring.mark_wired();
        assert!(wiring.is_wired());
    }
}
