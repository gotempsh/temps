// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! When the server pool checks a connection before handing it out.
//!
//! sqlx's default pings a connection on every hand-out: one round trip to the
//! database in front of every statement, which doubles the time a caller
//! waits for each query. The ping is there so that a connection which died
//! while it sat in the pool is replaced instead of failing the caller's
//! statement. This module keeps that guarantee for the cases that produce
//! dead connections and drops the ping everywhere else.
//!
//! A pooled connection is handed out unchecked only when all of these hold:
//!
//! - it was idle for at most [`IDLE_CHECK_THRESHOLD`]. Whatever closes idle
//!   connections one by one (a firewall or load balancer dropping idle flows,
//!   `idle_session_timeout`, a pooler) acts after tens of seconds or more;
//! - **nothing has failed** since the connection was last seen working. When
//!   the database restarts, fails over or the network drops, the pool's
//!   connections die together, recently used or not. The first statement
//!   that fails, or the first ping that finds a connection dead, is the sign:
//!   from then on every connection not seen working since is pinged before
//!   its next use, and a dead one is replaced within the same acquire. A
//!   statement that fails for an ordinary reason costs each connection one
//!   ping and nothing else;
//! - **the database has answered** since all but a few of the unchecked
//!   hand-outs before this one ([`unconfirmed_hand_out_limit`]). A link can
//!   go silent without closing anything (a failover that isolates the old
//!   primary, a firewall that lost its state): nothing fails, statements
//!   just wait. A ping that waits is bounded by the pool's acquire timeout,
//!   which also discards the connection; a statement that waits holds its
//!   connection for as long as the kernel keeps trying. So only a few
//!   hand-outs may go unchecked without an answer in between, and the rest
//!   of the pool is pinged, shed and reopened as before.
//!
//! What still reaches a caller as an error: a statement already in flight
//! when the connection dies, as before, and the statements handed a dead
//! connection before anything has shown that connections are dying. That is
//! the first one after connections were closed within
//! [`IDLE_CHECK_THRESHOLD`] of their last use (a restart, backends terminated
//! by hand), and those that started in the same instant: one statement per
//! event when they run one after another, not one per connection.
//!
//! Three limits of what the pool can see:
//!
//! - the ORM reports how a statement ended for `execute`, `query_one` and
//!   `query_all`. `BEGIN`, `COMMIT`, unprepared statements and statements
//!   run on the sqlx pool directly are not reported: one of those that fails
//!   on a dead connection is not a sign to anyone, so a few more of them can
//!   fail, until the limit on unconfirmed hand-outs has the next connection
//!   pinged and that ping finds it dead. A stream is reported when it is
//!   dropped and always as answered, whether it finished, failed or was
//!   cancelled, so one that ends on a silent link lets a few more
//!   connections out unchecked;
//! - an answer does not say which connection it came from, so the count of
//!   unconfirmed hand-outs is one for the whole pool and any answer clears
//!   it. That bounds a link on which every connection goes silent together.
//!   When only some go silent while the others keep answering, each silent
//!   one that was used within [`IDLE_CHECK_THRESHOLD`] can still be handed
//!   out unchecked, one between two answers, and its statement waits as one
//!   already in flight on it would have;
//! - sqlx's maintenance task goes over the idle connections once per
//!   connection lifetime and puts each one back without checking it, which
//!   restarts its idle time. For [`IDLE_CHECK_THRESHOLD`] after such a pass a
//!   connection that has really been idle for longer counts as recently
//!   used. It takes a pool quiet enough to leave a connection unused that
//!   long, which the server's background work does not allow; the first
//!   statement that fails on such a connection has every other one checked.

use sqlx::pool::PoolConnectionMetadata;
use sqlx::postgres::PgConnection;
use sqlx::Connection as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a pooled connection may sit idle and still be handed out without
/// a ping.
///
/// The pool hands connections out in turn, so after a burst has opened many
/// of them each one waits its turn between two uses: up to 4 s measured
/// during a start against a database 200 ms away, about 1.5 s on an idle
/// server whose pool is still at its start-up size. Below this threshold
/// those hand-outs skip the ping; far above it nothing is gained, and it must
/// stay well under the tens of seconds after which idle connections get
/// closed by network equipment.
pub(super) const IDLE_CHECK_THRESHOLD: Duration = Duration::from_secs(5);

/// `failed_at` until something fails. Times start at 1, so every connection
/// was last seen working after this.
const NOTHING_FAILED: u64 = 0;

