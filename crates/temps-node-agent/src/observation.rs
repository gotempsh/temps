// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! This agent process's [`ObservationStamp`]s: one per observation of its
//! containers' overlay addresses (a heartbeat report, a status answer, a
//! create answer), in the order it made them. The control plane orders
//! what it is told by them, never by when it heard it (see
//! [`temps_service_protocol::observation`]).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

use temps_service_protocol::ObservationStamp;

/// This process's identifier, chosen at random when it first stamps.
static BOOT: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

/// The last sequence handed out by [`next`].
static SEQ: AtomicU64 = AtomicU64::new(0);

/// The stamp of an observation made now: later than every stamp this
/// process handed out before. Take it after reading Docker, so a stamp is
/// never older than what it stamps.
pub fn next() -> ObservationStamp {
    ObservationStamp {
        boot: BOOT.clone(),
        seq: SEQ.fetch_add(1, Ordering::Relaxed) + 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_stamp_is_newer_than_the_ones_before_it() {
        let first = next();
        let second = next();
        assert_eq!(first.boot, second.boot);
        assert!(second.is_newer_than(&first));
        assert!(!first.is_newer_than(&second));
    }
}
