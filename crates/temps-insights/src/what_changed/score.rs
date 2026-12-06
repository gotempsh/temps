// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The deterministic score of a candidate cause (ADR-126 D9): no model
//! call, the same data always ranks the same way.
//!
//! `score = relevance(kind, metric) * strength * alignment`, each in 0..=1:
//! - relevance: how directly a kind of cause can move the metric (the table
//!   in [`relevance`]);
//! - strength: how strong its own evidence is (its impact verdict, its share
//!   of the shift, its size);
//! - alignment: 1 when it moved the way the metric did, 0.2 when the
//!   opposite way, 0.5 when the metric's direction is unknown or unchanged.

use crate::impact::{ImpactMetric, ImpactVerdict};

use super::types::{CauseKind, MetricDirection};

pub const SCORING: &str = "score = relevance of the cause's kind to the metric x strength of its \
evidence x alignment with the metric's direction, each 0 to 1. Deployments, flag changes and \
experiments are as strong as their own before/after impact on the metric (1 when it moved the same \
way significantly, 0.35 without enough data, 0.15 without a significant change); error groups, \
routes and channels by their share of the shift (new error groups start at 0.4); uptime incidents by \
severity and overlap. Alignment is 1 when the cause moved the metric's way, 0.2 when the opposite way, \
0.5 when the metric did not clearly move.";

/// How directly a kind of cause can move a metric.
pub fn relevance(kind: CauseKind, metric: ImpactMetric) -> f64 {
    use CauseKind::*;
    use ImpactMetric::*;
    match (kind, metric) {
        (Deployment | FlagChange | Experiment, _) => 1.0,
        (UptimeIncident, ErrorRate) => 1.0,
        (UptimeIncident, Conversion | Revenue) => 0.8,
        (UptimeIncident, Visitors | P95Latency) => 0.7,
        (UptimeIncident, BounceRate) => 0.5,
        (ErrorGroup, ErrorRate) => 1.0,
        (ErrorGroup, Conversion) => 0.8,
        (ErrorGroup, Revenue | BounceRate) => 0.6,
        (ErrorGroup, P95Latency) => 0.5,
        (ErrorGroup, Visitors) => 0.3,
        (RouteShift, P95Latency) => 1.0,
        (RouteShift, ErrorRate) => 0.8,
        (RouteShift, Conversion | BounceRate) => 0.6,
        (RouteShift, Revenue) => 0.4,
        (RouteShift, Visitors) => 0.2,
        (ChannelShift, Visitors) => 1.0,
        (ChannelShift, Conversion | BounceRate) => 0.6,
        (ChannelShift, Revenue) => 0.5,
        (ChannelShift, ErrorRate | P95Latency) => 0.1,
    }
}

/// The metric's direction from the verdict of the window against the one
/// before.
pub fn direction(verdict: Option<ImpactVerdict>) -> MetricDirection {
    match verdict {
        Some(ImpactVerdict::Regressed) => MetricDirection::Worse,
        Some(ImpactVerdict::Improved) => MetricDirection::Better,
        Some(ImpactVerdict::NoSignificantChange) => MetricDirection::Unchanged,
        Some(ImpactVerdict::NotEnoughData) | None => MetricDirection::Unknown,
    }
}

/// Strength of a change from its own impact on the metric, and whether it
/// moved the metric's way.
pub fn change_strength(verdict: Option<ImpactVerdict>, metric: MetricDirection) -> f64 {
    match (verdict, metric) {
        (Some(ImpactVerdict::Regressed), MetricDirection::Worse)
        | (Some(ImpactVerdict::Improved), MetricDirection::Better) => 1.0,
        (Some(ImpactVerdict::Regressed), MetricDirection::Better)
        | (Some(ImpactVerdict::Improved), MetricDirection::Worse) => 0.05,
        (Some(ImpactVerdict::Regressed | ImpactVerdict::Improved), _) => 0.7,
        (Some(ImpactVerdict::NoSignificantChange), _) => 0.15,
        (Some(ImpactVerdict::NotEnoughData) | None, _) => 0.35,
    }
}

/// 1 when a cause that made things `bad` (or good) matches the metric
/// getting worse (or better); 0.2 against it; 0.5 when the metric did not
/// clearly move.
pub fn alignment(bad: bool, metric: MetricDirection) -> f64 {
    match (metric, bad) {
        (MetricDirection::Worse, true) | (MetricDirection::Better, false) => 1.0,
        (MetricDirection::Worse, false) | (MetricDirection::Better, true) => 0.2,
        _ => 0.5,
    }
}

/// `part / total`, clamped to 0..=1.
pub fn share(part: f64, total: f64) -> f64 {
    if total <= 0.0 {
        0.0
    } else {
        (part / total).clamp(0.0, 1.0)
    }
}

/// An uptime incident: its severity and how much of the window it covered.
pub fn incident_strength(severity: &str, overlap_minutes: i64, window_minutes: i64) -> f64 {
    let weight = match severity {
        "critical" => 1.0,
        "major" => 0.8,
        _ => 0.6,
    };
    weight * (0.5 + 0.5 * share(overlap_minutes as f64, window_minutes.max(1) as f64))
}

pub fn score(relevance: f64, strength: f64, alignment: f64) -> f64 {
    ((relevance * strength * alignment).clamp(0.0, 1.0) * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_that_moved_the_metric_the_same_way_ranks_first() {
        let same = score(
            relevance(CauseKind::Deployment, ImpactMetric::Conversion),
            change_strength(Some(ImpactVerdict::Regressed), MetricDirection::Worse),
            1.0,
        );
        let unclear = score(
            1.0,
            change_strength(Some(ImpactVerdict::NotEnoughData), MetricDirection::Worse),
            1.0,
        );
        let flat = score(
            1.0,
            change_strength(
                Some(ImpactVerdict::NoSignificantChange),
                MetricDirection::Worse,
            ),
            1.0,
        );
        let opposite = score(
            1.0,
            change_strength(Some(ImpactVerdict::Improved), MetricDirection::Worse),
            1.0,
        );
        assert_eq!((same, unclear, flat, opposite), (1.0, 0.35, 0.15, 0.05));
    }

    #[test]
    fn relevance_follows_what_a_kind_can_move() {
        assert!(
            relevance(CauseKind::ErrorGroup, ImpactMetric::ErrorRate)
                > relevance(CauseKind::ErrorGroup, ImpactMetric::Visitors)
        );
        assert!(
            relevance(CauseKind::ChannelShift, ImpactMetric::Visitors)
                > relevance(CauseKind::ChannelShift, ImpactMetric::P95Latency)
        );
    }

    #[test]
    fn alignment_and_direction() {
        assert_eq!(
            direction(Some(ImpactVerdict::Regressed)),
            MetricDirection::Worse
        );
        assert_eq!(direction(None), MetricDirection::Unknown);
        assert_eq!(alignment(true, MetricDirection::Worse), 1.0);
        assert_eq!(alignment(true, MetricDirection::Better), 0.2);
        assert_eq!(alignment(false, MetricDirection::Unchanged), 0.5);
    }

    #[test]
    fn incidents_and_shares_are_bounded() {
        assert_eq!(incident_strength("critical", 60, 60), 1.0);
        assert_eq!(incident_strength("minor", 0, 60), 0.3);
        assert_eq!(share(5.0, 0.0), 0.0);
        assert_eq!(share(15.0, 10.0), 1.0);
        assert_eq!(score(0.8, 0.5, 0.5), 0.2);
    }
}