/// How many connections a pool of `max_connections` may hand out unchecked
/// before the database has to answer again: an eighth of the pool, at least
/// one. It is what a link on which every connection went silent together can
/// hold on to through statements that never return, so it has to leave most
/// of the pool to be pinged and reopened. One is enough for statements that run one after another (each
/// starts after the previous answer); more only spares pings when several
/// callers start in the same instant.
pub(super) fn unconfirmed_hand_out_limit(max_connections: u32) -> u32 {
    (max_connections / 8).max(1)
}

/// What the pool knows about its link to the database: read by the
/// `before_acquire` hook on every hand-out, written by that hook and by the
/// statement callback. Times are microseconds since `started`.
pub(super) struct LinkWatch {
    started: Instant,
    /// When a statement or a ping last failed, or [`NOTHING_FAILED`].
    failed_at: AtomicU64,
    /// Connections handed out unchecked since the database last answered.
    unconfirmed_hand_outs: AtomicU32,
    /// How many of those there may be: [`unconfirmed_hand_out_limit`].
    unconfirmed_hand_out_limit: u32,
}

impl LinkWatch {
    /// The watch of a pool of `max_connections`.
    pub(super) fn for_pool(max_connections: u32) -> Arc<Self> {
        Self::with_limit(unconfirmed_hand_out_limit(max_connections))
    }

    /// A watch that never asks for an answer from the database between
    /// unchecked hand-outs, for tests of the other conditions.
    #[cfg(test)]
    pub(super) fn new() -> Arc<Self> {
        Self::with_limit(u32::MAX)
    }

    fn with_limit(unconfirmed_hand_out_limit: u32) -> Arc<Self> {
        Arc::new(Self {
            started: Instant::now(),
            failed_at: AtomicU64::new(NOTHING_FAILED),
            unconfirmed_hand_outs: AtomicU32::new(0),
            unconfirmed_hand_out_limit,
        })
    }

    fn now(&self) -> u64 {
        self.started.elapsed().as_micros() as u64 + 1
    }

    /// A statement failed, or a pooled connection did not answer its ping,
    /// just now. Why is unknown here (the connection died, or the statement
    /// itself was refused), so every connection not seen working since is
    /// pinged before its next use.
    pub(super) fn something_failed(&self) {
        self.failed_at.fetch_max(self.now(), Ordering::Relaxed);
    }

    /// The database answered just now (a statement returned its result, or
    /// a ping came back): the link was alive a moment ago.
    pub(super) fn database_answered(&self) {
        self.unconfirmed_hand_outs.store(0, Ordering::Relaxed);
    }

    /// Whether one more connection may be handed out unchecked before the
    /// database answers again. Counts the hand-out either way; the count
    /// starts over with the next answer.
    fn may_hand_out_unconfirmed(&self) -> bool {
        self.unconfirmed_hand_outs.fetch_add(1, Ordering::Relaxed) < self.unconfirmed_hand_out_limit
    }

    /// Whether a connection that has been idle for `idle_for` was seen
    /// working after the last failure.
    ///
    /// sqlx pings a connection as it returns to the pool, so the start of its
    /// idle time is the last moment it was seen working.
    fn seen_working_since_the_last_failure(&self, idle_for: Duration) -> bool {
        self.seen_working_since_the_last_failure_at(self.now(), idle_for)
    }

    fn seen_working_since_the_last_failure_at(&self, now: u64, idle_for: Duration) -> bool {
        let last_seen_working = now.saturating_sub(idle_for.as_micros() as u64);
        last_seen_working > self.failed_at.load(Ordering::Relaxed)
    }
}

