// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Service for first-class, metric-centric alert rules.
//!
//! An alert rule is defined on a *signal* (project + metric + aggregation +
//! threshold), independent of any dashboard. Rules are Postgres config/metadata
//! (the `metric_alert_rules` table), so this service owns its own
//! `Arc<DatabaseConnection>` rather than going through the ClickHouse/TimescaleDB
//! `OtelStorage` trait used by `OtelService`.
//!
//! The background `MetricAlertEvaluator` drives evaluation; this service owns CRUD
//! plus two evaluator-support methods (`list_enabled`, `persist_evaluation`).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sea_orm::ActiveValue::Set;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, TransactionTrait,
};

use temps_entities::metric_alert_rules::{ActiveModel, Column, Entity, Model};

use crate::detectors::{Comparator, DetectionConfig};
use crate::error::OtelError;
use temps_core::analytics_series::{
    AnalyticsSeriesKind, ANALYTICS_ALERT_MAX_WINDOW_SECS, ANALYTICS_ALERT_MIN_WINDOW_SECS,
};
use temps_core::log_series::{LOG_ALERT_COUNT_CAP, LOG_ALERT_MAX_WINDOW_SECS};

/// Metric alert rules one project may create through the API (#1210). Each
/// rule is a recurring query against the metrics store, so the count is a
/// cost an API caller controls. Rules declared in `.temps.yaml` (non-null
/// `environment_id`) are bounded per file by the deployment reconciler and
/// are not counted here.
pub const MAX_METRIC_ALERT_RULES_PER_PROJECT: u64 = 100;

pub const MAX_LABEL_FILTERS: usize = 10;
const MAX_LABEL_VALUE_LEN: usize = 500;

/// Max `group_by` keys (ADR-026 Phase 3). More than two is unreadable in the
/// per-series alarm label and multiplies cardinality; the dashboard tile applies
/// the same limit (Phase 2).
pub const MAX_GROUP_BY_KEYS: usize = 2;

/// Inclusive bounds on `max_series` (the dynamic-alerting cardinality cap). The
/// hard upper bound of 100 is the ADR's ceiling on per-rule alarm fan-out.
const MIN_MAX_SERIES: i32 = 1;
const MAX_MAX_SERIES: i32 = 100;

/// Inclusive bounds on `grouped_notification_threshold` (the notification-grouping
/// threshold for dynamic alerting). The hard ceiling of 1000 prevents nonsense
/// values while still comfortably exceeding the 100-series cardinality cap.
const MIN_GROUPED_THRESHOLD: i32 = 1;
const MAX_GROUPED_THRESHOLD: i32 = 1000;

/// The allowlisted aggregations a rule may request. Mirrors the keyword/quantile
/// forms accepted by `MetricAggregation::parse`.
pub const ALLOWED_AGGREGATIONS: &[&str] = &[
    "avg", "sum", "min", "max", "count", "rate", "p50", "p90", "p95", "p99",
];

/// The allowlisted severities, mapped to `AlarmSeverity` by the evaluator.
pub const ALLOWED_SEVERITIES: &[&str] = &["info", "warning", "critical"];

const MAX_NAME_LEN: usize = 200;
pub const MAX_METRIC_NAME_LEN: usize = 256;

/// The series name a log alert reports (ADR 108 D1). A log rule is not
/// defined on an OTel metric, but every notification, alarm payload and
/// chart axis expects a series name, so it gets one that says what it is.
/// Set by this service, never by the caller.
pub const LOG_ALERT_METRIC_NAME: &str = "logs.matched_lines";

/// The only aggregation a log alert can have: a window's matching lines are
/// counted, never averaged.
pub const LOG_ALERT_AGGREGATION: &str = "count";

/// Prefix of the series name an analytics alert reports (ADR-126 D5):
/// `analytics.visitors` or `analytics.conversions`. Set by this service.
pub const ANALYTICS_ALERT_METRIC_PREFIX: &str = "analytics.";

/// What series a rule is evaluated on (ADR 108 D1).
///
/// A log rule carries its saved search in the same value, so "a log alert
/// with nothing to count" cannot be constructed.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    utoipa::ToSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AlertSeriesSource {
    /// The OTel metric the rule names. Every rule before ADR 108.
    #[default]
    Metric,
    /// The number of log lines matching a saved search per window.
    Logs {
        /// `log_saved_searches.id`, in the rule's own project.
        saved_search_id: i32,
    },
    /// An analytics series per window (ADR-126 D5): distinct visitors, or
    /// distinct visitors converting on a goal.
    Analytics {
        series: AnalyticsSeriesKind,
        /// `analytics_goals.id` in the rule's own project; required for
        /// `conversions`, refused for `visitors`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal_id: Option<i32>,
    },
}

impl AlertSeriesSource {
    /// The stored `metric_alert_rules.source` discriminator.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Metric => "metric",
            Self::Logs { .. } => "logs",
            Self::Analytics { .. } => "analytics",
        }
    }

    /// Rebuild the source from a stored row's two columns. An unknown
    /// discriminator, or `logs` with no saved search, reads as `None` so the
    /// evaluator can skip the rule loudly instead of evaluating the wrong
    /// series.
    pub fn from_columns(source: &str, saved_search_id: Option<i32>) -> Option<Self> {
        Self::from_row(source, saved_search_id, None, None)
    }

    /// [`Self::from_columns`] with the analytics columns (ADR-126 D5). An
    /// `analytics` row with an unknown series, or a `conversions` series
    /// whose goal was deleted, reads as `None`.
    pub fn from_row(
        source: &str,
        saved_search_id: Option<i32>,
        analytics_series: Option<&str>,
        analytics_goal_id: Option<i32>,
    ) -> Option<Self> {
        match (source, saved_search_id) {
            ("metric", _) => Some(Self::Metric),
            ("logs", Some(saved_search_id)) => Some(Self::Logs { saved_search_id }),
            ("analytics", None) => {
                let series = AnalyticsSeriesKind::parse(analytics_series?)?;
                match (series, analytics_goal_id) {
                    (AnalyticsSeriesKind::Conversions, None) => None,
                    (AnalyticsSeriesKind::Visitors, Some(_)) => None,
                    (series, goal_id) => Some(Self::Analytics { series, goal_id }),
                }
            }
            _ => None,
        }
    }

    /// The source of a stored rule.
    pub fn from_model(model: &Model) -> Option<Self> {
        Self::from_row(
            &model.source,
            model.saved_search_id,
            model.analytics_series.as_deref(),
            model.analytics_goal_id,
        )
    }

    pub fn saved_search_id(self) -> Option<i32> {
        match self {
            Self::Logs { saved_search_id } => Some(saved_search_id),
            Self::Metric | Self::Analytics { .. } => None,
        }
    }

    pub fn analytics_series(self) -> Option<AnalyticsSeriesKind> {
        match self {
            Self::Analytics { series, .. } => Some(series),
            Self::Metric | Self::Logs { .. } => None,
        }
    }

    pub fn analytics_goal_id(self) -> Option<i32> {
        match self {
            Self::Analytics { goal_id, .. } => goal_id,
            Self::Metric | Self::Logs { .. } => None,
        }
    }
}

/// Validate `label_filters` pairs: at most [`MAX_LABEL_FILTERS`] pairs, each
/// key passing the OTel metric-name character allowlist `[a-zA-Z0-9_.:-]`, each
/// value at most [`MAX_LABEL_VALUE_LEN`] characters.
pub fn validate_label_filters(filters: &[(String, String)]) -> Result<(), OtelError> {
    if filters.len() > MAX_LABEL_FILTERS {
        return Err(OtelError::Validation {
            message: format!(
                "Too many label filters ({}, max {MAX_LABEL_FILTERS})",
                filters.len()
            ),
        });
    }
    for (key, value) in filters {
        if temps_metrics::validate_metric_name(key).is_err() {
            return Err(OtelError::Validation {
                message: format!(
                    "Label filter key '{key}' contains characters outside the allowed set [a-zA-Z0-9_.:-]"
                ),
            });
        }
        if value.len() > MAX_LABEL_VALUE_LEN {
            return Err(OtelError::Validation {
                message: format!(
                    "Label filter value for key '{key}' exceeds {MAX_LABEL_VALUE_LEN} characters"
                ),
            });
        }
    }
    Ok(())
}

/// Validate `group_by` keys: at most [`MAX_GROUP_BY_KEYS`] keys, each passing the
/// same OTel metric-name character allowlist as `label_filters`.
pub fn validate_group_by(group_by: &[String]) -> Result<(), OtelError> {
    if group_by.len() > MAX_GROUP_BY_KEYS {
        return Err(OtelError::Validation {
            message: format!(
                "Too many group_by keys ({}, max {MAX_GROUP_BY_KEYS})",
                group_by.len()
            ),
        });
    }
    for key in group_by {
        if temps_metrics::validate_metric_name(key).is_err() {
            return Err(OtelError::Validation {
                message: format!(
                    "group_by key '{key}' contains characters outside the allowed set [a-zA-Z0-9_.:-]"
                ),
            });
        }
    }
    Ok(())
}

