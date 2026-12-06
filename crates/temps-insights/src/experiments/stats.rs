// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Experiment statistics (ADR-126 D7): one method, deterministic.
//!
//! Each variant's conversion rate gets a Beta(1 + conversions, 1 +
//! non-conversions) posterior from a uniform prior. The probability that a
//! variant is best is integrated numerically on a grid covering every
//! posterior's mass (ten standard deviations each side), so the same counts
//! always give the same answer, with no sampling.

use crate::impact::stats::Z95;

/// Grid points of the integration.
const GRID: usize = 10_000;
/// Standard deviations each side of a posterior's mean the grid covers.
const SPREAD: f64 = 10.0;

/// 95% Wilson score interval of `successes / trials`.
pub fn wilson(successes: i64, trials: i64) -> Option<(f64, f64)> {
    if trials <= 0 {
        return None;
    }
    let n = trials as f64;
    let p = successes.clamp(0, trials) as f64 / n;
    let z2 = Z95 * Z95;
    let denominator = 1.0 + z2 / n;
    let centre = (p + z2 / (2.0 * n)) / denominator;
    let half = Z95 * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt() / denominator;
    Some(((centre - half).max(0.0), (centre + half).min(1.0)))
}

/// Probability that each variant has the highest true rate, given
/// `(conversions, exposed)` per variant. Sums to 1.
pub fn probability_best(counts: &[(i64, i64)]) -> Vec<f64> {
    if counts.is_empty() {
        return Vec::new();
    }
    let posteriors: Vec<(f64, f64)> = counts
        .iter()
        .map(|&(s, n)| {
            let n = n.max(0);
            let s = s.clamp(0, n);
            (1.0 + s as f64, 1.0 + (n - s) as f64)
        })
        .collect();
    let (mut lo, mut hi) = (1.0_f64, 0.0_f64);
    for &(a, b) in &posteriors {
        let total = a + b;
        let mean = a / total;
        let sd = (a * b / (total * total * (total + 1.0))).sqrt();
        lo = lo.min(mean - SPREAD * sd);
        hi = hi.max(mean + SPREAD * sd);
    }
    let (lo, hi) = (lo.max(0.0), hi.min(1.0));
    let step = (hi - lo) / GRID as f64;

    // Each posterior as mass per grid cell, normalised on the grid.
    let mass: Vec<Vec<f64>> = posteriors
        .iter()
        .map(|&(a, b)| {
            let log: Vec<f64> = (0..GRID)
                .map(|k| {
                    let x = lo + (k as f64 + 0.5) * step;
                    (a - 1.0) * x.ln() + (b - 1.0) * (1.0 - x).ln()
                })
                .collect();
            let peak = log.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let weights: Vec<f64> = log.iter().map(|l| (l - peak).exp()).collect();
            let sum: f64 = weights.iter().sum();
            weights.into_iter().map(|w| w / sum).collect()
        })
        .collect();
    // P(X_j < x_k): mass of the cells below plus half of this one.
    let below: Vec<Vec<f64>> = mass
        .iter()
        .map(|m| {
            let mut acc = 0.0;
            m.iter()
                .map(|&p| {
                    let value = acc + p / 2.0;
                    acc += p;
                    value
                })
                .collect()
        })
        .collect();

    let mut best: Vec<f64> = (0..posteriors.len())
        .map(|i| {
            (0..GRID)
                .map(|k| {
                    let others: f64 = (0..posteriors.len())
                        .filter(|&j| j != i)
                        .map(|j| below[j][k])
                        .product();
                    mass[i][k] * others
                })
                .sum()
        })
        .collect();
    let total: f64 = best.iter().sum();
    if total > 0.0 {
        for p in &mut best {
            *p /= total;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wilson_matches_a_known_interval() {
        // 10 of 100: the textbook Wilson interval is [0.0552, 0.1744].
        let (lower, upper) = wilson(10, 100).unwrap();
        assert!((lower - 0.0552).abs() < 1e-3, "{lower}");
        assert!((upper - 0.1744).abs() < 1e-3, "{upper}");
        assert_eq!(wilson(0, 0), None);
        let (lower, _) = wilson(0, 50).unwrap();
        assert!(lower.abs() < 1e-12, "{lower}");
    }

    #[test]
    fn identical_variants_are_equally_likely_best() {
        let p = probability_best(&[(50, 1000), (50, 1000)]);
        assert!((p[0] - 0.5).abs() < 1e-6, "{p:?}");
        assert!((p.iter().sum::<f64>() - 1.0).abs() < 1e-9);
        let three = probability_best(&[(5, 100), (5, 100), (5, 100)]);
        for value in three {
            assert!((value - 1.0 / 3.0).abs() < 1e-6);
        }
    }

    #[test]
    fn a_clear_winner_is_almost_certainly_best() {
        let p = probability_best(&[(100, 1000), (150, 1000)]);
        assert!(p[1] > 0.99, "{p:?}");
    }

    #[test]
    fn a_two_variant_answer_matches_the_normal_approximation() {
        // 10% vs 12% on 2,000 each: P(B > A) is about 0.979.
        let p = probability_best(&[(200, 2000), (240, 2000)]);
        assert!((p[1] - 0.979).abs() < 0.01, "{p:?}");
    }

    #[test]
    fn very_large_samples_stay_accurate() {
        let p = probability_best(&[(10_000, 1_000_000), (10_000, 1_000_000)]);
        assert!((p[0] - 0.5).abs() < 1e-6, "{p:?}");
        let p = probability_best(&[(10_000, 1_000_000), (10_400, 1_000_000)]);
        assert!(p[1] > 0.99, "{p:?}");
    }

    #[test]
    fn no_data_is_a_coin_flip() {
        let p = probability_best(&[(0, 0), (0, 0)]);
        assert!((p[0] - 0.5).abs() < 1e-6, "{p:?}");
    }
}
