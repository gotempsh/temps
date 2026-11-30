// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-window explicit-bucket histograms, shared by the TimescaleDB and
//! ClickHouse metric readers.
//!
//! An OTLP histogram with CUMULATIVE temporality carries running totals since
//! the series started (`start_time_unix_nano`). Reading the latest snapshot of
//! a time bucket therefore answers "the distribution since the process
//! started", and a p95 computed from it barely moves from one bucket to the
//! next. The observations made *in* a bucket are the latest snapshot of the
//! bucket minus the latest snapshot before it, per series. This module turns
//! the per-(bucket, series) latest snapshots the stores return into those
//! per-window increases, and builds the [`MetricBucket`] a histogram window
//! answers with.
//!
//! A series is one exporter's stream: deployment, service, attribute set and
//! start time. Replicas of one deployment that export the same attributes have
//! different start times, so they stay separate series and their increases
//! add up. A restart begins a new series; a counter that goes backwards inside
//! one series (an SDK that does not report a start time) is read as a reset.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

use chrono::{DateTime, Duration, Utc};
use tracing::debug;

use crate::types::{HistogramSummary, MetricAggregation, MetricBucket};

/// The latest cumulative snapshot of one series within one time bucket.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CumulativeSnapshot<G> {
    /// Opaque series identity: deployment, service, attribute set, start time.
    pub series: String,
    /// The output group (the `group_by` label values) this series belongs to.
    pub group: G,
    /// Start of the time bucket this snapshot is the latest of.
    pub bucket: DateTime<Utc>,
    /// The series start time, when the producer reported one.
    pub start_time: Option<DateTime<Utc>>,
    pub count: u64,
    pub sum: f64,
    pub bounds: Vec<f64>,
    pub bucket_counts: Vec<u64>,
}

/// How far before the query start the stores read cumulative snapshots, so
/// the first bucket has a baseline: the bucket that contains the start can
/// begin up to one interval earlier, and its baseline is the last snapshot
/// before that. Exporters push every 10–60 s, so a margin of one interval,
/// clamped to 5 minutes..1 hour, finds it without scanning a whole extra day
/// for daily buckets.
pub(crate) fn lookback_start(start: DateTime<Utc>, interval_secs: i64) -> DateTime<Utc> {
    let interval = interval_secs.max(1);
    let margin = interval.clamp(300, 3600);
    start - Duration::seconds(interval + margin)
}

/// Whether bucket `bucket` (of width `interval_secs`) overlaps a query that
/// starts at `start`: the buckets read only as a baseline do not.
pub(crate) fn bucket_in_range(
    bucket: DateTime<Utc>,
    start: Option<DateTime<Utc>>,
    interval_secs: i64,
) -> bool {
    match start {
        Some(start) => bucket + Duration::seconds(interval_secs.max(1)) > start,
        None => true,
    }
}

/// Streams per-(bucket, series) cumulative snapshots into per-(bucket, group)
/// window increases, holding only the previous snapshot and the output.
///
/// Snapshots must arrive ordered by `(series, bucket)`; the stores' queries
/// sort them that way and stream the rows, so memory is bounded by the output
/// (at most `max_keys` windows), never by the number of snapshots scanned.
///
/// - `scan_from` is the earliest timestamp the store read (the lookback
///   start), or `None` when the query had no lower bound. A series' first
///   snapshot has no earlier one to subtract; its whole count belongs to the
///   window only when the series started inside the scanned range. Otherwise
///   it is the baseline of the next window and contributes nothing.
/// - `keep` decides which buckets are returned (the lookback buckets are only
///   baselines).
/// - Past `max_keys` windows, the latest bucket is evicted to make room for an
///   earlier one (the query answers the earliest buckets first, like its row
///   limit), and [`Self::finish`] reports the truncation.
///
/// Windowed summaries carry no min/max: a cumulative point's min/max cover the
/// series' whole lifetime, not the window.
pub(crate) struct CumulativeWindows<G, F> {
    scan_from: Option<DateTime<Utc>>,
    keep: F,
    max_keys: usize,
    prev: Option<CumulativeSnapshot<G>>,
    out: HashMap<(DateTime<Utc>, G), HistogramSummary>,
    keys_per_bucket: BTreeMap<DateTime<Utc>, usize>,
    truncated: bool,
}

