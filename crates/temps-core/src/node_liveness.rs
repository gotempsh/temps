// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! When the control plane stops counting on a worker node: one rule for the
//! node health check, the proxy's replica selection and the internal DNS
//! publisher, so a node is never "gone" for one of them and "up" for another.

use chrono::{DateTime, Duration, Utc};

/// How long a node may go without a heartbeat before the control plane
/// treats it as unreachable. The health check marks an `active` node
/// `offline` after this long, the proxy stops sending it requests while any
/// other replica can take them, and its internal DNS names are withdrawn.
pub const NODE_HEARTBEAT_STALE_SECS: i64 = 90;

/// When this process started watching heartbeats: the first call's time,
/// the same for every observer in the process. The route table and the
/// internal DNS publisher count silence from it, so a worker goes silent for
/// both at once, and the reload the route table runs then withdraws its
/// internal names too.
pub fn process_watching_since() -> DateTime<Utc> {
    static WATCHING_SINCE: std::sync::OnceLock<DateTime<Utc>> = std::sync::OnceLock::new();
    *WATCHING_SINCE.get_or_init(Utc::now)
}

/// Whether a node whose last heartbeat the control plane received at
/// `last_heartbeat` (`None`: never) has gone silent at `now`.
///
/// Silence is only counted from `watching_since`, when the observer started
/// watching heartbeats: while it was not running it could not record any, so
/// right after a control-plane restart every node would otherwise look silent
/// until its next heartbeat arrived.
pub fn heartbeat_is_stale(
    last_heartbeat: Option<DateTime<Utc>>,
    watching_since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> bool {
    let heard = last_heartbeat.map_or(watching_since, |heartbeat| heartbeat.max(watching_since));
    now - heard > Duration::seconds(NODE_HEARTBEAT_STALE_SECS)
}

/// The oldest heartbeat that still counts as fresh at `now`, or `None` while
/// no node can be stale yet (the observer started watching less than
/// [`NODE_HEARTBEAT_STALE_SECS`] ago). For a query: nodes whose heartbeat is
/// older than the cutoff, or absent, are stale.
pub fn stale_heartbeat_cutoff(
    watching_since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let cutoff = now - Duration::seconds(NODE_HEARTBEAT_STALE_SECS);
    (watching_since < cutoff).then_some(cutoff)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + secs, 0).expect("valid timestamp")
    }

    #[test]
    fn every_observer_counts_silence_from_the_same_moment() {
        let first = process_watching_since();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(process_watching_since(), first);
    }

    #[test]
    fn a_node_is_stale_only_after_the_threshold() {
        let since = at(0);
        assert!(!heartbeat_is_stale(Some(at(1_000)), since, at(1_090)));
        assert!(heartbeat_is_stale(Some(at(1_000)), since, at(1_091)));
    }

    #[test]
    fn silence_counts_from_when_the_observer_started_watching() {
        // An old heartbeat right after a restart is not silence yet.
        let since = at(1_000);
        assert!(!heartbeat_is_stale(Some(at(0)), since, at(1_050)));
        assert!(!heartbeat_is_stale(None, since, at(1_090)));
        assert!(heartbeat_is_stale(Some(at(0)), since, at(1_091)));
        assert!(heartbeat_is_stale(None, since, at(1_091)));
    }

    #[test]
    fn the_cutoff_matches_the_predicate() {
        assert_eq!(stale_heartbeat_cutoff(at(1_000), at(1_090)), None);
        assert_eq!(
            stale_heartbeat_cutoff(at(1_000), at(1_091)),
            Some(at(1_001))
        );
        let cutoff = stale_heartbeat_cutoff(at(0), at(2_000)).expect("watching long enough");
        assert!(heartbeat_is_stale(
            Some(cutoff - Duration::seconds(1)),
            at(0),
            at(2_000)
        ));
        assert!(!heartbeat_is_stale(Some(cutoff), at(0), at(2_000)));
    }
}
