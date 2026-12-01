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

use std::collections::{BTreeSet, HashMap};
use std::hash::Hash;

use chrono::{DateTime, Duration, Utc};

use crate::types::{HistogramSummary, MetricAggregation, MetricBucket};

/// The latest cumulative snapshot of one series within one time bucket.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CumulativeSnapshot<G> {
    /// Opaque series identity: metric, deployment, service, attribute set,
    /// start time.
    pub series: String,
    /// The output group (the `group_by` label values) this series belongs to.
    pub group: G,
    /// Start of the time bucket this snapshot is the latest of.
    pub bucket: DateTime<Utc>,
    /// When the snapshot was taken (the point's timestamp).
    pub timestamp: DateTime<Utc>,
    /// The series start time, when the producer reported one.
    pub start_time: Option<DateTime<Utc>>,
    pub count: u64,
    /// Running sum, when the producer reported one (OTLP makes it optional).
    pub sum: Option<f64>,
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

/// Whether a snapshot can be returned for a query starting at `start`. A
/// snapshot taken before the start only serves as the next window's baseline,
/// even when its bucket overlaps the start.
pub(crate) fn snapshot_in_range(timestamp: DateTime<Utc>, start: Option<DateTime<Utc>>) -> bool {
    start.is_none_or(|start| timestamp >= start)
}

/// Streams per-(bucket, series) cumulative snapshots into per-(bucket, group)
/// window increases, holding only the previous snapshot and the output.
///
/// Snapshots must arrive ordered by `(series, bucket)`; the stores' queries
/// sort them that way and stream the rows, so memory is bounded by the output
/// (at most `max_keys` windows), never by the number of snapshots scanned.
///
/// - A series' first snapshot has no earlier one to subtract. Its whole count
///   belongs to its bucket only when the series started inside the part of
///   that bucket the query returns: at or after both the bucket start and
///   `query_start` (or, for a producer that reports no start time, when the
///   query had no lower bound). Otherwise it is only the baseline of the
///   next window.
/// - `keep` decides which snapshots produce a window (those read before the
///   query start are only baselines); every snapshot is still a baseline.
/// - Windows are ranked by `(bucket, group)`. Past `max_keys`, a better key
///   evicts the worst one and a worse key is refused, so the earliest buckets
///   are kept (like the query's row limit) and a refused key can never come
///   back with a partial count. [`Self::finish`] reports the truncation.
///
/// Windowed summaries carry no min/max: a cumulative point's min/max cover the
/// series' whole lifetime, not the window.
pub(crate) struct CumulativeWindows<G, F> {
    query_start: Option<DateTime<Utc>>,
    keep: F,
    max_keys: usize,
    prev: Option<CumulativeSnapshot<G>>,
    out: HashMap<(DateTime<Utc>, G), HistogramSummary>,
    ranked: BTreeSet<(DateTime<Utc>, G)>,
    truncated: bool,
}

