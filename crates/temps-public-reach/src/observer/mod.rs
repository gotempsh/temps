// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The reachability observer: a small server, run by Temps, that tells an
//! instance whether the internet reaches it on ports 80 and 443 (#2003).
//!
//! `POST /v1/measure` connects back to the request's TCP peer, on each
//! port the request names, and reports one outcome per port. Its controls,
//! each tested where it is implemented:
//!
//! | Control | Where |
//! |---|---|
//! | The origin is the transport peer; no request field or forwarding header is read | [`measure`] reads only [`ObserverConnection`]; tests below |
//! | CDN edges, private, reserved, documentation and the observer's own addresses are refused | [`origin::judge_origin`] |
//! | Only ports 80 and 443 | [`validate`] |
//! | The literal socket peer is dialled and verified, with no DNS and no redirects | [`probe`] |
//! | A random one-time nonce, compared in constant time over one connection | [`probe`]; the one-time store is `temps_core::public_reach` |
//! | Request body, answer, time, rate and concurrency are bounded | [`router`], [`probe::ProbeLimits`], [`limits`] |
//! | Only per-port outcomes, never an address | [`crate::protocol::MeasureResponse`] |

pub mod limits;
pub mod origin;
pub mod probe;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use rustls::pki_types::ServerName;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use crate::protocol::{
    MeasureRequest, MeasureResponse, ObserverRefusal, PortResult, RefusalCode, ALLOWED_PORTS,
    MAX_SECRET_LEN, MEASURE_PATH, MIN_SECRET_LEN,
};
use limits::{Limited, Limits, RateConfig};
use origin::{judge_origin, OriginRefusal};
use probe::{Probe, ProbeLimits, Transport};

/// Largest request body accepted, in bytes. Two challenges and a server
/// name fit in well under half of it.
pub const MAX_REQUEST_BYTES: usize = 4096;

/// Configuration of an observer.
#[derive(Debug, Clone)]
pub struct ObserverConfig {
    /// The observer's own public addresses, never measured. The address a
    /// request arrived on is always added.
    pub own_addresses: Vec<IpAddr>,
    pub probe: ProbeLimits,
    pub rate: RateConfig,
    /// Measurements running at once, across all origins.
    pub max_in_flight: usize,
    /// Connections served at once; more are closed on accept.
    pub max_connections: usize,
    /// Time to read a request's headers, and to finish a TLS handshake.
    pub handshake_timeout: Duration,
    /// Time for a whole connection: handshake, request body, measurement
    /// and answer. A client that stalls anywhere, a body sent byte by byte
    /// included, is cut off and its connection slot freed. Longer than the
    /// probes' own total bound, so a real measurement always finishes.
    pub connection_deadline: Duration,
}

impl Default for ObserverConfig {
    fn default() -> Self {
        Self {
            own_addresses: Vec::new(),
            probe: ProbeLimits::default(),
            rate: RateConfig::default(),
            max_in_flight: 32,
            max_connections: 256,
            handshake_timeout: Duration::from_secs(10),
            connection_deadline: Duration::from_secs(30),
        }
    }
}

/// The addresses of one accepted connection, recorded by the accept loop.
/// This is the only source of the origin.
#[derive(Debug, Clone, Copy)]
pub struct ObserverConnection {
    pub peer: SocketAddr,
    pub local: Option<SocketAddr>,
}

pub struct Observer {
    config: ObserverConfig,
    limits: Limits,
}

impl Observer {
    pub fn new(config: ObserverConfig) -> Arc<Self> {
        let limits = Limits::new(config.rate, config.max_in_flight);
        Arc::new(Self { config, limits })
    }
}

/// A refusal with its status.
#[derive(Debug)]
pub struct Refused {
    pub status: StatusCode,
    pub body: ObserverRefusal,
    pub retry_after: Option<Duration>,
}

impl Refused {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            body: ObserverRefusal {
                code: RefusalCode::InvalidRequest,
                message: message.into(),
            },
            retry_after: None,
        }
    }
}

