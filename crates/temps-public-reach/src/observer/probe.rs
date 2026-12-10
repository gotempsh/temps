// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One port, one connection, one answer.
//!
//! The observer connects to a literal socket address: no name is resolved,
//! so no DNS answer can move the connection elsewhere. Once connected it
//! checks that the socket's peer is the address it dialled, sends one
//! `GET /.well-known/temps-reach/<token>` with `Connection: close`, reads at
//! most [`ProbeLimits::max_answer_bytes`], and compares the body with the
//! nonce in constant time. A redirect is an answer like any other: it is
//! never followed, and it does not carry the nonce.
//!
//! On port 443 the connection is TLS. The certificate is not verified here:
//! the observer measures whether the server is reachable, not whether its
//! certificate is trusted (the instance verifies that itself, and a
//! certificate alone never proves reachability). The pinned peer is what
//! ties the answer to the caller.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use super::origin::canonical;
use crate::protocol::PortOutcome;
use temps_core::public_reach::REACH_CHALLENGE_PREFIX;

/// How the observer talks to a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Plain,
    Tls,
}

impl Transport {
    /// Port 443 is TLS; port 80 is plain HTTP.
    pub fn for_port(port: u16) -> Self {
        if port == 443 {
            Self::Tls
        } else {
            Self::Plain
        }
    }
}

/// Bounds of one probe.
#[derive(Debug, Clone, Copy)]
pub struct ProbeLimits {
    /// Time to open the TCP connection.
    pub connect_timeout: Duration,
    /// Time for the whole probe: connection, handshake, request and answer.
    pub total_timeout: Duration,
    /// Bytes of answer read (status line, headers and body). A longer
    /// answer is a wrong answer.
    pub max_answer_bytes: usize,
}

impl Default for ProbeLimits {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(3),
            total_timeout: Duration::from_secs(8),
            max_answer_bytes: 2048,
        }
    }
}

/// What to ask for and how.
#[derive(Debug, Clone)]
pub struct Probe<'a> {
    /// The literal address dialled.
    pub target: SocketAddr,
    pub transport: Transport,
    pub token: &'a str,
    pub nonce: &'a str,
    /// TLS server name and `Host`; `None` sends the address literal and no
    /// SNI.
    pub server_name: Option<&'a str>,
}

/// Run one probe within `limits`.
pub async fn probe(request: &Probe<'_>, limits: &ProbeLimits) -> PortOutcome {
    match tokio::time::timeout(limits.total_timeout, run(request, limits)).await {
        Ok(outcome) => outcome,
        Err(_) => PortOutcome::TimedOut,
    }
}

async fn run(request: &Probe<'_>, limits: &ProbeLimits) -> PortOutcome {
    let stream = match tokio::time::timeout(
        limits.connect_timeout,
        TcpStream::connect(request.target),
    )
    .await
    {
        Err(_) => return PortOutcome::TimedOut,
        Ok(Err(error)) => return connect_failure(&error),
        Ok(Ok(stream)) => stream,
    };
    if !peer_is(&stream, request.target) {
        return PortOutcome::PeerMismatch;
    }
    let wire = request_bytes(request);
    match request.transport {
        Transport::Plain => exchange(stream, &wire, request.nonce, limits).await,
        Transport::Tls => {
            let Some(config) = tls_config() else {
                return PortOutcome::TlsFailed;
            };
            let connector = tokio_rustls::TlsConnector::from(config);
            let name = tls_server_name(request);
            match connector.connect(name, stream).await {
                Ok(tls) => exchange(tls, &wire, request.nonce, limits).await,
                Err(_) => PortOutcome::TlsFailed,
            }
        }
    }
}

/// The socket is connected to exactly the address dialled.
fn peer_is(stream: &TcpStream, target: SocketAddr) -> bool {
    stream
        .peer_addr()
        .is_ok_and(|peer| same_socket(peer, target))
}

fn same_socket(peer: SocketAddr, target: SocketAddr) -> bool {
    canonical(peer.ip()) == canonical(target.ip()) && peer.port() == target.port()
}

fn connect_failure(error: &std::io::Error) -> PortOutcome {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::ConnectionRefused
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted => PortOutcome::Refused,
        // Unreachable networks and hosts, and filtered ports, look like
        // nothing answering: the same as a timeout to whoever is measured.
        ErrorKind::TimedOut | ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => {
            PortOutcome::TimedOut
        }
        // Anything else failed on the observer's side (no descriptor, no
        // local address, no memory) and says nothing about the port.
        _ => PortOutcome::ObserverFailed,
    }
}

