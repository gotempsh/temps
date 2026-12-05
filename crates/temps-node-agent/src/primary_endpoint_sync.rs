// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! This worker's PostgreSQL HA primary endpoints
//! ([`temps_network::primary_endpoint`]).
//!
//! Polls the control plane every [`SyncTiming::interval`] for where each
//! cluster's endpoint forwards to, and runs the forwarder on this node's app
//! network with what it last heard. A control plane that cannot be reached
//! changes nothing: the endpoints keep forwarding to the last primary they
//! were given, which is still right unless the cluster fails over while the
//! control plane is down (apps' `POSTGRES_URL` also lists the members for
//! that case). A control plane that predates the endpoints answers 404 and
//! is asked again only every [`SyncTiming::unsupported_retry`].
//!
//! Load: one small GET per interval; the answer is the control plane's
//! in-memory table.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use temps_network::primary_endpoint::{NodeEndpointSlot, PrimaryEndpoint};
use thiserror::Error;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::AgentConfig;

/// How often the endpoints are read, and how failures back off.
#[derive(Debug, Clone, Copy)]
pub struct SyncTiming {
    /// Between two successful reads. With the control plane's 5 s monitor
    /// tick, a switchover reaches this node's endpoints within about 7 s.
    pub interval: Duration,
    /// The longest wait between attempts while the control plane fails.
    pub max_backoff: Duration,
    /// Between attempts against a control plane that predates the route.
    pub unsupported_retry: Duration,
}

impl Default for SyncTiming {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(2),
            max_backoff: Duration::from_secs(30),
            unsupported_retry: Duration::from_secs(60),
        }
    }
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PrimaryEndpointSyncError {
    #[error("could not read the primary endpoints from {url}: {reason}")]
    Request { url: String, reason: String },

    #[error("the control plane at {url} does not serve primary endpoints (it predates them)")]
    NotServed { url: String },

    #[error("the control plane answered {status} for {url}")]
    Status { url: String, status: u16 },

    #[error("the primary endpoints from {url} could not be read: {reason}")]
    Decode { url: String, reason: String },
}

#[derive(Deserialize)]
struct PrimaryEndpointsResponse {
    endpoints: Vec<PrimaryEndpoint>,
}

/// Start syncing this node's endpoints and serving them on the app network.
pub fn start(config: &AgentConfig, docker: Arc<bollard::Docker>, slot: NodeEndpointSlot) {
    let http = match crate::control_plane_client_builder(config)
        .timeout(REQUEST_TIMEOUT)
        .build()
    {
        Ok(http) => http,
        Err(error) => {
            warn!(
                node_id = config.node_id,
                error = %error,
                "Cannot build the client for PostgreSQL HA primary endpoints; apps on this node \
                 reach cluster members directly"
            );
            return;
        }
    };
    let url = endpoints_url(&config.control_plane_url, config.node_id);
    let (endpoints, receiver) = watch::channel(Vec::new());
    tokio::spawn(poll(
        http,
        url,
        config.token.clone(),
        endpoints,
        SyncTiming::default(),
    ));
    temps_network::primary_endpoint::spawn_node_endpoints(
        docker,
        temps_core::NETWORK_NAME.clone(),
        slot,
        receiver,
    );
}

fn endpoints_url(control_plane_url: &str, node_id: i32) -> String {
    format!(
        "{}/api/internal/nodes/{node_id}/postgres/primary-endpoints",
        control_plane_url.trim_end_matches('/')
    )
}

async fn fetch(
    http: &reqwest::Client,
    url: &str,
    token: &str,
) -> Result<Vec<PrimaryEndpoint>, PrimaryEndpointSyncError> {
    let response = http
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|error| PrimaryEndpointSyncError::Request {
            url: url.to_string(),
            reason: error.to_string(),
        })?;
    match response.status() {
        reqwest::StatusCode::OK => {}
        reqwest::StatusCode::NOT_FOUND => {
            return Err(PrimaryEndpointSyncError::NotServed {
                url: url.to_string(),
            })
        }
        status => {
            return Err(PrimaryEndpointSyncError::Status {
                url: url.to_string(),
                status: status.as_u16(),
            })
        }
    }
    response
        .json::<PrimaryEndpointsResponse>()
        .await
        .map(|body| body.endpoints)
        .map_err(|error| PrimaryEndpointSyncError::Decode {
            url: url.to_string(),
            reason: error.to_string(),
        })
}

