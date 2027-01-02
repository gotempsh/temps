// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The server pool against a real PostgreSQL: what it sends around a
//! statement, and what a caller sees when connections die.
//!
//! The pool connects through [`WireTap`], a TCP relay that reads the
//! PostgreSQL frontend messages passing through it, so the tests count
//! round trips on the wire instead of trusting the pool's own bookkeeping.

use super::liveness::{self, LinkWatch};
use super::*;

use sea_orm::DatabaseBackend;
use sqlx::postgres::{PgConnection, PgPool, PgSslMode};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use temps_test_utils::TestDatabase;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A threshold no test reaches: every hand-out is of a "recently used"
/// connection, however slow the machine running the test is.
const NEVER_IDLE_ENOUGH: Duration = Duration::from_secs(3600);
/// A threshold a test crosses by sleeping [`PAST_SHORT_THRESHOLD`].
const SHORT_THRESHOLD: Duration = Duration::from_millis(100);
const PAST_SHORT_THRESHOLD: Duration = Duration::from_millis(400);

/// One round trip the client started, by what it carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoundTrip {
    /// A `Sync` on its own: a liveness check.
    Ping,
    /// `Parse`/`Describe`/`Close` without a `Bind`: preparing a statement.
    Prepare,
    /// `Bind`/`Execute`, or a simple `Query`: a statement running.
    Statement,
}

/// Splits one connection's client-to-server bytes into PostgreSQL frontend
/// messages and records the round trips they make up.
#[derive(Default)]
struct FrontendMessages {
    buffer: Vec<u8>,
    startup_done: bool,
    extended: bool,
    bound: bool,
}

impl FrontendMessages {
    const SSL_REQUEST: u32 = 80_877_103;
    const GSSENC_REQUEST: u32 = 80_877_104;

    fn feed(&mut self, bytes: &[u8], round_trips: &Mutex<Vec<RoundTrip>>) {
        self.buffer.extend_from_slice(bytes);
        loop {
            if !self.startup_done {
                // Untyped: length, then a protocol or request code.
                let Some(header) = self.buffer.first_chunk::<8>() else {
                    return;
                };
                let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
                let code = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
                if self.buffer.len() < length as usize {
                    return;
                }
                self.buffer.drain(..length as usize);
                // An encryption request is followed by the real startup message.
                self.startup_done = code != Self::SSL_REQUEST && code != Self::GSSENC_REQUEST;
                continue;
            }
            let Some(header) = self.buffer.first_chunk::<5>() else {
                return;
            };
            let kind = header[0];
            let length = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
            if self.buffer.len() < 1 + length {
                return;
            }
            self.buffer.drain(..1 + length);
            match kind {
                b'B' | b'E' => {
                    self.extended = true;
                    self.bound = true;
                }
                b'P' | b'D' | b'C' | b'H' => self.extended = true,
                b'S' => {
                    let round_trip = if self.bound {
                        RoundTrip::Statement
                    } else if self.extended {
                        RoundTrip::Prepare
                    } else {
                        RoundTrip::Ping
                    };
                    round_trips.lock().unwrap().push(round_trip);
                    self.extended = false;
                    self.bound = false;
                }
                b'Q' => round_trips.lock().unwrap().push(RoundTrip::Statement),
                // Password and SASL responses, Terminate.
                _ => {}
            }
        }
    }
}

/// A TCP relay in front of PostgreSQL that records every round trip the
/// client starts, and can cut or silence every connection at once.
struct WireTap {
    port: u16,
    round_trips: Arc<Mutex<Vec<RoundTrip>>>,
    relays: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// Connections accepted from the client so far.
    accepted: Arc<AtomicUsize>,
    /// Set once the connections accepted so far have gone silent; replaced
    /// by a new flag for the connections accepted after that.
    silent: Arc<Mutex<Arc<AtomicBool>>>,
    accept_loop: tokio::task::JoinHandle<()>,
}

