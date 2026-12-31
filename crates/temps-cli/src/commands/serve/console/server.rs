// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Serves the console's listeners so that the process can leave without
//! failing a request.
//!
//! `axum::serve` with a graceful shutdown closes idle keep-alive connections
//! and connections whose first request has not been read yet at the moment of
//! the signal, and waits without a bound for streams that never end. A client
//! that was just about to use such a connection gets a reset, and one browser
//! tab with an event stream holds the restart up. This server leaves in two
//! steps instead:
//!
//! 1. **Draining** ([`ConsoleServer::settle`]). It still accepts and answers
//!    everything, but every HTTP/1 response says `Connection: close`, so
//!    clients stop reusing connections. Requests in progress finish, and
//!    clients with a short idle timeout, the Temps proxy among them, close
//!    their idle connections themselves. Nobody waits for anything here.
//! 2. **Closing** ([`ConsoleServer::close`]). The listeners stop accepting.
//!    From here new connections wait in the kernel's queue when the socket is
//!    inherited, and are refused when it is not, so this step is short: it
//!    finishes the last requests and nothing else.
//!
//! Event streams (SSE) are cut in the second step, never waited for: their
//! clients reconnect, and each second spent on one is a second every new
//! request waits. A WebSocket leaves this server's hands when it is upgraded,
//! so it does not hold the exit up either.

use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderValue, Request, Response, StatusCode, Version};
use axum::Router;
use bytes::Buf;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::Instant;
use tower::ServiceExt;
use tracing::{debug, error, info};

/// How long the exit waits for what is still open. The sum bounds the time a
/// restart can take on account of connections.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExitBounds {
    /// Requests in progress when the exit began. New requests are still
    /// answered meanwhile.
    pub(crate) requests: Duration,
    /// Idle connections, for their client to close, counted for each from
    /// when it became idle. New requests are still answered meanwhile.
    pub(crate) idle: Duration,
    /// Requests that arrived while the others finished. New connections wait
    /// for this one.
    pub(crate) late_requests: Duration,
    /// The first request of a connection that was accepted right before the
    /// listener closed. Within `late_requests`.
    pub(crate) first_request: Duration,
}

impl ExitBounds {
    /// For an exit that another process follows. `idle` is above
    /// [`temps_proxy::CONSOLE_POOL_IDLE_TIMEOUT`], so the proxy has closed
    /// every idle connection by itself before this process would.
    pub(crate) const RESTART: Self = Self {
        requests: Duration::from_secs(10),
        idle: Duration::from_secs(temps_proxy::CONSOLE_POOL_IDLE_TIMEOUT.as_secs() + 1),
        late_requests: Duration::from_secs(5),
        first_request: Duration::from_secs(1),
    };

    /// For an exit nobody follows, or whose clients leave with it.
    pub(crate) const STOP: Self = Self {
        idle: Duration::ZERO,
        ..Self::RESTART
    };

    /// The most [`ConsoleServer::settle`] takes: the last request it waits for
    /// ends just in time, and its connection is idle from then on.
    pub(crate) const fn settling(&self) -> Duration {
        self.requests.saturating_add(self.idle)
    }
}

/// How often the exit looks at what is still open. It happens once per
/// process, so polling costs nothing and the request path stays free of
/// notifications.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Wait before accepting again after an error such as a full descriptor
/// table, as `axum::serve` does.
const ACCEPT_RETRY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Serving,
    Draining,
    Closing,
    /// Whatever is still open is cut.
    Cut,
}

/// What one connection is doing. Requests touch only the atomics.
#[derive(Debug, Default)]
struct Connection {
    /// Requests whose response has not been sent completely, as three counts:
    /// [`REQUEST`], [`LATE_REQUEST`] and [`STREAM`]. One number, so that a
    /// reader never combines two moments and takes a busy connection for one
    /// that only streams.
    in_progress: AtomicU64,
    /// It has carried a request.
    used: AtomicBool,
    http2: AtomicBool,
    /// A request in progress when the exit began outlasted its time.
    overdue: AtomicBool,
}

#[derive(Debug, PartialEq, Eq)]
enum Activity {
    /// Answering a request that ends.
    Busy,
    /// Only event streams are open.
    Streaming,
    /// Nothing in progress.
    Idle,
}

/// One request that ends, in [`Connection::in_progress`].
const REQUEST: u64 = 1;
/// One that ends and began after the exit did.
const LATE_REQUEST: u64 = 1 << 21;
/// One event stream.
const STREAM: u64 = 1 << 42;

impl Connection {
    fn activity(&self) -> Activity {
        match self.in_progress.load(Ordering::Acquire) {
            0 => Activity::Idle,
            in_progress if in_progress % STREAM == 0 => Activity::Streaming,
            _ => Activity::Busy,
        }
    }

