// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The statistics behind an impact comparison (ADR-126 D4).
//!
//! Plain closed forms, no sampling: a 95% interval on the difference of two
//! proportions (normal approximation), of two rates (Poisson), and of two
//! summed amounts per hour (compound Poisson). Each returns `None` when the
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

/// Counts over windows of different lengths, compared per hour.
pub fn rate_difference(
    before_count: i64,
    before_hours: f64,
    after_count: i64,
    after_hours: f64,
) -> Option<Difference> {
    if before_hours <= 0.0 || after_hours <= 0.0 || before_count < 0 || after_count < 0 {
        return None;
    }
    let r1 = before_count as f64 / before_hours;
    let r2 = after_count as f64 / after_hours;
    let se = (before_count as f64 / before_hours.powi(2)
        + after_count as f64 / after_hours.powi(2))
    .sqrt();
    let change = r2 - r1;
    Some(Difference {
        before: r1,
        after: r2,
        change,
        lower: change - Z95 * se,
        upper: change + Z95 * se,
    })
}

/// A summed amount per hour, where the amounts arrive as a Poisson process
/// of sizes `x`: the variance of the sum is `Σx²`.
pub fn amount_rate_difference(
    before_sum: f64,
    before_sum_squares: f64,
    before_hours: f64,
    after_sum: f64,
    after_sum_squares: f64,
    after_hours: f64,
) -> Option<Difference> {
    if before_hours <= 0.0
        || after_hours <= 0.0
        || before_sum_squares < 0.0
        || after_sum_squares < 0.0
    {
        return None;
    }
    let r1 = before_sum / before_hours;
    let r2 = after_sum / after_hours;
    let se = (before_sum_squares / before_hours.powi(2) + after_sum_squares / after_hours.powi(2))
        .sqrt();
    let change = r2 - r1;
    Some(Difference {
        before: r1,
        after: r2,
        change,
        lower: change - Z95 * se,
        upper: change + Z95 * se,
    })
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
    fn rates_are_compared_per_hour_across_unequal_windows() {
        // 240 in 24 h before, 50 in 5 h after: 10/h and 10/h.
        let d = rate_difference(240, 24.0, 50, 5.0).unwrap();
        assert!(close(d.change, 0.0));
        assert!(!d.significant());
        let d = rate_difference(2_400, 24.0, 250, 5.0).unwrap();
        assert!(d.significant() && d.change < 0.0);
        assert!(rate_difference(1, 0.0, 1, 1.0).is_none());
    }

    #[test]
    fn amounts_use_the_spread_of_payments() {
        // The same total from one huge payment is far less certain than
        // from many small ones.
        let many =
            amount_rate_difference(1_000.0, 10_000.0, 10.0, 2_000.0, 20_000.0, 10.0).unwrap();
        let one =
            amount_rate_difference(1_000.0, 1_000_000.0, 10.0, 2_000.0, 4_000_000.0, 10.0).unwrap();
        assert!(many.significant());
        assert!(!one.significant());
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
