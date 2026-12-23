// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Alert rules on analytics series (ADR-126 D5, amending ADR-109 D8).
//!
//! A rule counts distinct visitors, or distinct visitors converting on a
//! goal, over the last `window_secs`, and judges the count with a static
//! threshold or an anomaly band. The series comes from the insights plugin
//! through `temps_core::analytics_series::AnalyticsSeriesSource`.
//!
//! Cost: one bounded count per rule per tick, plus one bucketed baseline
//! per anomaly rule per `BASELINE_REFRESH_SECS`, at most
//! `ANALYTICS_BASELINE_MAX_BUCKETS` buckets. Nothing runs on ingest.

use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use temps_core::analytics_series::{
    AnalyticsSeriesKind, AnalyticsSeriesScope, ANALYTICS_ALERT_MAX_WINDOW_SECS,
    ANALYTICS_ALERT_MIN_WINDOW_SECS, ANALYTICS_BASELINE_MAX_BUCKETS,
};
use tracing::{debug, error, warn};

use super::{
    baseline_cache_key, AlertRule, AnomalyEval, CachedBaseline, FireDetails, MetricAlertEvaluator,
    BASELINE_REFRESH_SECS,
};
use crate::detectors::{
    AnomalyParams, BandModel, DetectionConfig, StaticParams, DEFAULT_LOOKBACK_DAYS,
    MIN_BASELINE_SAMPLES,
};

/// The rule's window in seconds, inside the bounds the service enforces
/// (a row written before validation tightened is clamped, not trusted).
pub(super) fn analytics_window_secs(rule_window_secs: i32) -> i64 {
    i64::from(rule_window_secs.clamp(
        ANALYTICS_ALERT_MIN_WINDOW_SECS,
        ANALYTICS_ALERT_MAX_WINDOW_SECS,
    ))
}

/// How far back an anomaly baseline reaches: the detector's lookback,
/// capped so it never spans more than `ANALYTICS_BASELINE_MAX_BUCKETS`
/// windows.
pub(super) fn baseline_span(window_secs: i64, lookback_days: Option<i32>) -> Duration {
    let days = i64::from(lookback_days.unwrap_or(DEFAULT_LOOKBACK_DAYS).clamp(1, 90));
    let by_days = days * 86_400;
    let by_buckets = window_secs * ANALYTICS_BASELINE_MAX_BUCKETS;
    Duration::seconds(by_days.min(by_buckets))
}

/// Baseline buckets that end before the scored window starts, so the
/// window being judged never feeds its own band.
pub(super) fn baseline_before(
    buckets: &[(DateTime<Utc>, f64)],
    window_start: DateTime<Utc>,
    window_secs: i64,
) -> Vec<(DateTime<Utc>, f64)> {
    buckets
        .iter()
        .filter(|(start, _)| *start + Duration::seconds(window_secs) <= window_start)
        .copied()
        .collect()
}

/// What a person reads on the alarm: the series in words.
pub(super) fn series_label(series: AnalyticsSeriesKind, goal_id: Option<i32>) -> String {
    match (series, goal_id) {
        (AnalyticsSeriesKind::Conversions, Some(goal_id)) => {
            format!("visitors converting on goal {goal_id}")
        }
        _ => "visitors".to_string(),
    }
}

impl FireDetails {
    /// An analytics alert's breach: the detector's own details, retitled
    /// and labelled with the series it counted.
    pub(super) fn analytics_breach(
        rule: &AlertRule,
        series: AnalyticsSeriesKind,
        goal_id: Option<i32>,
        base: FireDetails,
    ) -> Self {
        let label = series_label(series, goal_id);
        let mut metadata = base.metadata;
        if let serde_json::Value::Object(map) = &mut metadata {
            map.insert("analytics_series".into(), json!(series.as_str()));
            map.insert("analytics_goal_id".into(), json!(goal_id));
            map.insert("source".into(), json!("analytics_alert"));
        }
        // The detector's sentence names the stored series; say it in words.
        let message = base.message.replacen(&rule.metric_name, &label, 1);
        FireDetails {
            title: format!("Analytics alert: {}", rule.name),
            message,
            metadata,
        }
    }
}