    /// Whether a request that began after the exit did is in progress. It has
    /// time until the connections are cut, also on an overdue connection.
    fn has_late_request(&self) -> bool {
        self.in_progress.load(Ordering::Acquire) % STREAM >= LATE_REQUEST
    }

    /// Whether a request from before the exit is in progress.
    fn has_early_request(&self) -> bool {
        !self
            .in_progress
            .load(Ordering::Acquire)
            .is_multiple_of(LATE_REQUEST)
    }
}

/// Counts one request on its connection for as long as its response lives.
struct RequestInProgress {
    connection: Arc<Connection>,
    /// What it counts as: [`REQUEST`], [`LATE_REQUEST`] or [`STREAM`].
    counted: u64,
}

impl RequestInProgress {
    fn start(connection: Arc<Connection>, exiting: bool) -> Self {
        let counted = if exiting { LATE_REQUEST } else { REQUEST };
        connection.in_progress.fetch_add(counted, Ordering::AcqRel);
        connection.used.store(true, Ordering::Release);
        Self {
            connection,
            counted,
        }
    }

    /// Its response is an event stream. Called at most once.
    fn is_stream(&mut self) {
        self.connection
            .in_progress
            .fetch_add(STREAM - self.counted, Ordering::AcqRel);
        self.counted = STREAM;
    }
}

impl Drop for RequestInProgress {
    fn drop(&mut self) {
        self.connection
            .in_progress
            .fetch_sub(self.counted, Ordering::AcqRel);
    }
}

/// A response body that keeps its request counted until it has been sent.
struct CountedBody {
    body: Body,
    request: Arc<RequestInProgress>,
}

/// A part of a [`CountedBody`]. HTTP/2 queues it while the client does not
/// read, when the body itself has ended and is gone: the request is in
/// progress until it has been sent.
struct CountedData {
    data: Bytes,
    _request: Arc<RequestInProgress>,
}

impl Buf for CountedData {
    fn remaining(&self) -> usize {
        self.data.remaining()
    }

    fn chunk(&self) -> &[u8] {
        self.data.chunk()
    }

    fn advance(&mut self, count: usize) {
        self.data.advance(count);
    }
}

impl HttpBody for CountedBody {
    type Data = CountedData;
    type Error = <Body as HttpBody>::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let frame = std::task::ready!(Pin::new(&mut self.body).poll_frame(context));
        Poll::Ready(frame.map(|frame| {
            frame.map(|frame| {
                frame.map_data(|data| CountedData {
                    data,
                    _request: self.request.clone(),
                })
            })
        }))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

/// A console listener, and which of its connections are the console's.
#[derive(Debug)]
pub(crate) struct ConsoleListener {
    listener: TcpListener,
    /// Set when the socket is not the one that was asked for but overlaps it
    /// (`[::]:8081` for `127.0.0.1:8081`): only connections made to one of
    /// these addresses are served, so a wider socket never exposes the
    /// console further than its flag says.
    only: Option<Vec<SocketAddr>>,
}

impl From<TcpListener> for ConsoleListener {
    fn from(listener: TcpListener) -> Self {
        Self {
            listener,
            only: None,
        }
    }
}

impl ConsoleListener {
    pub(crate) fn overlapping(listener: TcpListener, asked: &[SocketAddr]) -> Self {
        Self {
            listener,
            only: Some(asked.to_vec()),
        }
    }

    #[cfg(test)]
    pub(crate) fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    async fn accept(&self) -> (TcpStream, SocketAddr) {
        loop {
            match self.listener.accept().await {
                Ok((stream, peer)) => match &self.only {
                    None => return (stream, peer),
                    Some(only) => {
                        let asked_for = stream.local_addr().is_ok_and(|local| reaches(only, local));
                        if asked_for {
                            // A dual-stack socket reports IPv4 peers as mapped
                            // addresses, which the admin allowlist would not
                            // recognise.
                            let peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());
                            return (stream, peer);
                        }
                        debug!(%peer, "Closed a connection to an address the console is not on");
                    }
                },
                Err(error) if is_connection_error(&error) => {}
                Err(error) => {
                    error!(%error, "Could not accept a console connection");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                }
            }
        }
    }
}

/// Whether a connection made to `local` is one to an address in `asked`. The
/// same link-local address can exist on several interfaces: one asked for with
/// its interface (`fe80::1%2`) is not reached through another.
fn reaches(asked: &[SocketAddr], local: SocketAddr) -> bool {
    let scope = |address: &SocketAddr| match address {
        SocketAddr::V4(_) => 0,
        SocketAddr::V6(address) => address.scope_id(),
    };
    let ip = local.ip().to_canonical();
    asked.iter().any(|asked| match asked.ip().to_canonical() {
        IpAddr::V4(asked) if asked.is_unspecified() => ip.is_ipv4(),
        IpAddr::V6(asked) if asked.is_unspecified() => true,
        address => address == ip && (scope(asked) == 0 || scope(asked) == scope(&local)),
    })
}

