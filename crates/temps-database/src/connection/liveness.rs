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
//! - the **sentinel** vouches for it. The sentinel is one extra connection
//!   that runs no statements and is read continuously, so the moment the
//!   database restarts, fails over or the network drops, it sees its own
//!   connection close. From then on every connection last used before the
//!   sentinel reconnected is pinged before it is handed out, and a dead one
//!   is replaced within the same acquire;
//! - **no statement has failed** since the connection was last seen working.
//!   Connections do not all die in the same instant, and the sentinel's can
//!   be the last to go: the first statement that fails is the earlier sign,
//!   and from then on every other connection is pinged before its next use.
//!   A statement that fails for an ordinary reason costs each connection one
//!   ping and nothing else;
//! - **the database has answered** since all but a few of the unchecked
//!   hand-outs before this one ([`unconfirmed_hand_out_limit`]). A link can
//!   go silent without closing anything (a failover that isolates the old
//!   primary, a firewall that lost its state): nothing fails, statements
//!   just wait, and the sentinel needs a heartbeat to notice. A ping that
//!   waits is bounded by the pool's acquire timeout, which also discards the
//!   connection; a statement that waits holds its connection for as long as
//!   the kernel keeps trying. So only a few hand-outs may go unchecked
//!   without an answer in between, and the rest of the pool is pinged,
//!   shed and reopened as before.
//!
//! Without a live sentinel (not connected yet, connection lost, its task
//! stalled or gone) nothing is vouched for and every hand-out is pinged,
//! which is sqlx's default behaviour.
//!
//! What still reaches a caller as an error: a statement already in flight
//! when the connection dies, as before, and the statements handed a dead
//! connection before anything has shown that connections are dying. That is
//! the first one after connections were closed within
//! [`IDLE_CHECK_THRESHOLD`] of their last use while the sentinel's survived
//! (backends terminated by hand), and those that started in the same instant.
//!
//! Two limits of what the pool can see:
//!
//! - the ORM reports how a statement ended for `execute`, `query_one` and
//!   `query_all`. `BEGIN`, `COMMIT`, unprepared statements and statements
//!   run on the sqlx pool directly are not reported; for those only the
//!   sentinel and the limit on unconfirmed hand-outs apply. A stream is
//!   reported when it is dropped and always as answered, whether it
//!   finished, failed or was cancelled, so one that ends on a silent link
//!   lets a few more connections out unchecked until the sentinel notices;
//! - sqlx's maintenance task goes over the idle connections once per
//!   connection lifetime and puts each one back without checking it, which
//!   restarts its idle time. For [`IDLE_CHECK_THRESHOLD`] after such a pass a
//!   connection that has really been idle for longer counts as recently
//!   used. It takes a pool quiet enough to leave a connection unused that
//!   long, which the server's background work does not allow; the first
//!   statement that fails on such a connection has every other one checked.

use sqlx::pool::{CloseEvent, PoolConnectionMetadata};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgListener, PgPoolOptions};
use sqlx::{Acquire as _, Connection as _};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::timeout;

/// How long a pooled connection may sit idle and still be handed out without
/// a ping (while the sentinel vouches for it).
///
/// The pool hands connections out in turn, so after a burst has opened many
/// of them each one waits its turn between two uses: up to 4 s measured
/// during a start against a database 200 ms away, about 1.5 s on an idle
/// server whose pool is still at its start-up size. Below this threshold
/// those hand-outs skip the ping; far above it nothing is gained, and it must
/// stay well under the tens of seconds after which idle connections get
/// closed by network equipment.
pub(super) const IDLE_CHECK_THRESHOLD: Duration = Duration::from_secs(5);

/// How often the sentinel proves its own connection still carries traffic
/// when nothing has arrived on it. This also keeps the connection from
/// looking idle to the network.
const SENTINEL_HEARTBEAT: Duration = Duration::from_secs(5);

