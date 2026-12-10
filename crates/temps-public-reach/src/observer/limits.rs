// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How often an origin may ask, and how many measurements run at once.
//!
//! Every measurement opens connections to the origin, so the observer must
//! not become a way to make it open many. An origin (an IPv4 address, or an
//! IPv6 /64, which one host can rotate through) gets
//! [`RateConfig::per_origin`] measurements per [`RateConfig::window`]. The
//! table of origins is bounded by [`RateConfig::max_origins`]: when it is
//! full of origins still inside their window, new origins are refused until
//! one ages out, instead of the table growing. At most `max_in_flight`
//! measurements run at once, across all origins.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Debug, Clone, Copy)]
pub struct RateConfig {
    pub window: Duration,
    pub per_origin: usize,
    pub max_origins: usize,
}

impl Default for RateConfig {
    fn default() -> Self {
        Self {
            window: Duration::from_secs(600),
            per_origin: 10,
            max_origins: 4096,
        }
    }
}

/// Why a measurement is not run now, and when to try again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limited {
    /// This origin asked too often.
    Origin { retry_after: Duration },
    /// Too many origins are being tracked, or too many measurements run.
    Busy { retry_after: Duration },
}

impl Limited {
    pub fn retry_after(self) -> Duration {
        match self {
            Self::Origin { retry_after } | Self::Busy { retry_after } => retry_after,
        }
    }
}

/// The bucket an address is counted in.
fn origin_key(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(v4) => u128::from(u32::from(v4)),
        // The upper 64 bits, tagged so they never collide with an IPv4 key.
        IpAddr::V6(v6) => (u128::from(v6) & !((1u128 << 64) - 1)) | 1,
    }
}

pub struct Limits {
    config: RateConfig,
    seen: Mutex<HashMap<u128, VecDeque<Instant>>>,
    in_flight: Arc<Semaphore>,
}

impl Limits {
    pub fn new(config: RateConfig, max_in_flight: usize) -> Self {
        Self {
            config,
            seen: Mutex::new(HashMap::new()),
            // Tokio refuses more than MAX_PERMITS; a larger setting means
            // "as many as possible", not a panic at startup.
            in_flight: Arc::new(Semaphore::new(
                max_in_flight.clamp(1, Semaphore::MAX_PERMITS),
            )),
        }
    }

    /// Count a measurement for `origin` now and reserve a slot for it, or
    /// say why not. The slot is released when the permit drops.
    pub fn admit(&self, origin: IpAddr) -> Result<OwnedSemaphorePermit, Limited> {
        self.admit_at(origin, Instant::now())
    }

    fn admit_at(&self, origin: IpAddr, now: Instant) -> Result<OwnedSemaphorePermit, Limited> {
        let busy = Limited::Busy {
            retry_after: Duration::from_secs(5),
        };
        let permit = Arc::clone(&self.in_flight)
            .try_acquire_owned()
            .map_err(|_| busy)?;
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let window = self.config.window;
        let key = origin_key(origin);
        if !seen.contains_key(&key) && seen.len() >= self.config.max_origins {
            seen.retain(|_, times| {
                times.retain(|at| now.duration_since(*at) < window);
                !times.is_empty()
            });
            if seen.len() >= self.config.max_origins {
                return Err(Limited::Busy {
                    retry_after: Duration::from_secs(60),
                });
            }
        }
        let times = seen.entry(key).or_default();
        times.retain(|at| now.duration_since(*at) < window);
        if times.len() >= self.config.per_origin {
            // Concurrent admissions can append out of order, so the oldest
            // entry (the first slot to free) is the minimum, not the front.
            let oldest = times.iter().min().copied().unwrap_or(now);
            let retry_after = window.saturating_sub(now.duration_since(oldest));
            return Err(Limited::Origin {
                retry_after: retry_after.max(Duration::from_secs(1)),
            });
        }
        times.push_back(now);
        Ok(permit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn limits(per_origin: usize, max_origins: usize, max_in_flight: usize) -> Limits {
        Limits::new(
            RateConfig {
                window: Duration::from_secs(60),
                per_origin,
                max_origins,
            },
            max_in_flight,
        )
    }

    #[test]
    fn an_origin_is_limited_per_window_and_recovers() {
        let limits = limits(2, 10, 10);
        let start = Instant::now();
        let origin = ip("11.22.33.44");
        assert!(limits.admit_at(origin, start).is_ok());
        assert!(limits.admit_at(origin, start).is_ok());
        let refused = limits.admit_at(origin, start).unwrap_err();
        assert!(matches!(refused, Limited::Origin { .. }));
        assert!(refused.retry_after() <= Duration::from_secs(60));
        // Another origin is not affected.
        assert!(limits.admit_at(ip("11.22.33.45"), start).is_ok());
        // After the window the origin may ask again.
        assert!(limits
            .admit_at(origin, start + Duration::from_secs(61))
            .is_ok());
    }

    #[test]
    fn one_ipv6_64_counts_as_one_origin() {
        let limits = limits(1, 10, 10);
        let start = Instant::now();
        assert!(limits.admit_at(ip("2a01:4f9:1:2::3"), start).is_ok());
        assert!(matches!(
            limits.admit_at(ip("2a01:4f9:1:2:ffff::9"), start),
            Err(Limited::Origin { .. })
        ));
        assert!(limits.admit_at(ip("2a01:4f9:1:3::3"), start).is_ok());
    }

    #[test]
    fn the_origin_table_is_bounded() {
        let limits = limits(5, 2, 10);
        let start = Instant::now();
        assert!(limits.admit_at(ip("11.0.0.1"), start).is_ok());
        assert!(limits.admit_at(ip("11.0.0.2"), start).is_ok());
        assert!(matches!(
            limits.admit_at(ip("11.0.0.3"), start),
            Err(Limited::Busy { .. })
        ));
        // Known origins still get their quota.
        assert!(limits.admit_at(ip("11.0.0.1"), start).is_ok());
        // Once the others age out, a new origin fits.
        assert!(limits
            .admit_at(ip("11.0.0.3"), start + Duration::from_secs(61))
            .is_ok());
    }

    #[test]
    fn concurrent_measurements_are_bounded() {
        let limits = limits(10, 10, 1);
        let start = Instant::now();
        let held = limits.admit_at(ip("11.0.0.1"), start).unwrap();
        assert!(matches!(
            limits.admit_at(ip("11.0.0.2"), start),
            Err(Limited::Busy { .. })
        ));
        drop(held);
        assert!(limits.admit_at(ip("11.0.0.2"), start).is_ok());
    }

    #[test]
    fn an_oversized_concurrency_setting_does_not_panic() {
        let limits = limits(10, 10, usize::MAX);
        assert!(limits.admit_at(ip("11.0.0.1"), Instant::now()).is_ok());
    }

    #[test]
    fn retry_after_names_the_first_slot_to_free_even_out_of_order() {
        let limits = limits(2, 10, 10);
        let start = Instant::now();
        let origin = ip("11.0.0.1");
        // Two concurrent admissions appended out of order: the later one
        // first.
        drop(
            limits
                .admit_at(origin, start + Duration::from_secs(20))
                .unwrap(),
        );
        drop(limits.admit_at(origin, start).unwrap());
        match limits.admit_at(origin, start + Duration::from_secs(30)) {
            // The entry at `start` frees at 60 s: 30 s from now, not 50.
            Err(Limited::Origin { retry_after }) => {
                assert_eq!(retry_after, Duration::from_secs(30))
            }
            other => panic!("expected a rate limit, got {other:?}"),
        }
    }
}