fn is_connection_error(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    )
}

/// All console listeners of this process, and the connections made to them.
/// Clones share one state.
#[derive(Debug, Clone)]
pub(crate) struct ConsoleServer {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    phase: watch::Sender<Phase>,
    /// The phase is past [`Phase::Serving`]; read once per response.
    leaving: AtomicBool,
    /// Listeners that still accept.
    accepting: AtomicUsize,
    /// Open connections. Locked when one opens, never per request.
    connections: Mutex<Vec<Weak<Connection>>>,
}

impl Shared {
    fn enter(&self, phase: Phase) {
        self.leaving.store(true, Ordering::Release);
        self.phase.send_replace(phase);
    }

    fn connections(&self) -> std::sync::MutexGuard<'_, Vec<Weak<Connection>>> {
        self.connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Counts a listener until it is closed, or was never served.
struct Accepting(Arc<Shared>);

impl Drop for Accepting {
    fn drop(&mut self) {
        self.0.accepting.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ConsoleServer {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                phase: watch::channel(Phase::Serving).0,
                leaving: AtomicBool::new(false),
                accepting: AtomicUsize::new(0),
                connections: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Serve `app` on `listener` until [`Self::close`].
    pub(crate) fn serve(
        &self,
        listener: ConsoleListener,
        app: Router,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let shared = self.shared.clone();
        shared.accepting.fetch_add(1, Ordering::AcqRel);
        let accepting = Accepting(shared.clone());
        async move {
            let mut phase = shared.phase.subscribe();
            loop {
                tokio::select! {
                    // First, or a busy listener would never close. A connection
                    // left in the queue is the next process's.
                    biased;
                    _ = phase.wait_for(|phase| *phase >= Phase::Closing) => break,
                    (stream, peer) = listener.accept() => {
                        spawn_connection(&shared, stream, peer, app.clone());
                    }
                }
            }
            // Ends this process's use of the socket. The copy an inherited
            // socket keeps elsewhere holds the port open and the queue intact.
            drop(listener);
            drop(accepting);
        }
    }

    /// Step 1: ask clients to stop reusing connections, and wait for what was
    /// open when this was called. Everything new is still answered. Takes no
    /// longer than [`ExitBounds::settling`].
    pub(crate) async fn settle(&self, bounds: &ExitBounds) {
        self.shared.enter(Phase::Draining);
        // Each with the moment it was first seen idle. A response that began
        // before this call did not ask its client to let the connection go, so
        // the client keeps it for reuse from when that response ended.
        let mut open: Vec<(Weak<Connection>, Option<Instant>)> = self
            .shared
            .connections()
            .iter()
            .map(|connection| (connection.clone(), None))
            .collect();
        let started = Instant::now();
        loop {
            let (mut busy, mut idle_done) = (Vec::new(), true);
            open.retain_mut(|(connection, idle_since)| {
                let Some(connection) = connection.upgrade() else {
                    return false;
                };
                match connection.activity() {
                    Activity::Busy => {
                        *idle_since = None;
                        busy.push(connection);
                    }
                    Activity::Streaming => *idle_since = None,
                    // An HTTP/2 client was told to go away and does not have
                    // to close anything.
                    Activity::Idle if connection.http2.load(Ordering::Acquire) => {}
                    Activity::Idle => {
                        let since = idle_since.get_or_insert_with(Instant::now);
                        idle_done &= since.elapsed() >= bounds.idle;
                    }
                }
                true
            });
            let waited = started.elapsed();
            let requests_done = busy.is_empty() || waited >= bounds.requests;
            let idle_done = idle_done || waited >= bounds.settling();
            if requests_done && idle_done {
                if !busy.is_empty() {
                    info!(
                        requests = busy.len(),
                        waited_secs = waited.as_secs(),
                        "Requests are still in progress; they are cut when the console closes"
                    );
                }
                // A request that began meanwhile gets the time of the close.
                for connection in busy {
                    if connection.has_early_request() {
                        connection.overdue.store(true, Ordering::Release);
                    }
                }
                return;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Step 2: stop accepting, finish the last requests, and cut the rest.
    pub(crate) async fn close(&self, bounds: &ExitBounds) {
        self.shared.enter(Phase::Closing);
        let started = Instant::now();
        while started.elapsed() < bounds.late_requests {
            // Read before the connections: a listener adds its last one before
            // it stops counting.
            let accepting = self.shared.accepting.load(Ordering::Acquire) > 0;
            let open = self
                .shared
                .connections()
                .iter()
                .filter_map(Weak::upgrade)
                .any(|connection| {
                    connection.has_late_request()
                        || !connection.overdue.load(Ordering::Acquire)
                            && match connection.activity() {
                                Activity::Busy => true,
                                Activity::Streaming => false,
                                // On its way out, except an HTTP/2 client that
                                // takes its time to acknowledge.
                                Activity::Idle => {
                                    !connection.http2.load(Ordering::Acquire)
                                        || started.elapsed() < bounds.first_request
                                }
                            }
                });
            if !accepting && !open {
                break;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        self.shared.enter(Phase::Cut);
    }
}

fn spawn_connection(shared: &Arc<Shared>, stream: TcpStream, peer: SocketAddr, app: Router) {
    let connection = Arc::new(Connection::default());
    {
        let mut connections = shared.connections();
        // Amortised: closed connections leave whenever the list would grow.
        if connections.len() == connections.capacity() {
            connections.retain(|connection| connection.strong_count() > 0);
        }
        connections.push(Arc::downgrade(&connection));
    }
    tokio::spawn(serve_connection(
        shared.clone(),
        stream,
        peer,
        app,
        connection,
    ));
}

async fn serve_connection(
    shared: Arc<Shared>,
    stream: TcpStream,
    peer: SocketAddr,
    app: Router,
    connection: Arc<Connection>,
) {
    let service = {
        let (shared, connection) = (shared.clone(), connection.clone());
        hyper::service::service_fn(move |request: Request<hyper::body::Incoming>| {
            let exiting = shared.leaving.load(Ordering::Acquire);
            let in_progress = RequestInProgress::start(connection.clone(), exiting);
            answer(shared.clone(), in_progress, peer, app.clone(), request)
        })
    };
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    // HTTP/2 WebSockets.
    builder.http2().enable_connect_protocol();
    let mut serving =
        std::pin::pin!(builder.serve_connection_with_upgrades(TokioIo::new(stream), service));

    let mut phases = shared.phase.subscribe();
    let mut phase = Phase::Serving;
    let first_request = tokio::time::sleep(Duration::ZERO);
    let mut first_request = std::pin::pin!(first_request);
    let mut awaits_first_request = false;
    loop {
        let entered = *phases.borrow_and_update();
        if entered != phase {
            phase = entered;
            let http2 = connection.http2.load(Ordering::Acquire);
            match phase {
                Phase::Serving => {}
                // HTTP/2 has no `Connection: close`; its GOAWAY lets the
                // client finish the requests it has sent.
                Phase::Draining if http2 => serving.as_mut().graceful_shutdown(),
                Phase::Draining => {}
                Phase::Closing if http2 || connection.used.load(Ordering::Acquire) => {
                    serving.as_mut().graceful_shutdown();
                }
                // Accepted, but its first request has not arrived: closing
                // now would fail it.
                Phase::Closing => {
                    awaits_first_request = true;
                    first_request
                        .as_mut()
                        .reset(Instant::now() + ExitBounds::RESTART.first_request);
                }
                Phase::Cut => return,
            }
        }
        tokio::select! {
            result = serving.as_mut() => {
                if let Err(error) = result {
                    debug!(%peer, %error, "A console connection ended with an error");
                }
                return;
            }
            _ = phases.changed() => {}
            () = first_request.as_mut(), if awaits_first_request => {
                awaits_first_request = false;
                serving.as_mut().graceful_shutdown();
            }
        }
    }
}

async fn answer(
    shared: Arc<Shared>,
    mut in_progress: RequestInProgress,
    peer: SocketAddr,
    app: Router,
    request: Request<hyper::body::Incoming>,
) -> Result<Response<CountedBody>, std::convert::Infallible> {
    let http2 = request.version() >= Version::HTTP_2;
    if http2 {
        in_progress.connection.http2.store(true, Ordering::Release);
    }
    let mut request = request.map(Body::new);
    request.extensions_mut().insert(ConnectInfo(peer));
    let mut response = app.oneshot(request).await?;
    if is_event_stream(&response) {
        in_progress.is_stream();
    }
    // `Connection: upgrade` must reach a WebSocket client as it is.
    if !http2
        && response.status() != StatusCode::SWITCHING_PROTOCOLS
        && shared.leaving.load(Ordering::Acquire)
    {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    Ok(response.map(|body| CountedBody {
        body,
        request: Arc::new(in_progress),
    }))
}

fn is_event_stream(response: &Response<Body>) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("text/event-stream"))
        })
}

#[cfg(test)]
mod tests;
