// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use std::convert::Infallible;
use std::sync::atomic::AtomicU64;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PATIENCE: Duration = Duration::from_secs(30);

/// Answers at once, after a while, and never.
fn app() -> Router {
    Router::new()
        .route("/", get(|| async { "hello" }))
        .route(
            "/peer",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.ip().to_string() }),
        )
        .route("/echo", post(|body: String| async move { body }))
        .route(
            "/slow",
            post(|body: String| async move {
                tokio::time::sleep(Duration::from_millis(700)).await;
                body
            }),
        )
        .route("/stuck", get(std::future::pending::<&'static str>))
        // Its head and first bytes are out long before its last ones.
        .route(
            "/trickle",
            get(|| async {
                Body::from_stream(futures::stream::unfold(0u32, |step| async move {
                    let part = match step {
                        0 => "begun",
                        1 => {
                            tokio::time::sleep(Duration::from_millis(700)).await;
                            "ended"
                        }
                        _ => return None,
                    };
                    Some((Ok::<_, Infallible>(part), step + 1))
                }))
            }),
        )
        .route(
            "/events",
            get(|| async {
                Sse::new(futures::stream::unfold(0u32, |count| async move {
                    if count > 0 {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    let event = Event::default().data(count.to_string());
                    Some((Ok::<_, Infallible>(event), count + 1))
                }))
            }),
        )
}

async fn listening() -> (ConsoleServer, SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = ConsoleServer::new();
    let serving = tokio::spawn(server.serve(listener.into(), app()));
    (server, address, serving)
}

fn request(method: &str, path: &str, body: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: console\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// One response with a `Content-Length` body: its head and its body.
async fn read_response(stream: &mut TcpStream) -> std::io::Result<(String, String)> {
    let mut raw = Vec::new();
    loop {
        if let Some(end) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
            let length: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .and_then(|length| length.parse().ok())
                .ok_or_else(|| std::io::Error::other(format!("no content-length: {head}")))?;
            if raw.len() >= end + 4 + length {
                let body = String::from_utf8_lossy(&raw[end + 4..end + 4 + length]).into_owned();
                return Ok((head, body));
            }
        }
        let mut chunk = [0; 4096];
        match stream.read(&mut chunk).await? {
            0 => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!(
                        "closed after {:?}",
                        String::from_utf8_lossy(&raw).into_owned()
                    ),
                ))
            }
            read => raw.extend_from_slice(&chunk[..read]),
        }
    }
}

async fn exchange(
    stream: &mut TcpStream,
    method: &str,
    path: &str,
    body: &str,
) -> std::io::Result<(String, String)> {
    stream
        .write_all(request(method, path, body).as_bytes())
        .await?;
    read_response(stream).await
}

/// Read until `text` has arrived.
async fn read_until(stream: &mut TcpStream, text: &str) {
    let mut seen = String::new();
    while !seen.contains(text) {
        let mut chunk = [0; 1024];
        let read = stream.read(&mut chunk).await.unwrap();
        assert_ne!(read, 0, "closed after {seen:?}");
        seen.push_str(&String::from_utf8_lossy(&chunk[..read]));
    }
}