impl MetricAlertEvaluator {
    pub(super) async fn evaluate_analytics_rule(
        &self,
        rule: AlertRule,
        series: AnalyticsSeriesKind,
        goal_id: Option<i32>,
    ) -> Result<(), crate::error::OtelError> {
        let now = Utc::now();
        let Some(source) = self.analytics_series.get().cloned() else {
            warn!(
                rule_id = rule.id,
                series = series.as_str(),
                "No analytics series source is registered; the analytics alert was not evaluated"
            );
            self.persist_unchanged(&rule, now).await;
            return Ok(());
        };
        let window_secs = analytics_window_secs(rule.window_secs);
        let window_start = now - Duration::seconds(window_secs);
        let value = match source
            .value(
                AnalyticsSeriesScope::project(rule.project_id)
                    .with_environment(rule.environment_id),
                series,
                goal_id,
                window_start,
                now,
            )
            .await
        {
            Ok(value) => value,
            Err(e) => {
                error!(
                    rule_id = rule.id,
                    project_id = rule.project_id,
                    series = series.as_str(),
                    goal_id = ?goal_id,
                    error = %e,
                    "Reading an analytics series for an alert failed; state preserved"
                );
                self.persist_unchanged(&rule, now).await;
                return Ok(());
            }
        };

        let config = DetectionConfig::from_value(&rule.detection_config)?;
        let (breaching, base) = match &config {
            DetectionConfig::Static(params) => (
                params.comparator.breaches(value, params.threshold),
                FireDetails::static_breach(&rule, value, params as &StaticParams),
            ),
            DetectionConfig::Anomaly(params) => {
                match self
                    .analytics_anomaly(
                        &rule,
                        series,
                        goal_id,
                        value,
                        window_start,
                        window_secs,
                        params,
                        now,
                    )
                    .await
                {
                    Some(eval) => (
                        eval.breaching,
                        FireDetails::anomaly_breach(&rule, value, params, &eval),
                    ),
                    None => {
                        self.persist_unchanged(&rule, now).await;
                        return Ok(());
                    }
                }
            }
            other => {
                debug!(
                    rule_id = rule.id,
                    kind = other.kind_str(),
                    "Skipping analytics alert: only static and anomaly detectors are evaluable"
                );
                self.persist_unchanged(&rule, now).await;
                return Ok(());
            }
        };
        let details = FireDetails::analytics_breach(&rule, series, goal_id, base);
        self.apply_decision(&rule, value, breaching, details, now)
            .await;
        Ok(())
    }