impl From<OriginRefusal> for Refused {
    fn from(refusal: OriginRefusal) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            body: ObserverRefusal {
                code: RefusalCode::OriginRefused,
                message: refusal.to_string(),
            },
            retry_after: None,
        }
    }
}

/// A wait in whole seconds, rounded up: a client told to wait 1 second
/// when 1.8 remain would be refused again.
fn whole_seconds(wait: Duration) -> u64 {
    (wait.as_secs() + u64::from(wait.subsec_nanos() > 0)).max(1)
}

impl From<Limited> for Refused {
    fn from(limited: Limited) -> Self {
        let message = match limited {
            Limited::Origin { retry_after } => format!(
                "too many measurements from this address; try again in {} seconds",
                whole_seconds(retry_after)
            ),
            Limited::Busy { retry_after } => format!(
                "the observer is busy; try again in {} seconds",
                whole_seconds(retry_after)
            ),
        };
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            body: ObserverRefusal {
                code: RefusalCode::RateLimited,
                message,
            },
            retry_after: Some(limited.retry_after()),
        }
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(self.body)).into_response();
        if let Some(retry_after) = self.retry_after {
            if let Ok(value) = HeaderValue::from_str(&whole_seconds(retry_after).to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
        }
        response
    }
}

fn valid_secret(value: &str) -> bool {
    (MIN_SECRET_LEN..=MAX_SECRET_LEN).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Check everything the request controls before any network work: ports,
/// tokens, nonces and the server name.
pub fn validate(request: &MeasureRequest) -> Result<(), Refused> {
    if request.challenges.is_empty() {
        return Err(Refused::invalid("name at least one port to measure"));
    }
    if request.challenges.len() > ALLOWED_PORTS.len() {
        return Err(Refused::invalid(format!(
            "at most {} challenges, one per port",
            ALLOWED_PORTS.len()
        )));
    }
    let mut seen = Vec::with_capacity(ALLOWED_PORTS.len());
    for challenge in &request.challenges {
        if !ALLOWED_PORTS.contains(&challenge.port) {
            return Err(Refused::invalid(format!(
                "port {} cannot be measured; only 80 and 443 can",
                challenge.port
            )));
        }
        if seen.contains(&challenge.port) {
            return Err(Refused::invalid(format!(
                "port {} is named twice",
                challenge.port
            )));
        }
        seen.push(challenge.port);
        if !valid_secret(&challenge.token) || !valid_secret(&challenge.nonce) {
            return Err(Refused::invalid(format!(
                "the token and nonce for port {} must be {MIN_SECRET_LEN} to {MAX_SECRET_LEN} \
                 base64url characters",
                challenge.port
            )));
        }
        if challenge.token == challenge.nonce {
            return Err(Refused::invalid(format!(
                "the nonce for port {} must differ from its token",
                challenge.port
            )));
        }
    }
    if let Some(name) = &request.server_name {
        let is_dns_name = name.len() <= 253
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            && matches!(
                ServerName::try_from(name.as_str()),
                Ok(ServerName::DnsName(_))
            )
            && name.parse::<IpAddr>().is_err();
        if !is_dns_name {
            return Err(Refused::invalid(
                "server_name must be a DNS name; it is only sent as the TLS server name and Host",
            ));
        }
    }
    Ok(())
}

/// Validate, judge the origin, admit, then probe every port of the
/// request's own peer. The request body is never consulted for where to
/// connect.
pub async fn measure(
    observer: &Observer,
    connection: ObserverConnection,
    request: &MeasureRequest,
) -> Result<MeasureResponse, Refused> {
    validate(request)?;
    let mut own = observer.config.own_addresses.clone();
    if let Some(local) = connection.local {
        own.push(local.ip());
    }
    let origin = judge_origin(connection.peer.ip(), &own)?;
    let _permit = observer.limits.admit(origin)?;
    let response = probe_all(origin, request, &observer.config.probe, |port| port).await;
    info!(
        outcomes = ?response.ports,
        "Reachability measured"
    );
    Ok(response)
}

/// Probe each requested port of `origin`, concurrently. `dial_port` maps a
/// requested port to the one dialled: the identity outside tests.
async fn probe_all(
    origin: IpAddr,
    request: &MeasureRequest,
    limits: &ProbeLimits,
    dial_port: impl Fn(u16) -> u16,
) -> MeasureResponse {
    let probes: Vec<_> = request
        .challenges
        .iter()
        .map(|challenge| {
            let target = SocketAddr::new(origin, dial_port(challenge.port));
            let port = challenge.port;
            let probe = Probe {
                target,
                transport: Transport::for_port(port),
                token: &challenge.token,
                nonce: &challenge.nonce,
                server_name: request.server_name.as_deref(),
            };
            async move {
                PortResult {
                    port,
                    outcome: probe::probe(&probe, limits).await,
                }
            }
        })
        .collect();
    MeasureResponse {
        ports: futures_util::future::join_all(probes).await,
    }
}

async fn measure_handler(
    State(observer): State<Arc<Observer>>,
    Extension(connection): Extension<ObserverConnection>,
    body: Result<Json<MeasureRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match body {
        Ok(body) => body,
        Err(rejection) => {
            return Refused::invalid(format!("unreadable request: {}", rejection.body_text()))
                .into_response()
        }
    };
    match measure(&observer, connection, &request).await {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(refused) => {
            debug!(code = ?refused.body.code, "Measurement refused");
            refused.into_response()
        }
    }
}

async fn health() -> &'static str {
    "ok\n"
}