#[tokio::test]
async fn a_request_in_progress_is_answered_and_new_ones_too_until_the_close() {
    let (server, address, serving) = listening().await;
    let mut slow = TcpStream::connect(address).await.unwrap();
    slow.write_all(request("POST", "/slow", "in progress").as_bytes())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let settling = tokio::spawn({
        let server = server.clone();
        async move { server.settle(&ExitBounds::RESTART).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    // While it drains, the console still answers whoever comes.
    let mut late = TcpStream::connect(address).await.unwrap();
    let (head, body) = exchange(&mut late, "GET", "/", "").await.unwrap();
    assert_eq!(body, "hello");
    assert!(head.contains("connection: close"), "{head}");
    assert!(!settling.is_finished(), "a request is still in progress");

    let (_, body) = read_response(&mut slow).await.unwrap();
    assert_eq!(body, "in progress");

    settling.await.unwrap();
    server.close(&ExitBounds::RESTART).await;
    serving.await.unwrap();
}

#[tokio::test]
async fn an_idle_connection_can_be_used_once_more_while_the_console_drains() {
    let (server, address, _serving) = listening().await;
    let mut pooled = TcpStream::connect(address).await.unwrap();
    let (head, _) = exchange(&mut pooled, "GET", "/", "").await.unwrap();
    assert!(!head.contains("connection: close"), "{head}");

    let started = Instant::now();
    let settling = tokio::spawn({
        let server = server.clone();
        async move { server.settle(&ExitBounds::RESTART).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (head, body) = exchange(&mut pooled, "POST", "/echo", "reused")
        .await
        .expect("a pooled connection must not be closed under a request");
    assert_eq!(body, "reused");
    assert!(head.contains("connection: close"), "{head}");

    settling.await.unwrap();
    assert!(
        started.elapsed() < ExitBounds::RESTART.idle,
        "nothing is left to wait for once the client let go"
    );
}

#[tokio::test]
async fn a_client_that_keeps_an_idle_connection_delays_the_exit_only_so_long() {
    let (server, address, serving) = listening().await;
    let mut pooled = TcpStream::connect(address).await.unwrap();
    exchange(&mut pooled, "GET", "/", "").await.unwrap();
    let bounds = ExitBounds {
        idle: Duration::from_millis(300),
        ..ExitBounds::RESTART
    };

    let started = Instant::now();
    server.settle(&bounds).await;
    let settled = started.elapsed();
    assert!(settled >= bounds.idle, "{settled:?}");
    server.close(&bounds).await;
    serving.await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    let mut rest = Vec::new();
    assert_eq!(pooled.read_to_end(&mut rest).await.unwrap(), 0);
}

/// The response to the last request before the exit does not say
/// `Connection: close` when it began earlier, so the client keeps the
/// connection for as long as it keeps any, counted from the end of it.
#[tokio::test]
async fn a_connection_is_kept_for_the_full_idle_time_after_its_last_response() {
    let (server, address, _serving) = listening().await;
    let mut pooled = TcpStream::connect(address).await.unwrap();
    pooled
        .write_all(request("GET", "/trickle", "").as_bytes())
        .await
        .unwrap();
    read_until(&mut pooled, "begun").await;
    let bounds = ExitBounds {
        idle: Duration::from_millis(900),
        ..ExitBounds::RESTART
    };

    let settling = tokio::spawn({
        let server = server.clone();
        async move { server.settle(&bounds).await }
    });
    // Takes most of `bounds.idle`.
    read_until(&mut pooled, "ended").await;
    let ended = Instant::now();
    settling.await.unwrap();
    assert!(
        ended.elapsed() >= bounds.idle - Duration::from_millis(100),
        "the client had {:?} to let go of the connection",
        ended.elapsed()
    );
}

#[tokio::test]
async fn settling_has_an_end_whatever_the_connections_do() {
    let (server, address, _serving) = listening().await;
    let mut stuck = TcpStream::connect(address).await.unwrap();
    stuck
        .write_all(request("GET", "/stuck", "").as_bytes())
        .await
        .unwrap();
    // Ends after the time for requests is up, and its client keeps it.
    let mut late = TcpStream::connect(address).await.unwrap();
    late.write_all(request("GET", "/trickle", "").as_bytes())
        .await
        .unwrap();
    read_until(&mut late, "begun").await;
    let mut pooled = TcpStream::connect(address).await.unwrap();
    exchange(&mut pooled, "GET", "/", "").await.unwrap();
    let bounds = ExitBounds {
        requests: Duration::from_millis(300),
        idle: Duration::from_millis(600),
        ..ExitBounds::RESTART
    };

    let started = Instant::now();
    server.settle(&bounds).await;
    assert!(
        started.elapsed() < bounds.settling() + Duration::from_millis(300),
        "{:?}",
        started.elapsed()
    );
}

/// Read as two numbers, a stream that starts between them hides the request.
#[test]
fn a_request_in_progress_is_never_taken_for_a_stream() {
    let connection = Arc::new(Connection::default());
    assert_eq!(connection.activity(), Activity::Idle);
    let request = RequestInProgress::start(connection.clone(), false);
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                let mut stream = RequestInProgress::start(connection.clone(), false);
                stream.is_stream();
            }
        });
        let misread = (0..500_000)
            .filter(|_| connection.activity() != Activity::Busy)
            .count();
        done.store(true, Ordering::Relaxed);
        assert_eq!(misread, 0);
    });

    let mut stream = RequestInProgress::start(connection.clone(), false);
    stream.is_stream();
    drop(request);
    assert_eq!(connection.activity(), Activity::Streaming);
    drop(stream);
    assert_eq!(connection.activity(), Activity::Idle);
}

#[tokio::test]
async fn a_connection_accepted_right_before_the_close_is_answered() {
    let (server, address, serving) = listening().await;
    let mut fresh = TcpStream::connect(address).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let closing = tokio::spawn({
        let server = server.clone();
        async move { server.close(&ExitBounds::RESTART).await }
    });
    serving.await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, body) = exchange(&mut fresh, "POST", "/echo", "just in time")
        .await
        .unwrap();
    assert_eq!(body, "just in time");
    closing.await.unwrap();
}

