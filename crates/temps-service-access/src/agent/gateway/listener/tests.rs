// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use sea_orm::{DatabaseBackend, MockDatabase};
use temps_core::{EncryptionService, NoopAuditLogger};
use temps_service_access_runtime::AuditSlot;
use tokio::net::TcpStream;

const TOKEN: &str = "tvs_live-session-token";

/// A loopback address, so tests never listen on the host's interfaces.
fn local(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn gateway() -> Arc<AgentGateway> {
    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    Arc::new(
        AgentGateway::new(
            db,
            Arc::new(EncryptionService::new(&"ab".repeat(32)).unwrap()),
            Arc::new(NoopAuditLogger),
            Arc::new(AuditSlot::default()),
        )
        .unwrap(),
    )
}

#[test]
fn a_connect_with_a_session_token_is_forwarded_without_it() {
    let head = format!(
        "CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\n\
         proxy-authorization: Bearer {TOKEN}\r\nUser-Agent: agent\r\n\r\n\x16\x03\x01"
    );
    let (token, forwarded) = authorize(head.as_bytes()).expect("a valid agent request");
    assert_eq!(token, TOKEN);
    assert_eq!(
        forwarded,
        b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\n\
          User-Agent: agent\r\n\r\n\x16\x03\x01"
            .to_vec(),
        "the token never reaches the data plane, and bytes after the head are kept"
    );
}

#[test]
fn requests_without_exactly_one_agent_session_token_are_refused() {
    let connect = |headers: &str| {
        format!(
            "CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\n{headers}\r\n"
        )
    };
    for (case, head) in [
        ("no token", connect("")),
        (
            "basic credentials",
            connect("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"),
        ),
        // An API key or a sandbox placeholder is not a session token.
        (
            "an API key",
            connect("Proxy-Authorization: Bearer tk_0123456789abcdef\r\n"),
        ),
        (
            "an agent key",
            connect("Proxy-Authorization: Bearer tkv_0123456789abcdef\r\n"),
        ),
        (
            "a placeholder",
            connect("Proxy-Authorization: Bearer temps-vault-placeholder\r\n"),
        ),
        (
            "two tokens",
            connect(&format!(
                "Proxy-Authorization: Bearer {TOKEN}\r\nProxy-Authorization: Bearer tvs_other\r\n"
            )),
        ),
        (
            "a plain HTTP request",
            format!(
                "GET http://api.example.com/ HTTP/1.1\r\nHost: api.example.com\r\n\
                 Proxy-Authorization: Bearer {TOKEN}\r\n\r\n"
            ),
        ),
        (
            "an unfinished head",
            format!("CONNECT a:443 HTTP/1.1\r\nProxy-Authorization: Bearer {TOKEN}\r\n"),
        ),
        ("not HTTP", "\x16\x03\x01\x02\x00\r\n\r\n".to_owned()),
    ] {
        assert!(
            authorize(head.as_bytes()).is_none(),
            "{case} must be refused"
        );
    }
}

#[tokio::test]
async fn a_prefixed_stream_yields_what_was_read_then_the_rest() {
    let (mut client, server) = tokio::io::duplex(64);
    client.write_all(b" world").await.unwrap();
    drop(client);
    let mut stream = Prefixed::new(b"hello".to_vec(), server);
    let mut read = String::new();
    stream.read_to_string(&mut read).await.unwrap();
    assert_eq!(read, "hello world");
}

#[tokio::test]
async fn a_head_longer_than_the_bound_is_refused() {
    let (mut client, mut server) = tokio::io::duplex(64 * 1024);
    let long = format!(
        "CONNECT a:443 HTTP/1.1\r\nX-Pad: {}\r\n\r\n",
        "a".repeat(MAX_HEAD_BYTES)
    );
    tokio::spawn(async move {
        let _ = client.write_all(long.as_bytes()).await;
    });
    let error = read_head(&mut server).await.unwrap_err();
    assert!(error.contains("16 KiB"), "{error}");
}

fn pinned_client(certificate_pem: &str) -> tokio_rustls::TlsConnector {
    let body: String = certificate_pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(
            STANDARD.decode(body).unwrap(),
        ))
        .unwrap();
    let config =
        rustls::ClientConfig::builder_with_provider(temps_core::tls_provider::crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(config))
}

