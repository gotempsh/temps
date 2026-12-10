// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How an instance asks the observer to measure it.
//!
//! The answer is either a per-port measurement or the reason there is
//! none. An observer that cannot be reached, answers slowly, is rate
//! limited, refuses this server's address or answers something unreadable
//! leaves the instance **unmeasured**: never reachable, never blocked.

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

pub struct ObserverClient {
    http: reqwest::Client,
}

/// Errors building the client. Construction only fails if the TLS backend
/// cannot initialise.
#[derive(Debug, thiserror::Error)]
#[error("could not build the HTTP client for the reachability observer: {0}")]
pub struct ClientBuildError(#[from] reqwest::Error);

impl ObserverClient {
    pub fn new() -> Result<Self, ClientBuildError> {
        let http = temps_core::http_client::client_builder()
            .timeout(OBSERVER_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            // The observer must answer itself; a redirect could hand the
            // measurement to someone else.
            .redirect(reqwest::redirect::Policy::none())
            // The observer measures the connection's source address: a proxy
            // would make it measure the proxy.
            .no_proxy()
            .build()?;
        Ok(Self { http })
    }

    /// Ask the observer at `observer` to measure.
    pub async fn measure(
        &self,
        observer: &Url,
        request: &MeasureRequest,
    ) -> Result<MeasureResponse, Unmeasured> {
        let endpoint = observer
            .join(MEASURE_PATH)
            .map_err(|error| Unmeasured::Rejected(format!("invalid observer URL: {error}")))?;
        let response = self
            .http
            .post(endpoint)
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
        return serde_json::from_slice(body)
            .map_err(|error| Unmeasured::Rejected(format!("unreadable answer: {error}")));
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
        let client = ObserverClient::new().unwrap();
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
}