#[tokio::test]
async fn an_event_stream_never_delays_the_exit() {
    let (server, address, serving) = listening().await;
    let mut events = TcpStream::connect(address).await.unwrap();
    events
        .write_all(request("GET", "/events", "").as_bytes())
        .await
        .unwrap();
    read_until(&mut events, "data: 2").await;

    let started = Instant::now();
    server.settle(&ExitBounds::RESTART).await;
    server.close(&ExitBounds::RESTART).await;
    serving.await.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    // Cut, not ended: a client must not take what it has for everything.
    let mut rest = Vec::new();
    let _ = tokio::time::timeout(PATIENCE, events.read_to_end(&mut rest))
        .await
        .expect("the stream is closed");
    assert!(!String::from_utf8_lossy(&rest).ends_with("0\r\n\r\n"));
}

#[tokio::test]
async fn a_request_that_never_ends_is_cut_once_its_time_is_up() {
    let (server, address, serving) = listening().await;
    let mut stuck = TcpStream::connect(address).await.unwrap();
    stuck
        .write_all(request("GET", "/stuck", "").as_bytes())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let bounds = ExitBounds {
        requests: Duration::from_millis(300),
        ..ExitBounds::RESTART
    };

    let started = Instant::now();
    server.settle(&bounds).await;
    assert!(started.elapsed() >= bounds.requests);
    // New connections wait during this step, so what had its time gets none.
    let closing = Instant::now();
    server.close(&bounds).await;
    serving.await.unwrap();
    assert!(
        closing.elapsed() < Duration::from_millis(500),
        "{:?}",
        closing.elapsed()
    );
    // Cut: the client is not left waiting for an answer that never comes.
    let mut chunk = [0; 64];
    let read = tokio::time::timeout(Duration::from_secs(2), stuck.read(&mut chunk))
        .await
        .expect("the connection is closed");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
}

