// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How many scans may talk to one registry host at once, and whether the
//! host asked every caller to wait (ADR-140 D14).
//!
//! The wait is also stored on every source of the host, which is what the
//! other control-plane processes and a restart see. This copy covers the
//! sources this process had already claimed when the registry said so.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Scans of one registry host in flight at once, in this process. Below the
/// reconciler's own concurrency, and waited for before one of its slots is
/// taken, so one slow registry never holds every slot.
pub(crate) const SCANS_PER_HOST: usize = 2;

/// Hosts remembered before those with nothing to remember are dropped.
const PRUNE_ABOVE: usize = 256;

struct Host {
    permits: Arc<Semaphore>,
    waiting_until: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct HostLimits {
    hosts: Mutex<HashMap<String, Host>>,
}

impl HostLimits {
    /// Wait for a turn at `host`. `Err` with the time that is left when the
    /// host asked callers to stay away, checked once the turn has come: the
    /// scan before this one may be the one that was told.
    pub(crate) async fn enter(&self, host: &str) -> Result<OwnedSemaphorePermit, Duration> {
        let permits = {
            let mut hosts = self.hosts();
            if hosts.len() >= PRUNE_ABOVE {
                let now = Instant::now();
                hosts.retain(|_, host| {
                    host.permits.available_permits() < SCANS_PER_HOST
                        || host.waiting_until.is_some_and(|until| until > now)
                });
            }
            hosts
                .entry(host.to_string())
                .or_insert_with(|| Host {
                    permits: Arc::new(Semaphore::new(SCANS_PER_HOST)),
                    waiting_until: None,
                })
                .permits
                .clone()
        };
        // The semaphore is never closed.
        let permit = permits.acquire_owned().await.map_err(|_| Duration::ZERO)?;
        match self.wait_left(host) {
            Some(left) => Err(left),
            None => Ok(permit),
        }
    }

    /// How much longer `host` asked callers to stay away, if it did.
    pub(crate) fn wait_left(&self, host: &str) -> Option<Duration> {
        self.hosts()
            .get(host)
            .and_then(|host| host.waiting_until)
            .map(|until| until.saturating_duration_since(Instant::now()))
            .filter(|left| !left.is_zero())
    }

    /// `host` asked callers to stay away for `wait`.
    pub(crate) fn defer(&self, host: &str, wait: Duration) {
        if let Some(host) = self.hosts().get_mut(host) {
            host.waiting_until = Instant::now().checked_add(wait);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_idle(&self, host: &str) -> bool {
        self.hosts()
            .get(host)
            .is_none_or(|host| host.permits.available_permits() == SCANS_PER_HOST)
    }

    /// A panic while the map was held cannot leave it inconsistent: every
    /// change is one insert, one removal or one field.
    fn hosts(&self) -> MutexGuard<'_, HashMap<String, Host>> {
        self.hosts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_host_admits_a_fixed_number_of_scans_and_others_are_unaffected() {
        let limits = HostLimits::default();
        let first = limits.enter("ghcr.io").await.expect("a turn");
        let _second = limits.enter("ghcr.io").await.expect("a turn");

        assert!(
            tokio::time::timeout(Duration::from_millis(50), limits.enter("ghcr.io"))
                .await
                .is_err(),
            "the third scan of the host waits"
        );
        assert!(limits.enter("docker.io").await.is_ok());

        drop(first);
        assert!(limits.enter("ghcr.io").await.is_ok());
    }

    #[tokio::test]
    async fn a_host_that_asked_to_wait_turns_scans_away_until_then() {
        let limits = HostLimits::default();
        drop(limits.enter("ghcr.io").await);
        limits.defer("ghcr.io", Duration::from_millis(80));

        assert!(limits.enter("ghcr.io").await.is_err());
        assert!(limits.enter("docker.io").await.is_ok());

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(limits.enter("ghcr.io").await.is_ok());
    }

    #[tokio::test]
    async fn idle_hosts_are_forgotten_and_waiting_ones_are_not() {
        let limits = HostLimits::default();
        drop(limits.enter("limited.example").await);
        limits.defer("limited.example", Duration::from_secs(60));
        for index in 0..PRUNE_ABOVE + 10 {
            drop(limits.enter(&format!("registry-{index}.example")).await);
        }
        assert!(limits.hosts().len() <= PRUNE_ABOVE);
        assert!(limits.enter("limited.example").await.is_err());
    }
}