/// The pool's `before_acquire` hook: `Ok(true)` hands the connection out,
/// `Ok(false)` closes it and makes the pool open another one for the same
/// acquire.
pub(super) fn check_before_acquire<'c>(
    watch: Arc<LinkWatch>,
    idle_check_threshold: Duration,
    connection: &'c mut PgConnection,
    metadata: PoolConnectionMetadata,
) -> Pin<Box<dyn Future<Output = Result<bool, sqlx::Error>> + Send + 'c>> {
    Box::pin(async move {
        if metadata.idle_for <= idle_check_threshold
            && watch.seen_working_since_the_last_failure(metadata.idle_for)
            && watch.may_hand_out_unconfirmed()
        {
            return Ok(true);
        }
        match connection.ping().await {
            Ok(()) => {
                watch.database_answered();
                Ok(true)
            }
            Err(error) => {
                watch.something_failed();
                tracing::warn!(
                    idle_ms = metadata.idle_for.as_millis() as u64,
                    age_secs = metadata.age.as_secs(),
                    error = %error,
                    "Pooled database connection stopped answering while idle; replacing it"
                );
                Ok(false)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000;

    #[test]
    fn a_connection_is_trusted_until_something_fails() {
        let watch = LinkWatch::new();
        assert!(watch.seen_working_since_the_last_failure(Duration::ZERO));
        assert!(watch.seen_working_since_the_last_failure_at(100 * SECOND, Duration::from_secs(5)));
        // Idle for longer than the watch has existed: never seen working.
        assert!(
            !watch.seen_working_since_the_last_failure_at(100 * SECOND, Duration::from_secs(500))
        );
    }

    /// Connections die together: a failure withdraws the trust in every
    /// connection that has not been seen working since, and in no other.
    #[test]
    fn a_failure_has_every_connection_not_seen_since_checked() {
        let watch = LinkWatch::new();
        // Something failed at t=97 s; now t=100 s.
        watch.failed_at.store(97 * SECOND, Ordering::Relaxed);
        // Back in the pool since t=95 s and since t=97 s exactly: checked.
        assert!(!watch.seen_working_since_the_last_failure_at(100 * SECOND, Duration::from_secs(5)));
        assert!(!watch.seen_working_since_the_last_failure_at(100 * SECOND, Duration::from_secs(3)));
        // Seen working at t=99 s, after the failure: still trusted.
        assert!(watch.seen_working_since_the_last_failure_at(100 * SECOND, Duration::from_secs(1)));
    }

    #[test]
    fn a_failure_is_remembered_at_the_time_it_happened() {
        let watch = LinkWatch::new();
        std::thread::sleep(Duration::from_millis(20));
        watch.something_failed();
        // Seen working 15 ms ago, before the failure; and right now, after it.
        assert!(!watch.seen_working_since_the_last_failure(Duration::from_millis(15)));
        std::thread::sleep(Duration::from_millis(2));
        assert!(watch.seen_working_since_the_last_failure(Duration::ZERO));

        // An earlier report arriving late does not move the time back.
        let failed_at = watch.failed_at.load(Ordering::Relaxed);
        watch.failed_at.fetch_max(1, Ordering::Relaxed);
        assert_eq!(watch.failed_at.load(Ordering::Relaxed), failed_at);
    }

    /// A link that went silent fails nothing: only a few hand-outs may go
    /// unchecked until the database answers again.
    #[test]
    fn only_a_few_hand_outs_go_unchecked_until_the_database_answers() {
        let watch = LinkWatch::for_pool(30);
        assert_eq!(watch.unconfirmed_hand_out_limit, 3);
        assert!(watch.may_hand_out_unconfirmed());
        assert!(watch.may_hand_out_unconfirmed());
        assert!(watch.may_hand_out_unconfirmed());
        assert!(!watch.may_hand_out_unconfirmed());
        assert!(!watch.may_hand_out_unconfirmed());

        watch.database_answered();
        assert!(watch.may_hand_out_unconfirmed());
    }

    /// Statements that run one after another never wait for a ping: each
    /// starts after the answer to the one before.
    #[test]
    fn one_statement_after_another_is_never_held_back() {
        let watch = LinkWatch::for_pool(1);
        for _ in 0..100 {
            assert!(watch.may_hand_out_unconfirmed());
            watch.database_answered();
        }
    }

    #[test]
    fn the_limit_leaves_most_of_the_pool_to_be_checked() {
        assert_eq!(unconfirmed_hand_out_limit(1), 1);
        assert_eq!(unconfirmed_hand_out_limit(7), 1);
        assert_eq!(unconfirmed_hand_out_limit(30), 3);
        assert_eq!(unconfirmed_hand_out_limit(100), 12);
        for max_connections in 2..=500 {
            assert!(unconfirmed_hand_out_limit(max_connections) * 2 <= max_connections);
        }
    }

    #[test]
    fn the_threshold_stays_below_what_closes_idle_connections() {
        // Idle connections are closed by network equipment after tens of
        // seconds; the threshold has to stay well below that.
        assert!(IDLE_CHECK_THRESHOLD <= Duration::from_secs(10));
    }
}