/// Read the endpoints until the forwarder stops listening, publishing each
/// change to `endpoints`.
async fn poll(
    http: reqwest::Client,
    url: String,
    token: String,
    endpoints: watch::Sender<Vec<PrimaryEndpoint>>,
    timing: SyncTiming,
) {
    let mut last_error: Option<PrimaryEndpointSyncError> = None;
    let mut backoff = timing.interval;
    while !endpoints.is_closed() {
        let wait = match fetch(&http, &url, &token).await {
            Ok(current) => {
                endpoints.send_if_modified(|known| {
                    let changed = *known != current;
                    if changed {
                        debug!(
                            clusters = current.len(),
                            "PostgreSQL HA primary endpoints changed"
                        );
                        *known = current;
                    }
                    changed
                });
                if last_error.take().is_some() {
                    info!(%url, "Reading PostgreSQL HA primary endpoints again");
                }
                backoff = timing.interval;
                timing.interval
            }
            Err(error @ PrimaryEndpointSyncError::NotServed { .. }) => {
                if last_error.as_ref() != Some(&error) {
                    info!(error = %error, "This node serves no PostgreSQL HA primary endpoints until the control plane is upgraded");
                    last_error = Some(error);
                }
                timing.unsupported_retry
            }
            Err(error) => {
                if last_error.as_ref() != Some(&error) {
                    warn!(
                        error = %error,
                        "PostgreSQL HA primary endpoints keep their last targets until the \
                         control plane answers"
                    );
                    last_error = Some(error);
                }
                let wait = backoff;
                backoff = (backoff * 2).min(timing.max_backoff);
                wait
            }
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use std::sync::Mutex;
    use temps_network::primary_endpoint::Upstream;

    /// What the fake control plane answers next.
    #[derive(Clone)]
    struct Answer(Arc<Mutex<(StatusCode, String)>>);

    impl Answer {
        fn set(&self, status: StatusCode, body: serde_json::Value) {
            *self.0.lock().unwrap() = (status, body.to_string());
        }
    }

    async fn respond(State(answer): State<Answer>, headers: HeaderMap) -> (StatusCode, String) {
        if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer t0ken") {
            return (StatusCode::UNAUTHORIZED, String::new());
        }
        answer.0.lock().unwrap().clone()
    }

    async fn control_plane() -> (String, Answer) {
        let answer = Answer(Arc::new(Mutex::new((
            StatusCode::OK,
            r#"{"endpoints":[]}"#.to_string(),
        ))));
        let app = Router::new()
            .route(
                "/api/internal/nodes/{node_id}/postgres/primary-endpoints",
                get(respond),
            )
            .with_state(answer.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), answer)
    }

    fn quick() -> SyncTiming {
        SyncTiming {
            interval: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
            unsupported_retry: Duration::from_millis(40),
        }
    }

    fn body(member: &str) -> serde_json::Value {
        serde_json::json!({"endpoints": [{
            "service_id": 7,
            "listen_port": 6040,
            "upstream": {"member": member, "host": "10.0.0.2", "port": 6042}
        }]})
    }

    async fn next(receiver: &mut watch::Receiver<Vec<PrimaryEndpoint>>) -> Vec<PrimaryEndpoint> {
        tokio::time::timeout(Duration::from_secs(5), receiver.changed())
            .await
            .expect("a change within 5s")
            .unwrap();
        receiver.borrow_and_update().clone()
    }

    #[tokio::test]
    async fn changes_are_published_and_an_unreachable_control_plane_keeps_the_last_targets() {
        let (base, answer) = control_plane().await;
        answer.set(StatusCode::OK, body("postgres-orders-node-1"));
        let (endpoints, mut receiver) = watch::channel(Vec::new());
        let task = tokio::spawn(poll(
            reqwest::Client::new(),
            endpoints_url(&format!("{base}/"), 3),
            "t0ken".to_string(),
            endpoints,
            quick(),
        ));

        let first = next(&mut receiver).await;
        assert_eq!(
            first[0].upstream,
            Some(Upstream {
                member: "postgres-orders-node-1".into(),
                host: "10.0.0.2".into(),
                port: 6042,
            })
        );

        // A switchover: the next read moves the endpoint.
        answer.set(StatusCode::OK, body("postgres-orders-node-2"));
        let second = next(&mut receiver).await;
        assert_eq!(
            second[0].upstream.as_ref().map(|u| u.member.as_str()),
            Some("postgres-orders-node-2")
        );

        // The control plane fails: nothing changes.
        answer.set(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({}));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!receiver.has_changed().unwrap());
        assert_eq!(*receiver.borrow(), second);

        // An older control plane: still nothing dropped.
        answer.set(StatusCode::NOT_FOUND, serde_json::json!({}));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!receiver.has_changed().unwrap());

        // Recovery: the cluster was removed meanwhile.
        answer.set(StatusCode::OK, serde_json::json!({"endpoints": []}));
        assert!(next(&mut receiver).await.is_empty());

        drop(receiver);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the poller stops once nothing listens")
            .unwrap();
    }

    #[tokio::test]
    async fn every_failure_says_what_and_where() {
        let (base, answer) = control_plane().await;
        let http = reqwest::Client::new();
        let url = endpoints_url(&base, 3);

        answer.set(StatusCode::NOT_FOUND, serde_json::json!({}));
        assert_eq!(
            fetch(&http, &url, "t0ken").await,
            Err(PrimaryEndpointSyncError::NotServed { url: url.clone() })
        );
        assert_eq!(
            fetch(&http, &url, "wrong").await,
            Err(PrimaryEndpointSyncError::Status {
                url: url.clone(),
                status: 401
            })
        );
        answer.set(StatusCode::OK, serde_json::json!({"nope": 1}));
        assert!(matches!(
            fetch(&http, &url, "t0ken").await,
            Err(PrimaryEndpointSyncError::Decode { .. })
        ));
        let unreachable = endpoints_url("http://127.0.0.1:1", 3);
        let error = fetch(&http, &unreachable, "t0ken").await.unwrap_err();
        assert!(error.to_string().contains("127.0.0.1:1"), "{error}");
    }
}
