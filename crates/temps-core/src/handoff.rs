// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The two moments a self-update socket handoff asks every non-Pingora
//! listener and background task about (ADR-130).
//!
//! A handoff runs two Temps processes side by side for a few seconds. The
//! public ports move first, over Pingora's socket transfer, and never close.
//! Everything else — the console listeners, the container DNS resolver on the
//! bridge, the internal ports, every scheduler and sweep — can only exist
//! once: a successor that bound them while its predecessor still held them
//! would fail to bind, and a scheduler running in both would run every job
//! twice.
//!
//! So each of them is given two signals:
//!
//! - `start`: a successor may not start until its predecessor has released
//!   it. In every ordinary process this has **already fired**, so the wait
//!   returns immediately and nothing about a normal start changes.
//! - `stop`: a predecessor stops them and reports when they are gone, which
//!   is what it then tells the successor over the control socket.
//!
//! [`ReleaseSignal`] is both: a one-shot flag any number of tasks can await,
//! plus a register of holders so the side that fires it can wait for them to
//! actually finish instead of assuming they did.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::watch;

/// How often [`ReleaseSignal::release`] re-reads the holder register. The
/// whole operation happens once per update, so polling costs nothing and
/// avoids a second channel per holder.
const HOLDER_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// What the register holds while a participant is still working. The `Arc`
/// is the liveness token — the register keeps only a `Weak` to it — and the
/// name is what [`ReleaseSignal::outstanding`] reports.
#[derive(Debug)]
struct HoldEntry {
    name: &'static str,
}

/// A named participant whose work must finish before the handoff moves on.
/// Dropping it reports that it has.
#[derive(Debug)]
pub struct ReleaseHold {
    /// Observed only through the `Weak` in the register.
    _entry: Arc<HoldEntry>,
}

/// A one-shot signal shared between a process and the listeners and tasks a
/// handoff sequences. Clones share one state.
#[derive(Debug, Clone)]
pub struct ReleaseSignal {
    fired: Arc<watch::Sender<bool>>,
    holders: Arc<Mutex<Vec<Weak<HoldEntry>>>>,
}

impl ReleaseSignal {
    /// Already fired: nothing waits on it. Every start that is not a
    /// successor uses this for `start`, so the handoff adds no wait to an
    /// ordinary boot.
    pub fn fired() -> Self {
        Self::with_state(true)
    }

    /// Not fired yet.
    pub fn pending() -> Self {
        Self::with_state(false)
    }

    fn with_state(fired: bool) -> Self {
        Self {
            fired: Arc::new(watch::channel(fired).0),
            holders: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn is_fired(&self) -> bool {
        *self.fired.borrow()
    }

    /// Fire the signal. Idempotent: a second call is a no-op, so a retried
    /// or duplicated release cannot restart anything.
    pub fn fire(&self) {
        self.fired.send_replace(true);
    }

    /// Resolve once the signal has fired. Returns immediately when it
    /// already has, including on a [`ReleaseSignal::fired`] signal.
    pub async fn wait(&self) {
        if self.is_fired() {
            return;
        }
        let mut fired = self.fired.subscribe();
        // The sender lives in this struct, so the only way `wait_for` ends is
        // the value turning true.
        let _ = fired.wait_for(|fired| *fired).await;
    }

    /// Register a holder of `name`. The returned guard must be dropped when
    /// that subsystem has finished; until then [`Self::release`] reports it
    /// as outstanding.
    pub fn hold(&self, name: &'static str) -> ReleaseHold {
        let entry = Arc::new(HoldEntry { name });
        if let Ok(mut holders) = self.holders.lock() {
            // Drop the dead ones here so a long-lived process that releases
            // nothing does not accumulate `Weak`s.
            holders.retain(|holder| holder.strong_count() > 0);
            holders.push(Arc::downgrade(&entry));
        }
        ReleaseHold { _entry: entry }
    }

    /// Who has not finished yet.
    pub fn outstanding(&self) -> Vec<&'static str> {
        let Ok(holders) = self.holders.lock() else {
            return Vec::new();
        };
        holders
            .iter()
            .filter_map(|holder| holder.upgrade().map(|entry| entry.name))
            .collect()
    }

    /// Fire, then wait up to `timeout` for every holder to finish. Returns
    /// the names still outstanding — empty on a clean release.
    ///
    /// Bounded on purpose: a subsystem that will not stop must not keep the
    /// predecessor from telling the successor to take over, or the handoff
    /// would hang with the public ports already moved and the rest of the
    /// platform down. The caller logs what is named here and continues.
    pub async fn release(&self, timeout: Duration) -> Vec<&'static str> {
        self.fire();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let outstanding = self.outstanding();
            if outstanding.is_empty() {
                return outstanding;
            }
            if tokio::time::Instant::now() >= deadline {
                return outstanding;
            }
            tokio::time::sleep(HOLDER_POLL_INTERVAL).await;
        }
    }
}