impl<G, F> CumulativeWindows<G, F>
where
    G: Clone + Eq + Hash,
    F: Fn(DateTime<Utc>) -> bool,
{
    pub(crate) fn new(scan_from: Option<DateTime<Utc>>, keep: F, max_keys: usize) -> Self {
        Self {
            scan_from,
            keep,
            max_keys: max_keys.max(1),
            prev: None,
            out: HashMap::new(),
            keys_per_bucket: BTreeMap::new(),
            truncated: false,
        }
    }

    /// Add the next snapshot, in `(series, bucket)` order.
    pub(crate) fn push(&mut self, snapshot: CumulativeSnapshot<G>) {
        let prev = self
            .prev
            .take()
            .filter(|p| p.series == snapshot.series && p.bucket < snapshot.bucket);
        if (self.keep)(snapshot.bucket) {
            if let Some(increase) = window_increase(prev.as_ref(), &snapshot, self.scan_from) {
                self.add(snapshot.bucket, snapshot.group.clone(), increase);
            }
        }
        self.prev = Some(snapshot);
    }

    fn add(&mut self, bucket: DateTime<Utc>, group: G, increase: HistogramSummary) {
        let key = (bucket, group);
        if let Some(existing) = self.out.get_mut(&key) {
            merge_summary(existing, increase);
            return;
        }
        if self.out.len() >= self.max_keys {
            self.truncated = true;
            let Some(last) = self.keys_per_bucket.keys().next_back().copied() else {
                return;
            };
            if bucket >= last {
                return;
            }
            self.out.retain(|(b, _), _| *b != last);
            self.keys_per_bucket.remove(&last);
        }
        *self.keys_per_bucket.entry(bucket).or_default() += 1;
        self.out.insert(key, increase);
    }

    /// The windows, and whether `max_keys` truncated them.
    pub(crate) fn finish(self) -> (HashMap<(DateTime<Utc>, G), HistogramSummary>, bool) {
        (self.out, self.truncated)
    }
}

/// [`CumulativeWindows`] over an unordered list, for callers that already hold
/// the snapshots (and tests).
#[cfg(test)]
pub(crate) fn window_cumulative<G, F>(
    mut snapshots: Vec<CumulativeSnapshot<G>>,
    scan_from: Option<DateTime<Utc>>,
    keep: F,
) -> HashMap<(DateTime<Utc>, G), HistogramSummary>
where
    G: Clone + Eq + Hash,
    F: Fn(DateTime<Utc>) -> bool,
{
    snapshots.sort_by(|a, b| a.series.cmp(&b.series).then(a.bucket.cmp(&b.bucket)));
    let mut windows = CumulativeWindows::new(scan_from, keep, usize::MAX);
    for snapshot in snapshots {
        windows.push(snapshot);
    }
    windows.finish().0
}

/// What one series observed between `prev` (the latest snapshot of an earlier
/// bucket) and `cur`, or `None` when there is no baseline to subtract.
fn window_increase<G>(
    prev: Option<&CumulativeSnapshot<G>>,
    cur: &CumulativeSnapshot<G>,
    scan_from: Option<DateTime<Utc>>,
) -> Option<HistogramSummary> {
    let whole = || HistogramSummary {
        count: cur.count,
        sum: cur.sum,
        min: None,
        max: None,
        bounds: cur.bounds.clone(),
        bucket_counts: cur.bucket_counts.clone(),
    };
    let Some(prev) = prev else {
        let started_in_scan = match (scan_from, cur.start_time) {
            (None, _) => true,
            (Some(from), Some(started)) => started >= from,
            (Some(_), None) => false,
        };
        return started_in_scan.then(whole);
    };
    let comparable = prev.bounds == cur.bounds
        && prev.bucket_counts.len() == cur.bucket_counts.len()
        && cur.count >= prev.count
        && cur
            .bucket_counts
            .iter()
            .zip(&prev.bucket_counts)
            .all(|(c, p)| c >= p);
    if !comparable {
        // The running total went backwards (or the bucket layout changed):
        // the series restarted, and everything it holds now is new.
        return Some(whole());
    }
    Some(HistogramSummary {
        count: cur.count - prev.count,
        sum: cur.sum - prev.sum,
        min: None,
        max: None,
        bounds: cur.bounds.clone(),
        bucket_counts: cur
            .bucket_counts
            .iter()
            .zip(&prev.bucket_counts)
            .map(|(c, p)| c - p)
            .collect(),
    })
}

