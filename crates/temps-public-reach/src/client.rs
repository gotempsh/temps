// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How an instance asks the observer to measure it.
//!
//! The answer is either a per-port measurement or the reason there is
//! none. An observer that cannot be reached, answers slowly, is rate
//! limited, refuses this server's address or answers something unreadable
//! leaves the instance **unmeasured**: never reachable, never blocked.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use reqwest::StatusCode;
use url::Url;

use crate::protocol::{
    MeasureRequest, MeasureResponse, ObserverRefusal, RefusalCode, MEASURE_PATH,
};

/// Time for the whole exchange with the observer, which itself bounds each
/// probe to a few seconds.
pub const OBSERVER_TIMEOUT: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest answer read from the observer.
const MAX_ANSWER_BYTES: usize = 16 * 1024;

/// Why the observer gave no measurement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unmeasured {
    /// It could not be reached or did not answer in time.
    Unavailable(String),
    /// It is rate limiting this server, or busy.
    RateLimited { retry_after_secs: Option<u64> },
    /// It will not measure the address this server's request came from.
    OriginRefused(String),
    /// It refused the request itself, or answered something unreadable.
    Rejected(String),
}

impl Unmeasured {
    pub fn describe(&self) -> String {
        match self {
            Self::Unavailable(detail) => {
                format!("The reachability observer could not be reached: {detail}")
            }
            Self::RateLimited {
                retry_after_secs: Some(secs),
            } => format!(
                "The reachability observer is rate limiting this server; measure again in {secs} seconds"
            ),
            Self::RateLimited {
                retry_after_secs: None,
            } => "The reachability observer is rate limiting this server; measure again later"
                .to_string(),
            Self::OriginRefused(detail) => format!(
                "The reachability observer will not measure this server's outgoing address: {detail}"
            ),
            Self::Rejected(detail) => {
                format!("The reachability observer did not accept the measurement: {detail}")
            }
        }
    }
}

/// Whether the observer may be contacted at `ip`. Production allows only
/// public addresses; tests substitute a policy that admits loopback.
type AddressPolicy = fn(IpAddr) -> Result<(), String>;

pub struct ObserverClient {
    address_policy: AddressPolicy,
}

/// Refuse anything that is not a public internet address, so the observer
/// URL cannot aim the instance's requests at its own network.
pub(crate) fn public_address(ip: IpAddr) -> Result<(), String> {
    let ip = match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };
    match ip {
        IpAddr::V4(v4) => temps_core::url_validation::validate_ipv4(&v4),
        IpAddr::V6(v6) => temps_core::url_validation::validate_ipv6(&v6),
    }
    .map_err(|error| error.to_string())
}

fn client_builder() -> reqwest::ClientBuilder {
    temps_core::http_client::client_builder()
        .timeout(OBSERVER_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        // The observer must answer itself; a redirect could hand the
        // measurement to someone else.
        .redirect(reqwest::redirect::Policy::none())
        // The observer measures the connection's source address: a proxy
        // would make it measure the proxy.
        .no_proxy()
}

/// Errors building the client. Construction only fails if the TLS backend
/// cannot initialise.
#[derive(Debug, thiserror::Error)]
#[error("could not build the HTTP client for the reachability observer: {0}")]
pub struct ClientBuildError(#[from] reqwest::Error);

impl ObserverClient {
    pub fn new() -> Result<Self, ClientBuildError> {
        // Fail at startup, not at the first measurement, if the TLS backend
        // cannot initialise.
        client_builder().build()?;
        Ok(Self {
            address_policy: public_address,
        })
    }

    /// Resolve the observer's host once and refuse it unless every address
    /// is allowed.
    async fn checked_addresses(&self, observer: &Url) -> Result<Vec<SocketAddr>, Unmeasured> {
        let port = observer
            .port_or_known_default()
            .ok_or_else(|| Unmeasured::Rejected("the observer URL has no port".to_string()))?;
        let addresses: Vec<SocketAddr> = match observer.host() {
            Some(url::Host::Ipv4(ip)) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
            Some(url::Host::Ipv6(ip)) => vec![SocketAddr::new(IpAddr::V6(ip), port)],
            Some(url::Host::Domain(name)) => {
                tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((name, port)))
                    .await
                    .map_err(|_| {
                        Unmeasured::Unavailable(format!("resolving {name} did not finish in time"))
                    })?
                    .map_err(|error| {
                        Unmeasured::Unavailable(format!("{name} could not be resolved: {error}"))
                    })?
                    .collect()
            }
            None => {
                return Err(Unmeasured::Rejected(
                    "the observer URL has no host".to_string(),
                ))
            }
        };
        if addresses.is_empty() {
            return Err(Unmeasured::Unavailable(
                "the observer's host resolved to no address".to_string(),
            ));
        }
        // One disallowed answer refuses the host: a name that mixes public
        // and private addresses is not an internet observer.
        for address in &addresses {
            (self.address_policy)(address.ip()).map_err(|reason| {
                Unmeasured::Rejected(format!("the observer's address is not public ({reason})"))
            })?;
        }
        Ok(addresses)
    }

    /// Ask the observer at `observer` to measure.
    pub async fn measure(
        &self,
        observer: &Url,
        request: &MeasureRequest,
    ) -> Result<MeasureResponse, Unmeasured> {
        let addresses = self.checked_addresses(observer).await?;
        let http = pinned_client(observer, &addresses)?;
        send(&http, observer, request).await
    }
}

/// A client that connects to the observer's host only at `addresses`, the
/// ones already checked, so a second lookup at connect time cannot answer
/// differently.
fn pinned_client(observer: &Url, addresses: &[SocketAddr]) -> Result<reqwest::Client, Unmeasured> {
    let builder = match observer.host() {
        Some(url::Host::Domain(name)) => client_builder().resolve_to_addrs(name, addresses),
        _ => client_builder(),
    };
    builder
        .build()
        .map_err(|error| Unmeasured::Unavailable(format!("no HTTP client: {error}")))
}

/// The measurement endpoint beneath the observer URL's own path, so an
/// observer mounted under `/base/` is asked at `/base/v1/measure`.
fn measure_endpoint(observer: &Url) -> Url {
    let mut endpoint = observer.clone();
    let base = observer.path().trim_end_matches('/');
    endpoint.set_path(&format!("{base}{MEASURE_PATH}"));
    endpoint
}

async fn send(
    http: &reqwest::Client,
    observer: &Url,
    request: &MeasureRequest,
) -> Result<MeasureResponse, Unmeasured> {
    let response = http
        .post(measure_endpoint(observer))
        .json(request)
        .send()
        .await
        .map_err(|error| Unmeasured::Unavailable(describe_transport(&error)))?;
    let status = response.status();
    let retry_after_secs = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok());
    let body = read_capped(response).await?;
    interpret(status, retry_after_secs, &body)
}