/// How long the sentinel waits for a login or for a heartbeat reply.
const SENTINEL_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// A sentinel that has not confirmed its connection for this long vouches
/// for nothing: its task is stalled or gone. Two missed heartbeats plus the
/// wait for a reply.
const SENTINEL_STALE_AFTER: Duration = Duration::from_secs(15);

/// Delay before the sentinel reconnects; doubled after every failed attempt.
const SENTINEL_RETRY_MIN: Duration = Duration::from_millis(100);
const SENTINEL_RETRY_MAX: Duration = Duration::from_secs(10);

/// How operators recognise the sentinel in `pg_stat_activity`.
pub(super) const SENTINEL_APPLICATION_NAME: &str = "temps_pool_sentinel";

/// `sentinel_up_since` while the sentinel has no connection.
const SENTINEL_DOWN: u64 = u64::MAX;

/// `statement_failed_at` until a statement fails. Times start at 1, so every
/// connection was last seen working after this.
const NO_STATEMENT_FAILED: u64 = 0;

/// How many connections a pool of `max_connections` may hand out unchecked
/// before the database has to answer again: an eighth of the pool, at least
/// one. It is what a link that went silent can hold on to through statements
/// that never return, so it has to leave most of the pool to be pinged and
/// reopened. One is enough for statements that run one after another (each
/// starts after the previous answer); more only spares pings when several
/// callers start in the same instant.
pub(super) fn unconfirmed_hand_out_limit(max_connections: u32) -> u32 {
    (max_connections / 8).max(1)
}

/// What the pool knows about its link to the database: shared by the
/// `before_acquire` hook, which reads it on every hand-out, and by the
/// sentinel and the statement callback, which write it. Times are
/// microseconds since `started`.
pub(super) struct LinkWatch {
    started: Instant,
    /// When the sentinel's current connection was established, or
    /// [`SENTINEL_DOWN`].
    sentinel_up_since: AtomicU64,
    /// When the sentinel last saw its connection work.
    sentinel_confirmed_at: AtomicU64,
    /// When a statement last failed, or [`NO_STATEMENT_FAILED`].
    statement_failed_at: AtomicU64,
    /// Connections handed out unchecked since the database last answered.
    unconfirmed_hand_outs: AtomicU32,
    /// How many of those there may be: [`unconfirmed_hand_out_limit`].
    unconfirmed_hand_out_limit: u32,
}