async fn send(port: u16, certificate_pem: &str, head: &str) -> String {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from(LISTENER_SERVER_NAME).unwrap();
    let mut tls = pinned_client(certificate_pem)
        .connect(name, tcp)
        .await
        .expect("the pinned listener certificate verifies");
    tls.write_all(head.as_bytes()).await.unwrap();
    let mut response = String::new();
    let _ = tls.read_to_string(&mut response).await;
    response
}

/// Over the listener itself: TLS with the pinned certificate, and a 407
/// (then close) for a connection whose token is missing or not live.
#[tokio::test]
async fn the_listener_refuses_connections_without_a_live_session_token() {
    let gateway = gateway();
    let state = gateway.supervisor().apply(&gateway, true, local(0)).await;
    let ListenerState::Listening { port } = state else {
        panic!("listener did not start: {state:?}");
    };
    assert_eq!(
        gateway.supervisor().state(),
        ListenerState::Listening { port }
    );
    let pem = gateway.listener_certificate_pem().to_owned();

    let none = send(port, &pem, "CONNECT api.example.com:443 HTTP/1.1\r\n\r\n").await;
    let unknown = send(
        port,
        &pem,
        &format!(
            "CONNECT api.example.com:443 HTTP/1.1\r\nProxy-Authorization: Bearer {TOKEN}\r\n\r\n"
        ),
    )
    .await;
    for response in [&none, &unknown] {
        assert!(
            response.starts_with("HTTP/1.1 407 Proxy Authentication Required\r\n"),
            "{response}"
        );
        let body = response.split("\r\n\r\n").nth(1).unwrap();
        assert_eq!(body.len(), 57, "Content-Length matches the body");
    }
    assert_eq!(gateway.supervisor().refused(), 2);

    // Turning the proxy off closes the port.
    assert_eq!(
        gateway
            .supervisor()
            .apply(&gateway, false, local(port))
            .await,
        ListenerState::Stopped
    );
    assert_eq!(gateway.supervisor().listening_port(), None);
}

#[tokio::test]
async fn a_port_in_use_is_reported_and_bound_once_free() {
    let taken = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let gateway = gateway();
    let state = gateway
        .supervisor()
        .apply(&gateway, true, local(port))
        .await;
    let ListenerState::Failed {
        port: failed,
        reason,
    } = state
    else {
        panic!("expected a failure: {state:?}");
    };
    assert_eq!(failed, port);
    assert!(reason.contains(&format!("port {port}")), "{reason}");

    // Still taken: retrying changes nothing.
    gateway.supervisor().retry(&gateway).await;
    assert!(matches!(
        gateway.supervisor().state(),
        ListenerState::Failed { .. }
    ));
    // The previous owner (a process handing over during a self-update) lets
    // go: the next reconciliation's retry binds it.
    drop(taken);
    gateway.supervisor().retry(&gateway).await;
    assert_eq!(
        gateway.supervisor().state(),
        ListenerState::Listening { port }
    );
    assert_eq!(gateway.supervisor().listening_port(), Some(port));

    // Turned off, nothing is retried.
    gateway
        .supervisor()
        .apply(&gateway, false, local(port))
        .await;
    gateway.supervisor().retry(&gateway).await;
    assert_eq!(gateway.supervisor().listening_port(), None);
    assert!(!gateway.supervisor().accepting());
}

/// Silent connections from one source take at most its share of the
/// unauthenticated slots, and none of the tunnels'.
#[tokio::test]
async fn silent_connections_from_one_source_cannot_fill_the_listener() {
    let gateway = gateway();
    let ListenerState::Listening { port } =
        gateway.supervisor().apply(&gateway, true, local(0)).await
    else {
        panic!("listener did not start");
    };
    let mut silent = Vec::new();
    for _ in 0..MAX_PENDING_PER_PEER {
        silent.push(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    // One more from the same source is closed at once.
    let mut extra = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(2), extra.read(&mut byte))
        .await
        .expect("closed without waiting for the head deadline");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    assert_eq!(gateway.supervisor().shed(), 1);

    // Once one leaves, a client is served again (a 407 here: no session).
    drop(silent.pop());
    tokio::time::sleep(Duration::from_millis(200)).await;
    let pem = gateway.listener_certificate_pem().to_owned();
    let response = send(port, &pem, "CONNECT api.example.com:443 HTTP/1.1\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 407"), "{response}");
}