fn describe_transport(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "it did not answer in time".to_string()
    } else if error.is_connect() {
        "the connection failed".to_string()
    } else {
        // reqwest's message names the URL, which is the operator's own
        // setting; no secret is involved.
        error.to_string()
    }
}

async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, Unmeasured> {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_ANSWER_BYTES {
                    return Err(Unmeasured::Rejected(format!(
                        "its answer is larger than {MAX_ANSWER_BYTES} bytes"
                    )));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(error) => return Err(Unmeasured::Unavailable(describe_transport(&error))),
        }
    }
}

/// What an observer's answer means. Pure, so every status is tested.
pub fn interpret(
    status: StatusCode,
    retry_after_secs: Option<u64>,
    body: &[u8],
) -> Result<MeasureResponse, Unmeasured> {
    if status == StatusCode::OK {
        let response: MeasureResponse = serde_json::from_slice(body)
            .map_err(|error| Unmeasured::Rejected(format!("unreadable answer: {error}")))?;
        // Two results for one port contradict each other; trusting either
        // would make the order of the answer decide.
        for (index, result) in response.ports.iter().enumerate() {
            if response.ports[..index]
                .iter()
                .any(|earlier| earlier.port == result.port)
            {
                return Err(Unmeasured::Rejected(format!(
                    "it answered port {} more than once",
                    result.port
                )));
            }
        }
        return Ok(response);
    }
    let refusal: Option<ObserverRefusal> = serde_json::from_slice(body).ok();
    match (status, refusal) {
        (StatusCode::TOO_MANY_REQUESTS, _) => Err(Unmeasured::RateLimited { retry_after_secs }),
        (_, Some(refusal)) => Err(match refusal.code {
            RefusalCode::RateLimited => Unmeasured::RateLimited { retry_after_secs },
            RefusalCode::OriginRefused => Unmeasured::OriginRefused(refusal.message),
            RefusalCode::InvalidRequest => Unmeasured::Rejected(refusal.message),
        }),
        (status, None) if status.is_server_error() => Err(Unmeasured::Unavailable(format!(
            "it answered HTTP {}",
            status.as_u16()
        ))),
        (status, None) => Err(Unmeasured::Rejected(format!(
            "it answered HTTP {}",
            status.as_u16()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{PortOutcome, PortResult};

    fn refusal(code: &str) -> Vec<u8> {
        format!(r#"{{"code":"{code}","message":"because"}}"#).into_bytes()
    }

    #[test]
    fn a_measurement_is_read() {
        let body =
            br#"{"ports":[{"port":80,"outcome":"reachable"},{"port":443,"outcome":"refused"}]}"#;
        assert_eq!(
            interpret(StatusCode::OK, None, body).unwrap().ports,
            vec![
                PortResult {
                    port: 80,
                    outcome: PortOutcome::Reachable
                },
                PortResult {
                    port: 443,
                    outcome: PortOutcome::Refused
                },
            ]
        );
    }

    #[test]
    fn a_rate_limited_observer_is_unmeasured() {
        assert_eq!(
            interpret(
                StatusCode::TOO_MANY_REQUESTS,
                Some(30),
                &refusal("rate_limited")
            ),
            Err(Unmeasured::RateLimited {
                retry_after_secs: Some(30)
            })
        );
        assert_eq!(
            interpret(StatusCode::TOO_MANY_REQUESTS, None, b"slow down"),
            Err(Unmeasured::RateLimited {
                retry_after_secs: None
            })
        );
    }

    #[test]
    fn a_failing_observer_is_unmeasured() {
        assert!(matches!(
            interpret(StatusCode::BAD_GATEWAY, None, b"<html>"),
            Err(Unmeasured::Unavailable(_))
        ));
        assert!(matches!(
            interpret(StatusCode::OK, None, b"not json"),
            Err(Unmeasured::Rejected(_))
        ));
        assert!(matches!(
            interpret(StatusCode::NOT_FOUND, None, b""),
            Err(Unmeasured::Rejected(_))
        ));
    }

    #[test]
    fn refusals_keep_their_reason() {
        assert_eq!(
            interpret(StatusCode::FORBIDDEN, None, &refusal("origin_refused")),
            Err(Unmeasured::OriginRefused("because".into()))
        );
        assert_eq!(
            interpret(StatusCode::BAD_REQUEST, None, &refusal("invalid_request")),
            Err(Unmeasured::Rejected("because".into()))
        );
    }

    #[tokio::test]
    async fn an_unreachable_observer_is_unmeasured() {
        // Nothing listens on this port once the listener is dropped.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let client = ObserverClient {
            address_policy: |_| Ok(()),
        };
        let url = Url::parse(&format!("http://{address}/")).unwrap();
        let request = MeasureRequest {
            challenges: Vec::new(),
            server_name: None,
        };
        assert!(matches!(
            client.measure(&url, &request).await,
            Err(Unmeasured::Unavailable(_))
        ));
    }

    fn empty_request() -> MeasureRequest {
        MeasureRequest {
            challenges: Vec::new(),
            server_name: None,
        }
    }

    #[tokio::test]
    async fn an_observer_on_a_private_address_is_never_contacted() {
        // Something listens, so only the address check can stop the request.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = ObserverClient::new().unwrap();
        for url in [
            format!("https://127.0.0.1:{port}/"),
            // A hostname is resolved and every answer checked.
            format!("https://localhost:{port}/"),
        ] {
            let result = client
                .measure(&Url::parse(&url).unwrap(), &empty_request())
                .await;
            assert!(
                matches!(&result, Err(Unmeasured::Rejected(reason)) if reason.contains("not public")),
                "{url}: {result:?}"
            );
        }
        let accepted = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
        assert!(accepted.is_err(), "no connection was made");
    }

    #[tokio::test]
    async fn a_hostname_connects_only_to_the_address_it_was_checked_at() {
        // `.invalid` never resolves, so the request can reach the listener
        // only through the pinned, already-checked address; without the
        // pin the connector's own lookup fails.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 4096];
            let read = socket.read(&mut buffer).await.unwrap();
            let head = String::from_utf8_lossy(&buffer[..read]).to_string();
            let body = br#"{"ports":[]}"#;
            let answer = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(answer.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            head
        });
        let observer = Url::parse(&format!(
            "http://observer.reach-test.invalid:{}/base/",
            address.port()
        ))
        .unwrap();
        let http = pinned_client(&observer, &[address]).unwrap();
        let response = send(&http, &observer, &empty_request()).await.unwrap();
        assert!(response.ports.is_empty());
        let head = server.await.unwrap();
        // Asked beneath the configured path, with the configured host name.
        assert!(head.starts_with("POST /base/v1/measure HTTP/1.1"), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains("host: observer.reach-test.invalid"),
            "{head}"
        );
    }

    #[test]
    fn the_endpoint_keeps_the_observer_path() {
        for (observer, endpoint) in [
            (
                "https://observer.example.com",
                "https://observer.example.com/v1/measure",
            ),
            (
                "https://observer.example.com/",
                "https://observer.example.com/v1/measure",
            ),
            (
                "https://observer.example.com/base/",
                "https://observer.example.com/base/v1/measure",
            ),
            (
                "https://observer.example.com/base",
                "https://observer.example.com/base/v1/measure",
            ),
        ] {
            assert_eq!(
                measure_endpoint(&Url::parse(observer).unwrap()).as_str(),
                endpoint
            );
        }
    }

    #[test]
    fn two_results_for_one_port_are_rejected() {
        let body =
            br#"{"ports":[{"port":80,"outcome":"reachable"},{"port":80,"outcome":"refused"}]}"#;
        assert!(matches!(
            interpret(StatusCode::OK, None, body),
            Err(Unmeasured::Rejected(reason)) if reason.contains("port 80 more than once")
        ));
    }

    #[test]
    fn only_public_addresses_are_allowed() {
        for private in [
            "10.0.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "::1",
            "::ffff:10.0.0.1",
            "fc00::1",
        ] {
            assert!(
                public_address(private.parse().unwrap()).is_err(),
                "{private}"
            );
        }
        for public in ["11.22.33.44", "2a01:4f9:1:2::3"] {
            assert!(public_address(public.parse().unwrap()).is_ok(), "{public}");
        }
    }
}