/// Validate the parts of an analytics alert that differ from a metric alert
/// (ADR-126 D5): one series, counted over a bounded window, judged by a
/// static threshold or an anomaly band built from the same series.
#[allow(
    clippy::too_many_arguments,
    reason = "the rule fields an analytics series constrains, as validate_log_rule takes them"
)]
fn validate_analytics_rule(
    series: AnalyticsSeriesKind,
    goal_id: Option<i32>,
    aggregation: &str,
    window_secs: i32,
    detection_config: &DetectionConfig,
    label_filters: &[(String, String)],
    group_by: &[String],
    dynamic_alerts: bool,
) -> Result<(), OtelError> {
    match (series, goal_id) {
        (AnalyticsSeriesKind::Conversions, None) => {
            return Err(OtelError::Validation {
                message: "A conversions alert needs goal_id: the goal whose conversions it counts"
                    .to_string(),
            })
        }
        (AnalyticsSeriesKind::Visitors, Some(goal_id)) => {
            return Err(OtelError::Validation {
                message: format!(
                    "A visitors alert counts every visitor, so it takes no goal_id (got {goal_id})"
                ),
            })
        }
        _ => {}
    }
    if !label_filters.is_empty() || !group_by.is_empty() || dynamic_alerts {
        return Err(OtelError::Validation {
            message: "An analytics alert watches one series, so it takes no label_filters, no \
                      group_by keys and no per-series alerting"
                .to_string(),
        });
    }
    if aggregation.trim().to_ascii_lowercase() != LOG_ALERT_AGGREGATION {
        return Err(OtelError::Validation {
            message: format!(
                "An analytics alert counts visitors, so its aggregation must be \
                 '{LOG_ALERT_AGGREGATION}' (got '{aggregation}')"
            ),
        });
    }
    if !(ANALYTICS_ALERT_MIN_WINDOW_SECS..=ANALYTICS_ALERT_MAX_WINDOW_SECS).contains(&window_secs) {
        return Err(OtelError::Validation {
            message: format!(
                "An analytics alert's window must be between {ANALYTICS_ALERT_MIN_WINDOW_SECS} and \
                 {ANALYTICS_ALERT_MAX_WINDOW_SECS} seconds (got {window_secs})"
            ),
        });
    }
    match detection_config {
        DetectionConfig::Static(params) => {
            if !params.threshold.is_finite() || params.threshold < 0.0 {
                return Err(OtelError::Validation {
                    message: format!(
                        "An analytics alert's threshold is a number of visitors, so it must be \
                         finite and not negative (got {})",
                        params.threshold
                    ),
                });
            }
            Ok(())
        }
        DetectionConfig::Anomaly(_) => Ok(()),
        other => Err(OtelError::Validation {
            message: format!(
                "An analytics alert supports static and anomaly detectors, not '{}'",
                other.kind_str()
            ),
        }),
    }
}

/// Validate the parts of a log alert that differ from a metric alert
/// (ADR 108 D1).
///
/// Deliberately narrow in this phase. A log alert counts lines in one
/// bounded window and compares the count against a threshold:
///
/// - **Static detectors only.** An anomaly band is built from the metrics
///   store's history, which holds no log counts, so an anomaly log rule
///   would score against a baseline that does not exist.
/// - **No breakdowns.** Splitting a line count into per-label series needs
///   a grouped count the saved search does not express yet.
/// - **A bounded window.** Counting walks the log store, so the window is
///   capped rather than left to reach back arbitrarily on a small host.
/// - **A reachable threshold.** Counting stops at
///   [`LOG_ALERT_COUNT_CAP`] and reports a lower bound, so a
///   "more than the cap" rule could never fire and is refused instead of
///   silently never alerting.
fn validate_log_rule(
    aggregation: &str,
    window_secs: i32,
    detection_config: &DetectionConfig,
    label_filters: &[(String, String)],
    group_by: &[String],
    dynamic_alerts: bool,
) -> Result<(), OtelError> {
    // Stored and returned but never applied, a label filter would make the
    // rule look narrower than what it counts.
    if !label_filters.is_empty() {
        return Err(OtelError::Validation {
            message: "A log alert counts what its saved search matches, so it takes no \
                      label_filters; put the filter in the saved search instead"
                .to_string(),
        });
    }
    if aggregation.trim().to_ascii_lowercase() != LOG_ALERT_AGGREGATION {
        return Err(OtelError::Validation {
            message: format!(
                "A log alert counts matching lines, so its aggregation must be \
                 '{LOG_ALERT_AGGREGATION}' (got '{aggregation}')"
            ),
        });
    }
    if window_secs > LOG_ALERT_MAX_WINDOW_SECS {
        return Err(OtelError::Validation {
            message: format!(
                "A log alert's window must be at most {LOG_ALERT_MAX_WINDOW_SECS} seconds \
                 (got {window_secs}); counting lines reads the log store, so the window is \
                 bounded"
            ),
        });
    }
    if !group_by.is_empty() || dynamic_alerts {
        return Err(OtelError::Validation {
            message: "A log alert counts one series, so it takes no group_by keys and no \
                      per-series alerting"
                .to_string(),
        });
    }
    match detection_config {
        DetectionConfig::Static(params) => {
            if !params.threshold.is_finite() || params.threshold < 0.0 {
                return Err(OtelError::Validation {
                    message: format!(
                        "A log alert's threshold is a number of lines, so it must be finite \
                         and not negative (got {})",
                        params.threshold
                    ),
                });
            }
            let cap = LOG_ALERT_COUNT_CAP as f64;
            if matches!(params.comparator, Comparator::Gt | Comparator::Gte)
                && params.threshold >= cap
            {
                return Err(OtelError::Validation {
                    message: format!(
                        "A log alert counts at most {LOG_ALERT_COUNT_CAP} lines per window, so \
                         a threshold of {} lines could never be exceeded. Use a shorter window \
                         or a lower threshold",
                        params.threshold
                    ),
                });
            }
            Ok(())
        }
        other => Err(OtelError::Validation {
            message: format!(
                "A log alert compares a line count against a threshold, so it needs a static \
                 detector, not '{}'",
                other.kind_str()
            ),
        }),
    }
}

/// The result of [`MetricAlertService::update`].
#[derive(Debug, Clone)]
pub struct RuleUpdate {
    pub model: Model,
    /// The rule now watches a different series (source or saved search):
    /// its stored state was reset, and the caller must resolve the alarms
    /// the previous series left open.
    pub series_changed: bool,
}

/// The series name and aggregation a rule is stored with.
///
/// A metric rule keeps what the caller sent. A log rule gets
/// [`LOG_ALERT_METRIC_NAME`] and [`LOG_ALERT_AGGREGATION`], so a log alert
/// is never labelled with a metric that does not exist and never claims to
/// average anything.
fn normalize_series(
    series_source: AlertSeriesSource,
    metric_name: String,
    aggregation: String,
) -> (String, String) {
    match series_source {
        AlertSeriesSource::Metric => (metric_name, aggregation),
        AlertSeriesSource::Logs { .. } => (
            LOG_ALERT_METRIC_NAME.to_string(),
            LOG_ALERT_AGGREGATION.to_string(),
        ),
        AlertSeriesSource::Analytics { series, .. } => (
            format!("{ANALYTICS_ALERT_METRIC_PREFIX}{}", series.as_str()),
            LOG_ALERT_AGGREGATION.to_string(),
        ),
    }
}