    /// Score `value` against the series' own history. `None` (state kept)
    /// when the baseline cannot be read, is too short, or is flat.
    #[allow(
        clippy::too_many_arguments,
        reason = "the scored window and the series it belongs to, as anomaly_eval takes them"
    )]
    async fn analytics_anomaly(
        &self,
        rule: &AlertRule,
        series: AnalyticsSeriesKind,
        goal_id: Option<i32>,
        value: f64,
        window_start: DateTime<Utc>,
        window_secs: i64,
        params: &AnomalyParams,
        now: DateTime<Utc>,
    ) -> Option<AnomalyEval> {
        let buckets = self
            .analytics_baseline(rule, series, goal_id, window_secs, params, now)
            .await?;
        let baseline = baseline_before(&buckets, window_start, window_secs);
        let band = BandModel::from_baseline(&baseline, params.seasonality, MIN_BASELINE_SAMPLES);
        if band.samples < MIN_BASELINE_SAMPLES {
            debug!(
                rule_id = rule.id,
                samples = band.samples,
                "Analytics anomaly: insufficient baseline, preserving state"
            );
            return None;
        }
        let breaching = band.breaches(window_start, value, params.deviations, params.direction)?;
        let (center, scale) = band.band_for(window_start).unwrap_or((value, 0.0));
        Some(AnomalyEval {
            breaching,
            center,
            scale,
        })
    }

    /// The series per window over the lookback, cached like a metric
    /// baseline under the rule's aggregate key.
    async fn analytics_baseline(
        &self,
        rule: &AlertRule,
        series: AnalyticsSeriesKind,
        goal_id: Option<i32>,
        window_secs: i64,
        params: &AnomalyParams,
        now: DateTime<Utc>,
    ) -> Option<Vec<(DateTime<Utc>, f64)>> {
        let key = baseline_cache_key(rule.id, &[]);
        if let Some(cached) = self.baseline_cache.read().await.get(&key) {
            if cached.fetched_at.elapsed().as_secs() < BASELINE_REFRESH_SECS {
                return Some(cached.values.clone());
            }
        }
        let source = self.analytics_series.get()?;
        let span = baseline_span(window_secs, params.baseline_lookback_days);
        let values = match source
            .buckets(
                AnalyticsSeriesScope::project(rule.project_id)
                    .with_environment(rule.environment_id),
                series,
                goal_id,
                now - span,
                now,
                window_secs,
            )
            .await
        {
            Ok(values) => values,
            Err(e) => {
                error!(
                    rule_id = rule.id,
                    project_id = rule.project_id,
                    series = series.as_str(),
                    error = %e,
                    "Reading an analytics baseline failed; state preserved"
                );
                return None;
            }
        };
        self.baseline_cache.write().await.insert(
            key,
            CachedBaseline {
                fetched_at: std::time::Instant::now(),
                values: values.clone(),
            },
        );
        Some(values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detectors::Comparator;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(secs, 0).unwrap()
    }

    #[test]
    fn windows_are_clamped_to_the_validated_bounds() {
        assert_eq!(analytics_window_secs(60), 300);
        assert_eq!(analytics_window_secs(3_600), 3_600);
        assert_eq!(analytics_window_secs(i32::MAX), 86_400);
    }

    #[test]
    fn a_baseline_never_spans_more_buckets_than_allowed() {
        // Five-minute windows: 2016 buckets is exactly seven days.
        assert_eq!(baseline_span(300, Some(28)), Duration::days(7));
        // Hourly windows: 28 days is 672 buckets, under the cap.
        assert_eq!(baseline_span(3_600, Some(28)), Duration::days(28));
        // Lookback is clamped to 1..=90 days.
        assert_eq!(baseline_span(86_400, Some(0)), Duration::days(1));
        assert_eq!(baseline_span(86_400, Some(365)), Duration::days(90));
    }

    #[test]
    fn the_scored_window_does_not_feed_its_own_band() {
        let buckets = vec![(at(0), 1.0), (at(3_600), 2.0), (at(7_200), 3.0)];
        // Scoring [5400, 9000): the bucket [3600, 7200) overlaps it.
        let kept = baseline_before(&buckets, at(5_400), 3_600);
        assert_eq!(kept, vec![(at(0), 1.0)]);
        let kept = baseline_before(&buckets, at(7_200), 3_600);
        assert_eq!(kept.len(), 2);
    }

    fn analytics_rule() -> AlertRule {
        AlertRule {
            id: 7,
            project_id: 3,
            environment_id: None,
            name: "Signups dropped".to_string(),
            metric_name: "analytics.conversions".to_string(),
            aggregation: "count".to_string(),
            detection_kind: "static".to_string(),
            detection_config: json!({"kind":"static","comparator":"<","threshold":5.0}),
            label_filters: json!([]),
            group_by: json!([]),
            dynamic_alerts: false,
            max_series: 20,
            grouped_notification_threshold: 5,
            window_secs: 3_600,
            for_duration_secs: 0,
            severity: "warning".to_string(),
            enabled: true,
            last_state: "ok".to_string(),
            last_value: None,
            series_states: json!({}),
            last_dropped_series_count: 0,
            config_revision: 0,
            last_evaluated_at: None,
            source: "analytics".to_string(),
            saved_search_id: None,
            analytics_series: Some("conversions".to_string()),
            analytics_goal_id: Some(4),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// Records the scope of every read.
    #[derive(Default)]
    struct RecordingSeries {
        value_scopes: std::sync::Mutex<Vec<AnalyticsSeriesScope>>,
        bucket_scopes: std::sync::Mutex<Vec<AnalyticsSeriesScope>>,
    }

    #[async_trait::async_trait]
    impl temps_core::analytics_series::AnalyticsSeriesSource for RecordingSeries {
        async fn value(
            &self,
            scope: AnalyticsSeriesScope,
            _series: AnalyticsSeriesKind,
            _goal_id: Option<i32>,
            _start: DateTime<Utc>,
            _end: DateTime<Utc>,
        ) -> Result<f64, temps_core::analytics_series::AnalyticsSeriesError> {
            self.value_scopes.lock().unwrap().push(scope);
            Ok(10.0)
        }

        async fn buckets(
            &self,
            scope: AnalyticsSeriesScope,
            _series: AnalyticsSeriesKind,
            _goal_id: Option<i32>,
            _start: DateTime<Utc>,
            _end: DateTime<Utc>,
            _bucket_secs: i64,
        ) -> Result<Vec<(DateTime<Utc>, f64)>, temps_core::analytics_series::AnalyticsSeriesError>
        {
            self.bucket_scopes.lock().unwrap().push(scope);
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn an_environment_scoped_rule_counts_only_its_environment() {
        let evaluator = super::super::tests::offline_evaluator();
        let source = std::sync::Arc::new(RecordingSeries::default());
        evaluator.set_analytics_series(source.clone());
        let rule = AlertRule {
            environment_id: Some(42),
            detection_kind: "anomaly".to_string(),
            detection_config: json!({"kind": "anomaly"}),
            ..analytics_rule()
        };
        let scope = AnalyticsSeriesScope {
            project_id: rule.project_id,
            environment_id: Some(42),
        };
        evaluator
            .evaluate_analytics_rule(rule, AnalyticsSeriesKind::Visitors, None)
            .await
            .expect("evaluated");
        assert_eq!(*source.value_scopes.lock().unwrap(), vec![scope]);
        assert_eq!(
            *source.bucket_scopes.lock().unwrap(),
            vec![scope],
            "the baseline is scoped like the scored window"
        );
    }

    #[test]
    fn an_alarm_names_the_series_and_goal() {
        let rule = analytics_rule();
        let params = StaticParams {
            comparator: Comparator::Lt,
            threshold: 5.0,
        };
        let base = FireDetails::static_breach(&rule, 2.0, &params);
        let details =
            FireDetails::analytics_breach(&rule, AnalyticsSeriesKind::Conversions, Some(4), base);
        assert_eq!(details.title, "Analytics alert: Signups dropped");
        assert_eq!(details.metadata["source"], json!("analytics_alert"));
        assert_eq!(details.metadata["analytics_series"], json!("conversions"));
        assert_eq!(details.metadata["analytics_goal_id"], json!(4));
        assert_eq!(details.metadata["threshold"], json!(5.0));
        assert!(
            details.message.contains("visitors converting on goal 4"),
            "{}",
            details.message
        );
    }
}
