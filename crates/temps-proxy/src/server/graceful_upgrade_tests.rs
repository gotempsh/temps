// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A real handoff of a listening socket between two processes.
//!
//! This is the mechanism ADR-130 rests on: a self-update starts the new binary
//! and passes it the sockets ports 80/443 are accepted on, so applications
//! stay reachable while the versions change. The claim worth testing is not
//! that the transfer succeeds — it is that **no connection is refused while it
//! happens**, which only two real processes sharing one listening socket can
//! show.
//!
//! The predecessor is this test. The successor is this same test binary,
//! re-executed with [`HANDOFF_DIR_VAR`] set, running
//! [`receive_handed_over_socket`] — so no extra binary or fixture is needed,
//! and the child does nothing at all in an ordinary test run.
//!
//! The transfer itself goes through [`Fds`], Pingora's own `SCM_RIGHTS`
//! implementation, rather than a copy of it: a Pingora release that changes
//! the wire format has to fail here.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pingora_core::server::Fds;

/// Set in the re-executed child only. Its value is the directory holding the
/// upgrade socket and the markers the two halves coordinate with.
const HANDOFF_DIR_VAR: &str = "TEMPS_TEST_SOCKET_HANDOFF_DIR";
/// The address, as a bind key, the socket being handed over was bound to.
const HANDOFF_ADDR_VAR: &str = "TEMPS_TEST_SOCKET_HANDOFF_ADDR";

/// How long the successor keeps serving before giving up on the stop marker,
/// so a failed run cannot leave a process holding a port.
const SUCCESSOR_MAX_LIFETIME: Duration = Duration::from_secs(60);

/// How long the predecessor waits for the successor to boot, receive the
/// socket and start accepting.
const HANDOFF_DEADLINE: Duration = Duration::from_secs(45);

/// Gap between two probe connections. Short enough that the window in which
/// neither process is accepting — if there were one — is sampled many times.
const PROBE_INTERVAL: Duration = Duration::from_millis(5);

#[allow(
    clippy::disallowed_methods,
    reason = "test fixture: the child half of the handoff is this same test binary, told which \
              role to play through its environment"
)]
fn handoff_role() -> Option<(PathBuf, String)> {
    let dir = std::env::var_os(HANDOFF_DIR_VAR)?;
    let address = std::env::var(HANDOFF_ADDR_VAR).ok()?;
    Some((PathBuf::from(dir), address))
}

/// `Fds` wants a path that is both `NixPath` and `Display`, which `PathBuf`
/// is not, so the socket path is carried as a string. The directory is one
/// this test made under the temp dir, so it is valid UTF-8 by construction.
fn upgrade_socket(dir: &Path) -> String {
    dir.join("upgrade.sock")
        .to_str()
        .expect("the test's own temp path is UTF-8")
        .to_string()
}

/// Written by the successor once it is accepting on the inherited socket.
fn accepting_marker(dir: &Path) -> PathBuf {
    dir.join("successor-accepting")
}

/// Written by the predecessor when the successor may stop.
fn stop_marker(dir: &Path) -> PathBuf {
    dir.join("stop")
}

/// Serve one line per connection, until `stop` is set or `until` passes.
///
/// Non-blocking because both processes accept on the same socket for part of
/// the handoff, and neither may park in `accept` while the other needs to
/// stop: `O_NONBLOCK` is a file-status flag, shared by every descriptor the
/// transfer duplicates, so this is also what the successor sees.
fn serve_until(listener: &TcpListener, answer: &str, stop: &AtomicBool, until: Instant) {
    listener
        .set_nonblocking(true)
        .expect("the listening socket accepts non-blocking mode");
    while !stop.load(Ordering::SeqCst) && Instant::now() < until {
        match listener.accept() {
            Ok((stream, _)) => {
                let mut stream = stream;
                let _ = stream.set_nodelay(true);
                let _ = writeln!(stream, "{answer}");
                let _ = stream.flush();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(_) => break,
        }
    }
}

/// One probe: connect, read the line whoever accepted wrote.
fn probe(address: &str) -> std::io::Result<String> {
    let stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// The successor's half: receive the listening socket and serve on it.
///
/// A no-op in an ordinary test run — without [`HANDOFF_DIR_VAR`] there is
/// nothing to receive, and this is simply not the child.
#[test]
fn receive_handed_over_socket() {
    let Some((dir, address)) = handoff_role() else {
        return;
    };
    let deadline = Instant::now() + SUCCESSOR_MAX_LIFETIME;

    let mut fds = Fds::new();
    fds.get_from_sock(upgrade_socket(&dir).as_str())
        .expect("receive the listening sockets from the predecessor");
    let raw = *fds
        .get(&address)
        .unwrap_or_else(|| panic!("the transfer carried a socket bound to {address}"));

    // SAFETY: `raw` was just received over SCM_RIGHTS, is a listening socket,
    // and nothing else in this process owns it.
    let listener = unsafe { TcpListener::from_raw_fd(raw) };

    let stop = AtomicBool::new(false);
    std::fs::write(accepting_marker(&dir), b"").expect("announce that the successor is accepting");
    let stop_at = stop_marker(&dir);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop_at.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            stop.store(true, Ordering::SeqCst);
        });
        serve_until(&listener, "successor", &stop, deadline);
    });
}