/// It did not begin before the exit, so what it gets is the time of the close,
/// also when it reuses a connection from before.
#[tokio::test]
async fn a_request_that_began_during_the_exit_is_not_cut_with_the_earlier_ones() {
    let (server, address, serving) = listening().await;
    let mut pooled = TcpStream::connect(address).await.unwrap();
    exchange(&mut pooled, "GET", "/", "").await.unwrap();
    let mut stuck = TcpStream::connect(address).await.unwrap();
    stuck
        .write_all(request("GET", "/stuck", "").as_bytes())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let bounds = ExitBounds {
        requests: Duration::from_millis(400),
        idle: Duration::from_millis(300),
        ..ExitBounds::RESTART
    };

    let exiting = tokio::spawn({
        let server = server.clone();
        async move {
            server.settle(&bounds).await;
            server.close(&bounds).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    // Takes 700 ms, longer than requests from before the exit still have.
    let (_, body) = exchange(&mut pooled, "POST", "/slow", "began late")
        .await
        .expect("cut with the requests from before the exit");
    assert_eq!(body, "began late");
    exiting.await.unwrap();
    serving.await.unwrap();
}

/// HTTP/2 takes a whole response at once and queues what the client is not
/// ready for. It is in progress until the client has read it.
#[tokio::test]
async fn a_response_an_http2_client_reads_slowly_is_not_cut() {
    const SIZE: usize = 1 << 20;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = ConsoleServer::new();
    let app = Router::new().route("/file", get(|| async { vec![7u8; SIZE] }));
    let serving = tokio::spawn(server.serve(listener.into(), app));

    let (mut client, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .initial_stream_window_size(1 << 16)
        .handshake(TokioIo::new(TcpStream::connect(address).await.unwrap()))
        .await
        .unwrap();
    tokio::spawn(connection);
    let file = Request::get(format!("http://{address}/file"))
        .body(Body::empty())
        .unwrap();
    let response = client.send_request(file).await.unwrap();

    let bounds = ExitBounds {
        idle: Duration::from_millis(100),
        ..ExitBounds::RESTART
    };
    let exiting = tokio::spawn({
        let server = server.clone();
        async move {
            server.settle(&bounds).await;
            server.close(&bounds).await;
        }
    });
    // Longer than an idle connection gets.
    tokio::time::sleep(bounds.idle + bounds.first_request + Duration::from_millis(500)).await;
    let body = axum::body::to_bytes(Body::new(response.into_body()), SIZE)
        .await
        .expect("cut while the client was still reading");
    assert_eq!(body.len(), SIZE);
    exiting.await.unwrap();
    serving.await.unwrap();
}

/// HTTP/2 carries several requests on one connection: an overdue one does not
/// take a late one with it, and counts for nothing once that has ended.
#[test]
fn a_connection_tells_requests_from_before_the_exit_from_later_ones() {
    let connection = Arc::new(Connection::default());
    let early = RequestInProgress::start(connection.clone(), false);
    assert!(connection.has_early_request() && !connection.has_late_request());
    let late = RequestInProgress::start(connection.clone(), true);
    let mut stream = RequestInProgress::start(connection.clone(), true);
    stream.is_stream();
    assert!(connection.has_early_request() && connection.has_late_request());
    drop(early);
    assert!(!connection.has_early_request() && connection.has_late_request());
    assert_eq!(connection.activity(), Activity::Busy);
    drop(late);
    assert!(!connection.has_early_request() && !connection.has_late_request());
    assert_eq!(connection.activity(), Activity::Streaming);
    drop(stream);
    assert_eq!(connection.activity(), Activity::Idle);
}

#[test]
fn a_link_local_address_is_reached_only_through_its_interface() {
    let on = |scope| {
        SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            8081,
            0,
            scope,
        ))
    };
    assert!(reaches(&[on(2)], on(2)));
    assert!(!reaches(&[on(2)], on(3)));
    assert!(reaches(&[on(0)], on(3)), "asked for without an interface");
    let any: SocketAddr = "[::]:8081".parse().unwrap();
    assert!(reaches(&[any], on(3)));
    let mapped: SocketAddr = "[::ffff:127.0.0.1]:8081".parse().unwrap();
    assert!(reaches(&["127.0.0.1:8081".parse().unwrap()], mapped));
}

#[tokio::test]
async fn a_wider_socket_serves_only_the_configured_address() {
    let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let elsewhere = ConsoleListener::overlapping(listener, &[([192, 0, 2, 1], port).into()]);
    let server = ConsoleServer::new();
    tokio::spawn(server.serve(elsewhere, app()));

    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    assert!(
        exchange(&mut stream, "GET", "/", "").await.is_err(),
        "the console is not configured for this address"
    );
}

#[tokio::test]
async fn a_dual_stack_socket_reports_ipv4_clients_as_ipv4() {
    let Ok(listener) = TcpListener::bind("[::]:0").await else {
        eprintln!("skipped: this machine has no IPv6");
        return;
    };
    let port = listener.local_addr().unwrap().port();
    let asked = SocketAddr::from(([127, 0, 0, 1], port));
    let server = ConsoleServer::new();
    tokio::spawn(server.serve(ConsoleListener::overlapping(listener, &[asked]), app()));

    let Ok(mut stream) = TcpStream::connect(asked).await else {
        eprintln!("skipped: IPv6 sockets take no IPv4 connections on this machine");
        return;
    };
    let (_, body) = exchange(&mut stream, "GET", "/peer", "").await.unwrap();
    assert_eq!(body, "127.0.0.1");
}

// ---------------------------------------------------------------------------
// Restarting the process behind an inherited socket
// ---------------------------------------------------------------------------

/// Tells the re-executed test binary to be a console: the address it is
/// configured for, and which process of the test it is.
const CHILD_ADDRESS: &str = "TEMPS_TEST_CONSOLE_ADDRESS";
const CHILD_GENERATION: &str = "TEMPS_TEST_CONSOLE_GENERATION";

/// Not a test of its own: the console process [`Console::start`] starts. It
/// adopts its socket, binds, serves and leaves through the same code as
/// `temps serve`.
#[test]
fn console_process() {
    let (Ok(address), Ok(generation)) = (
        std::env::var(CHILD_ADDRESS),
        std::env::var(CHILD_GENERATION),
    ) else {
        return;
    };
    crate::inherited_sockets::adopt();
    assert!(
        std::env::var_os("LISTEN_FDS").is_none(),
        "no child process may see the variables"
    );
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let exit = crate::commands::serve::exit_signal::ExitSignal::new();
    let app = {
        let exit = exit.clone();
        app()
            .route("/generation", get(move || async move { generation }))
            .route(
                "/update",
                post(move || async move {
                    tokio::spawn(async move { exit.exit_for_update(75).await });
                    "accepted"
                }),
            )
    };
    runtime.block_on(async {
        let server = ConsoleServer::new();
        let listener = super::super::bind_console_listener(&address).await.unwrap();
        let serving = server.serve(listener, app);
        tokio::join!(serving, async {
            exit.requested().await;
            server.settle(&ExitBounds::RESTART).await;
            server.close(&ExitBounds::RESTART).await;
        });
    });
    exit.leave(runtime, Ok(())).unwrap();
    // Not back through the test harness, whose exit status means something
    // else.
    std::process::exit(0);
}

struct Console(std::process::Child);

impl Console {
    /// Start a console process with `socket` as systemd passes one: as
    /// descriptor 3, announced by `LISTEN_FDS` and by a `LISTEN_PID` that is
    /// only known after the fork, which is why a shell sets it.
    fn start(socket: &std::net::TcpListener, generation: u32) -> Self {
        let socket: std::os::fd::OwnedFd = socket.try_clone().unwrap().into();
        let child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(r#"LISTEN_PID=$$ LISTEN_FDS=1 exec "$0" "$@" 3<&0 </dev/null"#)
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::serve::console::server::tests::console_process",
                "--nocapture",
            ])
            .env(CHILD_ADDRESS, socket_address(&socket).to_string())
            .env(CHILD_GENERATION, generation.to_string())
            .stdin(socket)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        Self(child)
    }

    fn terminate(&self) {
        // SAFETY: signals a child this test started and has not reaped.
        let sent = unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        assert_eq!(sent, 0);
    }

    /// Its exit status, and how long it took to leave.
    async fn exited(&mut self) -> (std::process::ExitStatus, Duration) {
        let started = Instant::now();
        while started.elapsed() < PATIENCE {
            if let Some(status) = self.0.try_wait().unwrap() {
                return (status, started.elapsed());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the console process did not exit");
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn socket_address(socket: &std::os::fd::OwnedFd) -> SocketAddr {
    std::net::TcpListener::from(socket.try_clone().unwrap())
        .local_addr()
        .unwrap()
}

/// Ask until the console process `generation` answers.
async fn answered_by(address: SocketAddr, generation: u32) {
    let answered = async {
        loop {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let (_, body) = exchange(&mut stream, "GET", "/generation", "")
                .await
                .unwrap();
            if body == generation.to_string() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    // The socket stays open when a console process dies, so nothing but this
    // would end the wait for one that never serves.
    if tokio::time::timeout(PATIENCE, answered).await.is_err() {
        panic!("console {generation} never answered");
    }
}

#[derive(Default)]
struct Observed {
    answered: AtomicU64,
    longest_ms: AtomicU64,
    failures: Mutex<Vec<String>>,
}

impl Observed {
    fn record(&self, client: &str, started: Instant, expected: &str, got: std::io::Result<String>) {
        match got {
            Ok(body) if body == expected => {
                self.answered.fetch_add(1, Ordering::Relaxed);
                self.longest_ms
                    .fetch_max(started.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
            other => self
                .failures
                .lock()
                .unwrap()
                .push(format!("{client}: {other:?}")),
        }
    }
}

/// One new connection every few milliseconds, whether or not the earlier ones
/// have been answered; every other request has a body.
async fn new_connections(address: SocketAddr, observed: Arc<Observed>, stop: Arc<AtomicBool>) {
    let mut requests = tokio::task::JoinSet::new();
    let mut number = 0u64;
    while !stop.load(Ordering::Relaxed) {
        number += 1;
        let observed = observed.clone();
        requests.spawn(async move {
            let started = Instant::now();
            let sent = format!("request {number}");
            let (method, path, body, expected) = if number.is_multiple_of(2) {
                ("POST", "/echo", sent.as_str(), sent.as_str())
            } else {
                ("GET", "/", "", "hello")
            };
            let got = async {
                let mut stream = TcpStream::connect(address).await?;
                exchange(&mut stream, method, path, body).await
            }
            .await
            .map(|(_, body)| body);
            observed.record("new connection", started, expected, got);
        });
        tokio::time::sleep(Duration::from_millis(4)).await;
    }
    while requests.join_next().await.is_some() {}
}

/// POSTs over one connection for as long as the console lets it, as the
/// proxy's pool does.
async fn pooled_connection(address: SocketAddr, observed: Arc<Observed>, stop: Arc<AtomicBool>) {
    let mut pooled: Option<TcpStream> = None;
    let mut number = 0u64;
    while !stop.load(Ordering::Relaxed) {
        number += 1;
        let started = Instant::now();
        let sent = format!("pooled {number}");
        let got = async {
            let mut stream = match pooled.take() {
                Some(stream) => stream,
                None => TcpStream::connect(address).await?,
            };
            let (head, body) = exchange(&mut stream, "POST", "/echo", &sent).await?;
            if !head.contains("connection: close") {
                pooled = Some(stream);
            }
            Ok(body)
        }
        .await;
        observed.record("pooled connection", started, &sent, got);
        tokio::time::sleep(Duration::from_millis(3)).await;
    }
}

/// The whole point: one console process leaves, on SIGTERM and then for an
/// update, and the next one starts, while clients keep coming. The parent
/// plays systemd and holds the socket.
#[tokio::test(flavor = "multi_thread")]
async fn no_request_fails_while_the_console_process_is_replaced() {
    if !std::path::Path::new("/bin/sh").exists() {
        eprintln!("skipped: passing the socket like systemd does needs /bin/sh");
        return;
    }
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    // As much of a queue as the system allows, like a `.socket` unit.
    // SAFETY: `socket` is an open listening socket; this only resizes its queue.
    unsafe { libc::listen(std::os::fd::AsRawFd::as_raw_fd(&socket), 4096) };
    let address = socket.local_addr().unwrap();

    let mut first = Console::start(&socket, 1);
    answered_by(address, 1).await;

    let observed = Arc::new(Observed::default());
    let stop = Arc::new(AtomicBool::new(false));
    let clients = [
        tokio::spawn(new_connections(address, observed.clone(), stop.clone())),
        tokio::spawn(pooled_connection(address, observed.clone(), stop.clone())),
    ];

    // SIGTERM, with a request in progress and a stream that never ends.
    let mut events = TcpStream::connect(address).await.unwrap();
    events
        .write_all(request("GET", "/events", "").as_bytes())
        .await
        .unwrap();
    read_until(&mut events, "data: 2").await;
    let in_progress = tokio::spawn(async move {
        let mut stream = TcpStream::connect(address).await?;
        exchange(&mut stream, "POST", "/slow", "across SIGTERM").await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    first.terminate();
    let (status, took) = first.exited().await;
    assert_eq!(status.code(), Some(0), "SIGTERM is a clean exit: {status}");
    assert!(
        took < Duration::from_secs(10),
        "the stream held it: {took:?}"
    );
    assert_eq!(in_progress.await.unwrap().unwrap().1, "across SIGTERM");
    // Nobody is there to accept. Clients wait.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut second = Console::start(&socket, 2);
    answered_by(address, 2).await;

    // The self-updater's exit, again with a request in progress.
    let in_progress = tokio::spawn(async move {
        let mut stream = TcpStream::connect(address).await?;
        exchange(&mut stream, "POST", "/slow", "across an update").await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut update = TcpStream::connect(address).await.unwrap();
    exchange(&mut update, "POST", "/update", "").await.unwrap();
    drop(update);
    let (status, _) = second.exited().await;
    assert_eq!(
        status.code(),
        Some(75),
        "the supervisor restarts on this status"
    );
    assert_eq!(in_progress.await.unwrap().unwrap().1, "across an update");
    let _third = Console::start(&socket, 3);
    answered_by(address, 3).await;

    tokio::time::sleep(Duration::from_millis(200)).await;
    stop.store(true, Ordering::Relaxed);
    for client in clients {
        client.await.unwrap();
    }
    let failures = observed.failures.lock().unwrap();
    let answered = observed.answered.load(Ordering::Relaxed);
    eprintln!(
        "{answered} requests answered, {} failed, longest wait {} ms",
        failures.len(),
        observed.longest_ms.load(Ordering::Relaxed)
    );
    assert!(failures.is_empty(), "{:#?}", *failures);
    assert!(answered > 100, "only {answered} requests were made");
}