impl LinkWatch {
    /// The watch of a pool of `max_connections`. Its sentinel is not
    /// connected: nothing is vouched for.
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
            sentinel_up_since: AtomicU64::new(SENTINEL_DOWN),
            sentinel_confirmed_at: AtomicU64::new(0),
            statement_failed_at: AtomicU64::new(NO_STATEMENT_FAILED),
            unconfirmed_hand_outs: AtomicU32::new(0),
            unconfirmed_hand_out_limit,
        })
    }

    fn now(&self) -> u64 {
        self.started.elapsed().as_micros() as u64 + 1
    }

    pub(super) fn sentinel_connected(&self) {
        let now = self.now();
        self.sentinel_confirmed_at.store(now, Ordering::Relaxed);
        self.sentinel_up_since.store(now, Ordering::Relaxed);
    }

    fn sentinel_confirmed(&self) {
        self.sentinel_confirmed_at
            .store(self.now(), Ordering::Relaxed);
    }

    pub(super) fn sentinel_lost(&self) {
        self.sentinel_up_since
            .store(SENTINEL_DOWN, Ordering::Relaxed);
    }

    /// A statement failed just now. Why is unknown here (its connection died,
    /// or the statement itself was refused), so every connection not seen
    /// working since is pinged before its next use.
    pub(super) fn statement_failed(&self) {
        self.statement_failed_at
            .fetch_max(self.now(), Ordering::Relaxed);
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

    /// When the sentinel's current connection was established, if it has one.
    #[cfg(test)]
    pub(super) fn sentinel_up_since(&self) -> Option<u64> {
        match self.sentinel_up_since.load(Ordering::Relaxed) {
            SENTINEL_DOWN => None,
            up_since => Some(up_since),
        }
    }

    /// Whether a connection that has been idle for `idle_for` is known to
    /// have worked at a moment since which the link has not dropped.
    ///
    /// sqlx pings a connection as it returns to the pool, so the start of its
    /// idle time is the last moment it was seen working. If the sentinel's
    /// connection was already up then and has stayed up, and no statement
    /// has failed since, nothing is known to have cut the link in between.
    fn vouches_for(&self, idle_for: Duration) -> bool {
        self.vouches_at(self.now(), idle_for)
    }

    fn vouches_at(&self, now: u64, idle_for: Duration) -> bool {
        let up_since = self.sentinel_up_since.load(Ordering::Relaxed);
        if up_since == SENTINEL_DOWN {
            return false;
        }
        let confirmed_at = self.sentinel_confirmed_at.load(Ordering::Relaxed);
        if now.saturating_sub(confirmed_at) > SENTINEL_STALE_AFTER.as_micros() as u64 {
            return false;
        }
        let last_seen_working = now.saturating_sub(idle_for.as_micros() as u64);
        last_seen_working >= up_since
            && last_seen_working > self.statement_failed_at.load(Ordering::Relaxed)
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
            && watch.vouches_for(metadata.idle_for)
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
                tracing::info!(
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

/// Marks the sentinel as lost when its task ends, however it ends: the pool
/// closed, the task was aborted, or the runtime that ran it went away. A
/// sentinel that is not running must not keep vouching.
struct LostWhenDropped(Arc<LinkWatch>);

impl Drop for LostWhenDropped {
    fn drop(&mut self) {
        self.0.sentinel_lost();
    }
}

/// Start the sentinel for a pool. It runs until `pool_closed` fires (the pool
/// was closed or dropped).
pub(super) fn spawn_sentinel(
    watch: Arc<LinkWatch>,
    options: PgConnectOptions,
    mut pool_closed: CloseEvent,
) {
    let options = options.application_name(SENTINEL_APPLICATION_NAME);
    tokio::spawn(async move {
        let _lost = LostWhenDropped(watch.clone());
        let _ = pool_closed.do_until(watch_link(&watch, &options)).await;
    });
}

/// Keep one sentinel connection open, reconnecting with backoff, forever.
async fn watch_link(watch: &LinkWatch, options: &PgConnectOptions) {
    let mut retry_in = SENTINEL_RETRY_MIN;
    loop {
        let end = hold_sentinel_connection(watch, options).await;
        watch.sentinel_lost();
        if end.was_connected {
            retry_in = SENTINEL_RETRY_MIN;
            tracing::warn!(
                reason = %end.reason,
                "Lost the database link sentinel connection; pooled connections are \
                 checked before every use until it reconnects"
            );
        } else {
            tracing::debug!(
                reason = %end.reason,
                retry_in_ms = retry_in.as_millis() as u64,
                "Database link sentinel could not connect; pooled connections are \
                 checked before every use"
            );
        }
        tokio::time::sleep(retry_in).await;
        retry_in = (retry_in * 2).min(SENTINEL_RETRY_MAX);
    }
}

/// Why one sentinel connection ended.
struct SentinelEnd {
    was_connected: bool,
    reason: String,
}

/// Open one sentinel connection and read it until it fails.
async fn hold_sentinel_connection(watch: &LinkWatch, options: &PgConnectOptions) -> SentinelEnd {
    // `PgListener` is sqlx's only way to wait for whatever the server sends
    // next, and it takes its connection from a pool.
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .acquire_timeout(SENTINEL_IO_TIMEOUT)
        .test_before_acquire(false)
        .connect_lazy_with(options.clone());
    let end = read_sentinel_connection(watch, &pool).await;
    // Closing waits for the listener to give its connection back, which can
    // hang on a link that swallows packets: bound it, and do not wait for it.
    tokio::spawn(async move {
        let _ = timeout(SENTINEL_IO_TIMEOUT, pool.close()).await;
    });
    end
}

async fn read_sentinel_connection(watch: &LinkWatch, pool: &sqlx::PgPool) -> SentinelEnd {
    let mut listener = match PgListener::connect_with(pool).await {
        Ok(listener) => listener,
        Err(error) => {
            return SentinelEnd {
                was_connected: false,
                reason: error.to_string(),
            }
        }
    };
    // This loop reconnects, with a new pool, so the watch sees the gap.
    listener.eager_reconnect(false);
    watch.sentinel_connected();
    tracing::debug!("Database link sentinel connected");
    let lost = |reason: String| SentinelEnd {
        was_connected: true,
        reason,
    };
    loop {
        // Nothing is listened for, so this returns only when the connection
        // fails. Cancelling it between heartbeats is safe: sqlx consumes a
        // message from its buffer only once all of it has arrived.
        match timeout(SENTINEL_HEARTBEAT, listener.try_recv()).await {
            Ok(Ok(Some(_notification))) => {}
            Ok(Ok(None)) => return lost("the server closed the connection".to_owned()),
            Ok(Err(error)) => return lost(error.to_string()),
            Err(_quiet) => {
                let heartbeat = async { (&mut listener).acquire().await?.ping().await };
                match timeout(SENTINEL_IO_TIMEOUT, heartbeat).await {
                    Ok(Ok(())) => watch.sentinel_confirmed(),
                    Ok(Err(error)) => return lost(format!("heartbeat failed: {error}")),
                    Err(_) => {
                        return lost(format!(
                            "no heartbeat reply within {} seconds",
                            SENTINEL_IO_TIMEOUT.as_secs()
                        ))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000;

    fn watch_up_since(up_since: u64, confirmed_at: u64) -> Arc<LinkWatch> {
        let watch = LinkWatch::new();
        watch.sentinel_up_since.store(up_since, Ordering::Relaxed);
        watch
            .sentinel_confirmed_at
            .store(confirmed_at, Ordering::Relaxed);
        watch
    }

    #[test]
    fn nothing_is_vouched_for_without_a_sentinel() {
        let watch = LinkWatch::new();
        assert_eq!(watch.sentinel_up_since(), None);
        assert!(!watch.vouches_at(100 * SECOND, Duration::ZERO));
        assert!(!watch.vouches_for(Duration::ZERO));
    }

    #[test]
    fn a_connection_seen_working_while_the_sentinel_was_up_is_vouched_for() {
        // Sentinel up since t=10 s, confirmed at t=98 s; now t=100 s.
        let watch = watch_up_since(10 * SECOND, 98 * SECOND);
        assert_eq!(watch.sentinel_up_since(), Some(10 * SECOND));
        // Released 1 s ago, 30 s ago, and at the instant the sentinel came up.
        assert!(watch.vouches_at(100 * SECOND, Duration::from_secs(1)));
        assert!(watch.vouches_at(100 * SECOND, Duration::from_secs(30)));
        assert!(watch.vouches_at(100 * SECOND, Duration::from_secs(90)));
    }

    /// The link dropped and the sentinel reconnected at t=10 s: a connection
    /// that has sat in the pool since before that may have died with it.
    #[test]
    fn a_connection_last_seen_before_the_sentinel_reconnected_is_not_vouched_for() {
        let watch = watch_up_since(10 * SECOND, 98 * SECOND);
        assert!(!watch.vouches_at(100 * SECOND, Duration::from_micros(90 * SECOND + 1)));
        assert!(!watch.vouches_at(100 * SECOND, Duration::from_secs(95)));
        // Idle for longer than the watch has existed.
        assert!(!watch.vouches_at(100 * SECOND, Duration::from_secs(500)));
    }

    #[test]
    fn losing_the_sentinel_withdraws_every_voucher_until_it_reconnects() {
        let watch = LinkWatch::new();
        watch.sentinel_connected();
        assert!(watch.vouches_for(Duration::ZERO));
        watch.sentinel_lost();
        assert_eq!(watch.sentinel_up_since(), None);
        assert!(!watch.vouches_for(Duration::ZERO));

        // Reconnected: only what is seen working from now on is vouched for.
        std::thread::sleep(Duration::from_millis(20));
        watch.sentinel_connected();
        assert!(watch.vouches_for(Duration::ZERO));
        assert!(!watch.vouches_for(Duration::from_millis(15)));
    }

    /// Connections die one after another, and the sentinel's may be the last:
    /// a failed statement withdraws the voucher of every connection that has
    /// not been seen working since, and of no other.
    #[test]
    fn a_failed_statement_withdraws_the_vouchers_of_connections_not_seen_since() {
        let watch = watch_up_since(10 * SECOND, 98 * SECOND);
        assert!(watch.vouches_at(100 * SECOND, Duration::from_secs(5)));

        // A statement failed at t=97 s.
        watch
            .statement_failed_at
            .store(97 * SECOND, Ordering::Relaxed);
        // Back in the pool since t=95 s and since t=97 s exactly: checked.
        assert!(!watch.vouches_at(100 * SECOND, Duration::from_secs(5)));
        assert!(!watch.vouches_at(100 * SECOND, Duration::from_secs(3)));
        // Seen working at t=99 s, after the failure: still vouched for.
        assert!(watch.vouches_at(100 * SECOND, Duration::from_secs(1)));
    }

    #[test]
    fn a_failed_statement_is_remembered_at_the_time_it_failed() {
        let watch = LinkWatch::new();
        watch.sentinel_connected();
        assert!(watch.vouches_for(Duration::ZERO));
        std::thread::sleep(Duration::from_millis(20));
        watch.statement_failed();
        // Seen working 15 ms ago, before the failure; and right now, after it.
        assert!(!watch.vouches_for(Duration::from_millis(15)));
        std::thread::sleep(Duration::from_millis(2));
        assert!(watch.vouches_for(Duration::ZERO));

        // An earlier report arriving late does not move the time back.
        let failed_at = watch.statement_failed_at.load(Ordering::Relaxed);
        watch.statement_failed_at.fetch_max(1, Ordering::Relaxed);
        assert_eq!(watch.statement_failed_at.load(Ordering::Relaxed), failed_at);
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

    /// A sentinel whose task stopped running (a stalled or dropped runtime)
    /// stops confirming, and must not keep vouching.
    #[test]
    fn a_sentinel_that_stopped_confirming_vouches_for_nothing() {
        let stale = SENTINEL_STALE_AFTER.as_micros() as u64;
        let watch = watch_up_since(10 * SECOND, 50 * SECOND);
        assert!(watch.vouches_at(50 * SECOND + stale, Duration::ZERO));
        assert!(!watch.vouches_at(50 * SECOND + stale + 1, Duration::ZERO));
        // Confirming again restores it.
        watch
            .sentinel_confirmed_at
            .store(50 * SECOND + stale, Ordering::Relaxed);
        assert!(watch.vouches_at(50 * SECOND + stale + 1, Duration::ZERO));
    }

    #[test]
    fn a_dropped_sentinel_task_marks_the_sentinel_lost() {
        let watch = LinkWatch::new();
        watch.sentinel_connected();
        drop(LostWhenDropped(watch.clone()));
        assert_eq!(watch.sentinel_up_since(), None);
    }

    #[test]
    fn the_timings_leave_room_for_a_missed_heartbeat() {
        // A healthy sentinel confirms every heartbeat; it must not go stale
        // between two of them, or after one slow reply.
        assert!(SENTINEL_STALE_AFTER >= SENTINEL_HEARTBEAT * 2 + SENTINEL_IO_TIMEOUT);
        // Idle connections are closed by network equipment after tens of
        // seconds; the threshold has to stay well below that.
        assert!(IDLE_CHECK_THRESHOLD <= Duration::from_secs(10));
    }
}
