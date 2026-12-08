// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The statistics behind an impact comparison (ADR-126 D4).
//!
//! Plain closed forms, no sampling: a 95% interval on the difference of two
//! proportions (normal approximation), and a prediction interval for a
//! count or an amount against the same hours of earlier periods (its spread
//! from history, floored at Poisson noise). Each returns `None` when the
//! inputs cannot support an interval, never a made-up one.

/// Two-sided 95% normal quantile.
pub const Z95: f64 = 1.959_963_984_540_054;

/// A difference `after - before` with its 95% interval.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Difference {
    pub before: f64,
    pub after: f64,
    pub change: f64,
    pub lower: f64,
    pub upper: f64,
}

impl Difference {
    /// The interval excludes zero.
    pub fn significant(&self) -> bool {
        self.lower > 0.0 || self.upper < 0.0
    }
}

/// `successes / trials` before and after, as a difference of proportions.
pub fn proportion_difference(
    before_successes: i64,
    before_trials: i64,
    after_successes: i64,
    after_trials: i64,
) -> Option<Difference> {
    if before_trials <= 0 || after_trials <= 0 {
        return None;
    }
    let p1 = before_successes.clamp(0, before_trials) as f64 / before_trials as f64;
    let p2 = after_successes.clamp(0, after_trials) as f64 / after_trials as f64;
    let se =
        (p1 * (1.0 - p1) / before_trials as f64 + p2 * (1.0 - p2) / after_trials as f64).sqrt();
    let change = p2 - p1;
    Some(Difference {
        before: p1,
        after: p2,
        change,
        lower: change - Z95 * se,
        upper: change + Z95 * se,
    })
}

/// Two-sided 95% Student t quantile for `df` degrees of freedom.
pub fn t95(df: usize) -> f64 {
    const TABLE: [f64; 10] = [
        12.706, 4.303, 3.182, 2.776, 2.571, 2.447, 2.365, 2.306, 2.262, 2.228,
    ];
    match df {
        0 => f64::INFINITY,
        1..=10 => TABLE[df - 1],
        11..=30 => 2.042 + (2.201 - 2.042) * (30 - df) as f64 / 19.0,
        _ => Z95,
    }
}

/// `after` against earlier periods of the same length at the same clock
/// hours. The interval is a t prediction interval for one more period:
/// `t(n-1) * sqrt(var * (1 + 1/n))`, where `var` is the periods' own
/// spread (day-to-day variation included), never below `noise_floor`, the
/// variance chance alone gives a period this size (a Poisson count's mean,
/// a compound Poisson sum's mean of squares). `None` below two periods.
pub fn baseline_difference(baseline: &[f64], after: f64, noise_floor: f64) -> Option<Difference> {
    let n = baseline.len();
    if n < 2 || baseline.iter().any(|v| !v.is_finite()) || !after.is_finite() {
        return None;
    }
    let mean = baseline.iter().sum::<f64>() / n as f64;
    let spread = baseline.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
    let variance = spread.max(noise_floor.max(0.0));
    let half = t95(n - 1) * (variance * (1.0 + 1.0 / n as f64)).sqrt();
    let change = after - mean;
    Some(Difference {
        before: mean,
        after,
        change,
        lower: change - half,
        upper: change + half,
    })
}

/// Two totals over windows of the same length, `after - before`, with a 95%
/// interval from the variance chance alone gives each: a Poisson count's
/// own value, a compound Poisson sum's sum of squares. `None` when a value
/// is not finite.
pub fn total_difference(
    before: f64,
    before_variance: f64,
    after: f64,
    after_variance: f64,
) -> Option<Difference> {
    if ![before, before_variance, after, after_variance]
        .iter()
        .all(|v| v.is_finite())
    {
        return None;
    }
    let half = Z95 * (before_variance.max(0.0) + after_variance.max(0.0)).sqrt();
    let change = after - before;
    Some(Difference {
        before,
        after,
        change,
        lower: change - half,
        upper: change + half,
    })
}

impl Difference {
    /// Every value divided by `by` (a total over a window, per hour).
    pub fn scaled(self, by: f64) -> Option<Self> {
        (by > 0.0).then(|| Self {
            before: self.before / by,
            after: self.after / by,
            change: self.change / by,
            lower: self.lower / by,
            upper: self.upper / by,
        })
    }
}