/// Validate the cross-cutting rule fields against the allowlists and sane bounds,
/// then delegate detector-specific validation to the typed [`DetectionConfig`].
///
/// Returns [`OtelError::Validation`] on the first invalid field so the caller
/// surfaces a 400 rather than persisting an un-evaluable rule.
#[allow(clippy::too_many_arguments)]
fn validate_rule(
    name: &str,
    metric_name: &str,
    aggregation: &str,
    severity: &str,
    window_secs: i32,
    for_duration_secs: i32,
    detection_config: &DetectionConfig,
    label_filters: &[(String, String)],
    group_by: &[String],
    dynamic_alerts: bool,
    max_series: i32,
    grouped_notification_threshold: i32,
    series_source: AlertSeriesSource,
) -> Result<(), OtelError> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err(OtelError::Validation {
            message: "Alert rule name cannot be empty".to_string(),
        });
    }
    if trimmed_name.len() > MAX_NAME_LEN {
        return Err(OtelError::Validation {
            message: format!("Alert rule name exceeds {MAX_NAME_LEN} characters"),
        });
    }
    // A log rule has no metric: its series is the count of lines matching a
    // saved search, and this service names it (`LOG_ALERT_METRIC_NAME`), so
    // a caller cannot label a log alert with a misleading metric.
    let is_metric_rule = matches!(series_source, AlertSeriesSource::Metric);
    let trimmed_metric = metric_name.trim();
    match series_source {
        AlertSeriesSource::Logs { .. } => validate_log_rule(
            aggregation,
            window_secs,
            detection_config,
            label_filters,
            group_by,
            dynamic_alerts,
        )?,
        AlertSeriesSource::Analytics { series, goal_id } => validate_analytics_rule(
            series,
            goal_id,
            aggregation,
            window_secs,
            detection_config,
            label_filters,
            group_by,
            dynamic_alerts,
        )?,
        AlertSeriesSource::Metric if trimmed_metric.is_empty() => {
            return Err(OtelError::Validation {
                message: "Alert rule metric_name cannot be empty (required unless the rule's source is a saved log search or an analytics series)"
                    .to_string(),
            });
        }
        AlertSeriesSource::Metric => {}
    }
    if is_metric_rule {
        if trimmed_metric.len() > MAX_METRIC_NAME_LEN {
            return Err(OtelError::Validation {
                message: format!("Alert rule metric_name exceeds {MAX_METRIC_NAME_LEN} characters"),
            });
        }
        // Same allowlist the label-filter and group_by keys already use. Length
        // alone was not enough: `metric_name` is interpolated into the alert
        // summary prompt (`purpose: alert.summary`), and when the configured
        // summary provider is an agent CLI that prompt is handed to a host
        // process. A metric name is a machine identifier, so restricting it to
        // `[a-zA-Z0-9_.:-]` costs nothing and removes the injection surface
        // (newlines, quotes and instruction-shaped prose can no longer appear).
        if temps_metrics::validate_metric_name(trimmed_metric).is_err() {
            return Err(OtelError::Validation {
                message: format!(
                    "Alert rule metric_name '{trimmed_metric}' contains characters outside the \
                 allowed set [a-zA-Z0-9_.:-]"
                ),
            });
        }
    }
    let agg = aggregation.trim().to_ascii_lowercase();
    if !ALLOWED_AGGREGATIONS.contains(&agg.as_str()) {
        return Err(OtelError::Validation {
            message: format!(
                "Invalid aggregation '{}' (allowed: {})",
                aggregation,
                ALLOWED_AGGREGATIONS.join(", ")
            ),
        });
    }
    let sev = severity.trim().to_ascii_lowercase();
    if !ALLOWED_SEVERITIES.contains(&sev.as_str()) {
        return Err(OtelError::Validation {
            message: format!(
                "Invalid severity '{}' (allowed: {})",
                severity,
                ALLOWED_SEVERITIES.join(", ")
            ),
        });
    }
    if window_secs <= 0 {
        return Err(OtelError::Validation {
            message: "window_secs must be greater than 0".to_string(),
        });
    }
    if for_duration_secs <= 0 {
        return Err(OtelError::Validation {
            message: "for_duration_secs must be greater than 0".to_string(),
        });
    }
    // Detector-specific invariants (threshold finiteness for static rules; the
    // not-yet-supported guard for anomaly/forecast/outlier/auto_watch).
    detection_config.validate()?;
    validate_label_filters(label_filters)?;
    validate_group_by(group_by)?;
    if !(MIN_MAX_SERIES..=MAX_MAX_SERIES).contains(&max_series) {
        return Err(OtelError::Validation {
            message: format!(
                "max_series must be between {MIN_MAX_SERIES} and {MAX_MAX_SERIES} (got {max_series})"
            ),
        });
    }
    if !(MIN_GROUPED_THRESHOLD..=MAX_GROUPED_THRESHOLD).contains(&grouped_notification_threshold) {
        return Err(OtelError::Validation {
            message: format!(
                "grouped_notification_threshold must be between {MIN_GROUPED_THRESHOLD} and {MAX_GROUPED_THRESHOLD} (got {grouped_notification_threshold})"
            ),
        });
    }
    // Per-series ("dynamic") alerting is supported for static AND anomaly
    // detectors (each series gets its own independently-scoped, independently-
    // cached baseline). Forecast/outlier/auto_watch remain genuinely unsupported
    // per-series — those are already rejected wholesale by
    // `detection_config.validate()` above (regardless of `dynamic_alerts`), but
    // this guard keeps a clear, dynamic-specific error should any of them ever
    // become evaluable in aggregate before their per-series design lands.
    if dynamic_alerts
        && !matches!(
            detection_config,
            DetectionConfig::Static(_) | DetectionConfig::Anomaly(_)
        )
    {
        return Err(OtelError::Validation {
            message: format!(
                "dynamic_alerts is only supported for static and anomaly detectors, not '{}'",
                detection_config.kind_str()
            ),
        });
    }
    Ok(())
}

/// Service managing CRUD over `metric_alert_rules`, plus evaluator support.
pub struct MetricAlertService {
    db: Arc<DatabaseConnection>,
}