/// The observer's routes. The accept loop adds each connection's
/// [`ObserverConnection`] as an extension.
pub fn router(observer: Arc<Observer>) -> Router {
    Router::new()
        .route(MEASURE_PATH, post(measure_handler))
        .route("/healthz", get(health))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(observer)
}

/// Errors that stop the observer from serving.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("the observer could not accept connections on {address}: {source}")]
    Accept {
        address: String,
        #[source]
        source: std::io::Error,
    },
}

/// Accept connections on `listener` and serve the observer, over TLS when
/// `tls` is given. Returns only when accepting fails.
pub async fn serve(
    listener: TcpListener,
    observer: Arc<Observer>,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> Result<(), ServeError> {
    let address = listener
        .local_addr()
        .map(|address| address.to_string())
        .unwrap_or_else(|_| "its listener".to_string());
    let connections = Arc::new(Semaphore::new(observer.config.max_connections.max(1)));
    let handshake_timeout = observer.config.handshake_timeout;
    let connection_deadline = observer.config.connection_deadline;
    let app = router(observer);
    let mut backoff = ACCEPT_BACKOFF_MIN;
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => {
                backoff = ACCEPT_BACKOFF_MIN;
                accepted
            }
            // Running out of descriptors or memory, or a connection that
            // went away before it was accepted, leaves the listener usable.
            Err(error) if accept_error_is_recoverable(&error) => {
                warn!(%error, "Observer could not accept a connection; retrying");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(ACCEPT_BACKOFF_MAX);
                continue;
            }
            Err(source) => {
                return Err(ServeError::Accept {
                    address: address.clone(),
                    source,
                })
            }
        };
        let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
            warn!("Observer connection limit reached; closing a new connection");
            continue;
        };
        let connection = ObserverConnection {
            peer,
            local: stream.local_addr().ok(),
        };
        let app = app.clone().layer(Extension(connection));
        let tls = tls.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let connection = async move {
                match tls {
                    Some(acceptor) => {
                        match tokio::time::timeout(handshake_timeout, acceptor.accept(stream)).await
                        {
                            Ok(Ok(stream)) => {
                                serve_connection(stream, app, handshake_timeout).await
                            }
                            Ok(Err(error)) => debug!(%error, "Observer TLS handshake failed"),
                            Err(_) => debug!("Observer TLS handshake timed out"),
                        }
                    }
                    None => serve_connection(stream, app, handshake_timeout).await,
                }
            };
            // Dropping the connection future closes the socket; the permit
            // is released when this task ends.
            if tokio::time::timeout(connection_deadline, connection)
                .await
                .is_err()
            {
                debug!("Observer connection exceeded its deadline; closed");
            }
        });
    }
}