/// A source refused because every pending place is taken leaves nothing
/// behind: the map never holds more addresses than there are places.
#[test]
fn a_source_refused_for_lack_of_places_is_not_remembered() {
    let peers = Arc::new(PendingPeers::default());
    let pending = Arc::new(Semaphore::new(2));
    let first: IpAddr = "192.0.2.1".parse().unwrap();
    let held: Vec<_> = (0..2)
        .map(|_| peers.admit(first, &pending).unwrap())
        .collect();
    for last in 2..=200u8 {
        let other = IpAddr::from([198, 51, 100, last]);
        assert!(peers.admit(other, &pending).is_none());
    }
    assert_eq!(peers.0.lock().unwrap().len(), 1);
    drop(held);
    assert!(peers.0.lock().unwrap().is_empty());
}

/// A free loopback port: bound once and released.
/// `N` distinct loopback ports nothing listens on: all held at once while
/// chosen, so two cannot be the same port.
fn free_ports<const N: usize>() -> [u16; N] {
    let held: Vec<std::net::TcpListener> = (0..N)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    std::array::from_fn(|index| held[index].local_addr().unwrap().port())
}

/// Whether nothing listens on loopback `port` any more, waiting up to two
/// seconds for an aborted listener task to drop its socket.
async fn released(port: u16) -> bool {
    for _ in 0..40 {
        if std::net::TcpListener::bind(local(port)).is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// A retry of a failed bind that is still binding when the proxy is turned
/// off must not reopen the port once its bind returns.
#[tokio::test]
async fn a_bind_retry_overlapping_a_disable_does_not_reopen_the_port() {
    let taken = TcpListener::bind(local(0)).await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let gateway = gateway();
    let supervisor = gateway.supervisor();
    assert!(matches!(
        supervisor.apply(&gateway, true, local(port)).await,
        ListenerState::Failed { .. }
    ));
    drop(taken);

    // The reconciler's retry binds the now free port and is held there.
    let gate = Arc::new(Semaphore::new(0));
    supervisor.gate_binds(Some(Arc::clone(&gate)));
    let retry = tokio::spawn({
        let gateway = Arc::clone(&gateway);
        async move { gateway.supervisor().retry(&gateway).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Meanwhile an administrator turns the proxy off.
    assert_eq!(
        supervisor.apply(&gateway, false, local(port)).await,
        ListenerState::Stopped
    );
    gate.add_permits(1);
    retry.await.unwrap();

    assert_eq!(supervisor.listening_port(), None);
    assert_eq!(supervisor.state(), ListenerState::Stopped);
    assert!(!supervisor.accepting());
    assert!(released(port).await, "the retried bind closed its port");
}

/// Two binds in flight at once (a move applied while an earlier apply is
/// still binding): the newer settings win, and the listener of the older
/// one is not left running untracked on its port.
#[tokio::test]
async fn an_overlapping_bind_does_not_leave_the_displaced_listener_running() {
    let gateway = gateway();
    let supervisor = gateway.supervisor();
    let gate = Arc::new(Semaphore::new(0));
    supervisor.gate_binds(Some(Arc::clone(&gate)));
    let [older, newer] = free_ports::<2>();
    let apply = |port: u16| {
        let gateway = Arc::clone(&gateway);
        tokio::spawn(async move {
            gateway
                .supervisor()
                .apply(&gateway, true, local(port))
                .await
        })
    };
    let first = apply(older);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let second = apply(newer);
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The older bind returns first, then the newer one.
    gate.add_permits(1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    gate.add_permits(1);
    first.await.unwrap();
    assert_eq!(
        second.await.unwrap(),
        ListenerState::Listening { port: newer }
    );

    assert_eq!(supervisor.listening_port(), Some(newer));
    assert_eq!(supervisor.state(), ListenerState::Listening { port: newer });
    assert!(released(older).await, "the older listener closed its port");
    // The tracked one is the one stopped by turning the proxy off.
    supervisor.gate_binds(None);
    supervisor.apply(&gateway, false, local(newer)).await;
    assert!(released(newer).await);
}

/// The listener binds the configured address, not every interface.
#[tokio::test]
async fn the_listener_binds_the_configured_address() {
    let gateway = gateway();
    let supervisor = gateway.supervisor();
    let state = supervisor.apply(&gateway, true, local(0)).await;
    let ListenerState::Listening { port } = state else {
        panic!("listener did not start: {state:?}");
    };
    assert_eq!(supervisor.listening_address(), Some(local(port)));
    // Moving it to another address of the same port rebinds.
    let any = SocketAddr::from(([0, 0, 0, 0], port));
    supervisor.apply(&gateway, false, any).await;
    assert_eq!(supervisor.listening_address(), None);
}
