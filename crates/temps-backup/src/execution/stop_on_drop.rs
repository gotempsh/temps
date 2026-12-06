// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! [`StopOnDrop`]: stop work an engine started somewhere else (a backup on a
//! worker node) even when the engine's future is dropped.
//!
//! The executor races an engine's `run` against the backup's cancel token
//! and its wall-clock limit, and drops the engine's future when either wins:
//! code after an `.await` in the engine never runs then. A guard armed with
//! the stop runs it on its own task when it is dropped armed.

use std::future::Future;
use std::pin::Pin;

use tracing::warn;

type Stop = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Runs its stop when dropped armed. [`StopOnDrop::disarm`] once the work
/// it guards ended on its own; [`StopOnDrop::stop_now`] to stop it in line.
#[must_use = "a guard dropped at once stops the work it guards at once"]
pub(crate) struct StopOnDrop {
    /// What is stopped, for the log when there is no runtime to stop it on.
    what: String,
    stop: Option<Stop>,
}

impl StopOnDrop {
    pub(crate) fn arm(
        what: impl Into<String>,
        stop: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            what: what.into(),
            stop: Some(Box::pin(stop)),
        }
    }

    /// The work ended on its own: nothing to stop.
    pub(crate) fn disarm(mut self) {
        self.stop = None;
    }

    /// Stop the work now, waiting for the stop to finish.
    pub(crate) async fn stop_now(mut self) {
        if let Some(stop) = self.stop.take() {
            stop.await;
        }
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let Some(stop) = self.stop.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(stop);
            }
            Err(_) => warn!(
                what = %self.what,
                "Abandoned outside a Tokio runtime; it cannot be stopped and runs to its end"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;

    fn counting(stops: &Arc<AtomicUsize>) -> impl Future<Output = ()> + Send + 'static {
        let stops = Arc::clone(stops);
        async move {
            stops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_guard_dropped_armed_runs_its_stop() {
        let stops = Arc::new(AtomicUsize::new(0));
        drop(StopOnDrop::arm("backup 1", counting(&stops)));
        for _ in 0..100 {
            if stops.load(Ordering::SeqCst) == 1 {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the dropped guard's stop never ran");
    }

    #[tokio::test]
    async fn a_disarmed_guard_stops_nothing_and_stop_now_stops_once() {
        let stops = Arc::new(AtomicUsize::new(0));
        StopOnDrop::arm("backup 1", counting(&stops)).disarm();
        StopOnDrop::arm("backup 2", counting(&stops))
            .stop_now()
            .await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }
}