const ACCEPT_BACKOFF_MIN: Duration = Duration::from_millis(10);
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(1);

/// Whether an `accept()` failure leaves the listener usable: the
/// connection was aborted or reset before it was accepted, the call was
/// interrupted, or the process or system is out of descriptors, buffers
/// or memory for the moment.
fn accept_error_is_recoverable(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    if matches!(
        error.kind(),
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::Interrupted
            | ErrorKind::WouldBlock
            | ErrorKind::OutOfMemory
    ) {
        return true;
    }
    // EMFILE (24), ENFILE (23) and ENOMEM (12) on Linux and macOS;
    // ENOBUFS is 105 on Linux and 55 on macOS.
    let enobufs = if cfg!(target_os = "linux") { 105 } else { 55 };
    matches!(error.raw_os_error(), Some(code) if [24, 23, 12, enobufs].contains(&code))
}

async fn serve_connection<I>(io: I, app: Router, header_timeout: Duration)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper_util::service::TowerToHyperService::new(app);
    let result = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(header_timeout)
        .keep_alive(false)
        .serve_connection(hyper_util::rt::TokioIo::new(io), service)
        .await;
    if let Err(error) = result {
        debug!(%error, "Observer connection ended with an error");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{PortChallenge, PortOutcome};
    use axum::body::Body;
    use axum::http::Request;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt;

    const TOKEN_80: &str = "tok80aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NONCE_80: &str = "non80bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const TOKEN_443: &str = "tok443aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NONCE_443: &str = "non443bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const PUBLIC_PEER: &str = "11.22.33.44:50000";

    fn request(ports: &[u16]) -> MeasureRequest {
        MeasureRequest {
            challenges: ports
                .iter()
                .map(|port| PortChallenge {
                    port: *port,
                    token: if *port == 443 { TOKEN_443 } else { TOKEN_80 }.to_string(),
                    nonce: if *port == 443 { NONCE_443 } else { NONCE_80 }.to_string(),
                })
                .collect(),
            server_name: None,
        }
    }

    fn connection(peer: &str) -> ObserverConnection {
        ObserverConnection {
            peer: peer.parse().unwrap(),
            local: Some("11.0.0.9:443".parse().unwrap()),
        }
    }

    fn observer() -> Arc<Observer> {
        Observer::new(ObserverConfig::default())
    }

    #[test]
    fn only_ports_80_and_443_are_accepted() {
        assert!(validate(&request(&[80, 443])).is_ok());
        for port in [22, 25, 8080, 6379, 0, 65535] {
            let mut bad = request(&[80]);
            bad.challenges[0].port = port;
            let refused = validate(&bad).unwrap_err();
            assert_eq!(refused.status, StatusCode::BAD_REQUEST, "port {port}");
            assert_eq!(refused.body.code, RefusalCode::InvalidRequest);
        }
        let mut twice = request(&[80, 443]);
        twice.challenges[1].port = 80;
        assert!(validate(&twice).is_err(), "a port named twice");
        assert!(validate(&request(&[])).is_err(), "no port at all");
    }

    #[test]
    fn tokens_and_nonces_must_be_long_random_values() {
        let mut short = request(&[80]);
        short.challenges[0].nonce = "abc".into();
        assert!(validate(&short).is_err());
        let mut path = request(&[80]);
        path.challenges[0].token = format!("../../{}", &TOKEN_80[6..]);
        assert!(validate(&path).is_err(), "no path characters in the token");
        let mut same = request(&[80]);
        same.challenges[0].nonce = TOKEN_80.into();
        assert!(validate(&same).is_err(), "the nonce cannot be the token");
    }

    #[test]
    fn the_server_name_must_be_a_dns_name() {
        for name in ["11.22.33.44", "::1", "host name", "a/b", "host:80", ""] {
            let mut bad = request(&[443]);
            bad.server_name = Some(name.into());
            assert!(validate(&bad).is_err(), "{name:?} must be refused");
        }
        let mut good = request(&[443]);
        good.server_name = Some("console.example.com".into());
        assert!(validate(&good).is_ok());
    }

    #[tokio::test]
    async fn a_private_peer_is_refused_before_any_connection() {
        let refused = measure(&observer(), connection("10.1.2.3:4000"), &request(&[80]))
            .await
            .unwrap_err();
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(refused.body.code, RefusalCode::OriginRefused);
    }

    #[tokio::test]
    async fn the_address_a_request_arrived_on_is_never_measured() {
        let conn = ObserverConnection {
            peer: PUBLIC_PEER.parse().unwrap(),
            local: Some("11.22.33.44:443".parse().unwrap()),
        };
        let refused = measure(&observer(), conn, &request(&[80]))
            .await
            .unwrap_err();
        assert_eq!(refused.body.code, RefusalCode::OriginRefused);
    }

    #[tokio::test]
    async fn a_cdn_peer_is_refused() {
        let refused = measure(&observer(), connection("104.16.0.1:4000"), &request(&[80]))
            .await
            .unwrap_err();
        assert_eq!(refused.body.code, RefusalCode::OriginRefused);
        assert!(refused.body.message.contains("Cloudflare"));
    }

    #[tokio::test]
    async fn an_origin_over_its_quota_is_rate_limited_before_any_connection() {
        // A quota of zero refuses the first measurement, so the test never
        // opens a connection to the public peer.
        let observer = Observer::new(ObserverConfig {
            rate: RateConfig {
                window: Duration::from_secs(600),
                per_origin: 0,
                max_origins: 16,
            },
            ..ObserverConfig::default()
        });
        let refused = measure(&observer, connection(PUBLIC_PEER), &request(&[80]))
            .await
            .unwrap_err();
        assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refused.body.code, RefusalCode::RateLimited);
        let response = refused.into_response();
        assert!(response.headers().contains_key(header::RETRY_AFTER));
    }

    async fn post(
        app: Router,
        conn: ObserverConnection,
        body: String,
        headers: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let mut builder = Request::post(MEASURE_PATH).header("content-type", "application/json");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut request = builder.body(Body::from(body)).unwrap();
        request.extensions_mut().insert(conn);
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    #[tokio::test]
    async fn forwarding_headers_and_target_fields_cannot_choose_the_origin() {
        // A loopback peer claims a public address in every forwarding header
        // and names a public target in the body. The peer decides: refused.
        let body = format!(
            r#"{{"challenges":[{{"port":80,"token":"{TOKEN_80}","nonce":"{NONCE_80}"}}],
               "target":"11.22.33.44","host":"11.22.33.44","address":"11.22.33.44:80"}}"#
        );
        let (status, text) = post(
            router(observer()),
            connection("127.0.0.1:40000"),
            body,
            &[
                ("x-forwarded-for", "11.22.33.44"),
                ("x-real-ip", "11.22.33.44"),
                ("forwarded", "for=11.22.33.44"),
                ("cf-connecting-ip", "11.22.33.44"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
        let refusal: ObserverRefusal = serde_json::from_str(&text).unwrap();
        assert_eq!(refusal.code, RefusalCode::OriginRefused);
        assert!(
            !text.contains("127.0.0.1"),
            "no address in the answer: {text}"
        );
    }

    #[tokio::test]
    async fn an_oversized_body_is_refused() {
        // A valid request from a loopback peer reaches origin judgement and
        // is refused there; the same request padded past the cap must be
        // refused before it is read. Neither opens a connection.
        let loopback = || ObserverConnection {
            peer: "127.0.0.1:50000".parse().unwrap(),
            local: None,
        };
        let padded = |padding: usize| {
            format!(
                r#"{{"challenges":[{{"port":80,"token":"{TOKEN_80}","nonce":"{NONCE_80}"}}],"padding":"{}"}}"#,
                "x".repeat(padding)
            )
        };
        let (status, body) = post(router(observer()), loopback(), padded(16), &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("origin_refused"), "{body}");

        let (status, body) = post(
            router(observer()),
            loopback(),
            padded(MAX_REQUEST_BYTES),
            &[],
        )
        .await;
        assert!(
            status == StatusCode::PAYLOAD_TOO_LARGE || status == StatusCode::BAD_REQUEST,
            "{status}: {body}"
        );
        assert!(
            !body.contains("origin_refused"),
            "refused before judging: {body}"
        );
    }

    #[test]
    fn waits_are_rounded_up_to_whole_seconds() {
        assert_eq!(whole_seconds(Duration::from_millis(1800)), 2);
        assert_eq!(whole_seconds(Duration::from_secs(30)), 30);
        assert_eq!(whole_seconds(Duration::from_millis(1)), 1);
        assert_eq!(whole_seconds(Duration::ZERO), 1);
        let refused = Refused::from(Limited::Origin {
            retry_after: Duration::from_millis(1800),
        });
        let response = refused.into_response();
        assert_eq!(response.headers()[header::RETRY_AFTER], "2");
    }

    #[test]
    fn running_out_of_descriptors_does_not_stop_the_observer() {
        use std::io::{Error, ErrorKind};
        for recoverable in [
            Error::from_raw_os_error(24), // EMFILE
            Error::from_raw_os_error(23), // ENFILE
            Error::from(ErrorKind::ConnectionAborted),
            Error::from(ErrorKind::Interrupted),
        ] {
            assert!(accept_error_is_recoverable(&recoverable), "{recoverable}");
        }
        assert!(!accept_error_is_recoverable(&Error::from(
            ErrorKind::InvalidInput
        )));
        assert!(!accept_error_is_recoverable(&Error::from(
            ErrorKind::PermissionDenied
        )));
    }

    /// Answers the probe path on each of two loopback listeners as the
    /// instance's proxy would: plain HTTP standing in for 80, and TLS for
    /// 443.
    async fn instance_listener(tls: bool, token: &'static str, nonce: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = tls.then(|| {
            temps_core::tls_provider::install_default();
            let certified =
                rcgen::generate_simple_self_signed(vec!["console.example.com".to_string()])
                    .unwrap();
            let cert = rustls::pki_types::CertificateDer::from(certified.cert.der().to_vec());
            let key =
                rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der())
                    .unwrap();
            let config = rustls::ServerConfig::builder_with_provider(
                temps_core::tls_provider::crypto_provider(),
            )
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap();
            tokio_rustls::TlsAcceptor::from(Arc::new(config))
        });
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    async fn answer<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
                        mut socket: S,
                        token: &str,
                        nonce: &str,
                    ) {
                        let mut buffer = vec![0u8; 4096];
                        let read = socket.read(&mut buffer).await.unwrap_or(0);
                        let request = String::from_utf8_lossy(&buffer[..read]);
                        let body = if request.contains(token) { nonce } else { "" };
                        let _ = socket
                            .write_all(
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                                    body.len()
                                )
                                .as_bytes(),
                            )
                            .await;
                        let _ = socket.shutdown().await;
                    }
                    match acceptor {
                        Some(acceptor) => {
                            if let Ok(tls) = acceptor.accept(socket).await {
                                answer(tls, token, nonce).await;
                            }
                        }
                        None => answer(socket, token, nonce).await,
                    }
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn every_requested_port_gets_its_own_outcome_and_no_address() {
        let http = instance_listener(false, TOKEN_80, NONCE_80).await;
        let https = instance_listener(true, TOKEN_443, NONCE_443).await;
        let mut both = request(&[80, 443]);
        both.server_name = Some("console.example.com".into());
        let limits = ProbeLimits {
            connect_timeout: Duration::from_millis(500),
            total_timeout: Duration::from_secs(2),
            max_answer_bytes: 2048,
        };
        let response = probe_all("127.0.0.1".parse().unwrap(), &both, &limits, |port| {
            if port == 443 {
                https
            } else {
                http
            }
        })
        .await;
        assert_eq!(
            response.ports,
            vec![
                PortResult {
                    port: 80,
                    outcome: PortOutcome::Reachable
                },
                PortResult {
                    port: 443,
                    outcome: PortOutcome::Reachable
                },
            ]
        );
        let text = serde_json::to_string(&response).unwrap();
        assert!(!text.contains("127.0.0.1"), "{text}");
        assert_eq!(
            text,
            r#"{"ports":[{"port":80,"outcome":"reachable"},{"port":443,"outcome":"reachable"}]}"#
        );
    }

    #[tokio::test]
    async fn swapped_nonces_are_wrong_answers() {
        // The instance answers port 80's token with port 443's nonce: the
        // observer compares against the nonce sent for that port.
        let http = instance_listener(false, TOKEN_80, NONCE_443).await;
        let limits = ProbeLimits {
            connect_timeout: Duration::from_millis(500),
            total_timeout: Duration::from_secs(2),
            max_answer_bytes: 2048,
        };
        let response = probe_all(
            "127.0.0.1".parse().unwrap(),
            &request(&[80]),
            &limits,
            |_| http,
        )
        .await;
        assert_eq!(response.ports[0].outcome, PortOutcome::WrongAnswer);
    }

    #[tokio::test]
    async fn the_served_observer_reads_the_peer_from_the_socket() {
        // End to end through the accept loop: a loopback client is refused
        // because the socket says loopback, whatever the headers claim.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, observer(), None));
        let body = format!(
            r#"{{"challenges":[{{"port":80,"token":"{TOKEN_80}","nonce":"{NONCE_80}"}}]}}"#
        );
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        let request = format!(
            "POST {MEASURE_PATH} HTTP/1.1\r\nHost: observer\r\nX-Forwarded-For: 11.22.33.44\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
        assert!(answer.contains("origin_refused"), "{answer}");
    }

    #[tokio::test]
    async fn a_stalled_body_is_cut_off_and_frees_its_slot() {
        // One connection slot, a short deadline: a client that sends its
        // headers and then stalls must not keep the observer busy.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let observer = Observer::new(ObserverConfig {
            max_connections: 1,
            connection_deadline: Duration::from_millis(300),
            ..ObserverConfig::default()
        });
        tokio::spawn(serve(listener, observer, None));

        let mut stalled = tokio::net::TcpStream::connect(address).await.unwrap();
        stalled
            .write_all(
                format!(
                    "POST {MEASURE_PATH} HTTP/1.1\r\nHost: observer\r\n\
                     Content-Type: application/json\r\nContent-Length: 100\r\n\r\n{{\"chall"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        // The observer closes the stalled connection on its own.
        // A close or a reset both count; only waiting forever fails.
        let mut rest = Vec::new();
        let _closed_or_reset =
            tokio::time::timeout(Duration::from_secs(5), stalled.read_to_end(&mut rest))
                .await
                .expect("the stalled connection is closed by the deadline");

        // Its slot is free again for the next client. The slot is released
        // just after the socket closes, so allow a few quick attempts.
        let mut answer = String::new();
        for _ in 0..20 {
            let mut next = tokio::net::TcpStream::connect(address).await.unwrap();
            next.write_all(b"GET /healthz HTTP/1.1\r\nHost: observer\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            answer.clear();
            let _ = tokio::time::timeout(Duration::from_secs(5), next.read_to_string(&mut answer))
                .await
                .expect("the next connection is answered or closed");
            if answer.starts_with("HTTP/1.1 200") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    }
}