/// Add `other` into `into`. Histograms with different bucket layouts cannot be
/// added bucket by bucket; the one with more observations is kept.
pub(crate) fn merge_summary(into: &mut HistogramSummary, other: HistogramSummary) {
    if into.bounds != other.bounds || into.bucket_counts.len() != other.bucket_counts.len() {
        debug!(
            kept_bounds = into.bounds.len().max(other.bounds.len()),
            "histogram window: series with different bucket bounds in one group; \
             keeping the one with more observations"
        );
        if other.count > into.count {
            *into = other;
        }
        return;
    }
    into.count += other.count;
    into.sum += other.sum;
    into.min = min_option(into.min, other.min);
    into.max = max_option(into.max, other.max);
    for (a, b) in into.bucket_counts.iter_mut().zip(&other.bucket_counts) {
        *a += b;
    }
}

fn min_option(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

fn max_option(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, y) => x.or(y),
    }
}

/// The [`MetricBucket`] for one histogram window. Every scalar field comes
/// from the window's histogram: `count` is the number of observations,
/// `avg_value` is `sum / count`, and a quantile is interpolated from the
/// bucket counts. The scalar `value` column of a histogram point (the mean
/// since the series started) is never used.
pub(crate) fn histogram_bucket(
    bucket: DateTime<Utc>,
    series_key: Option<Vec<(String, String)>>,
    summary: HistogramSummary,
    aggregation: MetricAggregation,
) -> MetricBucket {
    let avg_value = if summary.count > 0 {
        summary.sum / summary.count as f64
    } else {
        0.0
    };
    let (est_min, est_max) = bucket_range(&summary.bounds, &summary.bucket_counts);
    let min_value = summary.min.or(est_min).unwrap_or(0.0);
    let max_value = summary.max.or(est_max).unwrap_or(0.0);
    let value = match aggregation {
        MetricAggregation::Sum => summary.sum,
        MetricAggregation::Count => summary.count as f64,
        MetricAggregation::Min => min_value,
        MetricAggregation::Max => max_value,
        MetricAggregation::Quantile(q) => {
            histogram_quantile(q, &summary.bounds, &summary.bucket_counts).unwrap_or(avg_value)
        }
        MetricAggregation::Avg | MetricAggregation::RatePerSec => avg_value,
    };
    let quantiles = match aggregation {
        MetricAggregation::Quantile(q) => vec![(q, value)],
        _ => Vec::new(),
    };
    MetricBucket {
        bucket,
        avg_value,
        min_value,
        max_value,
        count: i64::try_from(summary.count).unwrap_or(i64::MAX),
        value,
        quantiles,
        histogram_summary: Some(summary),
        series_key,
    }
}

/// The value range a histogram's non-empty buckets span: the lower bound of
/// the first one and the upper bound of the last one (the largest finite
/// bound when it is the overflow bucket). `None` for an empty histogram.
fn bucket_range(bounds: &[f64], bucket_counts: &[u64]) -> (Option<f64>, Option<f64>) {
    let first = bucket_counts.iter().position(|c| *c > 0);
    let last = bucket_counts.iter().rposition(|c| *c > 0);
    let lower = first.map(|i| {
        if i == 0 {
            bounds.first().map_or(0.0, |b| b.min(0.0))
        } else {
            bounds.get(i - 1).copied().unwrap_or(0.0)
        }
    });
    let upper = last.and_then(|i| bounds.get(i).or(bounds.last()).copied());
    (lower, upper)
}