/// How long a plain shutdown waits for the holders of
/// [`HandoffGates::drain`] to finish their unit of work.
pub const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// The signals one `temps serve` process holds for a handoff.
///
/// Threaded through startup as one value so a new listener or background task
/// picks up both halves at once: forgetting `start` would have a successor
/// bind a port its predecessor still holds, and forgetting `stop` would leave
/// the successor unable to bind it at all.
#[derive(Debug, Clone)]
pub struct HandoffGates {
    /// Fires when this process may start its non-Pingora listeners and
    /// background tasks. Already fired unless this process is a successor.
    pub start: ReleaseSignal,
    /// Fires when this process must stop them so a successor can take over.
    pub stop: ReleaseSignal,
    /// Fires when this process shuts down without a successor (Ctrl+C or
    /// SIGINT). A task whose unit of work must not be cut off midway (a
    /// committed batch) holds it and watches it, and the shutdown releases
    /// it, waiting a bounded time for those units to finish.
    pub drain: ReleaseSignal,
}

impl HandoffGates {
    /// An ordinary process: free to start everything, nothing to hand over
    /// yet.
    pub fn standalone() -> Self {
        Self {
            start: ReleaseSignal::fired(),
            stop: ReleaseSignal::pending(),
            drain: ReleaseSignal::pending(),
        }
    }

    /// A successor: nothing may start until its predecessor says so.
    pub fn successor() -> Self {
        Self {
            start: ReleaseSignal::pending(),
            stop: ReleaseSignal::pending(),
            drain: ReleaseSignal::pending(),
        }
    }

    /// Whether this process is waiting to be released by a predecessor.
    pub fn is_successor(&self) -> bool {
        !self.start.is_fired()
    }
}

impl Default for HandoffGates {
    fn default() -> Self {
        Self::standalone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_ordinary_process_waits_for_nothing() {
        let gates = HandoffGates::standalone();
        assert!(!gates.is_successor());
        // Would hang forever if `start` were pending: an ordinary boot must
        // not depend on a predecessor that does not exist.
        tokio::time::timeout(Duration::from_millis(50), gates.start.wait())
            .await
            .expect("an ordinary process starts without being released");
    }

    #[tokio::test]
    async fn a_successor_starts_nothing_until_it_is_released() {
        let gates = HandoffGates::successor();
        assert!(gates.is_successor());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), gates.start.wait())
                .await
                .is_err(),
            "a successor must hold until its predecessor releases it"
        );
        gates.start.fire();
        tokio::time::timeout(Duration::from_millis(50), gates.start.wait())
            .await
            .expect("the release lets it start");
    }

    #[tokio::test]
    async fn release_waits_for_every_holder_and_then_reports_none() {
        let signal = ReleaseSignal::pending();
        let console = signal.hold("console listeners");
        let dns = signal.hold("container DNS");
        assert_eq!(signal.outstanding().len(), 2);

        tokio::spawn({
            let signal = signal.clone();
            async move {
                signal.wait().await;
                drop(console);
                tokio::time::sleep(Duration::from_millis(30)).await;
                drop(dns);
            }
        });

        let outstanding = signal.release(Duration::from_secs(5)).await;
        assert!(
            outstanding.is_empty(),
            "every holder finished, so none is outstanding: {outstanding:?}"
        );
    }

    #[tokio::test]
    async fn a_holder_that_will_not_stop_is_named_rather_than_waited_on_forever() {
        // The public ports have already moved at this point. Blocking here
        // would leave the rest of the platform down indefinitely, so the
        // release is bounded and says who did not finish.
        let signal = ReleaseSignal::pending();
        let _wedged = signal.hold("egress proxy");
        let outstanding = signal.release(Duration::from_millis(100)).await;
        assert_eq!(outstanding, vec!["egress proxy"]);
    }

    #[tokio::test]
    async fn firing_twice_changes_nothing() {
        let signal = ReleaseSignal::pending();
        signal.fire();
        signal.fire();
        assert!(signal.is_fired());
        assert!(signal.release(Duration::from_millis(10)).await.is_empty());
    }

    #[tokio::test]
    async fn a_finished_holder_is_forgotten_even_without_a_release() {
        // A listener that stops for its own reasons (a bind failure, a
        // settings change) must not be reported as outstanding later.
        let signal = ReleaseSignal::pending();
        drop(signal.hold("node API"));
        assert!(signal.outstanding().is_empty());
        let _live = signal.hold("console listeners");
        assert_eq!(signal.outstanding(), vec!["console listeners"]);
    }
}