fn host_header(request: &Probe<'_>) -> String {
    match request.server_name {
        Some(name) => name.to_string(),
        None => match request.target {
            SocketAddr::V4(v4) => v4.ip().to_string(),
            SocketAddr::V6(v6) => format!("[{}]", v6.ip()),
        },
    }
}

fn request_bytes(request: &Probe<'_>) -> Vec<u8> {
    format!(
        "GET {REACH_CHALLENGE_PREFIX}{token} HTTP/1.1\r\n\
         Host: {host}\r\n\
         User-Agent: temps-reach-observer/1\r\n\
         Accept: text/plain\r\n\
         Connection: close\r\n\r\n",
        token = request.token,
        host = host_header(request),
    )
    .into_bytes()
}

fn tls_server_name(request: &Probe<'_>) -> ServerName<'static> {
    request
        .server_name
        .and_then(|name| ServerName::try_from(name.to_string()).ok())
        // An address as the server name sends no SNI.
        .unwrap_or_else(|| ServerName::IpAddress(request.target.ip().into()))
}

async fn exchange<S>(mut stream: S, wire: &[u8], nonce: &str, limits: &ProbeLimits) -> PortOutcome
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if stream.write_all(wire).await.is_err() || stream.flush().await.is_err() {
        return PortOutcome::Refused;
    }
    let answer = match read_answer(&mut stream, limits.max_answer_bytes).await {
        Some(answer) => answer,
        None => return PortOutcome::WrongAnswer,
    };
    judge_answer(&answer, nonce)
}

/// The answer, read until the body announced by `Content-Length` is
/// complete or the peer closes. `None` when it exceeds `cap`.
async fn read_answer<S: AsyncRead + Unpin>(stream: &mut S, cap: usize) -> Option<Vec<u8>> {
    let mut answer = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    loop {
        // An error (a TLS peer that closes without close_notify, or a reset
        // after the answer) reads as the end: judge what arrived.
        let read = stream.read(&mut chunk).await.unwrap_or_default();
        if read == 0 {
            return Some(answer);
        }
        if answer.len() + read > cap {
            return None;
        }
        answer.extend_from_slice(&chunk[..read]);
        if answer_is_complete(&answer) {
            return Some(answer);
        }
    }
}

fn split_head(answer: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = answer.windows(4).position(|window| window == b"\r\n\r\n")?;
    Some((&answer[..end], &answer[end + 4..]))
}

fn content_length(head: &[u8]) -> Option<usize> {
    let head = std::str::from_utf8(head).ok()?;
    head.split("\r\n").skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().ok())
            .flatten()
    })
}

fn answer_is_complete(answer: &[u8]) -> bool {
    split_head(answer)
        .and_then(|(head, body)| content_length(head).map(|length| body.len() >= length))
        .unwrap_or(false)
}

/// `Reachable` only for a `200` whose body is exactly the nonce.
fn judge_answer(answer: &[u8], nonce: &str) -> PortOutcome {
    let Some((head, body)) = split_head(answer) else {
        return PortOutcome::WrongAnswer;
    };
    let status_ok = std::str::from_utf8(head)
        .ok()
        .and_then(|head| head.split("\r\n").next())
        .is_some_and(|line| {
            let mut parts = line.split(' ');
            matches!(parts.next(), Some("HTTP/1.1" | "HTTP/1.0")) && parts.next() == Some("200")
        });
    if !status_ok {
        return PortOutcome::WrongAnswer;
    }
    let body = match content_length(head) {
        Some(length) if body.len() >= length => &body[..length],
        Some(_) => return PortOutcome::WrongAnswer,
        None => body,
    };
    if temps_core::crypto::constant_time_eq(body, nonce.as_bytes()) {
        PortOutcome::Reachable
    } else {
        PortOutcome::WrongAnswer
    }
}

/// `None` only if the workspace's crypto provider supports none of the
/// default protocol versions, which it always does.
fn tls_config() -> Option<Arc<rustls::ClientConfig>> {
    let provider = temps_core::tls_provider::crypto_provider();
    let config = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .ok()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate { provider }))
        .with_no_client_auth();
    Some(Arc::new(config))
}