impl<G, F> CumulativeWindows<G, F>
where
    G: Clone + Eq + Hash + Ord,
    F: Fn(&CumulativeSnapshot<G>) -> bool,
{
    pub(crate) fn new(query_start: Option<DateTime<Utc>>, keep: F, max_keys: usize) -> Self {
        Self {
            query_start,
            keep,
            max_keys: max_keys.max(1),
            prev: None,
            out: HashMap::new(),
            ranked: BTreeSet::new(),
            truncated: false,
        }
    }

    /// Add the next snapshot, in `(series, bucket, timestamp)` order. A
    /// snapshot taken before the query start may share its bucket with the
    /// next one (the bucket that holds the start): it is then that bucket's
    /// baseline, so the bucket counts what was observed since that snapshot.
    /// That is an approximation: a cumulative snapshot does not say when each
    /// observation happened, so observations made between the baseline and
    /// the query start are counted too. They are kept rather than dropped,
    /// since dropping them would also drop the ones made after the start.
    pub(crate) fn push(&mut self, snapshot: CumulativeSnapshot<G>) {
        let prev = self.prev.take().filter(|p| {
            p.series == snapshot.series
                && p.bucket <= snapshot.bucket
                && p.timestamp < snapshot.timestamp
        });
        if (self.keep)(&snapshot) {
            if let Some(increase) = window_increase(prev.as_ref(), &snapshot, self.query_start) {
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
            match self.ranked.last() {
                Some(worst) if key < *worst => {
                    let worst = worst.clone();
                    self.ranked.remove(&worst);
                    self.out.remove(&worst);
                }
                _ => return,
            }
        }
        self.ranked.insert(key.clone());
        self.out.insert(key, increase);
    }

    /// The windows, and whether `max_keys` truncated them.
    pub(crate) fn finish(self) -> (HashMap<(DateTime<Utc>, G), HistogramSummary>, bool) {
        (self.out, self.truncated)
    }
}

/// [`CumulativeWindows`] over an unordered list, for tests.
#[cfg(test)]
pub(crate) fn window_cumulative<G, F>(
    mut snapshots: Vec<CumulativeSnapshot<G>>,
    query_start: Option<DateTime<Utc>>,
    keep: F,
) -> HashMap<(DateTime<Utc>, G), HistogramSummary>
where
    G: Clone + Eq + Hash + Ord,
    F: Fn(&CumulativeSnapshot<G>) -> bool,
{
    snapshots.sort_by(|a, b| {
        a.series
            .cmp(&b.series)
            .then(a.bucket.cmp(&b.bucket))
            .then(a.timestamp.cmp(&b.timestamp))
    });
    let mut windows = CumulativeWindows::new(query_start, keep, usize::MAX);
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
    query_start: Option<DateTime<Utc>>,
) -> Option<HistogramSummary> {
    let whole = || HistogramSummary {
        count: cur.count,
        sum: cur
            .sum
            .unwrap_or_else(|| estimate_sum(&cur.bounds, &cur.bucket_counts)),
        min: None,
        max: None,
        bounds: cur.bounds.clone(),
        bucket_counts: cur.bucket_counts.clone(),
    };
    let Some(prev) = prev else {
        let started_in_bucket = match cur.start_time {
            Some(started) => {
                let returned_from = query_start.map_or(cur.bucket, |q| q.max(cur.bucket));
                started >= returned_from
            }
            None => query_start.is_none(),
        };
        return started_in_bucket.then(whole);
    };
    // A series that changed its bucket bounds without restarting is the same
    // stream (bounds are not part of a cumulative series' identity): both
    // snapshots are compared on the bounds they share, so only the
    // observations since `prev` are counted. With no shared bound the window
    // is one bucket, and its quantile is unavailable.
    let (bounds, prev_counts, cur_counts) =
        if prev.bounds == cur.bounds && prev.bucket_counts.len() == cur.bucket_counts.len() {
            (
                cur.bounds.clone(),
                prev.bucket_counts.clone(),
                cur.bucket_counts.clone(),
            )
        } else {
            let shared: Vec<f64> = cur
                .bounds
                .iter()
                .filter(|b| prev.bounds.contains(b))
                .copied()
                .collect();
            let prev_counts = coarsen(&prev.bounds, &prev.bucket_counts, &shared);
            let cur_counts = coarsen(&cur.bounds, &cur.bucket_counts, &shared);
            (shared, prev_counts, cur_counts)
        };
    let comparable =
        cur.count >= prev.count && cur_counts.iter().zip(&prev_counts).all(|(c, p)| c >= p);
    if !comparable {
        // The running total went backwards: the series restarted, and
        // everything it holds now is new.
        return Some(whole());
    }
    let bucket_counts: Vec<u64> = cur_counts
        .iter()
        .zip(&prev_counts)
        .map(|(c, p)| c - p)
        .collect();
    let sum = match (cur.sum, prev.sum) {
        (Some(c), Some(p)) => c - p,
        // One side has no sum: estimate the window's from its buckets rather
        // than subtracting a sum that was never reported.
        _ => estimate_sum(&bounds, &bucket_counts),
    };
    Some(HistogramSummary {
        count: cur.count - prev.count,
        sum,
        min: None,
        max: None,
        bounds,
        bucket_counts,
    })
}

/// A histogram's sum estimated from its buckets, for a window whose producer
/// omitted the sum. Every observation is placed at a value inside its bucket:
/// a bounded bucket's midpoint; the overflow bucket's finite lower edge; the
/// first bucket's midpoint of `[0, upper]` when `upper` is positive (the same
/// zero lower bound [`histogram_quantile`] assumes), otherwise its upper edge,
/// since `(-inf, upper]` has no other finite point to use. A histogram with no
/// bounds has no finite point at all and contributes zero.
pub(crate) fn estimate_sum(bounds: &[f64], bucket_counts: &[u64]) -> f64 {
    bucket_counts
        .iter()
        .enumerate()
        .map(|(i, count)| {
            let at = match (i.checked_sub(1).and_then(|j| bounds.get(j)), bounds.get(i)) {
                // Halved first, so two large finite bounds cannot overflow.
                (Some(lower), Some(upper)) => lower / 2.0 + upper / 2.0,
                (None, Some(upper)) if *upper > 0.0 => upper / 2.0,
                (None, Some(upper)) => *upper,
                (Some(lower), None) => *lower,
                (None, None) => 0.0,
            };
            *count as f64 * at
        })
        .sum()
}

/// [`estimate_sum`] for points that reported a min and/or max but no sum:
/// the estimated mean is kept inside the reported extrema, so a window never
/// reports a mean above its max or below its min.
pub(crate) fn estimate_sum_within(
    bounds: &[f64],
    bucket_counts: &[u64],
    min: Option<f64>,
    max: Option<f64>,
) -> f64 {
    let estimate = estimate_sum(bounds, bucket_counts);
    let count: u64 = bucket_counts.iter().sum();
    if count == 0 {
        return estimate;
    }
    let mut mean = estimate / count as f64;
    if let Some(min) = min {
        mean = mean.max(min);
    }
    if let Some(max) = max {
        mean = mean.min(max);
    }
    mean * count as f64
}

/// Keep the rows of the first `limit` distinct `(bucket, group)` keys of a
/// list sorted by that key, every row of each kept key included: the readers
/// apply their row limit to keys, and one key can hold both a scalar row and
/// a histogram window.
pub(crate) fn truncate_to_keys<G: PartialEq>(rows: &mut Vec<(G, MetricBucket)>, limit: usize) {
    let mut keys = 0_usize;
    let mut cut = rows.len();
    for i in 0..rows.len() {
        let new_key = match (i.checked_sub(1).and_then(|p| rows.get(p)), rows.get(i)) {
            (Some((pg, pb)), Some((g, b))) => pb.bucket != b.bucket || pg != g,
            _ => true,
        };
        if new_key {
            keys += 1;
            if keys > limit {
                cut = i;
                break;
            }
        }
    }
    rows.truncate(cut);
}

/// Add `other` into `into`, independent of merge order and without dropping
/// any series' observations.
///
/// Count and sum always add up. Bucket counts add up position by position
/// when both share a layout. When the bounds differ (replicas mid-rollout of
/// new buckets), both are coarsened onto the bounds they share: every source
/// bucket lies inside exactly one bucket of the shared layout, so no
/// observation is placed outside the range it was recorded in; only
/// resolution is lost. With no shared bound at all, the result is a single
/// bucket, and a quantile is unavailable ([`histogram_bucket`] leaves
/// `quantiles` empty) rather than read from a bucket the observations may not
/// be in. An empty side adopts the other's layout.
///
/// An exact min/max survives only if every non-empty side reported one;
/// otherwise it is left to the estimate from the combined buckets.
pub(crate) fn merge_summary(into: &mut HistogramSummary, other: HistogramSummary) {
    into.min = merged_extremum(into.count, into.min, other.count, other.min, f64::min);
    into.max = merged_extremum(into.count, into.max, other.count, other.max, f64::max);
    into.count += other.count;
    into.sum += other.sum;
    if into.bounds == other.bounds && into.bucket_counts.len() == other.bucket_counts.len() {
        for (a, b) in into.bucket_counts.iter_mut().zip(&other.bucket_counts) {
            *a += b;
        }
        return;
    }
    if other.bucket_counts.iter().all(|c| *c == 0) {
        return;
    }
    if into.bucket_counts.iter().all(|c| *c == 0) {
        into.bounds = other.bounds;
        into.bucket_counts = other.bucket_counts;
        return;
    }
    let shared: Vec<f64> = into
        .bounds
        .iter()
        .filter(|b| other.bounds.contains(b))
        .copied()
        .collect();
    let mut counts = coarsen(&into.bounds, &into.bucket_counts, &shared);
    for (a, b) in counts
        .iter_mut()
        .zip(coarsen(&other.bounds, &other.bucket_counts, &shared))
    {
        *a += b;
    }
    into.bounds = shared;
    into.bucket_counts = counts;
}

/// Move counts laid out on `bounds` onto `target` (a subset of `bounds`):
/// bucket `(lower, upper]` goes to the first target bucket whose upper bound
/// is at least `upper`, which contains it; the overflow bucket goes to the
/// overflow bucket.
fn coarsen(bounds: &[f64], bucket_counts: &[u64], target: &[f64]) -> Vec<u64> {
    let mut out = vec![0_u64; target.len() + 1];
    for (i, count) in bucket_counts.iter().enumerate() {
        let at = bounds
            .get(i)
            .and_then(|upper| target.iter().position(|t| t >= upper))
            .unwrap_or(target.len());
        if let Some(slot) = out.get_mut(at) {
            *slot += count;
        }
    }
    out
}

fn merged_extremum(
    count_a: u64,
    a: Option<f64>,
    count_b: u64,
    b: Option<f64>,
    pick: fn(f64, f64) -> f64,
) -> Option<f64> {
    match (count_a, count_b) {
        (0, _) => b,
        (_, 0) => a,
        _ => Some(pick(a?, b?)),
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
    let mean = (summary.count > 0).then(|| summary.sum / summary.count as f64);
    let avg_value = mean.unwrap_or(0.0);
    let (est_min, est_max) = bucket_range(&summary.bounds, &summary.bucket_counts, mean);
    let min_value = summary.min.or(est_min).unwrap_or(0.0);
    let max_value = summary.max.or(est_max).unwrap_or(0.0);
    // A quantile the buckets cannot locate (no finite bound, e.g. layouts
    // that share none) is reported as unavailable: `quantiles` stays empty,
    // and `value`, which the API requires, carries the window mean.
    let quantile = aggregation.quantile().and_then(|q| {
        histogram_quantile(q, &summary.bounds, &summary.bucket_counts).map(|v| (q, v))
    });
    let value = match aggregation {
        MetricAggregation::Sum => summary.sum,
        MetricAggregation::Count => summary.count as f64,
        MetricAggregation::Min => min_value,
        MetricAggregation::Max => max_value,
        MetricAggregation::Quantile(_) => quantile.map_or(avg_value, |(_, v)| v),
        MetricAggregation::Avg | MetricAggregation::RatePerSec => avg_value,
    };
    let quantiles = quantile.into_iter().collect();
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

/// Estimated min and max of a window without reported extrema, from its
/// non-empty buckets and its mean. A finite bucket edge is a true bound; the
/// unbounded buckets are not, so there the estimate is the tightest value the
/// data proves: the max is at least the largest finite bound and at least the
/// mean, the min at most the mean. `None` for an empty histogram.
fn bucket_range(
    bounds: &[f64],
    bucket_counts: &[u64],
    mean: Option<f64>,
) -> (Option<f64>, Option<f64>) {
    let (Some(first), Some(last)) = (
        bucket_counts.iter().position(|c| *c > 0),
        bucket_counts.iter().rposition(|c| *c > 0),
    ) else {
        return (None, None);
    };
    let lower = match first.checked_sub(1).and_then(|i| bounds.get(i)) {
        Some(edge) => Some(*edge),
        // The first bucket is unbounded below.
        None => {
            let edge = bounds.first().map(|b| b.min(0.0));
            match (edge, mean) {
                (Some(e), Some(m)) => Some(e.min(m)),
                (e, m) => e.or(m),
            }
        }
    };
    let upper = match bounds.get(last) {
        Some(edge) => Some(*edge),
        // The overflow bucket is unbounded above.
        None => match (bounds.last(), mean) {
            (Some(e), Some(m)) => Some(e.max(m)),
            (e, m) => e.copied().or(m),
        },
    };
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
            timestamp: at(minute) + Duration::minutes(4),
            start_time: Some(at(-60)),
            count: counts.iter().sum(),
            sum: Some(counts[0] as f64 * 5.0 + counts[2] as f64 * 300.0),
            bounds: BOUNDS.to_vec(),
            bucket_counts: counts.to_vec(),
        }
    }

    fn windows(
        snapshots: Vec<CumulativeSnapshot<String>>,
        query_start: Option<DateTime<Utc>>,
    ) -> Vec<(DateTime<Utc>, Vec<u64>)> {
        let mut out: Vec<_> = window_cumulative(snapshots, query_start, |_| true)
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
    fn a_series_that_started_inside_the_bucket_counts_whole() {
        let mut first = snap("a", 5, [3, 0, 0, 0]);
        first.start_time = Some(at(6));
        assert_eq!(
            windows(vec![first], Some(at(-5))),
            vec![(at(5), vec![3, 0, 0, 0])]
        );
    }

    #[test]
    fn a_series_that_started_before_the_bucket_is_only_a_baseline() {
        // Scanned from 0, the series started at 2 and first exported in the
        // bucket starting at 10: its observations from before 10 are not
        // that bucket's, so the first snapshot only anchors the next one.
        let mut first = snap("a", 10, [100, 0, 0, 0]);
        first.start_time = Some(at(2));
        let mut next = snap("a", 15, [130, 0, 0, 0]);
        next.start_time = Some(at(2));
        assert_eq!(
            windows(vec![first, next], Some(at(0))),
            vec![(at(15), vec![30, 0, 0, 0])]
        );
    }

    #[test]
    fn a_first_snapshot_counts_only_from_an_unaligned_query_start() {
        // Query from 12 (bucket 10 holds the start). A series that started at
        // 11 has observations from before 12 in its first snapshot: baseline
        // only. One that started at 13 counts whole.
        let first = |series: &str, started| {
            let mut s = snap(series, 10, [5, 0, 0, 0]);
            s.start_time = Some(at(started));
            s
        };
        assert!(windows(vec![first("a", 11)], Some(at(12))).is_empty());
        assert_eq!(
            windows(vec![first("b", 13)], Some(at(12))),
            vec![(at(10), vec![5, 0, 0, 0])]
        );
    }

    #[test]
    fn without_a_lower_bound_a_series_without_start_time_counts_whole() {
        let mut only = snap("a", 5, [3, 0, 0, 0]);
        only.start_time = None;
        assert_eq!(windows(vec![only], None), vec![(at(5), vec![3, 0, 0, 0])]);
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
    fn changed_bounds_continue_the_series_on_shared_bounds() {
        // Bounds [10, 100, 500] -> [10, 50, 500] without a restart: compared
        // on [10, 500], only the 10 new observations in (10, 500] count.
        let mut later = snap("a", 5, [100, 5, 5, 0]);
        later.bounds = vec![10.0, 50.0, 500.0];
        let summaries = window_cumulative(
            vec![snap("a", 0, [100, 0, 0, 0]), later],
            Some(at(-5)),
            |_| true,
        );
        let s = &summaries[&(at(5), String::new())];
        assert_eq!(s.count, 10);
        assert_eq!(s.bounds, vec![10.0, 500.0]);
        assert_eq!(s.bucket_counts, vec![0, 10, 0]);
    }

    #[test]
    fn changed_bounds_with_fewer_observations_are_a_reset() {
        let mut later = snap("a", 5, [20, 0, 0, 0]);
        later.bounds = vec![5.0, 50.0, 500.0];
        let out = windows(vec![snap("a", 0, [100, 0, 0, 0]), later], Some(at(-5)));
        assert_eq!(out, vec![(at(5), vec![20, 0, 0, 0])]);
    }

    #[test]
    fn changed_bounds_with_nothing_shared_keep_count_and_drop_the_quantile() {
        let mut later = snap("a", 5, [100, 0, 0, 0]);
        later.count = 130;
        later.bucket_counts = vec![100, 30];
        later.bounds = vec![7.0];
        let summaries = window_cumulative(
            vec![snap("a", 0, [100, 0, 0, 0]), later],
            Some(at(-5)),
            |_| true,
        );
        let s = &summaries[&(at(5), String::new())];
        assert_eq!(
            (s.count, s.bounds.clone(), s.bucket_counts.clone()),
            (30, vec![], vec![30])
        );
        assert_eq!(histogram_quantile(0.95, &s.bounds, &s.bucket_counts), None);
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
            |s| s.bucket >= at(10),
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
    fn only_snapshots_taken_after_the_start_are_returned() {
        let start = at(7);
        assert!(!snapshot_in_range(at(6), Some(start)));
        assert!(snapshot_in_range(at(7), Some(start)));
        assert!(snapshot_in_range(at(9), Some(start)));
        assert!(snapshot_in_range(at(-100), None));
    }

    #[test]
    fn a_snapshot_before_the_start_in_the_start_bucket_is_only_a_baseline() {
        // Query from 7; the bucket at 5 holds a snapshot taken at 6 (before
        // the start) and series "b"'s at 9. Only "b"'s is returned, but "a"'s
        // still anchors its next window.
        let start = Some(at(7));
        let mut a5 = snap("a", 5, [10, 0, 0, 0]);
        a5.timestamp = at(6);
        let mut b5 = snap("b", 5, [3, 0, 0, 0]);
        b5.timestamp = at(9);
        b5.start_time = Some(at(8));
        let mut a10 = snap("a", 10, [16, 0, 0, 0]);
        a10.timestamp = at(11);
        let out: Vec<_> = {
            let mut v: Vec<_> = window_cumulative(vec![a5, b5, a10], Some(at(-5)), |s| {
                snapshot_in_range(s.timestamp, start)
            })
            .into_iter()
            .map(|((b, _), s)| (b, s.count))
            .collect();
            v.sort();
            v
        };
        assert_eq!(out, vec![(at(5), 3), (at(10), 6)]);
    }

    #[test]
    fn a_window_without_a_reported_sum_estimates_it_from_its_buckets() {
        let mut first = snap("a", 0, [10, 0, 0, 0]);
        first.sum = None;
        let mut next = snap("a", 5, [10, 4, 0, 0]);
        next.sum = None;
        let summaries = window_cumulative(vec![first, next], Some(at(-5)), |_| true);
        let s = &summaries[&(at(5), String::new())];
        // Four observations in (10, 100]: midpoint 55 each.
        assert_eq!((s.count, s.sum), (4, 220.0));
    }

    #[test]
    fn an_estimated_sum_keeps_every_observation_inside_its_bucket() {
        // First bucket with a positive bound: midpoint of [0, upper].
        assert_eq!(estimate_sum(&[10.0, 100.0], &[2, 0, 0]), 10.0);
        // First bucket with a negative or zero bound: its upper edge, never a
        // value above it.
        assert_eq!(estimate_sum(&[-10.0, 0.0], &[3, 0, 0]), -30.0);
        assert_eq!(estimate_sum(&[0.0, 5.0], &[4, 0, 0]), 0.0);
        // Bounded bucket at its midpoint, overflow at its lower edge.
        assert_eq!(estimate_sum(&[-10.0, 0.0], &[0, 2, 1]), -10.0 + 0.0);
        // No bounds at all: one bucket with no finite edge.
        assert_eq!(estimate_sum(&[], &[5]), 0.0);
        // Large finite bounds do not overflow to infinity.
        let large = estimate_sum(&[1e308, 1.1e308], &[0, 1, 0]);
        assert!(
            large.is_finite() && (large / 1.05e308 - 1.0).abs() < 1e-12,
            "{large}"
        );
    }

    #[test]
    fn an_estimated_mean_stays_inside_the_reported_extrema() {
        // Two observations in (-20, -10], both reported at -19.
        assert_eq!(
            estimate_sum_within(&[-20.0, -10.0], &[0, 2, 0], Some(-19.0), Some(-19.0)),
            -38.0
        );
        // Without extrema the midpoint estimate stands.
        assert_eq!(
            estimate_sum_within(&[-20.0, -10.0], &[0, 2, 0], None, None),
            -30.0
        );
        // Only a min that the estimate already respects changes nothing.
        assert_eq!(
            estimate_sum_within(&[-20.0, -10.0], &[0, 2, 0], Some(-20.0), None),
            -30.0
        );
    }

    #[test]
    fn truncation_counts_keys_and_keeps_every_row_of_a_kept_key() {
        let row = |minute, group: &str, count| {
            (
                group.to_string(),
                MetricBucket {
                    bucket: at(minute),
                    avg_value: 0.0,
                    min_value: 0.0,
                    max_value: 0.0,
                    count,
                    value: 0.0,
                    quantiles: Vec::new(),
                    histogram_summary: None,
                    series_key: None,
                },
            )
        };
        let mut rows = vec![
            row(0, "a", 1),
            row(0, "a", 2),
            row(0, "b", 3),
            row(5, "a", 4),
        ];
        truncate_to_keys(&mut rows, 1);
        assert_eq!(
            rows.iter().map(|(_, b)| b.count).collect::<Vec<_>>(),
            vec![1, 2]
        );
        truncate_to_keys(&mut rows, 0);
        assert!(rows.is_empty());
    }

    #[test]
    fn a_sum_reported_on_one_side_only_is_not_subtracted() {
        let first = snap("a", 0, [10, 0, 0, 0]);
        let mut next = snap("a", 5, [12, 0, 0, 0]);
        next.sum = None;
        let summaries = window_cumulative(vec![first, next], Some(at(-5)), |_| true);
        let s = &summaries[&(at(5), String::new())];
        // Two observations in [0, 10]: midpoint 5 each, not 0 - 50.
        assert_eq!((s.count, s.sum), (2, 10.0));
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
            // No start time and no lower bound: every first snapshot counts.
            windows.push(CumulativeSnapshot {
                start_time: None,
                ..snapshot
            });
        }
        let (out, truncated) = windows.finish();
        let mut buckets: Vec<_> = out.keys().map(|(b, _)| *b).collect();
        buckets.sort();
        assert!(truncated);
        assert_eq!(buckets, vec![at(0), at(5)]);
    }

    #[test]
    fn the_cap_evicts_one_key_and_never_readmits_a_refused_one() {
        let grouped = |series: &str, group: &str, minute, counts| {
            let mut s = snap(series, minute, counts);
            s.group = group.to_string();
            s.start_time = Some(at(minute));
            s
        };
        let mut windows = CumulativeWindows::new(None, |_| true, 2);
        for snapshot in [
            grouped("a", "x", 5, [1, 0, 0, 0]),
            grouped("b", "y", 5, [2, 0, 0, 0]),
            // A better key evicts only the worst one, (5, "y").
            grouped("c", "x", 0, [4, 0, 0, 0]),
            // (5, "y") is now past the cap: refused, not re-added partially.
            grouped("d", "y", 5, [8, 0, 0, 0]),
            // (5, "x") is still held and keeps accumulating.
            grouped("e", "x", 5, [16, 0, 0, 0]),
        ] {
            windows.push(snapshot);
        }
        let (out, truncated) = windows.finish();
        let mut got: Vec<_> = out.into_iter().map(|((b, g), s)| (b, g, s.count)).collect();
        got.sort();
        assert!(truncated);
        assert_eq!(
            got,
            vec![(at(0), "x".to_string(), 4), (at(5), "x".to_string(), 17)]
        );
    }

    #[test]
    fn a_pre_start_snapshot_is_the_baseline_of_its_own_bucket() {
        // Query from 7; bucket 5 holds the start. The series exported 90 at
        // 4 (bucket 0), 100 at 6 (before the start) and 110 at 9. Only the 10
        // observed after the start belong to bucket 5.
        let start = Some(at(7));
        let point = |bucket, taken, count| {
            let mut s = snap("a", bucket, [count, 0, 0, 0]);
            s.timestamp = at(taken);
            s
        };
        let out: Vec<_> = window_cumulative(
            vec![point(0, 4, 90), point(5, 6, 100), point(5, 9, 110)],
            Some(at(7)),
            |s| snapshot_in_range(s.timestamp, start),
        )
        .into_iter()
        .map(|((b, _), s)| (b, s.count))
        .collect();
        assert_eq!(out, vec![(at(5), 10)]);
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
    fn merge_adds_matching_layouts_position_by_position() {
        let mut a = histogram_summary(5, &[10.0], vec![3, 2]);
        merge_summary(&mut a, histogram_summary(4, &[10.0], vec![4, 0]));
        assert_eq!((a.count, a.bucket_counts.clone()), (9, vec![7, 2]));
    }

    #[test]
    fn merge_of_different_layouts_keeps_every_observation_in_any_order() {
        let a = histogram_summary(4, &[10.0, 50.0, 100.0], vec![1, 1, 1, 1]);
        let b = histogram_summary(6, &[10.0, 100.0], vec![2, 3, 1]);
        let c = histogram_summary(3, &[10.0, 50.0, 100.0], vec![0, 3, 0, 0]);
        let fields =
            |s: &HistogramSummary| (s.count, s.sum, s.bounds.clone(), s.bucket_counts.clone());
        let mut abc = a.clone();
        merge_summary(&mut abc, b.clone());
        merge_summary(&mut abc, c.clone());
        let mut cab = c;
        merge_summary(&mut cab, a);
        merge_summary(&mut cab, b);
        assert_eq!(fields(&abc), fields(&cab));
        assert_eq!((abc.count, abc.sum), (13, 13.0));
        // Coarsened onto the shared bounds [10, 100]: (10,50] and (50,100]
        // both lie inside (10,100].
        assert_eq!(abc.bounds, vec![10.0, 100.0]);
        // a: [1, 1+1, 1], b: [2, 3, 1], c: [0, 3, 0].
        assert_eq!(abc.bucket_counts, vec![3, 8, 2]);
    }

    #[test]
    fn merging_layouts_never_moves_observations_out_of_their_range() {
        // 99 observations above 10 on bounds [10], one at or below 1e6 on
        // bounds [1e6]: nothing is shared, so no bucket can place either
        // group correctly, and the quantile is unavailable instead of
        // reading the 99 as 1e6.
        let mut a = histogram_summary(99, &[10.0], vec![0, 99]);
        merge_summary(&mut a, histogram_summary(1, &[1_000_000.0], vec![1, 0]));
        assert_eq!((a.count, a.bounds.clone()), (100, Vec::<f64>::new()));
        assert_eq!(a.bucket_counts, vec![100]);
        assert_eq!(histogram_quantile(0.95, &a.bounds, &a.bucket_counts), None);
    }

    #[test]
    fn a_quantile_the_buckets_cannot_locate_is_reported_unavailable() {
        let mut merged = histogram_summary(99, &[10.0], vec![0, 99]);
        merged.sum = 99.0 * 11.0;
        let mut other = histogram_summary(1, &[1_000_000.0], vec![1, 0]);
        other.sum = 1_000_000.0;
        merge_summary(&mut merged, other);
        let b = histogram_bucket(at(0), None, merged, MetricAggregation::Quantile(0.95));
        assert!(b.quantiles.is_empty(), "{:?}", b.quantiles);
        assert_eq!(b.count, 100);
        assert_eq!(b.value, b.avg_value);
    }

    #[test]
    fn an_empty_side_adopts_the_other_layout() {
        let mut empty = histogram_summary(0, &[], vec![0]);
        merge_summary(&mut empty, histogram_summary(2, &[10.0], vec![1, 1]));
        assert_eq!(
            (empty.bounds.clone(), empty.bucket_counts.clone()),
            (vec![10.0], vec![1, 1])
        );
        let mut full = histogram_summary(2, &[10.0], vec![1, 1]);
        merge_summary(&mut full, histogram_summary(0, &[50.0], vec![0, 0]));
        assert_eq!(
            (full.bounds.clone(), full.bucket_counts.clone()),
            (vec![10.0], vec![1, 1])
        );
    }

    #[test]
    fn merge_keeps_exact_extrema_only_when_every_side_reported_them() {
        let mut with = histogram_summary(2, &[10.0], vec![2, 0]);
        with.min = Some(1.0);
        with.max = Some(4.0);
        let mut other = with.clone();
        other.min = Some(0.5);
        other.max = Some(3.0);
        let mut both = with.clone();
        merge_summary(&mut both, other);
        assert_eq!((both.min, both.max), (Some(0.5), Some(4.0)));

        let mut partial = with.clone();
        merge_summary(&mut partial, histogram_summary(3, &[10.0], vec![3, 0]));
        assert_eq!((partial.min, partial.max), (None, None));

        let mut empty_side = with.clone();
        merge_summary(&mut empty_side, histogram_summary(0, &[10.0], vec![0, 0]));
        assert_eq!((empty_side.min, empty_side.max), (Some(1.0), Some(4.0)));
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
    fn bucket_range_reads_finite_edges_and_bounds_the_open_ones_by_the_mean() {
        assert_eq!(
            bucket_range(&[10.0, 50.0], &[0, 2, 0], Some(30.0)),
            (Some(10.0), Some(50.0))
        );
        // Overflow: the max is at least the last bound and at least the mean.
        assert_eq!(
            bucket_range(&[10.0, 50.0], &[0, 2, 1], Some(20.0)),
            (Some(10.0), Some(50.0))
        );
        assert_eq!(
            bucket_range(&[10.0, 50.0], &[0, 0, 3], Some(900.0)),
            (Some(50.0), Some(900.0))
        );
        // No bounds at all: only the mean is known.
        assert_eq!(bucket_range(&[], &[4], Some(7.0)), (Some(7.0), Some(7.0)));
        assert_eq!(bucket_range(&[10.0, 50.0], &[0, 0, 0], None), (None, None));
    }
}