/// The predecessor's half: hand the socket over and show that nothing was
/// refused while it happened.
#[test]
fn a_listening_socket_moves_between_processes_without_refusing_a_connection() {
    if handoff_role().is_some() {
        // This process IS the successor; its half is the test above.
        return;
    }
    let dir = std::env::temp_dir().join(format!("temps-fd-handoff-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create the handoff directory");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the public listener");
    let address = listener
        .local_addr()
        .expect("the listener has an address")
        .to_string();

    // Probing starts before anything is handed over and runs until after the
    // predecessor has stopped, so the whole window is covered.
    let refused = Arc::new(AtomicUsize::new(0));
    let answered_by_successor = Arc::new(AtomicBool::new(false));
    let probing = Arc::new(AtomicBool::new(true));
    let prober = std::thread::spawn({
        let address = address.clone();
        let refused = refused.clone();
        let answered_by_successor = answered_by_successor.clone();
        let probing = probing.clone();
        move || {
            let mut attempts = 0usize;
            while probing.load(Ordering::SeqCst) {
                attempts += 1;
                match probe(&address) {
                    Ok(answer) if answer == "successor" => {
                        answered_by_successor.store(true, Ordering::SeqCst)
                    }
                    Ok(_) => {}
                    // A refused connection is the outage this whole design
                    // exists to avoid; anything else (a half-served response
                    // while both are accepting) is not.
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                        refused.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(_) => {}
                }
                std::thread::sleep(PROBE_INTERVAL);
            }
            attempts
        }
    });

    let predecessor_stop = Arc::new(AtomicBool::new(false));
    let predecessor_done = Arc::new(AtomicBool::new(false));
    let raw = listener.as_raw_fd();
    let serving = std::thread::spawn({
        let predecessor_stop = predecessor_stop.clone();
        let predecessor_done = predecessor_done.clone();
        move || {
            serve_until(
                &listener,
                "predecessor",
                &predecessor_stop,
                Instant::now() + SUCCESSOR_MAX_LIFETIME,
            );
            // Dropping the listener here closes the predecessor's descriptor.
            // The port stays open only because the successor holds its own.
            drop(listener);
            predecessor_done.store(true, Ordering::SeqCst);
        }
    });

    // Give the probe loop a few passes against the predecessor alone, so a
    // refusal counted later cannot be the test's own setup.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        refused.load(Ordering::SeqCst),
        0,
        "the predecessor was not serving before the handoff even began"
    );

    let mut successor =
        std::process::Command::new(std::env::current_exe().expect("the test binary's own path"))
            .args([
                "--exact",
                "server::graceful_upgrade_tests::receive_handed_over_socket",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(HANDOFF_DIR_VAR, &dir)
            .env(HANDOFF_ADDR_VAR, &address)
            .spawn()
            .expect("start the successor process");

    // The successor binds the upgrade socket as it starts waiting, which is
    // how the predecessor knows there is someone to send to — the same signal
    // the real handoff waits for.
    let socket = upgrade_socket(&dir);
    let socket_path = Path::new(&socket);
    let until = Instant::now() + HANDOFF_DEADLINE;
    while !socket_path.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        socket_path.exists(),
        "the successor did not reach the upgrade socket within {HANDOFF_DEADLINE:?}"
    );

    let mut fds = Fds::new();
    fds.add(address.clone(), raw);
    fds.send_to_sock(socket.as_str())
        .expect("send the listening socket to the successor");

    let accepting = accepting_marker(&dir);
    while !accepting.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        accepting.exists(),
        "the successor did not start accepting within {HANDOFF_DEADLINE:?}"
    );

    // Now the predecessor stops, exactly as it does once Pingora has sent its
    // sockets and drained. From here only the successor is accepting.
    predecessor_stop.store(true, Ordering::SeqCst);
    serving.join().expect("the predecessor stops accepting");
    assert!(predecessor_done.load(Ordering::SeqCst));

    // Keep probing against the successor alone for long enough that a closed
    // port would be sampled many times over.
    std::thread::sleep(Duration::from_millis(300));
    probing.store(false, Ordering::SeqCst);
    let attempts = prober.join().expect("the probe loop finishes");

    std::fs::write(stop_marker(&dir), b"").expect("tell the successor to stop");
    let status = successor.wait().expect("wait for the successor");

    assert_eq!(
        refused.load(Ordering::SeqCst),
        0,
        "{} of {attempts} connections were refused while the listening socket moved between \
         processes; the whole point of the handoff is that none is",
        refused.load(Ordering::SeqCst)
    );
    assert!(
        answered_by_successor.load(Ordering::SeqCst),
        "no connection was answered by the successor, so the socket never actually moved"
    );
    assert!(
        attempts > 50,
        "only {attempts} probes ran, too few to show anything"
    );
    assert!(status.success(), "the successor exited with {status}");

    let _ = std::fs::remove_dir_all(&dir);
}