impl WireTap {
    async fn start(upstream_host: &str, upstream_port: u16) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let upstream = (upstream_host.to_owned(), upstream_port);
        let round_trips = Arc::new(Mutex::new(Vec::new()));
        let relays = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::new(AtomicUsize::new(0));
        let silent = Arc::new(Mutex::new(Arc::new(AtomicBool::new(false))));
        let accept_loop = tokio::spawn({
            let round_trips = round_trips.clone();
            let relays = relays.clone();
            let accepted = accepted.clone();
            let silent = silent.clone();
            async move {
                while let Ok((client, _)) = listener.accept().await {
                    accepted.fetch_add(1, Ordering::SeqCst);
                    let silent = silent.lock().unwrap().clone();
                    let relay = tokio::spawn(Self::relay(
                        client,
                        upstream.clone(),
                        round_trips.clone(),
                        silent,
                    ));
                    relays.lock().unwrap().push(relay);
                }
            }
        });
        Ok(Self {
            port,
            round_trips,
            relays,
            accepted,
            silent,
            accept_loop,
        })
    }

    /// Relay one connection until either side closes, then close both. Once
    /// `silent` is set, what either side sends is read and dropped.
    async fn relay(
        client: TcpStream,
        upstream: (String, u16),
        round_trips: Arc<Mutex<Vec<RoundTrip>>>,
        silent: Arc<AtomicBool>,
    ) {
        // An unreachable upstream closes the client connection.
        let Ok(server) = TcpStream::connect((upstream.0.as_str(), upstream.1)).await else {
            return;
        };
        let (mut from_client, mut to_client) = client.into_split();
        let (mut from_server, mut to_server) = server.into_split();
        let client_to_server = async {
            let mut messages = FrontendMessages::default();
            let mut chunk = vec![0_u8; 16 * 1024];
            loop {
                match from_client.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) if silent.load(Ordering::SeqCst) => {}
                    Ok(read) => {
                        messages.feed(&chunk[..read], &round_trips);
                        if to_server.write_all(&chunk[..read]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        };
        let server_to_client = async {
            let mut chunk = vec![0_u8; 16 * 1024];
            loop {
                match from_server.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) if silent.load(Ordering::SeqCst) => {}
                    Ok(read) => {
                        if to_client.write_all(&chunk[..read]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        };
        tokio::select! {
            () = client_to_server => {}
            () = server_to_client => {}
        }
    }

    /// Cut every connection open right now, as a network drop or a database
    /// that went away would. New connections are accepted as before.
    fn cut_every_connection(&self) {
        for relay in self.relays.lock().unwrap().drain(..) {
            relay.abort();
        }
    }

    /// Make every connection open right now go silent: nothing is closed and
    /// nothing passes any more, as when a firewall loses its state or the
    /// machine at the other end disappears. New connections work as before.
    fn silence_open_connections(&self) {
        let mut silent = self.silent.lock().unwrap();
        silent.store(true, Ordering::SeqCst);
        *silent = Arc::new(AtomicBool::new(false));
    }

    fn accepted_connections(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    /// The round trips recorded since the last call, in the order sent.
    fn take_round_trips(&self) -> Vec<RoundTrip> {
        std::mem::take(&mut *self.round_trips.lock().unwrap())
    }

    /// `direct`, rerouted through this tap.
    fn through_tap(&self, direct: &PgConnectOptions) -> PgConnectOptions {
        direct
            .clone()
            .host("127.0.0.1")
            .port(self.port)
            // The tap reads the protocol, so it must stay in clear text.
            .ssl_mode(PgSslMode::Disable)
    }

    /// The server pool, built as [`connect_pooled`] builds it except for the
    /// idle threshold, connecting through this tap.
    async fn pool(
        &self,
        direct: &PgConnectOptions,
        settings: &PoolSettings,
        watch: Arc<LinkWatch>,
        idle_check_threshold: Duration,
    ) -> anyhow::Result<PgPool> {
        Ok(
            pool_options_checking_idle_after(settings, watch, idle_check_threshold)
                .connect_with(self.through_tap(direct))
                .await?,
        )
    }
}

impl Drop for WireTap {
    fn drop(&mut self) {
        self.accept_loop.abort();
    }
}

fn pool_settings(max_connections: u32, acquire_timeout_secs: u64) -> PoolSettings {
    PoolSettings {
        max_connections,
        min_connections: 0,
        acquire_timeout_secs,
        idle_timeout_secs: 600,
    }
}

/// A schema of its own in the shared test database, or `None` (after saying
/// so) when no container runtime is available.
async fn test_database(test: &str) -> anyhow::Result<Option<TestDatabase>> {
    match TestDatabase::new().await {
        Ok(database) => Ok(Some(database)),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping Docker-dependent {test}: {error}");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn wait_until(what: &str, mut reached: impl FnMut() -> bool) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !reached() {
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("still waiting after 20 seconds until {what}");
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    Ok(())
}

/// Wait until `idle` connections are back in the pool: sqlx returns a
/// connection from a background task after the caller has dropped it.
async fn wait_for_idle(pool: &PgPool, idle: usize) -> anyhow::Result<()> {
    wait_until("the pool has its connections back", || {
        pool.num_idle() == idle
    })
    .await
}

/// Open `connections` pooled connections at the same time, run a statement
/// on each, and put them all back.
async fn warm(pool: &PgPool, connections: usize) -> anyhow::Result<Vec<i32>> {
    let mut held = Vec::new();
    let mut pids = Vec::new();
    for _ in 0..connections {
        let mut connection = pool.acquire().await?;
        pids.push(
            sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *connection)
                .await?,
        );
        held.push(connection);
    }
    drop(held);
    wait_for_idle(pool, connections).await?;
    Ok(pids)
}

async fn backend_pid(pool: &PgPool) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(pool)
        .await
}

/// Terminate backend `pid` from `admin` and wait until PostgreSQL no longer
/// lists it, so the pooled connection is known to be dead.
async fn terminate_backend(admin: &mut PgConnection, pid: i32) -> anyhow::Result<()> {
    let signalled: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .fetch_one(&mut *admin)
        .await?;
    anyhow::ensure!(signalled, "backend {pid} was not there to terminate");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let listed: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE pid = $1")
                .bind(pid)
                .fetch_one(&mut *admin)
                .await?;
        if listed == 0 {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("backend {pid} still listed 10 seconds after pg_terminate_backend");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn the_server_pool_decides_itself_which_hand_outs_are_pinged() {
    let options = pool_options(&pool_settings(30, 30), LinkWatch::new());
    // sqlx's ping on every hand-out is off; the `before_acquire` hook decides.
    assert!(!options.get_test_before_acquire());
    assert!(liveness::IDLE_CHECK_THRESHOLD < MAX_CONNECTION_LIFETIME);
}

#[test]
fn the_tap_tells_pings_prepares_and_statements_apart() {
    fn message(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut bytes = vec![kind];
        bytes.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
        bytes.extend_from_slice(body);
        bytes
    }
    let mut stream = Vec::new();
    // SSLRequest, then the startup message (protocol 3.0, no parameters).
    stream.extend_from_slice(&8_u32.to_be_bytes());
    stream.extend_from_slice(&FrontendMessages::SSL_REQUEST.to_be_bytes());
    stream.extend_from_slice(&9_u32.to_be_bytes());
    stream.extend_from_slice(&196_608_u32.to_be_bytes());
    stream.push(0);
    stream.extend(message(b'S', b""));
    stream.extend(message(b'P', b"s1\0SELECT 1\0\0\0"));
    stream.extend(message(b'D', b"Ss1\0"));
    stream.extend(message(b'S', b""));
    stream.extend(message(b'B', b"\0s1\0\0\0\0\0\0\0"));
    stream.extend(message(b'E', b"\0\0\0\0\0"));
    stream.extend(message(b'S', b""));
    stream.extend(message(b'Q', b"SELECT 1\0"));
    stream.extend(message(b'S', b""));

    // Fed a byte at a time: message boundaries do not follow read boundaries.
    let round_trips = Mutex::new(Vec::new());
    let mut messages = FrontendMessages::default();
    for byte in &stream {
        messages.feed(std::slice::from_ref(byte), &round_trips);
    }
    assert_eq!(
        *round_trips.lock().unwrap(),
        vec![
            RoundTrip::Ping,
            RoundTrip::Prepare,
            RoundTrip::Statement,
            RoundTrip::Statement,
            RoundTrip::Ping,
        ]
    );
}

/// The point of the change: a statement on a connection that was just used
/// is one round trip before the caller has its rows, not a ping and then the
/// statement. Statements run through Sea-ORM, as the server runs them.
#[tokio::test]
async fn a_recently_used_connection_runs_a_statement_without_a_ping_first() -> anyhow::Result<()> {
    let Some(database) = test_database("warm connection round-trip test").await? else {
        return Ok(());
    };
    let direct = pooled_connect_options(&database.database_url)?;
    let tap = WireTap::start(direct.get_host(), direct.get_port()).await?;
    let pool = tap
        .pool(
            &direct,
            &pool_settings(1, 30),
            LinkWatch::new(),
            NEVER_IDLE_ENOUGH,
        )
        .await?;
    let db = SqlxPostgresConnector::from_sqlx_postgres_pool(pool.clone());
    let select_one = || Statement::from_string(DatabaseBackend::Postgres, "SELECT 1".to_owned());

    // The first run opens the connection and prepares the statement.
    db.query_one(select_one()).await?;
    wait_for_idle(&pool, 1).await?;
    tap.take_round_trips();

    const STATEMENTS: usize = 5;
    for _ in 0..STATEMENTS {
        db.query_one(select_one()).await?;
        wait_for_idle(&pool, 1).await?;
    }
    // Each statement is followed by the check sqlx makes when a connection
    // returns to the pool. That one runs in a background task after the
    // caller has its result, and sqlx has no option to turn it off. Nothing
    // precedes the statement.
    assert_eq!(
        tap.take_round_trips(),
        [RoundTrip::Statement, RoundTrip::Ping].repeat(STATEMENTS)
    );
    Ok(())
}

/// A connection that sat idle past the threshold is pinged before it is
/// handed out, and a live one is kept.
#[tokio::test]
async fn a_connection_that_sat_idle_is_checked_before_it_is_handed_out() -> anyhow::Result<()> {
    let Some(database) = test_database("idle connection check test").await? else {
        return Ok(());
    };
    let direct = pooled_connect_options(&database.database_url)?;
    let tap = WireTap::start(direct.get_host(), direct.get_port()).await?;
    let pool = tap
        .pool(
            &direct,
            &pool_settings(1, 30),
            LinkWatch::new(),
            SHORT_THRESHOLD,
        )
        .await?;

    let first_pid = backend_pid(&pool).await?;
    wait_for_idle(&pool, 1).await?;
    tap.take_round_trips();

    tokio::time::sleep(PAST_SHORT_THRESHOLD).await;
    let second_pid = backend_pid(&pool).await?;
    wait_for_idle(&pool, 1).await?;

    assert_eq!(
        tap.take_round_trips(),
        vec![RoundTrip::Ping, RoundTrip::Statement, RoundTrip::Ping]
    );
    assert_eq!(second_pid, first_pid, "a live connection must be kept");
    Ok(())
}

/// A connection the server closed while it sat idle is replaced inside the
/// acquire: the caller gets a working connection and no error. The other
/// pooled connection, which nobody closed, is kept.
#[tokio::test]
async fn a_connection_closed_while_idle_is_replaced_without_an_error() -> anyhow::Result<()> {
    let Some(database) = test_database("idle connection replacement test").await? else {
        return Ok(());
    };
    let direct = pooled_connect_options(&database.database_url)?;
    let tap = WireTap::start(direct.get_host(), direct.get_port()).await?;
    let pool = tap
        .pool(
            &direct,
            &pool_settings(2, 30),
            LinkWatch::new(),
            SHORT_THRESHOLD,
        )
        .await?;
    let mut admin = direct.connect().await?;

    let pids = warm(&pool, 2).await?;
    let (doomed_pid, surviving_pid) = (pids[0], pids[1]);
    terminate_backend(&mut admin, doomed_pid).await?;
    tokio::time::sleep(PAST_SHORT_THRESHOLD).await;

    // Both hand-outs succeed, whichever of them gets the dead connection.
    let pids: HashSet<i32> = warm(&pool, 2).await?.into_iter().collect();
    assert_eq!(pids.len(), 2);
    assert!(
        !pids.contains(&doomed_pid),
        "the terminated backend cannot answer: {pids:?}"
    );
    assert!(
        pids.contains(&surviving_pid),
        "the connection nobody closed must be kept: {pids:?}"
    );
    assert_eq!(pool.size(), 2);
    Ok(())
}

/// What is left of the trade: a connection closed moments after it was last
/// used is handed out unchecked. The statement that finds out fails, the
/// connection is discarded, and the next statement gets a new one: the pool
/// does not stay broken.
#[tokio::test]
async fn one_connection_closed_right_after_use_fails_one_statement_and_is_discarded(
) -> anyhow::Result<()> {
    let Some(database) = test_database("recently used dead connection test").await? else {
        return Ok(());
    };
    let direct = pooled_connect_options(&database.database_url)?;
    let tap = WireTap::start(direct.get_host(), direct.get_port()).await?;
    let pool = tap
        .pool(
            &direct,
            &pool_settings(1, 30),
            LinkWatch::new(),
            NEVER_IDLE_ENOUGH,
        )
        .await?;
    let mut admin = direct.connect().await?;

    let dead_pid = backend_pid(&pool).await?;
    wait_for_idle(&pool, 1).await?;
    terminate_backend(&mut admin, dead_pid).await?;

    assert!(
        backend_pid(&pool).await.is_err(),
        "an unchecked dead connection cannot run a statement"
    );
    let replacement_pid = backend_pid(&pool).await?;
    assert_ne!(replacement_pid, dead_pid);
    let again = backend_pid(&pool).await?;
    assert_eq!(again, replacement_pid, "the replacement is kept");
    assert_eq!(pool.size(), 1);
    Ok(())
}

/// The case the ping on every hand-out existed for: a restart, a failover or
/// a network drop closes every pooled connection at once, moments after its
/// last use. The first statement finds out and fails; that failure is what
/// makes the pool check the other connections, so no second statement fails:
/// one statement per event, not one per connection.
#[tokio::test]
async fn one_failed_statement_makes_the_pool_check_every_other_connection() -> anyhow::Result<()> {
    let Some(database) = test_database("failed statement signal test").await? else {
        return Ok(());
    };
    const CONNECTIONS: usize = 4;
    let direct = pooled_connect_options(&database.database_url)?;
    let tap = WireTap::start(direct.get_host(), direct.get_port()).await?;
    let watch = LinkWatch::new();
    let pool = tap
        .pool(
            &direct,
            &pool_settings(CONNECTIONS as u32, 30),
            watch.clone(),
            NEVER_IDLE_ENOUGH,
        )
        .await?;
    let pids_before: HashSet<i32> = warm(&pool, CONNECTIONS).await?.into_iter().collect();
    let connection = watched_connection(pool.clone(), watch.clone());
    let statement = || Statement::from_string(DatabaseBackend::Postgres, "SELECT pg_backend_pid()");

    tap.cut_every_connection();

    let mut failed = 0;
    let mut pids_after = HashSet::new();
    for _ in 0..CONNECTIONS * 3 {
        match connection.query_one(statement()).await {
            Ok(row) => {
                let row = row.ok_or_else(|| anyhow::anyhow!("no row for pg_backend_pid()"))?;
                pids_after.insert(row.try_get_by_index::<i32>(0)?);
            }
            Err(_) => failed += 1,
        }
    }
    assert_eq!(
        failed, 1,
        "only the statement that found the first cut connection fails"
    );
    assert!(
        pids_after.is_disjoint(&pids_before),
        "a cut connection cannot have answered"
    );
    assert!(pool.size() as usize <= CONNECTIONS);

    // A statement PostgreSQL refuses is reported the same way, and costs
    // each other connection one ping, not its place in the pool.
    warm(&pool, CONNECTIONS).await?;
    let size = pool.size();
    let refused = Statement::from_string(DatabaseBackend::Postgres, "SELECT 1 / 0");
    assert!(connection.query_one(refused).await.is_err());
    wait_for_idle(&pool, size as usize).await?;
    tap.take_round_trips();
    connection.query_one(statement()).await?;
    assert_eq!(
        tap.take_round_trips().first(),
        Some(&RoundTrip::Ping),
        "after a failed statement the next connection is checked first"
    );
    assert_eq!(
        pool.size(),
        size,
        "a refused statement closes no connection"
    );
    Ok(())
}

/// A link that goes silent closes nothing and fails nothing: a statement on
/// it waits for as long as the kernel keeps trying, holding its connection.
/// The ping on every hand-out was bounded by the acquire timeout, which also
/// discarded the connection, so the pool shed its dead connections and opened
/// new ones. Handing every recently used connection out unchecked would leave
/// the whole pool waiting instead. Only as many go unchecked as the database
/// has not answered since; the others are pinged, shed and replaced.
#[tokio::test]
async fn a_link_that_goes_silent_holds_only_the_hand_outs_nothing_answered_since(
) -> anyhow::Result<()> {
    let Some(database) = test_database("silent link test").await? else {
        return Ok(());
    };
    const CONNECTIONS: usize = 8;
    const ACQUIRE_TIMEOUT_SECS: u64 = 2;
    let unconfirmed = liveness::unconfirmed_hand_out_limit(CONNECTIONS as u32) as usize;
    assert_eq!(unconfirmed, 1);
    let direct = pooled_connect_options(&database.database_url)?;
    let tap = WireTap::start(direct.get_host(), direct.get_port()).await?;
    let watch = LinkWatch::for_pool(CONNECTIONS as u32);
    let pool = tap
        .pool(
            &direct,
            &pool_settings(CONNECTIONS as u32, ACQUIRE_TIMEOUT_SECS),
            watch.clone(),
            NEVER_IDLE_ENOUGH,
        )
        .await?;
    warm(&pool, CONNECTIONS).await?;
    let connection = Arc::new(watched_connection(pool.clone(), watch));
    let statement = || Statement::from_string(DatabaseBackend::Postgres, "SELECT pg_backend_pid()");

    // One statement after another on a link that answers: none is pinged
    // first, whatever the limit. (Warming up handed a connection out with
    // no answer reported since, so the count starts after one statement.)
    connection.query_one(statement()).await?;
    wait_for_idle(&pool, CONNECTIONS).await?;
    tap.take_round_trips();
    for _ in 0..CONNECTIONS * 2 {
        connection.query_one(statement()).await?;
    }
    wait_for_idle(&pool, CONNECTIONS).await?;
    let round_trips = tap.take_round_trips();
    assert_eq!(
        round_trips
            .iter()
            .filter(|sent| **sent == RoundTrip::Ping)
            .count(),
        CONNECTIONS * 2,
        "only the check on release is expected: {round_trips:?}"
    );

    tap.silence_open_connections();

    // Every caller gives up after twice the acquire timeout.
    let mut callers = tokio::task::JoinSet::new();
    for _ in 0..CONNECTIONS {
        let connection = connection.clone();
        callers.spawn(async move {
            let patience = Duration::from_secs(ACQUIRE_TIMEOUT_SECS * 2);
            timeout(patience, connection.query_one(statement())).await
        });
    }
    let mut left_waiting = 0;
    let mut refused = 0;
    while let Some(caller) = callers.join_next().await {
        match caller? {
            Err(_gave_up) => left_waiting += 1,
            Ok(Err(_)) => refused += 1,
            Ok(Ok(_)) => anyhow::bail!("a statement was answered over a silent link"),
        }
    }
    assert_eq!(
        left_waiting, unconfirmed,
        "only the hand-outs nothing answered since wait on a statement"
    );
    assert_eq!(
        refused,
        CONNECTIONS - unconfirmed,
        "the other callers get the acquire timeout, as they always did"
    );

    // The pool has shed the connections it pinged, and serves again over
    // new ones.
    for _ in 0..CONNECTIONS * 2 {
        timeout(Duration::from_secs(10), connection.query_one(statement())).await??;
    }
    assert!(pool.size() as usize <= CONNECTIONS);
    Ok(())
}

/// Replacing dead connections does not let the pool outgrow its maximum, and
/// a caller that finds it exhausted still gets the acquire timeout.
#[tokio::test]
async fn the_pool_keeps_its_size_limit_and_acquire_timeout() -> anyhow::Result<()> {
    let Some(database) = test_database("pool limits test").await? else {
        return Ok(());
    };
    let direct = pooled_connect_options(&database.database_url)?;
    let tap = WireTap::start(direct.get_host(), direct.get_port()).await?;
    let pool = tap
        .pool(
            &direct,
            &pool_settings(2, 1),
            LinkWatch::new(),
            SHORT_THRESHOLD,
        )
        .await?;
    let mut admin = direct.connect().await?;

    let old_pids = warm(&pool, 2).await?;
    for pid in &old_pids {
        terminate_backend(&mut admin, *pid).await?;
    }
    tokio::time::sleep(PAST_SHORT_THRESHOLD).await;

    // Both dead connections are replaced, and the pool is full again.
    let mut first = pool.acquire().await?;
    let second = pool.acquire().await?;
    let new_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *first)
        .await?;
    assert!(!old_pids.contains(&new_pid));
    assert_eq!(pool.size(), 2);

    // A third caller waits for the acquire timeout (1 s) and is told so.
    let started = std::time::Instant::now();
    let exhausted = pool.acquire().await;
    let waited = started.elapsed();
    assert!(
        matches!(exhausted, Err(sqlx::Error::PoolTimedOut)),
        "expected the acquire timeout, got {exhausted:?}"
    );
    assert!(
        waited >= Duration::from_millis(900),
        "gave up early: {waited:?}"
    );
    assert!(waited < Duration::from_secs(10), "overshot: {waited:?}");
    assert_eq!(pool.size(), 2);

    // A returned connection serves the next caller.
    drop(second);
    let mut third = pool.acquire().await?;
    let value: i32 = sqlx::query_scalar("SELECT 7")
        .fetch_one(&mut *third)
        .await?;
    assert_eq!(value, 7);
    assert_eq!(pool.size(), 2);
    Ok(())
}

/// A connection found dead by the check on an idle connection is the same
/// sign as a failed statement: the connections used a moment ago are checked
/// too. A cut the pool discovers this way fails no statement at all.
#[tokio::test]
async fn a_dead_connection_found_by_a_check_has_the_recently_used_ones_checked(
) -> anyhow::Result<()> {
    let Some(database) = test_database("dead idle connection signal test").await? else {
        return Ok(());
    };
    const THRESHOLD: Duration = Duration::from_secs(2);
    let direct = pooled_connect_options(&database.database_url)?;
    let tap = WireTap::start(direct.get_host(), direct.get_port()).await?;
    let pool = tap
        .pool(&direct, &pool_settings(2, 30), LinkWatch::new(), THRESHOLD)
        .await?;

    // Two connections: the one at the front of the pool has sat idle past
    // the threshold, the one behind it was used just now.
    let long_idle = pool.acquire().await?;
    let recently_used = pool.acquire().await?;
    drop(long_idle);
    wait_for_idle(&pool, 1).await?;
    tokio::time::sleep(THRESHOLD + Duration::from_millis(500)).await;
    drop(recently_used);
    wait_for_idle(&pool, 2).await?;

    tap.cut_every_connection();
    let accepted = tap.accepted_connections();

    // The long-idle connection is checked, found dead and replaced within
    // the first acquire. The other one is next in line: without that dead
    // connection being taken as a sign it would be handed out unchecked,
    // and the second statement would fail.
    for _ in 0..4 {
        backend_pid(&pool).await?;
        wait_for_idle(&pool, pool.size() as usize).await?;
    }
    assert_eq!(pool.size(), 2);
    assert_eq!(
        tap.accepted_connections(),
        accepted + 2,
        "each cut connection was replaced once"
    );
    Ok(())
}

/// The cut in the middle of a steady stream of statements, run through
/// Sea-ORM as the server runs them. Statements in flight when their
/// connection is cut fail, as they always did, and so can the few handed a
/// cut connection before the first failure is known: never more than one
/// statement per connection, and every caller is served again right after.
#[tokio::test]
async fn every_connection_cut_under_load_fails_at_most_one_statement_per_connection(
) -> anyhow::Result<()> {
    let Some(database) = test_database("all connections cut under load test").await? else {
        return Ok(());
    };
    const CONNECTIONS: usize = 4;
    const CALLERS: usize = 8;
    let direct = pooled_connect_options(&database.database_url)?;
    let tap = WireTap::start(direct.get_host(), direct.get_port()).await?;
    let watch = LinkWatch::for_pool(CONNECTIONS as u32);
    let pool = tap
        .pool(
            &direct,
            &pool_settings(CONNECTIONS as u32, 30),
            watch.clone(),
            NEVER_IDLE_ENOUGH,
        )
        .await?;
    warm(&pool, CONNECTIONS).await?;
    let connection = Arc::new(watched_connection(pool.clone(), watch));
    let statement = || Statement::from_string(DatabaseBackend::Postgres, "SELECT pg_backend_pid()");

    let succeeded = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let mut callers = tokio::task::JoinSet::new();
    for _ in 0..CALLERS {
        let (connection, succeeded, failed, stop) = (
            connection.clone(),
            succeeded.clone(),
            failed.clone(),
            stop.clone(),
        );
        callers.spawn(async move {
            while !stop.load(Ordering::SeqCst) {
                match connection.query_one(statement()).await {
                    Ok(_) => succeeded.fetch_add(1, Ordering::SeqCst),
                    Err(_) => failed.fetch_add(1, Ordering::SeqCst),
                };
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            // Served again once the stream stops: the pool has recovered.
            connection.query_one(statement()).await
        });
    }

    wait_until("the stream of statements is running", || {
        succeeded.load(Ordering::SeqCst) >= 200
    })
    .await?;
    assert_eq!(failed.load(Ordering::SeqCst), 0);
    tap.cut_every_connection();
    let at_cut = succeeded.load(Ordering::SeqCst);
    wait_until("the stream of statements runs again after the cut", || {
        succeeded.load(Ordering::SeqCst) >= at_cut + 400
    })
    .await?;
    stop.store(true, Ordering::SeqCst);
    while let Some(caller) = callers.join_next().await {
        caller??;
    }

    let failed = failed.load(Ordering::SeqCst);
    assert!(
        failed <= CONNECTIONS,
        "{failed} statements failed; each of the {CONNECTIONS} cut connections can fail one"
    );
    assert!(pool.size() as usize <= CONNECTIONS);
    Ok(())
}