impl MetricAlertService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// A log rule may only count a saved search of its own project, and a
    /// conversions rule only a goal of its own project.
    ///
    /// The evaluator's lookups are project-scoped too, so a foreign id could
    /// never read another project's data; this refuses it at write time
    /// instead of storing a rule that silently never evaluates.
    ///
    /// It runs on `conn`, so `update` reuses the connection its transaction
    /// already holds instead of taking a second one from the pool.
    async fn ensure_source_in_project<C: sea_orm::ConnectionTrait>(
        conn: &C,
        project_id: i32,
        source: AlertSeriesSource,
    ) -> Result<(), OtelError> {
        use temps_entities::{analytics_goals, log_saved_searches};
        if let Some(goal_id) = source.analytics_goal_id() {
            let found = analytics_goals::Entity::find_by_id(goal_id)
                .filter(analytics_goals::Column::ProjectId.eq(project_id))
                .count(conn)
                .await?;
            if found == 0 {
                return Err(OtelError::Validation {
                    message: format!(
                        "Analytics goal {goal_id} not found in project {project_id}; a conversions \
                         alert can only count a goal of its own project"
                    ),
                });
            }
        }
        let Some(saved_search_id) = source.saved_search_id() else {
            return Ok(());
        };
        let found = log_saved_searches::Entity::find_by_id(saved_search_id)
            .filter(log_saved_searches::Column::ProjectId.eq(project_id))
            .count(conn)
            .await?;
        if found == 0 {
            return Err(OtelError::Validation {
                message: format!(
                    "Saved log search {saved_search_id} not found in project {project_id}; a log \
                     alert can only count a saved search of its own project"
                ),
            });
        }
        Ok(())
    }

    /// List rules for a project, newest first, paginated.
    ///
    /// Returns `(items, total)` where `total` is the unpaginated count.
    pub async fn list(
        &self,
        project_id: i32,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<(Vec<Model>, u64), OtelError> {
        let page = temps_core::pagination::clamp_page(page);
        let page_size = temps_core::pagination::clamp_page_size(page_size);
        let paginator = Entity::find()
            .filter(Column::ProjectId.eq(project_id))
            .order_by_desc(Column::CreatedAt)
            .paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let items = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;
        Ok((items, total))
    }

    /// Create a rule. Validates every field before persisting. `last_state`
    /// defaults to `unknown` via the DB default.
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        project_id: i32,
        name: String,
        metric_name: String,
        aggregation: String,
        detection_config: DetectionConfig,
        window_secs: i32,
        for_duration_secs: i32,
        severity: String,
        enabled: bool,
        label_filters: Vec<(String, String)>,
        group_by: Vec<String>,
        dynamic_alerts: bool,
        max_series: i32,
        grouped_notification_threshold: i32,
        series_source: AlertSeriesSource,
    ) -> Result<Model, OtelError> {
        // A log rule's series name and aggregation are ours to set, not the
        // caller's: there is no metric behind them.
        let (metric_name, aggregation) = normalize_series(series_source, metric_name, aggregation);
        validate_rule(
            &name,
            &metric_name,
            &aggregation,
            &severity,
            window_secs,
            for_duration_secs,
            &detection_config,
            &label_filters,
            &group_by,
            dynamic_alerts,
            max_series,
            grouped_notification_threshold,
            series_source,
        )?;
        Self::ensure_source_in_project(self.db.as_ref(), project_id, series_source).await?;

        let model = ActiveModel {
            project_id: Set(project_id),
            name: Set(name.trim().to_string()),
            metric_name: Set(metric_name.trim().to_string()),
            aggregation: Set(aggregation.trim().to_ascii_lowercase()),
            source: Set(series_source.as_str().to_string()),
            saved_search_id: Set(series_source.saved_search_id()),
            analytics_series: Set(series_source
                .analytics_series()
                .map(|s| s.as_str().to_string())),
            analytics_goal_id: Set(series_source.analytics_goal_id()),
            detection_kind: Set(detection_config.kind_str().to_string()),
            detection_config: Set(detection_config.to_value()?),
            window_secs: Set(window_secs),
            for_duration_secs: Set(for_duration_secs),
            severity: Set(severity.trim().to_ascii_lowercase()),
            enabled: Set(enabled),
            label_filters: Set(serde_json::to_value(&label_filters)?),
            group_by: Set(serde_json::to_value(&group_by)?),
            dynamic_alerts: Set(dynamic_alerts),
            max_series: Set(max_series),
            grouped_notification_threshold: Set(grouped_notification_threshold),
            ..Default::default()
        };

        // Count and insert under a lock on the project row so concurrent
        // creations for one project serialize and cannot overshoot the limit.
        let txn = self.db.begin().await?;
        if temps_entities::projects::Entity::find_by_id(project_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .is_none()
        {
            txn.rollback().await?;
            return Err(OtelError::ProjectNotFound { project_id });
        }
        let existing = Entity::find()
            .filter(Column::ProjectId.eq(project_id))
            .filter(Column::EnvironmentId.is_null())
            .count(&txn)
            .await?;
        if existing >= MAX_METRIC_ALERT_RULES_PER_PROJECT {
            txn.rollback().await?;
            return Err(OtelError::MetricAlertLimitReached {
                project_id,
                existing,
                limit: MAX_METRIC_ALERT_RULES_PER_PROJECT,
            });
        }
        let model = model.insert(&txn).await?;
        txn.commit().await?;
        Ok(model)
    }

    /// Fetch a single rule by id, SCOPED to `project_id`.
    ///
    /// Filtering by project_id (not a bare primary key) prevents a caller
    /// operating in one project from reading another project's rule by guessing
    /// its id (cross-tenant IDOR).
    pub async fn get(&self, project_id: i32, id: i32) -> Result<Model, OtelError> {
        Entity::find_by_id(id)
            .filter(Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(OtelError::MetricAlertNotFound { rule_id: id })
    }

    /// Update a rule (scoped to `project_id`). Validates any supplied fields by
    /// merging them onto the existing row and running the full validator.
    #[allow(clippy::too_many_arguments)]
    pub async fn update(
        &self,
        project_id: i32,
        id: i32,
        name: Option<String>,
        metric_name: Option<String>,
        aggregation: Option<String>,
        detection_config: Option<DetectionConfig>,
        window_secs: Option<i32>,
        for_duration_secs: Option<i32>,
        severity: Option<String>,
        enabled: Option<bool>,
        label_filters: Option<Vec<(String, String)>>,
        group_by: Option<Vec<String>>,
        dynamic_alerts: Option<bool>,
        max_series: Option<i32>,
        grouped_notification_threshold: Option<i32>,
        series_source: Option<AlertSeriesSource>,
    ) -> Result<RuleUpdate, OtelError> {
        // Read, validate and write under a lock on the row, so a concurrent
        // update reads this one's result instead of writing back the values
        // it read before (a severity-only edit must not undo a source change).
        let txn = self.db.begin().await?;
        let Some(existing) = Entity::find_by_id(id)
            .filter(Column::ProjectId.eq(project_id))
            .lock_exclusive()
            .one(&txn)
            .await?
        else {
            txn.rollback().await?;
            return Err(OtelError::MetricAlertNotFound { rule_id: id });
        };

        // Validate the merged effective field set so partial updates can't leave
        // the row in an un-evaluable state. A detector is replaced wholesale: the
        // supplied config, or the existing one decoded from the stored blob.
        let eff_name = name.clone().unwrap_or_else(|| existing.name.clone());
        let eff_metric = metric_name
            .clone()
            .unwrap_or_else(|| existing.metric_name.clone());
        let eff_agg = aggregation
            .clone()
            .unwrap_or_else(|| existing.aggregation.clone());
        let eff_sev = severity
            .clone()
            .unwrap_or_else(|| existing.severity.clone());
        let eff_window = window_secs.unwrap_or(existing.window_secs);
        let eff_for = for_duration_secs.unwrap_or(existing.for_duration_secs);
        let eff_config = match &detection_config {
            Some(c) => c.clone(),
            None => DetectionConfig::from_value(&existing.detection_config)?,
        };
        let eff_filters: Vec<(String, String)> = match &label_filters {
            Some(f) => f.clone(),
            None => serde_json::from_value(existing.label_filters.clone()).unwrap_or_default(),
        };
        let eff_group_by: Vec<String> = match &group_by {
            Some(g) => g.clone(),
            None => serde_json::from_value(existing.group_by.clone()).unwrap_or_default(),
        };
        let eff_dynamic = dynamic_alerts.unwrap_or(existing.dynamic_alerts);
        let eff_max_series = max_series.unwrap_or(existing.max_series);
        let eff_grouped_threshold =
            grouped_notification_threshold.unwrap_or(existing.grouped_notification_threshold);
        // An unreadable stored source (a `logs` row whose saved search id
        // went missing) is refused rather than silently re-validated as a
        // metric rule, which would let an update "fix" it into a rule that
        // watches a metric nobody asked for.
        let eff_source = match series_source {
            Some(source) => source,
            None => AlertSeriesSource::from_model(&existing).ok_or_else(|| OtelError::Validation {
                message: format!(
                    "Alert rule {id} has source '{}' with saved_search_id {:?}, analytics_series \
                     {:?} and analytics_goal_id {:?}, which is not a series this binary can \
                     evaluate (a deleted goal or saved search); set the source explicitly to repair it",
                    existing.source,
                    existing.saved_search_id,
                    existing.analytics_series,
                    existing.analytics_goal_id
                ),
            })?,
        };
        // A log rule's stored metric name is the placeholder this service
        // gives it. Becoming a metric rule must name the metric to watch, or
        // the rule would quietly query that placeholder.
        let was_derived_rule = existing.saved_search_id.is_some() || existing.source != "metric";
        if was_derived_rule
            && matches!(eff_source, AlertSeriesSource::Metric)
            && metric_name
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
        {
            txn.rollback().await?;
            return Err(OtelError::Validation {
                message: format!(
                    "Alert rule {id} counts a saved log search or an analytics series; switching it \
                     to a metric needs metric_name (and aggregation) for the metric to watch"
                ),
            });
        }
        let (eff_metric, eff_agg) = normalize_series(eff_source, eff_metric, eff_agg);
        validate_rule(
            &eff_name,
            &eff_metric,
            &eff_agg,
            &eff_sev,
            eff_window,
            eff_for,
            &eff_config,
            &eff_filters,
            &eff_group_by,
            eff_dynamic,
            eff_max_series,
            eff_grouped_threshold,
            eff_source,
        )?;
        if series_source.is_some() {
            Self::ensure_source_in_project(&txn, project_id, eff_source).await?;
        }

        // A rule that now watches a different series (another source or
        // saved search) starts from a clean state: the previous series' verdict
        // and per-series snapshot say nothing about the new one. The caller
        // resolves the alarms the old series left open.
        let series_changed = existing.source != eff_source.as_str()
            || existing.saved_search_id != eff_source.saved_search_id()
            || existing.analytics_series.as_deref()
                != eff_source.analytics_series().map(|s| s.as_str())
            || existing.analytics_goal_id != eff_source.analytics_goal_id();
        let mut active: ActiveModel = existing.into();
        if series_changed {
            active.last_state = Set("ok".to_string());
            active.last_value = Set(None);
            active.series_states = Set(serde_json::json!({}));
            active.last_dropped_series_count = Set(0);
        }
        // The source is set from the merged value either way: a rule that
        // becomes a log rule must get its saved search, and one that becomes
        // a metric rule must lose it, or the two columns disagree.
        active.source = Set(eff_source.as_str().to_string());
        active.saved_search_id = Set(eff_source.saved_search_id());
        active.analytics_series = Set(eff_source
            .analytics_series()
            .map(|s| s.as_str().to_string()));
        active.analytics_goal_id = Set(eff_source.analytics_goal_id());
        active.metric_name = Set(eff_metric.trim().to_string());
        active.aggregation = Set(eff_agg.trim().to_ascii_lowercase());
        if let Some(n) = name {
            active.name = Set(n.trim().to_string());
        }
        // `metric_name` and `aggregation` were applied above through the
        // merged values, which a log rule overrides with its own series.
        if let Some(c) = detection_config {
            active.detection_kind = Set(c.kind_str().to_string());
            active.detection_config = Set(c.to_value()?);
        }
        if let Some(w) = window_secs {
            active.window_secs = Set(w);
        }
        if let Some(f) = for_duration_secs {
            active.for_duration_secs = Set(f);
        }
        if let Some(s) = severity {
            active.severity = Set(s.trim().to_ascii_lowercase());
        }
        if let Some(e) = enabled {
            active.enabled = Set(e);
        }
        if let Some(lf) = label_filters {
            active.label_filters = Set(serde_json::to_value(&lf)?);
        }
        if let Some(gb) = group_by {
            active.group_by = Set(serde_json::to_value(&gb)?);
        }
        if let Some(d) = dynamic_alerts {
            active.dynamic_alerts = Set(d);
        }
        if let Some(ms) = max_series {
            active.max_series = Set(ms);
        }
        if let Some(gt) = grouped_notification_threshold {
            active.grouped_notification_threshold = Set(gt);
        }
        let model = active.update(&txn).await?;
        txn.commit().await?;
        Ok(RuleUpdate {
            model,
            series_changed,
        })
    }

    /// Whether `evaluated` is still the rule's current configuration: the
    /// row exists and its `config_revision` is the one the evaluation read.
    /// Asked just before an alarm is opened, so an edit made while the
    /// series was being read does not page anyone with the old verdict.
    pub async fn is_current(&self, evaluated: &Model) -> Result<bool, OtelError> {
        let found = Entity::find_by_id(evaluated.id)
            .filter(Column::ConfigRevision.eq(evaluated.config_revision))
            .count(self.db.as_ref())
            .await?;
        Ok(found > 0)
    }

    /// Persist an evaluation only while the rule still has the configuration
    /// the evaluation read: the same `config_revision` (bumped by any edit
    /// that changes a verdict, a threshold included) and the same series.
    /// Returns `false` when the rule changed underneath the tick, so its
    /// result is stale and must not be written over the newer
    /// configuration's state.
    pub async fn persist_evaluation_if_current(
        &self,
        evaluated: &Model,
        last_state: &str,
        last_value: Option<f64>,
        last_evaluated_at: DateTime<Utc>,
    ) -> Result<bool, OtelError> {
        let saved_search = match evaluated.saved_search_id {
            Some(id) => Column::SavedSearchId.eq(id),
            None => Column::SavedSearchId.is_null(),
        };
        let result = Entity::update_many()
            .col_expr(
                Column::LastState,
                sea_orm::sea_query::Expr::value(last_state),
            )
            .col_expr(
                Column::LastValue,
                sea_orm::sea_query::Expr::value(last_value),
            )
            .col_expr(
                Column::LastEvaluatedAt,
                sea_orm::sea_query::Expr::value(last_evaluated_at),
            )
            .col_expr(
                Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(Column::Id.eq(evaluated.id))
            .filter(Column::ConfigRevision.eq(evaluated.config_revision))
            .filter(Column::Source.eq(evaluated.source.clone()))
            .filter(saved_search)
            .filter(Column::MetricName.eq(evaluated.metric_name.clone()))
            .filter(Column::Aggregation.eq(evaluated.aggregation.clone()))
            .exec(self.db.as_ref())
            .await?;
        Ok(result.rows_affected > 0)
    }

    /// Delete a rule (scoped to `project_id`). Returns
    /// [`OtelError::MetricAlertNotFound`] when no matching row was removed.
    pub async fn delete(&self, project_id: i32, id: i32) -> Result<(), OtelError> {
        let result = Entity::delete_many()
            .filter(Column::Id.eq(id))
            .filter(Column::ProjectId.eq(project_id))
            .exec(self.db.as_ref())
            .await?;
        if result.rows_affected == 0 {
            return Err(OtelError::MetricAlertNotFound { rule_id: id });
        }
        Ok(())
    }

    // ── Evaluator support ───────────────────────────────────────────

    /// All enabled rules across all projects, for the background evaluator scan.
    pub async fn list_enabled(&self) -> Result<Vec<Model>, OtelError> {
        let rules = Entity::find()
            .filter(Column::Enabled.eq(true))
            .all(self.db.as_ref())
            .await?;
        Ok(rules)
    }

    /// Persist the evaluator's observed state for a rule. Loads by id (no project
    /// scope — the evaluator already holds the rule it loaded via `list_enabled`)
    /// and records the three evaluation columns.
    pub async fn persist_evaluation(
        &self,
        id: i32,
        last_state: &str,
        last_value: Option<f64>,
        last_evaluated_at: DateTime<Utc>,
    ) -> Result<(), OtelError> {
        let existing = Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .ok_or(OtelError::MetricAlertNotFound { rule_id: id })?;
        let mut active: ActiveModel = existing.into();
        active.last_state = Set(last_state.to_string());
        active.last_value = Set(last_value);
        active.last_evaluated_at = Set(Some(last_evaluated_at));
        active.update(self.db.as_ref()).await?;
        Ok(())
    }

    /// Persist a DYNAMIC (per-series) rule's evaluation: the aggregate-view columns
    /// (`last_state`/`last_value`/`last_evaluated_at`, as
    /// [`Self::persist_evaluation_if_current`]) PLUS the full per-series snapshot
    /// (`series_states`) and the latest tick's cardinality-cap drop count
    /// (`last_dropped_series_count`). The static/aggregate path keeps using the
    /// narrower write, so those two columns stay at their DB defaults (`{}` /
    /// `0`) for non-dynamic rules.
    ///
    /// Written only while the rule's `config_revision` is the one the tick
    /// read; returns `false` otherwise, so a tick that read the old
    /// configuration never overwrites the state an edit reset.
    #[allow(
        clippy::too_many_arguments,
        reason = "one guarded UPDATE of the rule row; each argument is a column it writes"
    )]
    pub async fn persist_dynamic_evaluation_if_current(
        &self,
        evaluated: &Model,
        last_state: &str,
        last_value: Option<f64>,
        last_evaluated_at: DateTime<Utc>,
        series_states: serde_json::Value,
        dropped_series_count: i32,
    ) -> Result<bool, OtelError> {
        use sea_orm::sea_query::Expr;
        let result = Entity::update_many()
            .col_expr(Column::LastState, Expr::value(last_state))
            .col_expr(Column::LastValue, Expr::value(last_value))
            .col_expr(Column::LastEvaluatedAt, Expr::value(last_evaluated_at))
            .col_expr(Column::SeriesStates, Expr::value(series_states))
            .col_expr(
                Column::LastDroppedSeriesCount,
                Expr::value(dropped_series_count),
            )
            .col_expr(Column::UpdatedAt, Expr::value(Utc::now()))
            .filter(Column::Id.eq(evaluated.id))
            .filter(Column::ConfigRevision.eq(evaluated.config_revision))
            .exec(self.db.as_ref())
            .await?;
        Ok(result.rows_affected > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detectors::{Comparator, StaticParams};
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
    use std::collections::BTreeMap;
    use temps_core::DBDateTime;

    /// A valid static detector config for test rules.
    fn static_cfg() -> DetectionConfig {
        DetectionConfig::Static(StaticParams {
            comparator: Comparator::Gt,
            threshold: 500.0,
        })
    }

    /// Build a MockRow representing a `COUNT(*) AS num_items` result for the
    /// sea-orm paginator. `num_items()` reads `try_get::<i64>("", "num_items")`.
    fn count_row(n: i64) -> BTreeMap<String, Value> {
        let mut m = BTreeMap::new();
        m.insert("num_items".to_string(), Value::BigInt(Some(n)));
        m
    }

    fn sample_model(id: i32) -> Model {
        let now: DBDateTime = chrono::Utc::now();
        Model {
            id,
            project_id: 7,
            environment_id: None,
            name: "High latency".to_string(),
            metric_name: "http.server.duration".to_string(),
            aggregation: "p95".to_string(),
            detection_kind: "static".to_string(),
            detection_config: serde_json::json!({
                "kind": "static", "comparator": "gt", "threshold": 500.0
            }),
            label_filters: serde_json::json!([]),
            group_by: serde_json::json!([]),
            dynamic_alerts: false,
            max_series: 20,
            grouped_notification_threshold: 5,
            window_secs: 300,
            for_duration_secs: 120,
            severity: "warning".to_string(),
            enabled: true,
            last_state: "unknown".to_string(),
            last_value: None,
            series_states: serde_json::json!({}),
            last_dropped_series_count: 0,
            config_revision: 0,
            last_evaluated_at: None,
            source: "metric".to_string(),
            saved_search_id: None,
            analytics_series: None,
            analytics_goal_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// The input clears validation. Persisting needs a real project row,
    /// which the mock database does not provide, so only a validation
    /// rejection counts as failure here; persistence and the per-project limit
    /// are covered by `create_persists_and_stops_at_the_per_project_limit`.
    fn assert_passes_validation(result: Result<Model, OtelError>) {
        assert!(
            !matches!(result, Err(OtelError::Validation { .. })),
            "rejected by validation: {result:?}"
        );
    }

    async fn create_rule(
        service: &MetricAlertService,
        project_id: i32,
        name: &str,
    ) -> Result<Model, OtelError> {
        service
            .create(
                project_id,
                name.to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec![],
                false,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await
    }

    /// Creation persists a valid rule, stops at the per-project limit for
    /// API-created rules (#1210), ignores `.temps.yaml` rules in that count,
    /// and reports a missing project as not found.
    #[tokio::test]
    async fn create_persists_and_stops_at_the_per_project_limit() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping metric alert limit test: {error}");
                return;
            }
            Err(error) => panic!("metric alert limit test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let now = chrono::Utc::now();
        let project = temps_entities::projects::ActiveModel {
            name: Set("Metric alerts".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set(format!("metric-alerts-{}", uuid::Uuid::new_v4())),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let environment = temps_entities::environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set(format!("metric-alerts-{}", project.id)),
            host: Set(format!("metric-alerts-{}.local", project.id)),
            upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert environment");
        let service = MetricAlertService::new(db.clone());

        let first = create_rule(&service, project.id, "High latency")
            .await
            .expect("valid rule is created");
        assert_eq!(first.project_id, project.id);
        assert_eq!(first.detection_kind, "static");
        assert_eq!(first.environment_id, None);

        for n in 1..MAX_METRIC_ALERT_RULES_PER_PROJECT {
            create_rule(&service, project.id, &format!("Rule {n}"))
                .await
                .expect("rules under the limit are created");
        }
        // A config-as-code rule is bounded by the reconciler, not this limit.
        let mut yaml_rule: ActiveModel = first.clone().into();
        yaml_rule.id = sea_orm::ActiveValue::NotSet;
        yaml_rule.environment_id = Set(Some(environment.id));
        yaml_rule.name = Set("From .temps.yaml".to_string());
        yaml_rule
            .insert(db.as_ref())
            .await
            .expect("insert yaml rule");

        let over = create_rule(&service, project.id, "One too many").await;
        assert!(
            matches!(
                over,
                Err(OtelError::MetricAlertLimitReached {
                    project_id,
                    existing: 100,
                    limit: 100,
                }) if project_id == project.id
            ),
            "{over:?}"
        );

        let missing = create_rule(&service, project.id + 100_000, "Orphan").await;
        assert!(
            matches!(missing, Err(OtelError::ProjectNotFound { .. })),
            "{missing:?}"
        );
    }

    /// An operator may run with one database connection. Switching a rule to
    /// a saved search checks the search inside the update's transaction, on
    /// the connection it already holds, instead of waiting for a second one.
    #[tokio::test]
    async fn switching_to_a_saved_search_works_on_a_single_connection_pool() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping single-pool metric alert test: {error}");
                return;
            }
            Err(error) => panic!("single-pool metric alert test database setup failed: {error}"),
        };
        let mut options = sea_orm::ConnectOptions::new(test_db.database_url.clone());
        options
            .max_connections(1)
            .min_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(5));
        let single = Arc::new(
            sea_orm::Database::connect(options)
                .await
                .expect("single-connection pool"),
        );
        let now = chrono::Utc::now();
        let project = temps_entities::projects::ActiveModel {
            name: Set("Single pool".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set(format!("single-pool-{}", uuid::Uuid::new_v4())),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(single.as_ref())
        .await
        .expect("insert project");
        let search = temps_entities::log_saved_searches::ActiveModel {
            project_id: Set(project.id),
            name: Set("Errors".to_string()),
            query: Set(serde_json::json!({})),
            time_range: Set("1h".to_string()),
            pinned: Set(false),
            ..Default::default()
        }
        .insert(single.as_ref())
        .await
        .expect("insert saved search");
        let service = MetricAlertService::new(single);
        let rule = create_rule(&service, project.id, "Latency")
            .await
            .expect("metric rule");

        let update = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            service.update(
                project.id,
                rule.id,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(AlertSeriesSource::Logs {
                    saved_search_id: search.id,
                }),
            ),
        )
        .await
        .expect("the update finishes")
        .expect("the rule switches to the saved search");
        assert!(update.series_changed);
        assert_eq!(update.model.saved_search_id, Some(search.id));
    }

    #[tokio::test]
    async fn test_create_empty_name_validation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service
            .create(
                7,
                "   ".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec![],
                false,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_create_bad_aggregation_validation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "median".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec![],
                false,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_create_unsupported_kind_rejected() {
        // Forecast/outlier/auto_watch detectors are typed/schema-present but not
        // yet evaluable, so creation is rejected with a Validation error.
        // (Anomaly IS now supported — see the detectors module tests.)
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let forecast = DetectionConfig::from_value(&serde_json::json!({
            "kind": "forecast", "forecast_horizon_secs": 3600, "comparator": "gt", "threshold": 1.0
        }))
        .expect("forecast config parses");
        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                forecast,
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec![],
                false,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_create_zero_window_validation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                0,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec![],
                false,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_get_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service.get(7, 999).await;
        assert!(matches!(
            result.unwrap_err(),
            OtelError::MetricAlertNotFound { rule_id: 999 }
        ));
    }

    #[tokio::test]
    async fn test_update_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service
            .update(
                7,
                999,
                Some("New Name".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await;
        assert!(matches!(
            result.unwrap_err(),
            OtelError::MetricAlertNotFound { rule_id: 999 }
        ));
    }

    #[tokio::test]
    async fn test_delete_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service.delete(7, 999).await;
        assert!(matches!(
            result.unwrap_err(),
            OtelError::MetricAlertNotFound { rule_id: 999 }
        ));
    }

    #[tokio::test]
    async fn test_delete_success() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service.delete(7, 1).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_list_pagination_caps_page_size() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![count_row(2)]])
            .append_query_results(vec![vec![sample_model(1), sample_model(2)]])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service.list(7, Some(1), Some(10_000)).await;
        assert!(result.is_ok());
        let (items, total) = result.unwrap();
        assert_eq!(total, 2);
        assert_eq!(items.len(), 2);
    }

    #[tokio::test]
    async fn test_list_serves_a_zero_page_size_without_panicking() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![count_row(0)]])
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));
        let (items, total) = service
            .list(7, Some(0), Some(0))
            .await
            .expect("a zero page and page size are served");
        assert_eq!((items.len(), total), (0, 0));
    }

    #[tokio::test]
    async fn test_list_enabled() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_model(1), sample_model(2)]])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let rules = service.list_enabled().await.unwrap();
        assert_eq!(rules.len(), 2);
    }

    #[tokio::test]
    async fn test_persist_evaluation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // get-by-id load, then the update returns the row again
            .append_query_results(vec![vec![sample_model(1)]])
            .append_query_results(vec![vec![sample_model(1)]])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service
            .persist_evaluation(1, "firing", Some(600.0), chrono::Utc::now())
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_label_filters_too_many_rejected() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let too_many: Vec<(String, String)> = (0..11)
            .map(|i| (format!("key{i}"), format!("val{i}")))
            .collect();
        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                too_many,
                vec![],
                false,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_label_filters_invalid_key_rejected() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![("bad key!".to_string(), "value".to_string())],
                vec![],
                false,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_label_filters_value_too_long_rejected() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let long_value = "x".repeat(501);
        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![("region".to_string(), long_value)],
                vec![],
                false,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_label_filters_valid_passes_validation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_model(1)]])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![
                    ("region".to_string(), "eu-west".to_string()),
                    ("endpoint".to_string(), "/checkout".to_string()),
                ],
                vec![],
                false,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert_passes_validation(result);
    }

    #[tokio::test]
    async fn test_group_by_too_many_keys_rejected() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec!["a".to_string(), "b".to_string(), "c".to_string()],
                false,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_group_by_invalid_key_rejected() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec!["bad key!".to_string()],
                false,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_max_series_out_of_range_rejected() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        // 0 is below MIN_MAX_SERIES.
        let too_low = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec!["endpoint".to_string()],
                true,
                0,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(too_low.unwrap_err(), OtelError::Validation { .. }));

        // 101 is above the hard cap of 100.
        let too_high = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec!["endpoint".to_string()],
                true,
                101,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(
            too_high.unwrap_err(),
            OtelError::Validation { .. }
        ));
    }

    #[tokio::test]
    async fn test_dynamic_alerts_with_anomaly_accepted() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_model(1)]])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        // Robust anomaly + dynamic (per-series) alerting is now supported: each
        // series gets its own independently-scoped baseline (ADR-026 follow-up).
        let anomaly =
            DetectionConfig::from_value(&serde_json::json!({ "kind": "anomaly" })).unwrap();
        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                anomaly,
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec!["endpoint".to_string()],
                true,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert_passes_validation(result);
    }

    #[tokio::test]
    async fn test_dynamic_alerts_with_forecast_rejected() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        // Forecast (like outlier/auto_watch) remains genuinely unsupported both in
        // aggregate AND per-series, so combining it with dynamic_alerts is rejected.
        let forecast = DetectionConfig::from_value(&serde_json::json!({
            "kind": "forecast", "forecast_horizon_secs": 3600, "comparator": "gt", "threshold": 1.0
        }))
        .expect("forecast config parses");
        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                forecast,
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec!["endpoint".to_string()],
                true,
                20,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_dynamic_static_valid_passes() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_model(1)]])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec!["endpoint".to_string(), "region".to_string()],
                true,
                50,
                5,
                AlertSeriesSource::Metric,
            )
            .await;
        assert_passes_validation(result);
    }

    #[tokio::test]
    async fn test_grouped_notification_threshold_valid_passes() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_model(1)]])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        // In-range custom threshold (1..=1000) is accepted.
        let result = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec!["endpoint".to_string()],
                true,
                20,
                250,
                AlertSeriesSource::Metric,
            )
            .await;
        assert_passes_validation(result);
    }

    #[tokio::test]
    async fn test_grouped_notification_threshold_out_of_range_rejected() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricAlertService::new(Arc::new(db));

        // 0 is below MIN_GROUPED_THRESHOLD.
        let too_low = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec!["endpoint".to_string()],
                true,
                20,
                0,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(too_low.unwrap_err(), OtelError::Validation { .. }));

        // 1001 is above the hard ceiling of 1000.
        let too_high = service
            .create(
                7,
                "Rule".to_string(),
                "http.server.duration".to_string(),
                "p95".to_string(),
                static_cfg(),
                300,
                120,
                "warning".to_string(),
                true,
                vec![],
                vec!["endpoint".to_string()],
                true,
                20,
                1001,
                AlertSeriesSource::Metric,
            )
            .await;
        assert!(matches!(
            too_high.unwrap_err(),
            OtelError::Validation { .. }
        ));
    }

    #[tokio::test]
    async fn test_persist_dynamic_evaluation() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([
                    MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 0,
                    },
                ])
                .into_connection(),
        );
        let service = MetricAlertService::new(db.clone());

        let series_states = serde_json::json!({
            "method=GET": {"state": "firing", "value": 12.5, "alarm_id": 259},
            "method=POST": {"state": "ok", "value": 3.1, "alarm_id": null},
        });
        let mut evaluated = sample_model(1);
        evaluated.config_revision = 4;
        let persist = |states: serde_json::Value| {
            service.persist_dynamic_evaluation_if_current(
                &evaluated,
                "firing",
                Some(12.5),
                chrono::Utc::now(),
                states,
                2,
            )
        };
        assert!(persist(series_states.clone()).await.expect("written"));
        assert!(
            !persist(series_states).await.expect("refused"),
            "an edited rule refuses the stale snapshot"
        );
        drop(service);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("sole owner")
                .into_transaction_log()
        )
        .replace(['\\', '"'], "");
        assert!(log.contains("config_revision = $"), "guarded: {log}");
        assert!(
            log.contains("BigInt(Some(4))"),
            "by the read revision: {log}"
        );
    }

    // ── Log alerts (ADR 108 D1) ─────────────────────────────────────────

    /// A log rule's validator input: the fields a caller controls.
    fn validate_log(
        aggregation: &str,
        window_secs: i32,
        detection: DetectionConfig,
        group_by: Vec<String>,
        dynamic: bool,
    ) -> Result<(), OtelError> {
        validate_rule(
            "Payment failures",
            "",
            aggregation,
            "warning",
            window_secs,
            60,
            &detection,
            &[],
            &group_by,
            dynamic,
            20,
            5,
            AlertSeriesSource::Logs { saved_search_id: 3 },
        )
    }

    fn log_threshold(comparator: Comparator, threshold: f64) -> DetectionConfig {
        DetectionConfig::Static(StaticParams {
            comparator,
            threshold,
        })
    }

    #[test]
    fn a_log_rule_needs_no_metric_name() {
        // The whole point: a log alert watches a saved search, so requiring
        // a metric would make it unconstructible.
        assert!(validate_log(
            LOG_ALERT_AGGREGATION,
            300,
            log_threshold(Comparator::Gt, 20.0),
            vec![],
            false,
        )
        .is_ok());
    }

    #[test]
    fn a_metric_rule_still_requires_a_metric_name() {
        let error = validate_rule(
            "High latency",
            "   ",
            "p95",
            "warning",
            300,
            60,
            &static_cfg(),
            &[],
            &[],
            false,
            20,
            5,
            AlertSeriesSource::Metric,
        )
        .expect_err("a metric rule with no metric is rejected");
        assert!(
            error.to_string().contains("metric_name cannot be empty"),
            "unexpected: {error}"
        );
    }

    #[test]
    fn a_log_rules_series_name_and_aggregation_are_set_by_the_server() {
        let (metric, aggregation) = normalize_series(
            AlertSeriesSource::Logs { saved_search_id: 3 },
            "something.misleading".to_string(),
            "p95".to_string(),
        );
        assert_eq!(metric, LOG_ALERT_METRIC_NAME);
        assert_eq!(aggregation, LOG_ALERT_AGGREGATION);

        // A metric rule keeps exactly what the caller sent.
        let (metric, aggregation) = normalize_series(
            AlertSeriesSource::Metric,
            "http.server.duration".to_string(),
            "p95".to_string(),
        );
        assert_eq!(metric, "http.server.duration");
        assert_eq!(aggregation, "p95");
    }

    #[test]
    fn a_log_rule_refuses_a_window_wider_than_the_cap() {
        assert!(validate_log(
            LOG_ALERT_AGGREGATION,
            LOG_ALERT_MAX_WINDOW_SECS,
            log_threshold(Comparator::Gt, 20.0),
            vec![],
            false,
        )
        .is_ok());
        let error = validate_log(
            LOG_ALERT_AGGREGATION,
            LOG_ALERT_MAX_WINDOW_SECS + 1,
            log_threshold(Comparator::Gt, 20.0),
            vec![],
            false,
        )
        .expect_err("a wider window is rejected");
        assert!(
            error
                .to_string()
                .contains(&LOG_ALERT_MAX_WINDOW_SECS.to_string()),
            "the message names the limit: {error}"
        );
    }

    #[test]
    fn a_log_rule_refuses_a_threshold_the_count_cap_can_never_reach() {
        // Counting stops at the cap and reports a lower bound, so
        // "more than the cap" would be an alert that can never fire.
        let error = validate_log(
            LOG_ALERT_AGGREGATION,
            300,
            log_threshold(Comparator::Gt, LOG_ALERT_COUNT_CAP as f64),
            vec![],
            false,
        )
        .expect_err("an unreachable threshold is rejected");
        assert!(
            error.to_string().contains("could never be exceeded"),
            "unexpected: {error}"
        );
        // Below the cap is fine, and so is a "fewer than" rule at any value:
        // a low count is always observable.
        assert!(validate_log(
            LOG_ALERT_AGGREGATION,
            300,
            log_threshold(Comparator::Gt, LOG_ALERT_COUNT_CAP as f64 - 1.0),
            vec![],
            false,
        )
        .is_ok());
        assert!(validate_log(
            LOG_ALERT_AGGREGATION,
            300,
            log_threshold(Comparator::Lt, LOG_ALERT_COUNT_CAP as f64 + 10.0),
            vec![],
            false,
        )
        .is_ok());
    }

    #[test]
    fn a_log_rule_refuses_a_negative_threshold() {
        assert!(validate_log(
            LOG_ALERT_AGGREGATION,
            300,
            log_threshold(Comparator::Gt, -1.0),
            vec![],
            false,
        )
        .is_err());
    }

    #[test]
    fn a_log_rule_refuses_detectors_with_no_log_baseline() {
        // An anomaly band is built from the metrics store, which holds no
        // log counts, so scoring against it would be meaningless.
        let anomaly = DetectionConfig::Anomaly(crate::detectors::AnomalyParams {
            algorithm: Default::default(),
            deviations: 3.0,
            direction: Default::default(),
            seasonality: Default::default(),
            pct_anomalous: 1.0,
            baseline_lookback_days: Some(14),
        });
        let error = validate_log(LOG_ALERT_AGGREGATION, 300, anomaly, vec![], false)
            .expect_err("an anomaly log rule is rejected");
        assert!(
            error.to_string().contains("static detector"),
            "unexpected: {error}"
        );
    }

    #[test]
    fn a_log_rule_refuses_breakdowns_and_an_aggregation_other_than_count() {
        assert!(validate_log(
            LOG_ALERT_AGGREGATION,
            300,
            log_threshold(Comparator::Gt, 20.0),
            vec!["service".to_string()],
            false,
        )
        .is_err());
        assert!(validate_log(
            "avg",
            300,
            log_threshold(Comparator::Gt, 20.0),
            vec![],
            false,
        )
        .is_err());
    }

    #[test]
    fn a_log_rule_refuses_label_filters_it_would_never_apply() {
        let error = validate_rule(
            "Payment failures",
            "",
            LOG_ALERT_AGGREGATION,
            "warning",
            300,
            60,
            &log_threshold(Comparator::Gt, 20.0),
            &[("region".to_string(), "eu-west".to_string())],
            &[],
            false,
            20,
            5,
            AlertSeriesSource::Logs { saved_search_id: 3 },
        )
        .expect_err("a label filter on a log rule is refused");
        assert!(error.to_string().contains("saved search"), "{error}");
        assert!(
            !error.to_string().contains("  "),
            "one message line: {error}"
        );
    }

    fn log_model(id: i32) -> Model {
        let mut model = sample_model(id);
        model.source = "logs".to_string();
        model.saved_search_id = Some(3);
        model.metric_name = LOG_ALERT_METRIC_NAME.to_string();
        model.aggregation = LOG_ALERT_AGGREGATION.to_string();
        model.last_state = "firing".to_string();
        model
    }

    /// `update` with only the fields a test sets.
    async fn update_with(
        service: &MetricAlertService,
        metric_name: Option<String>,
        severity: Option<String>,
        source: Option<AlertSeriesSource>,
    ) -> Result<RuleUpdate, OtelError> {
        service
            .update(
                7,
                1,
                None,
                metric_name,
                None,
                None,
                None,
                None,
                severity,
                None,
                None,
                None,
                None,
                None,
                None,
                source,
            )
            .await
    }

    #[tokio::test]
    async fn switching_a_log_rule_to_a_metric_needs_the_metric() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![log_model(1)]])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));
        let error = update_with(&service, None, None, Some(AlertSeriesSource::Metric))
            .await
            .expect_err("no metric named");
        assert!(error.to_string().contains("metric_name"), "{error}");
    }

    #[tokio::test]
    async fn a_new_source_resets_the_rule_state_and_says_so() {
        let mut after = log_model(1);
        after.last_state = "ok".to_string();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // The rule, locked: a metric rule that is firing.
                .append_query_results([vec![{
                    let mut m = sample_model(1);
                    m.last_state = "firing".to_string();
                    m
                }]])
                // The saved search exists in the project.
                .append_query_results([vec![std::collections::BTreeMap::from([(
                    "num_items".to_string(),
                    sea_orm::Value::BigInt(Some(1)),
                )])]])
                .append_query_results([vec![after]])
                .into_connection(),
        );
        let service = MetricAlertService::new(db.clone());
        let update = update_with(
            &service,
            None,
            None,
            Some(AlertSeriesSource::Logs { saved_search_id: 3 }),
        )
        .await
        .expect("updated");
        assert!(update.series_changed);
        drop(service);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("sole owner")
                .into_transaction_log()
        );
        // Debug output escapes quotes; compare without them.
        let log = log.replace(['\\', '"'], "");
        assert!(log.contains("FOR UPDATE"), "the row is locked: {log}");
        assert!(
            log.contains("SET metric_name = $1, aggregation = $2, last_state = $3"),
            "{log}"
        );
        assert!(log.contains("String(Some(ok))"), "state reset: {log}");
    }

    #[tokio::test]
    async fn a_severity_edit_keeps_the_rule_state() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![log_model(1)]])
            .append_query_results([vec![log_model(1)]])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));
        let update = update_with(&service, None, Some("critical".to_string()), None)
            .await
            .expect("updated");
        assert!(!update.series_changed);
    }

    #[tokio::test]
    async fn a_stale_evaluation_is_not_written_over_a_changed_rule() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .into_connection(),
        );
        let service = MetricAlertService::new(db.clone());
        let written = service
            .persist_evaluation_if_current(&log_model(1), "firing", Some(42.0), chrono::Utc::now())
            .await
            .expect("query ran");
        assert!(!written, "zero rows means the rule changed");
        drop(service);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("sole owner")
                .into_transaction_log()
        );
        let log = log.replace(['\\', '"'], "");
        for column in ["source", "saved_search_id", "metric_name", "aggregation"] {
            assert!(
                log.contains(&format!("metric_alert_rules.{column} = $")),
                "guarded on {column}: {log}"
            );
        }
    }

    #[test]
    fn the_stored_source_columns_round_trip() {
        let logs = AlertSeriesSource::Logs { saved_search_id: 3 };
        assert_eq!(logs.as_str(), "logs");
        assert_eq!(logs.saved_search_id(), Some(3));
        assert_eq!(AlertSeriesSource::from_columns("logs", Some(3)), Some(logs));
        assert_eq!(
            AlertSeriesSource::as_str(AlertSeriesSource::Metric),
            "metric"
        );
        assert_eq!(
            AlertSeriesSource::from_columns("metric", None),
            Some(AlertSeriesSource::Metric)
        );
        // A metric rule that still carries an old saved search id reads as a
        // metric rule: the discriminator decides.
        assert_eq!(
            AlertSeriesSource::from_columns("metric", Some(3)),
            Some(AlertSeriesSource::Metric)
        );
        // Columns that disagree, or a discriminator this binary does not
        // know, are refused rather than guessed.
        assert_eq!(AlertSeriesSource::from_columns("logs", None), None);
        assert_eq!(AlertSeriesSource::from_columns("traces", None), None);
    }

    #[test]
    fn the_wire_form_of_a_source_is_tagged_by_kind() {
        let logs: AlertSeriesSource =
            serde_json::from_value(serde_json::json!({ "kind": "logs", "saved_search_id": 3 }))
                .expect("a log source parses");
        assert_eq!(logs, AlertSeriesSource::Logs { saved_search_id: 3 });
        let metric: AlertSeriesSource =
            serde_json::from_value(serde_json::json!({ "kind": "metric" }))
                .expect("a metric source parses");
        assert_eq!(metric, AlertSeriesSource::Metric);
        // A log source with no saved search cannot be expressed at all.
        assert!(
            serde_json::from_value::<AlertSeriesSource>(serde_json::json!({ "kind": "logs" }))
                .is_err()
        );
    }

    // ── Analytics alerts (ADR-126 D5) ───────────────────────────────────

    fn visitors() -> AlertSeriesSource {
        AlertSeriesSource::Analytics {
            series: AnalyticsSeriesKind::Visitors,
            goal_id: None,
        }
    }

    fn validate_analytics(
        source: AlertSeriesSource,
        window_secs: i32,
        detection: DetectionConfig,
        group_by: Vec<String>,
    ) -> Result<(), OtelError> {
        let (metric, aggregation) = normalize_series(source, String::new(), "avg".to_string());
        validate_rule(
            "Traffic dropped",
            &metric,
            &aggregation,
            "warning",
            window_secs,
            60,
            &detection,
            &[],
            &group_by,
            false,
            20,
            5,
            source,
        )
    }

    #[test]
    fn an_analytics_rule_takes_a_static_or_anomaly_detector_over_a_bounded_window() {
        let threshold = log_threshold(Comparator::Lt, 10.0);
        assert!(validate_analytics(visitors(), 3_600, threshold.clone(), vec![]).is_ok());
        let anomaly = DetectionConfig::Anomaly(crate::detectors::AnomalyParams {
            algorithm: Default::default(),
            deviations: 3.0,
            direction: Default::default(),
            seasonality: Default::default(),
            pct_anomalous: 1.0,
            baseline_lookback_days: Some(14),
        });
        assert!(validate_analytics(visitors(), 3_600, anomaly, vec![]).is_ok());

        for window in [299, 86_401] {
            let error = validate_analytics(visitors(), window, threshold.clone(), vec![])
                .expect_err("window out of bounds");
            assert!(
                error.to_string().contains("between 300 and 86400"),
                "{error}"
            );
        }
        let error = validate_analytics(visitors(), 3_600, threshold.clone(), vec!["path".into()])
            .expect_err("no breakdowns");
        assert!(error.to_string().contains("no group_by"), "{error}");
        let error = validate_analytics(
            visitors(),
            3_600,
            log_threshold(Comparator::Lt, -1.0),
            vec![],
        )
        .expect_err("negative threshold");
        assert!(error.to_string().contains("not negative"), "{error}");
    }

    #[test]
    fn a_conversions_rule_needs_a_goal_and_a_visitors_rule_refuses_one() {
        let threshold = log_threshold(Comparator::Lt, 1.0);
        let error = validate_analytics(
            AlertSeriesSource::Analytics {
                series: AnalyticsSeriesKind::Conversions,
                goal_id: None,
            },
            3_600,
            threshold.clone(),
            vec![],
        )
        .expect_err("conversions without a goal");
        assert!(error.to_string().contains("needs goal_id"), "{error}");
        let error = validate_analytics(
            AlertSeriesSource::Analytics {
                series: AnalyticsSeriesKind::Visitors,
                goal_id: Some(4),
            },
            3_600,
            threshold,
            vec![],
        )
        .expect_err("visitors with a goal");
        assert!(
            error.to_string().contains("takes no goal_id (got 4)"),
            "{error}"
        );
    }

    #[test]
    fn analytics_rules_are_named_by_the_server_and_round_trip_through_their_columns() {
        let conversions = AlertSeriesSource::Analytics {
            series: AnalyticsSeriesKind::Conversions,
            goal_id: Some(4),
        };
        let (metric, aggregation) = normalize_series(conversions, "anything".into(), "p95".into());
        assert_eq!(metric, "analytics.conversions");
        assert_eq!(aggregation, LOG_ALERT_AGGREGATION);

        assert_eq!(
            AlertSeriesSource::from_row("analytics", None, Some("conversions"), Some(4)),
            Some(conversions)
        );
        assert_eq!(
            AlertSeriesSource::from_row("analytics", None, Some("visitors"), None),
            Some(visitors())
        );
        // A deleted goal, an unknown series or a stray saved search is
        // unreadable, never another series.
        assert_eq!(
            AlertSeriesSource::from_row("analytics", None, Some("conversions"), None),
            None
        );
        assert_eq!(
            AlertSeriesSource::from_row("analytics", None, Some("revenue"), None),
            None
        );
        assert_eq!(
            AlertSeriesSource::from_row("analytics", Some(3), Some("visitors"), None),
            None
        );
        assert_eq!(
            AlertSeriesSource::from_row("analytics", None, None, None),
            None
        );

        let json = serde_json::to_value(conversions).expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({"kind": "analytics", "series": "conversions", "goal_id": 4})
        );
        assert_eq!(
            serde_json::from_value::<AlertSeriesSource>(
                serde_json::json!({"kind": "analytics", "series": "visitors"})
            )
            .expect("deserialize"),
            visitors()
        );
    }

    #[tokio::test]
    async fn a_conversions_rule_cannot_count_another_projects_goal() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // The rule, locked.
            .append_query_results([vec![sample_model(1)]])
            // The goal is not in project 7.
            .append_query_results([vec![count_row(0)]])
            .into_connection();
        let service = MetricAlertService::new(Arc::new(db));
        let error = service
            .update(
                7,
                1,
                None,
                None,
                Some("count".to_string()),
                Some(log_threshold(Comparator::Lt, 1.0)),
                Some(3_600),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(AlertSeriesSource::Analytics {
                    series: AnalyticsSeriesKind::Conversions,
                    goal_id: Some(99),
                }),
            )
            .await
            .expect_err("a foreign goal is refused");
        assert!(
            error
                .to_string()
                .contains("Analytics goal 99 not found in project 7"),
            "{error}"
        );
    }
}