/// Estimate the `q`-th quantile (`0.0..=1.0`) from an explicit-bucket histogram
/// via linear interpolation within the bucket containing the q-th observation —
/// the Prometheus `histogram_quantile` model.
///
/// `bounds` are the inclusive upper bounds of the first N buckets (OTLP
/// `explicit_bounds`); `bucket_counts` has N+1 entries (one per bucket plus the
/// final `+Inf` overflow bucket), though a missing overflow bucket is tolerated.
/// Returns `None` for an empty/malformed histogram so the caller can fall back
/// to the arithmetic mean.
pub(crate) fn histogram_quantile(q: f64, bounds: &[f64], bucket_counts: &[u64]) -> Option<f64> {
    if bounds.is_empty() || bucket_counts.is_empty() {
        return None;
    }
    let total: u64 = bucket_counts.iter().sum();
    if total == 0 {
        return None;
    }
    let q = q.clamp(0.0, 1.0);
    let rank = q * total as f64;

    let mut cum_before = 0.0_f64;
    for (i, &count) in bucket_counts.iter().enumerate() {
        let cum_after = cum_before + count as f64;
        if cum_after < rank {
            cum_before = cum_after;
            continue;
        }
        // The q-th observation falls in bucket `i` = (lower, upper].
        let upper = match bounds.get(i) {
            Some(&u) => u,
            // Overflow (+Inf) bucket: no finite upper bound to interpolate to —
            // report the largest finite bound.
            None => return bounds.last().copied(),
        };
        // First bucket with a non-positive upper bound: no sensible lower bound
        // to interpolate from (Prometheus convention) — report the upper bound.
        if i == 0 && upper <= 0.0 {
            return Some(upper);
        }
        let lower = if i == 0 { 0.0 } else { *bounds.get(i - 1)? };
        if count == 0 {
            return Some(upper);
        }
        let frac = (rank - cum_before) / count as f64;
        return Some(lower + (upper - lower) * frac);
    }
    // rank == total (e.g. q == 1.0) → top of the distribution.
    bounds.last().copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const BOUNDS: [f64; 3] = [10.0, 100.0, 500.0];

    fn at(minute: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .single()
            .unwrap_or_default()
            + Duration::minutes(minute)
    }

    fn snap(series: &str, minute: i64, counts: [u64; 4]) -> CumulativeSnapshot<String> {
        CumulativeSnapshot {
            series: series.to_string(),
            group: String::new(),
            bucket: at(minute),
            start_time: Some(at(-60)),
            count: counts.iter().sum(),
            sum: counts[0] as f64 * 5.0 + counts[2] as f64 * 300.0,
            bounds: BOUNDS.to_vec(),
            bucket_counts: counts.to_vec(),
        }
    }

    fn windows(
        snapshots: Vec<CumulativeSnapshot<String>>,
        scan_from: Option<DateTime<Utc>>,
    ) -> Vec<(DateTime<Utc>, Vec<u64>)> {
        let mut out: Vec<_> = window_cumulative(snapshots, scan_from, |_| true)
            .into_iter()
            .map(|((bucket, _), s)| (bucket, s.bucket_counts))
            .collect();
        out.sort_by_key(|(b, _)| *b);
        out
    }

    #[test]
    fn a_window_holds_the_increase_since_the_previous_bucket() {
        let out = windows(
            vec![
                snap("a", 0, [100, 0, 0, 0]),
                snap("a", 5, [150, 0, 0, 0]),
                snap("a", 10, [150, 0, 40, 0]),
            ],
            Some(at(-5)),
        );
        // The first snapshot is only a baseline: the series started before
        // the scanned range, so its total is not this window's.
        assert_eq!(
            out,
            vec![(at(5), vec![50, 0, 0, 0]), (at(10), vec![0, 0, 40, 0])]
        );
    }

    #[test]
    fn the_per_window_p95_follows_the_distribution_of_that_window() {
        let summaries = window_cumulative(
            vec![
                snap("a", 0, [1000, 0, 0, 0]),
                snap("a", 5, [1100, 0, 0, 0]),
                snap("a", 10, [1100, 0, 100, 0]),
            ],
            Some(at(-5)),
            |_| true,
        );
        let p95 = |minute| {
            let s = &summaries[&(at(minute), String::new())];
            histogram_quantile(0.95, &s.bounds, &s.bucket_counts)
        };
        assert_eq!(p95(5), Some(9.5));
        assert_eq!(p95(10), Some(480.0));
    }

    #[test]
    fn a_series_that_started_inside_the_scan_counts_whole() {
        let mut first = snap("a", 5, [3, 0, 0, 0]);
        first.start_time = Some(at(2));
        assert_eq!(
            windows(vec![first], Some(at(-5))),
            vec![(at(5), vec![3, 0, 0, 0])]
        );
    }

    #[test]
    fn without_a_lower_bound_every_series_counts_from_its_start() {
        assert_eq!(
            windows(vec![snap("a", 5, [3, 0, 0, 0])], None),
            vec![(at(5), vec![3, 0, 0, 0])]
        );
    }

    #[test]
    fn no_start_time_and_no_baseline_contributes_nothing() {
        let mut only = snap("a", 5, [3, 0, 0, 0]);
        only.start_time = None;
        assert!(windows(vec![only], Some(at(-5))).is_empty());
    }

    #[test]
    fn a_counter_that_goes_backwards_is_a_reset() {
        let out = windows(
            vec![snap("a", 0, [100, 0, 0, 0]), snap("a", 5, [4, 0, 2, 0])],
            Some(at(-5)),
        );
        assert_eq!(out, vec![(at(5), vec![4, 0, 2, 0])]);
    }

    #[test]
    fn changed_bounds_are_a_reset() {
        let mut later = snap("a", 5, [200, 0, 0, 0]);
        later.bounds = vec![5.0, 50.0, 500.0];
        let out = windows(vec![snap("a", 0, [100, 0, 0, 0]), later], Some(at(-5)));
        assert_eq!(out, vec![(at(5), vec![200, 0, 0, 0])]);
    }

    #[test]
    fn series_in_one_group_add_up() {
        let out = windows(
            vec![
                snap("a", 0, [10, 0, 0, 0]),
                snap("b", 0, [0, 0, 7, 0]),
                snap("a", 5, [40, 0, 0, 0]),
                snap("b", 5, [0, 0, 17, 0]),
            ],
            Some(at(-5)),
        );
        assert_eq!(out, vec![(at(5), vec![30, 0, 10, 0])]);
    }

    #[test]
    fn a_gap_uses_the_last_snapshot_before_it_as_the_baseline() {
        let out = windows(
            vec![snap("a", 0, [10, 0, 0, 0]), snap("a", 15, [25, 0, 0, 0])],
            Some(at(-5)),
        );
        assert_eq!(out, vec![(at(15), vec![15, 0, 0, 0])]);
    }

    #[test]
    fn keep_drops_baseline_buckets_but_still_uses_them() {
        let out: Vec<_> = window_cumulative(
            vec![
                snap("a", 0, [10, 0, 0, 0]),
                snap("a", 5, [12, 0, 0, 0]),
                snap("a", 10, [20, 0, 0, 0]),
            ],
            None,
            |bucket| bucket >= at(10),
        )
        .into_iter()
        .map(|((b, _), s)| (b, s.count))
        .collect();
        assert_eq!(out, vec![(at(10), 8)]);
    }

    #[test]
    fn windowed_summaries_carry_no_lifetime_min_or_max() {
        let summaries = window_cumulative(
            vec![snap("a", 0, [1, 0, 0, 0]), snap("a", 5, [2, 0, 0, 0])],
            None,
            |_| true,
        );
        let s = &summaries[&(at(5), String::new())];
        assert_eq!((s.min, s.max), (None, None));
    }

    #[test]
    fn bucket_in_range_keeps_the_bucket_holding_the_start() {
        let start = at(7);
        assert!(!bucket_in_range(at(0), Some(start), 300));
        assert!(bucket_in_range(at(5), Some(start), 300));
        assert!(bucket_in_range(at(10), Some(start), 300));
        assert!(bucket_in_range(at(-100), None, 300));
    }

    #[test]
    fn lookback_covers_one_interval_plus_a_bounded_margin() {
        assert_eq!(lookback_start(at(60), 60), at(60) - Duration::seconds(360));
        assert_eq!(lookback_start(at(60), 300), at(60) - Duration::seconds(600));
        assert_eq!(
            lookback_start(at(60), 86_400),
            at(60) - Duration::seconds(86_400 + 3600)
        );
    }

    #[test]
    fn past_the_cap_the_latest_buckets_give_way_to_earlier_ones() {
        let mut windows = CumulativeWindows::new(None, |_| true, 2);
        // Series "a" fills both slots with buckets 5 and 10; series "b" then
        // brings bucket 0, which evicts the latest bucket (10), and bucket 15,
        // which no longer fits.
        for snapshot in [
            snap("a", 5, [1, 0, 0, 0]),
            snap("a", 10, [2, 0, 0, 0]),
            snap("b", 0, [1, 0, 0, 0]),
            snap("b", 15, [3, 0, 0, 0]),
        ] {
            windows.push(snapshot);
        }
        let (out, truncated) = windows.finish();
        let mut buckets: Vec<_> = out.keys().map(|(b, _)| *b).collect();
        buckets.sort();
        assert!(truncated);
        assert_eq!(buckets, vec![at(0), at(5)]);
    }

    #[test]
    fn an_out_of_order_snapshot_is_not_used_as_a_baseline() {
        let mut windows = CumulativeWindows::new(Some(at(-5)), |_| true, usize::MAX);
        windows.push(snap("a", 10, [50, 0, 0, 0]));
        // Earlier bucket after a later one: no baseline, and the series
        // started before the scan, so nothing is counted for it.
        windows.push(snap("a", 5, [40, 0, 0, 0]));
        let (out, truncated) = windows.finish();
        assert!(out.is_empty());
        assert!(!truncated);
    }

    #[test]
    fn merge_adds_matching_layouts_and_keeps_the_larger_otherwise() {
        let mut a = histogram_summary(5, &[10.0], vec![3, 2]);
        merge_summary(&mut a, histogram_summary(4, &[10.0], vec![4, 0]));
        assert_eq!((a.count, a.bucket_counts.clone()), (9, vec![7, 2]));
        merge_summary(&mut a, histogram_summary(20, &[50.0], vec![10, 10]));
        assert_eq!((a.count, a.bounds.clone()), (20, vec![50.0]));
        merge_summary(&mut a, histogram_summary(1, &[10.0], vec![1, 0]));
        assert_eq!(a.count, 20, "a smaller mismatched histogram is ignored");
    }

    fn histogram_summary(count: u64, bounds: &[f64], counts: Vec<u64>) -> HistogramSummary {
        HistogramSummary {
            count,
            sum: count as f64,
            min: None,
            max: None,
            bounds: bounds.to_vec(),
            bucket_counts: counts,
        }
    }

    #[test]
    fn histogram_bucket_derives_every_scalar_from_the_window() {
        let summary = HistogramSummary {
            count: 100,
            sum: 5000.0,
            min: None,
            max: None,
            bounds: vec![10.0, 50.0, 100.0, 200.0],
            bucket_counts: vec![5, 20, 50, 20, 5],
        };
        let b = histogram_bucket(
            at(0),
            None,
            summary.clone(),
            MetricAggregation::Quantile(0.5),
        );
        assert_eq!((b.count, b.avg_value), (100, 50.0));
        assert!((b.value - 75.0).abs() < 1e-9);
        assert_eq!(b.quantiles, vec![(0.5, b.value)]);
        // No reported min/max: estimated from the non-empty buckets.
        assert_eq!((b.min_value, b.max_value), (0.0, 200.0));
        let count = histogram_bucket(at(0), None, summary.clone(), MetricAggregation::Count);
        assert_eq!(count.value, 100.0);
        let sum = histogram_bucket(at(0), None, summary, MetricAggregation::Sum);
        assert_eq!(sum.value, 5000.0);
    }

    #[test]
    fn an_empty_window_reads_as_zero_not_as_an_error() {
        let summary = HistogramSummary {
            count: 0,
            sum: 0.0,
            min: None,
            max: None,
            bounds: vec![10.0],
            bucket_counts: vec![0, 0],
        };
        let b = histogram_bucket(at(0), None, summary, MetricAggregation::Quantile(0.95));
        assert_eq!(
            (b.count, b.value, b.min_value, b.max_value),
            (0, 0.0, 0.0, 0.0)
        );
    }

    #[test]
    fn bucket_range_reads_the_overflow_bucket_as_the_last_bound() {
        assert_eq!(
            bucket_range(&[10.0, 50.0], &[0, 2, 1]),
            (Some(10.0), Some(50.0))
        );
        assert_eq!(bucket_range(&[10.0, 50.0], &[0, 0, 0]), (None, None));
    }
}