/// Accepts any certificate. Used only to reach the probe path on port 443
/// of the pinned peer; see the module documentation for why trust is not
/// judged here.
#[derive(Debug)]
struct AnyCertificate {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    const TOKEN: &str = "tok_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NONCE: &str = "non_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn limits() -> ProbeLimits {
        ProbeLimits {
            connect_timeout: Duration::from_millis(500),
            total_timeout: Duration::from_secs(2),
            max_answer_bytes: 2048,
        }
    }

    fn ok_answer(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// A listener on loopback that answers each connection with `respond`
    /// given the request it read, and counts connections and requests.
    async fn serve<F>(
        respond: F,
    ) -> (
        SocketAddr,
        Arc<AtomicUsize>,
        Arc<std::sync::Mutex<Vec<String>>>,
    )
    where
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let respond = Arc::new(respond);
        let (count, seen) = (connections.clone(), requests.clone());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let respond = respond.clone();
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 4096];
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                    seen.lock().unwrap().push(request.clone());
                    let _ = socket.write_all(respond(&request).as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (address, connections, requests)
    }

    fn plain(target: SocketAddr) -> Probe<'static> {
        Probe {
            target,
            transport: Transport::Plain,
            token: TOKEN,
            nonce: NONCE,
            server_name: None,
        }
    }

    #[tokio::test]
    async fn the_nonce_over_one_connection_is_reachable() {
        let (address, connections, requests) = serve(|request| {
            if request.starts_with(&format!("GET {REACH_CHALLENGE_PREFIX}{TOKEN} HTTP/1.1\r\n")) {
                ok_answer(NONCE)
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
            }
        })
        .await;
        assert_eq!(
            probe(&plain(address), &limits()).await,
            PortOutcome::Reachable
        );
        assert_eq!(
            connections.load(Ordering::SeqCst),
            1,
            "exactly one connection"
        );
        let request = requests.lock().unwrap()[0].clone();
        assert!(request.contains("Connection: close\r\n"));
        assert!(request.contains("Host: 127.0.0.1\r\n"), "{request}");
    }

    #[tokio::test]
    async fn a_different_body_is_a_wrong_answer() {
        let (address, _, _) = serve(|_| ok_answer("someone else's server")).await;
        assert_eq!(
            probe(&plain(address), &limits()).await,
            PortOutcome::WrongAnswer
        );
        // A prefix of the nonce, or the nonce with more after it, is not it.
        let (address, _, _) = serve(|_| ok_answer(&NONCE[..20])).await;
        assert_eq!(
            probe(&plain(address), &limits()).await,
            PortOutcome::WrongAnswer
        );
        let (address, _, _) = serve(|_| ok_answer(&format!("{NONCE}x"))).await;
        assert_eq!(
            probe(&plain(address), &limits()).await,
            PortOutcome::WrongAnswer
        );
    }

    #[tokio::test]
    async fn redirects_are_never_followed() {
        let (redirected_to, followed, _) = serve(|_| ok_answer(NONCE)).await;
        let location = format!("http://{redirected_to}/");
        let (address, _, _) = serve(move |_| {
            format!("HTTP/1.1 301 Moved Permanently\r\nLocation: {location}\r\nContent-Length: {}\r\n\r\n{NONCE}", NONCE.len())
        })
        .await;
        assert_eq!(
            probe(&plain(address), &limits()).await,
            PortOutcome::WrongAnswer
        );
        assert_eq!(
            followed.load(Ordering::SeqCst),
            0,
            "the redirect target is never contacted"
        );
    }

    #[tokio::test]
    async fn an_answer_over_the_cap_is_a_wrong_answer() {
        let (address, _, _) = serve(|_| {
            let padding = "x".repeat(4096);
            format!(
                "HTTP/1.1 200 OK\r\nX-Padding: {padding}\r\nContent-Length: {}\r\n\r\n{NONCE}",
                NONCE.len()
            )
        })
        .await;
        assert_eq!(
            probe(&plain(address), &limits()).await,
            PortOutcome::WrongAnswer
        );
    }

    #[tokio::test]
    async fn a_closed_port_is_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        assert_eq!(
            probe(&plain(address), &limits()).await,
            PortOutcome::Refused
        );
    }

    #[tokio::test]
    async fn a_peer_that_never_answers_times_out_within_the_bound() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // Accept and hold the connection without writing anything.
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let started = std::time::Instant::now();
        assert_eq!(
            probe(&plain(address), &limits()).await,
            PortOutcome::TimedOut
        );
        assert!(started.elapsed() < limits().total_timeout + Duration::from_millis(500));
    }

    #[tokio::test]
    async fn the_server_name_is_sent_but_never_resolved() {
        let (address, connections, requests) = serve(|_| ok_answer(NONCE)).await;
        // A name that cannot resolve: the probe must still go to `address`.
        let request = Probe {
            server_name: Some("console.example.invalid"),
            ..plain(address)
        };
        assert_eq!(probe(&request, &limits()).await, PortOutcome::Reachable);
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        assert!(requests.lock().unwrap()[0].contains("Host: console.example.invalid\r\n"));
    }

    #[test]
    fn the_peer_must_be_the_address_dialled() {
        let target: SocketAddr = "127.0.0.1:80".parse().unwrap();
        assert!(same_socket(target, target));
        assert!(same_socket(
            "[::ffff:127.0.0.1]:80".parse().unwrap(),
            target
        ));
        assert!(!same_socket("127.0.0.2:80".parse().unwrap(), target));
        assert!(!same_socket("127.0.0.1:81".parse().unwrap(), target));
    }

    #[test]
    fn only_a_200_carrying_the_nonce_counts() {
        assert_eq!(
            judge_answer(ok_answer(NONCE).as_bytes(), NONCE),
            PortOutcome::Reachable
        );
        let not_found = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\n\r\n{NONCE}",
            NONCE.len()
        );
        assert_eq!(
            judge_answer(not_found.as_bytes(), NONCE),
            PortOutcome::WrongAnswer
        );
        assert_eq!(judge_answer(b"garbage", NONCE), PortOutcome::WrongAnswer);
        let short = format!("HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n{NONCE}");
        assert_eq!(
            judge_answer(short.as_bytes(), NONCE),
            PortOutcome::WrongAnswer
        );
        let unframed = format!("HTTP/1.0 200 OK\r\n\r\n{NONCE}");
        assert_eq!(
            judge_answer(unframed.as_bytes(), NONCE),
            PortOutcome::Reachable
        );
    }

    /// A TLS listener with a self-signed certificate for `name`.
    async fn serve_tls(name: &str, body: &'static str) -> SocketAddr {
        temps_core::tls_provider::install_default();
        let certified = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
        let cert = rustls::pki_types::CertificateDer::from(certified.cert.der().to_vec());
        let key = rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der())
            .unwrap();
        let config = rustls::ServerConfig::builder_with_provider(
            temps_core::tls_provider::crypto_provider(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(socket).await else {
                        return;
                    };
                    let mut buffer = vec![0u8; 4096];
                    let _ = tls.read(&mut buffer).await;
                    let _ = tls.write_all(ok_answer(body).as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        address
    }

    #[tokio::test]
    async fn port_443_is_measured_over_tls_without_trusting_the_certificate() {
        let address = serve_tls("console.example.invalid", NONCE).await;
        let request = Probe {
            transport: Transport::Tls,
            server_name: Some("console.example.invalid"),
            ..plain(address)
        };
        assert_eq!(probe(&request, &limits()).await, PortOutcome::Reachable);
    }

    #[tokio::test]
    async fn plain_http_on_the_tls_port_fails_the_handshake() {
        let (address, _, _) = serve(|_| ok_answer(NONCE)).await;
        let request = Probe {
            transport: Transport::Tls,
            ..plain(address)
        };
        assert_eq!(probe(&request, &limits()).await, PortOutcome::TlsFailed);
    }

    #[test]
    fn only_failures_of_the_port_count_against_it() {
        use std::io::{Error, ErrorKind};
        for (kind, outcome) in [
            (ErrorKind::ConnectionRefused, PortOutcome::Refused),
            (ErrorKind::ConnectionReset, PortOutcome::Refused),
            (ErrorKind::TimedOut, PortOutcome::TimedOut),
            (ErrorKind::HostUnreachable, PortOutcome::TimedOut),
            (ErrorKind::NetworkUnreachable, PortOutcome::TimedOut),
            // The observer's own failures say nothing about the port.
            (ErrorKind::AddrNotAvailable, PortOutcome::ObserverFailed),
            (ErrorKind::OutOfMemory, PortOutcome::ObserverFailed),
        ] {
            assert_eq!(connect_failure(&Error::from(kind)), outcome, "{kind:?}");
        }
        // Out of descriptors (EMFILE).
        assert_eq!(
            connect_failure(&Error::from_raw_os_error(24)),
            PortOutcome::ObserverFailed
        );
    }
}