/// `(after - before) / before`, when `before` is not zero.
pub fn relative_change(before: f64, after: f64) -> Option<f64> {
    (before.abs() > f64::EPSILON).then(|| (after - before) / before)
}

/// Weighted mean of per-bucket values (p95 per bucket weighted by the
/// bucket's request count). `None` when no bucket carries weight.
pub fn weighted_mean(points: impl IntoIterator<Item = (f64, i64)>) -> Option<f64> {
    let (sum, weight) = points
        .into_iter()
        .filter(|(_, w)| *w > 0)
        .fold((0.0, 0i64), |(s, w), (value, weight)| {
            (s + value * weight as f64, w + weight)
        });
    (weight > 0).then(|| sum / weight as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_totals_differ_beyond_poisson_noise() {
        let d = total_difference(120.0, 120.0, 40.0, 40.0).expect("difference");
        assert_eq!(d.change, -80.0);
        let half = Z95 * 160f64.sqrt();
        assert!(
            (d.upper - (-80.0 + half)).abs() < 1e-9 && d.significant(),
            "{d:?}"
        );
        let same = total_difference(40.0, 40.0, 42.0, 42.0).expect("difference");
        assert!(!same.significant(), "{same:?}");
        assert!(total_difference(f64::NAN, 1.0, 1.0, 1.0).is_none());
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn a_large_drop_in_conversion_is_significant_and_a_small_one_is_not() {
        let d = proportion_difference(100, 1_000, 60, 1_000).unwrap();
        assert!(close(d.before, 0.10) && close(d.after, 0.06));
        assert!(d.significant() && d.upper < 0.0);

        let d = proportion_difference(10, 100, 9, 100).unwrap();
        assert!(!d.significant());
    }

    #[test]
    fn proportions_need_trials_on_both_sides() {
        assert!(proportion_difference(0, 0, 1, 10).is_none());
        // Successes above trials are clamped, never a proportion above one.
        assert!(close(
            proportion_difference(20, 10, 0, 10).unwrap().before,
            1.0
        ));
    }

    #[test]
    fn a_value_inside_the_day_to_day_spread_is_not_a_change() {
        // Earlier days: 100, 120, 90, 110, 80 visitors at the same hours.
        let days = [100.0, 120.0, 90.0, 110.0, 80.0];
        let d = baseline_difference(&days, 125.0, 100.0).unwrap();
        assert!(close(d.before, 100.0) && close(d.change, 25.0));
        assert!(!d.significant(), "{d:?}");
        // Twice the usual is.
        let d = baseline_difference(&days, 200.0, 100.0).unwrap();
        assert!(d.significant() && d.lower > 0.0);
        // As is an outage.
        assert!(baseline_difference(&days, 5.0, 100.0).unwrap().upper < 0.0);
    }

    #[test]
    fn identical_earlier_days_still_leave_room_for_chance() {
        // No spread at all: the Poisson floor keeps 105 from being called
        // a change against a steady 100.
        let d = baseline_difference(&[100.0; 5], 105.0, 100.0).unwrap();
        assert!(!d.significant(), "{d:?}");
        assert!(baseline_difference(&[100.0], 105.0, 100.0).is_none());
    }

    #[test]
    fn the_t_quantile_widens_with_few_periods() {
        assert!(close(t95(4), 2.776));
        assert!(t95(2) > t95(4) && t95(4) > t95(30));
        assert!(close(t95(500), Z95));
        let d = Difference {
            before: 240.0,
            after: 480.0,
            change: 240.0,
            lower: 120.0,
            upper: 360.0,
        };
        assert!(close(d.scaled(24.0).unwrap().after, 20.0));
        assert!(d.scaled(0.0).is_none());
    }

    #[test]
    fn relative_change_and_weighted_mean_handle_zeroes() {
        assert_eq!(relative_change(0.0, 5.0), None);
        assert!(close(relative_change(4.0, 5.0).unwrap(), 0.25));
        assert_eq!(weighted_mean([(100.0, 0)]), None);
        assert!(close(
            weighted_mean([(100.0, 1), (200.0, 3)]).unwrap(),
            175.0
        ));
    }
}
